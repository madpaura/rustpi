//! One camera's stream on its own thread: RTSP over TCP (login, DESCRIBE, SETUP, PLAY,
//! keep-alives), RTP unpacked into access units, the VideoCore's H.264 decoder writing into
//! buffers shared with the display (zero copy). Pictures are shown as soon as they are
//! decoded (live: no timing of our own); the window is told through a channel byte. A lost
//! connection is retried with a growing pause; a refused login is not (the password is wrong
//! until the user changes it).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use cctv::auth::Credentials;
use cctv::config::Camera;
use cctv::rtp::H264;
use cctv::rtsp::{self, Client, Event, Item};
use cctv::sps;
use vibe_rt::channel::Channel;
use vibe_rt::net::TcpStream;
use vibe_rt::secret::SecretBuf;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Error, Handle};

use crate::decoder::{DecodeError, Decoder};

/// Shared picture buffers: decoding, on screen, the ones it replaced (kept a while: the
/// display may still be reading them, see the app), one waiting to be shown.
pub const POOL: usize = 8;
/// Input buffers of this size hold an access unit (a 3 MP key frame is a few hundred KiB).
const INPUT_SIZE: usize = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// No answer to a request, or no video for this long while playing: the connection is dead.
const STALL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    /// Pictures are coming: their visible size.
    Playing(u32, u32),
    /// Waiting to try again (the reason).
    Retrying(String),
    /// Given up (the reason): a refused login, a stream without H.264.
    Failed(String),
    /// The stream is larger than the decoder takes (its size).
    TooLarge(u32, u32),
}

/// A picture to show: its buffer (zero copy) and the stream generation it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub buffer: usize,
    pub generation: u32,
}

pub struct NewBuffer {
    pub index: u8,
    pub vmo: Handle,
    pub layout: vibe_app::VideoLayout,
}

pub struct State {
    pub quit: bool,
    pub status: Status,
    /// The newest decoded picture not yet taken by the window (an older one not taken is
    /// given back unseen).
    pub frame: Option<Frame>,
    /// Buffers the window let go of.
    pub released: Vec<usize>,
    /// Buffers to register with the compositor (a new decoder).
    pub new_buffers: Vec<NewBuffer>,
    /// Counts decoders (pictures of an older one are not shown).
    pub generation: u32,
    /// The window has not read the wake-up byte yet.
    pub woken: bool,
    pub stats: Stats,
    /// Play the camera's sound (where, how loud), or not.
    pub sound: Option<(vibe_rt::audio::Dest, i32)>,
    /// The stream has sound we can play.
    pub has_sound: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub pictures: u64,
    pub units: u64,
    pub lost: u64,
    pub dropped: u64,
}

pub struct Shared {
    pub state: Mutex<State>,
    pub cv: Condvar,
    /// One byte per wake-up of the window (it watches the other end).
    wake: Channel,
}

impl Shared {
    pub fn new(wake: Channel) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State {
                quit: false,
                status: Status::Connecting,
                frame: None,
                released: Vec::new(),
                new_buffers: Vec::new(),
                generation: 0,
                woken: false,
                stats: Stats::default(),
                sound: None,
                has_sound: false,
            }),
            cv: Condvar::new(),
            wake,
        })
    }

    fn wake(&self, s: &mut State) {
        if !s.woken {
            s.woken = true;
            let _ = self.wake.write(&[1], &mut Vec::new());
        }
    }

    fn set_status(&self, st: Status) {
        let mut s = self.state.lock();
        if s.status != st {
            s.status = st;
            self.wake(&mut s);
        }
    }

    pub fn stop(&self) {
        self.state.lock().quit = true;
        self.cv.notify_all();
    }

    fn quit(&self) -> bool {
        self.state.lock().quit
    }
}

/// Why a session ended.
enum End {
    Quit,
    /// Try again after a pause.
    Retry(String),
    /// Do not try again.
    Fatal(String),
    /// Do not try again: the pictures are this large.
    TooLarge(u32, u32),
}

/// Waits (in short steps, while `quit` says no) for the network to have an address, up to
/// 30 s: started with the desktop (kiosk mode), we come up seconds before WiFi and DHCP do,
/// and a first try would only fail and lengthen the pause before the next.
pub fn wait_network(quit: &dyn Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !quit() && Instant::now() < until {
        if vibe_rt::net::interface().is_ok_and(|i| i.addr.is_some()) {
            return;
        }
        vibe_rt::time::sleep(Duration::from_millis(250));
    }
}

/// Runs `cam`'s stream (`main`: the full-quality one; `audio`: its sound track too) until
/// [`Shared::stop`].
pub fn run(shared: Arc<Shared>, resource: Handle, cam: Camera, main: bool, audio: bool, password: SecretBuf) {
    let url = cam.url(main);
    let mut pause = Duration::from_secs(1);
    let begun = Instant::now();
    wait_network(&|| shared.quit());
    loop {
        if shared.quit() {
            return;
        }
        shared.set_status(Status::Connecting);
        let started = Instant::now();
        match session(&shared, &resource, &cam, &url, audio, password.as_slice()) {
            End::Quit => return,
            end @ (End::Fatal(_) | End::TooLarge(..)) => {
                let st = match end {
                    End::TooLarge(w, h) => {
                        vibe_rt::println!("cctv: {}: {}x{} is larger than the decoder takes", cam.name, w, h);
                        Status::TooLarge(w, h)
                    }
                    End::Fatal(why) => {
                        vibe_rt::println!("cctv: {}: {}", cam.name, why);
                        Status::Failed(why)
                    }
                    _ => unreachable!(),
                };
                shared.set_status(st);
                // Stay until stopped (the window shows the reason).
                let mut s = shared.state.lock();
                while !s.quit {
                    s = shared.cv.wait(s);
                }
                return;
            }
            End::Retry(why) => {
                vibe_rt::println!("cctv: {}: {} (trying again in {} s)", cam.name, why, pause.as_secs());
                shared.set_status(Status::Retrying(why));
                if started.elapsed() > Duration::from_secs(30) {
                    pause = Duration::from_secs(1); // it had been working
                }
                let until = Instant::now() + pause;
                let mut s = shared.state.lock();
                while !s.quit && Instant::now() < until {
                    s = shared.cv.wait_deadline(s, Some(until)).0;
                }
                drop(s);
                // Just after start-up (WiFi still settling: cameras unreachable for a few
                // seconds) the pause stays short; later it grows.
                let cap = if begun.elapsed() < Duration::from_secs(60) { 2 } else { 30 };
                pause = (pause * 2).min(Duration::from_secs(cap));
            }
        }
    }
}

/// Random hex for Digest's client nonce.
fn cnonce() -> String {
    let mut b = [0u8; 8];
    let _ = vibe_rt::random::fill(&mut b);
    let mut s = String::new();
    for x in b {
        s.push_str(&alloc::format!("{x:02x}"));
    }
    s
}

struct Conn {
    tcp: TcpStream,
    buf: Vec<u8>,
    start: usize,
}

impl Conn {
    /// Reads more into the buffer (up to the stream's read timeout). `Ok(false)`: nothing came.
    fn fill(&mut self) -> Result<bool, Error> {
        if self.start > 0 && self.start * 2 >= self.buf.len() {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        let old = self.buf.len();
        self.buf.resize(old + 64 * 1024, 0);
        match self.tcp.read(&mut self.buf[old..]) {
            Ok(0) => {
                self.buf.truncate(old);
                Err(Error::PEER_CLOSED)
            }
            Ok(n) => {
                self.buf.truncate(old + n);
                Ok(true)
            }
            Err(Error::TIMED_OUT) => {
                self.buf.truncate(old);
                Ok(false)
            }
            Err(e) => {
                self.buf.truncate(old);
                Err(e)
            }
        }
    }
}

/// The sound of a session: its payload type, A-law (else µ-law), the output while playing.
struct Sound {
    payload: u8,
    alaw: bool,
    rate: u32,
    out: Option<(vibe_rt::audio::Output, (vibe_rt::audio::Dest, i32))>,
    pcm: Vec<i16>,
    /// Samples held back until about 200 ms are there (at the start and after the output ran
    /// dry): a live stream trickles in small packets, and an output fed one at a time keeps
    /// running dry.
    pending: Vec<i16>,
    primed: bool,
    underruns: u32,
    /// For the log: packets, samples written, samples dropped.
    packets: u64,
    written: u64,
    dropped: u64,
}

impl Sound {
    fn new(payload: u8, alaw: bool, rate: u32) -> Sound {
        Sound {
            payload,
            alaw,
            rate,
            out: None,
            pcm: Vec::new(),
            pending: Vec::new(),
            primed: false,
            underruns: 0,
            packets: 0,
            written: 0,
            dropped: 0,
        }
    }

    /// One line for the log (and the counters start again).
    fn report(&mut self) -> Option<String> {
        let out = self.out.as_mut()?;
        let line = alloc::format!(
            "sound {} Hz {} to {:?}: {} packets, {} samples played, {} dropped, {} underruns",
            self.rate,
            if self.alaw { "A-law" } else { "u-law" },
            out.1 .0,
            self.packets,
            self.written,
            self.dropped,
            out.0.underruns()
        );
        (self.packets, self.written, self.dropped) = (0, 0, 0);
        Some(line)
    }
}

impl Sound {
    /// One RTP packet of the sound track: played when the window wants sound.
    fn push(&mut self, shared: &Shared, resource: &Handle, packet: &[u8]) {
        let want = shared.state.lock().sound;
        let Some(sd) = want else {
            self.out = None; // muted: the output goes (and its buffer with it)
            return;
        };
        let Some((h, payload)) = cctv::rtp::parse(packet) else { return };
        if h.payload_type != self.payload {
            return;
        }
        if self.out.as_ref().is_none_or(|(_, cur)| cur.0 != sd.0) {
            match vibe_rt::audio::Output::open(resource, self.rate, 1, sd.0) {
                Ok(mut o) => {
                    let _ = o.set_volume(sd.1, sd.0);
                    vibe_rt::println!("cctv: sound on: {} Hz mono to {:?}, {} cB", self.rate, sd.0, sd.1);
                    self.out = Some((o, sd));
                    self.primed = false;
                    self.pending.clear();
                }
                Err(e) => {
                    vibe_rt::println!("cctv: no sound output ({e:?})");
                    shared.state.lock().sound = None;
                    return;
                }
            }
        }
        let Some((out, cur)) = self.out.as_mut() else { return };
        if *cur != sd {
            let _ = out.set_volume(sd.1, sd.0);
            *cur = sd;
        }
        let dec = if self.alaw { cctv::g711::alaw } else { cctv::g711::ulaw };
        self.packets += 1;
        // The output ran dry: fill a little again before playing on.
        let u = out.underruns();
        if u != self.underruns {
            self.underruns = u;
            self.primed = false;
        }
        self.pending.extend(payload.iter().map(|&b| dec(b)));
        if !self.primed && self.pending.len() < self.rate as usize / 5 {
            return;
        }
        self.primed = true;
        self.pcm.clear();
        self.pcm.append(&mut self.pending);
        // Live: what does not fit now is dropped (no growing delay).
        let n = self.pcm.len().min(out.room());
        if let Ok(w) = out.write(&self.pcm[..n]) {
            self.written += w as u64;
            self.dropped += (self.pcm.len() - w) as u64;
        }
    }
}

fn session(shared: &Shared, resource: &Handle, cam: &Camera, url: &str, audio: bool, password: &[u8]) -> End {
    let addr = match vibe_rt::net::Ipv4Addr::parse(&cam.host)
        .map(Ok)
        .unwrap_or_else(|| vibe_rt::net::resolve(&cam.host).and_then(|v| v.first().copied().ok_or(Error::NOT_FOUND)))
    {
        Ok(ip) => vibe_rt::net::SocketAddr::v4(ip, cam.port),
        Err(e) => return End::Retry(alloc::format!("cannot find {} ({:?})", cam.host, e)),
    };
    let tcp = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(t) => t,
        Err(e) => return End::Retry(alloc::format!("cannot connect to {} ({:?})", cam.host, e)),
    };
    let mut c = Conn { tcp, buf: Vec::new(), start: 0 };
    c.tcp.set_read_timeout(Some(Duration::from_millis(20)));
    let mut client = Client::new(url, Credentials::new(&cam.user, password), &cnonce());
    if audio {
        client = client.with_audio();
    }
    let mut sound: Option<Sound> = None;
    if let Err(e) = c.tcp.write_all(&client.start()) {
        return End::Retry(alloc::format!("connection lost ({e:?})"));
    }
    let mut depack: Option<H264> = None;
    let mut dec: Option<Decoder> = None;
    let mut generation = 0u32;
    // Buffers the window holds (or that wait for it): not the decoder's.
    let mut out = [false; POOL];
    let mut handles: Vec<(Handle, u32)> = Vec::new();
    let mut last_rx = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut pending_units: VecDeque<(i64, Vec<u8>)> = VecDeque::new();
    let mut ts_base: Option<u32> = None;
    // Logged every 5 s while playing: what came, what the decoder gave, what was lost.
    let mut stat_at = Instant::now();
    let mut stat_last = Stats::default();
    let mut sent_units = 0u64;
    let end = loop {
        if stat_at.elapsed() >= Duration::from_secs(5) && client.playing() {
            stat_at = Instant::now();
            let st = shared.state.lock().stats;
            vibe_rt::println!(
                "cctv: {}: {} units in, {} to the decoder, {} pictures out, {} packets lost, {} units dropped (5 s)",
                cam.name,
                st.units - stat_last.units,
                sent_units,
                st.pictures - stat_last.pictures,
                st.lost - stat_last.lost,
                st.dropped - stat_last.dropped
            );
            stat_last = st;
            sent_units = 0;
            if let Some(line) = sound.as_mut().and_then(Sound::report) {
                vibe_rt::println!("cctv: {}: {}", cam.name, line);
            }
        }
        if shared.quit() {
            break End::Quit;
        }
        match c.fill() {
            Ok(true) => last_rx = Instant::now(),
            Ok(false) => {}
            Err(e) => break End::Retry(alloc::format!("connection lost ({e:?})")),
        }
        if last_rx.elapsed() > STALL {
            break End::Retry(String::from("the camera stopped sending"));
        }
        // Everything complete in the buffer.
        let mut fatal = None;
        loop {
            let item = match rtsp::read(&c.buf[c.start..]) {
                Ok(i) => i,
                Err(e) => {
                    fatal = Some(End::Retry(alloc::format!("bad data from the camera ({e:?})")));
                    break;
                }
            };
            match item {
                Item::More => break,
                Item::Skip(n) => c.start += n,
                Item::Response(r, n) => {
                    c.start += n;
                    match client.on_response(&r) {
                        Ok(Event::Send(b)) => {
                            if c.tcp.write_all(&b).is_err() {
                                fatal = Some(End::Retry(String::from("connection lost")));
                                break;
                            }
                        }
                        Ok(Event::Playing) => {
                            let v = client.video().cloned().unwrap_or_default();
                            depack = Some(H264::new(v.payload, &v.parameter_sets()));
                            sound = client.audio().map(|a| {
                                vibe_rt::println!(
                                    "cctv: {}: the stream has sound ({} {} Hz, payload {}, transport {})",
                                    cam.name,
                                    a.encoding,
                                    a.clock_rate,
                                    a.payload,
                                    client.audio_transport.as_deref().unwrap_or("?")
                                );
                                Sound::new(a.payload, a.encoding.eq_ignore_ascii_case("PCMA"), a.clock_rate.max(8000))
                            });
                            shared.state.lock().has_sound = sound.is_some();
                            shared.wake(&mut shared.state.lock());
                        }
                        Ok(Event::Nothing) => {}
                        Err(rtsp::Error::Unauthorized) => {
                            fatal = Some(End::Fatal(String::from("the camera refused the user name or password")));
                            break;
                        }
                        Err(rtsp::Error::NoVideo) => {
                            fatal = Some(End::Fatal(String::from("the stream has no H.264 video")));
                            break;
                        }
                        Err(e) => {
                            fatal = Some(End::Retry(alloc::format!("the camera said {e:?}")));
                            break;
                        }
                    }
                }
                Item::Frame(ch, payload, n) => {
                    if ch == 0
                        && let Some(d) = &mut depack
                    {
                        d.push(payload);
                    }
                    if ch == 2
                        && let Some(snd) = &mut sound
                    {
                        snd.push(shared, resource, payload);
                    }
                    c.start += n;
                }
            }
        }
        if let Some(f) = fatal {
            break f;
        }
        if client.playing() && last_keepalive.elapsed() > Duration::from_secs(client.timeout_s() as u64 / 2) {
            last_keepalive = Instant::now();
            if c.tcp.write_all(&client.keepalive()).is_err() {
                break End::Retry(String::from("connection lost"));
            }
        }
        // Access units: the decoder is made at the first key frame (its size from the SPS).
        if let Some(d) = &mut depack {
            while let Some(u) = d.pop() {
                if dec.is_none() {
                    let Some(info) = d.sps().and_then(sps::parse) else {
                        continue;
                    };
                    if too_large(info.width, info.height) {
                        fatal = Some(End::TooLarge(info.width, info.height));
                        break;
                    }
                    match start_decoder(shared, resource, info.width, info.height, &mut out) {
                        Ok((nd, h)) => {
                            dec = Some(nd);
                            handles = h;
                            let mut s = shared.state.lock();
                            s.generation = s.generation.wrapping_add(1);
                            generation = s.generation;
                            s.status = Status::Playing(info.width, info.height);
                            shared.wake(&mut s);
                        }
                        Err(why) => {
                            fatal = Some(End::Fatal(why));
                            break;
                        }
                    }
                }
                let base = *ts_base.get_or_insert(u.timestamp);
                let pts = (u.timestamp.wrapping_sub(base) as u64 * 1_000_000 / 90_000) as i64;
                if pending_units.len() >= 8 {
                    pending_units.pop_front(); // the decoder is behind: drop the oldest
                    shared.state.lock().stats.dropped += 1;
                }
                pending_units.push_back((pts, u.data));
            }
            let st = d.stats;
            let mut s = shared.state.lock();
            s.stats.units = st.units;
            s.stats.lost = st.lost;
            s.stats.dropped = st.dropped;
        }
        if let Some(f) = fatal {
            break f;
        }
        let Some(decoder) = dec.as_mut() else { continue };
        // Buffers the window gave back.
        let released = core::mem::take(&mut shared.state.lock().released);
        for i in released {
            if i < POOL && out[i] {
                out[i] = false;
                let _ = decoder.give(i);
            }
        }
        while let Some((pts, data)) = pending_units.front() {
            let pts = *pts;
            match decoder.send(pts, 0, |buf| {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                n
            }) {
                Ok(true) => {
                    pending_units.pop_front();
                    sent_units += 1;
                }
                Ok(false) => break,
                Err(e) => {
                    fatal = Some(End::Retry(alloc::format!("the decoder failed ({e:?})")));
                    break;
                }
            }
        }
        if let Some(f) = fatal {
            break f;
        }
        loop {
            let pic = match decoder.poll(Duration::from_millis(0)) {
                Ok(p) => p,
                Err(e) => {
                    fatal = Some(End::Retry(alloc::format!("the decoder failed ({e:?})")));
                    break;
                }
            };
            let Some(p) = pic else { break };
            let _ = decoder.recycle(p);
            out[p.index] = true;
            let mut s = shared.state.lock();
            s.stats.pictures += 1;
            if let Some(old) = s.frame.replace(Frame { buffer: p.index, generation }) {
                // Never shown: straight back.
                out[old.buffer] = false;
                drop(s);
                let _ = decoder.give(old.buffer);
                s = shared.state.lock();
            }
            shared.wake(&mut s);
        }
        if let Some(f) = fatal {
            break f;
        }
    };
    let _ = c.tcp.write_all(&client.teardown());
    // The window must stop showing these buffers before they go.
    {
        let mut s = shared.state.lock();
        s.frame = None;
        s.generation = s.generation.wrapping_add(1);
        shared.wake(&mut s);
    }
    drop(dec);
    drop(handles);
    end
}

/// The Pi 3's H.264 decoder: up to 1920x1088 (8160 macroblocks), sides up to 2048 (larger is
/// refused by the firmware: measured with the Video app).
fn too_large(width: u32, height: u32) -> bool {
    width.div_ceil(16) * height.div_ceil(16) > 8160 || width > 2048 || height > 2048
}

/// A decoder for `width x height` with a pool of shared buffers, all given to it; the pool's
/// VMOs go to the window to register.
fn start_decoder(
    shared: &Shared,
    resource: &Handle,
    width: u32,
    height: u32,
    out: &mut [bool; POOL],
) -> Result<(Decoder, Vec<(Handle, u32)>), String> {
    let need = crate::gpumem::decoder_need(width, height);
    if let Some(free) = crate::gpumem::free_reloc(resource)
        && free < need
    {
        return Err(alloc::format!(
            "not enough GPU memory: {} MiB free, this stream needs about {} MiB",
            free >> 20,
            need >> 20
        ));
    }
    let size = crate::decoder::output_size(width, height);
    let (stride, rows) = (width.next_multiple_of(32), height.next_multiple_of(16));
    let y = stride * rows;
    let layout = vibe_app::VideoLayout {
        width,
        height,
        offsets: [0, y, y + y / 4],
        pitches: [stride, stride / 2, stride / 2],
        bt709: height >= 720,
        format: vibe_app::VIDEO_I420,
    };
    let mut pool = Vec::new();
    let mut give = Vec::new();
    for i in 0..POOL {
        let (vmo, vc) = vibe_rt::vc::buffer(resource, size).map_err(|e| alloc::format!("no picture memory ({e:?})"))?;
        let h = vibe_rt::handle::AsHandle::as_handle(&vmo);
        let keep = h.duplicate(vibe_rt::abi::rights::SAME).map_err(|e| alloc::format!("{e:?}"))?;
        give.push(NewBuffer { index: i as u8, vmo: vmo.into_handle(), layout });
        pool.push((keep, vc));
    }
    let handles: Vec<u32> = pool.iter().map(|p| p.1).collect();
    let mut dec = Decoder::new(resource, width, height, 0, INPUT_SIZE, Some(&handles)).map_err(|e| match e {
        DecodeError::Os(Error::TIMED_OUT) => String::from("the hardware decoder is busy (too many streams?)"),
        e => alloc::format!("the hardware decoder failed ({e:?})"),
    })?;
    for (i, o) in out.iter_mut().enumerate() {
        *o = false;
        let _ = dec.give(i);
    }
    let mut s = shared.state.lock();
    s.new_buffers = give;
    s.frame = None;
    s.released.clear();
    drop(s);
    vibe_rt::println!("cctv: decoding {}x{} into {} shared buffers", width, height, POOL);
    Ok((dec, pool))
}
