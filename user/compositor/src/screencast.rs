//! Debug screen capture (cargo feature `screencast`, `cargo xtask ... --screencast`; never in
//! normal builds): a TCP server on port 7070 that streams the screen to `cargo xtask capture`,
//! which writes PNG screenshots or videos (through the host's ffmpeg).
//!
//! The compositor copies what it presents into a shared copy of the screen, only while a viewer
//! is connected: the damaged rectangles of each frame mark 64x64 tiles dirty. The server thread
//! takes the dirty tiles (runs of them per tile row), compresses them (DEFLATE, fastest level)
//! and sends them, at most `fps` times a second. A new viewer pokes the compositor through a
//! channel (the last item of its wait set) for one full copy, so an idle desktop is sent too.
//!
//! Wire format (after an HTTP/1.0 response header, `GET /stream?fps=N` or `GET /screen` for one
//! frame): `VSC1`, then frames: `FRM2`, width u32, height u32, time us u64, tile count u32, and
//! per tile x, y, w, h (u16 each), compressed length u32, DEFLATE of w*h pixels (u32 LE,
//! 0xAARRGGBB: B G R A bytes, premultiplied: alpha is kept); then the videos: a count u32
//! (`u32::MAX`: the same pictures as the frame before) and that many records ([`pack_video`]).
//! All little-endian.
//!
//! With the `remote-input` feature, `POST /input` hands evdev events to the compositor as if a
//! device sent them (`cargo xtask input`). Body: records of 12 bytes, type u16, code u16, value
//! i32, then the milliseconds to wait before the event u32, all little-endian; at most 4096
//! records and 120 s of waits. The server plays them with that timing (a script is one
//! connection: the network's own timing does not matter), handing over each `SYN_REPORT`'s
//! batch, and answers `200` when done.
//!
//! What the screen shows is more than the framebuffer: the hardware cursor and the videos on the
//! display's video planes (the Pi's HVS) are composed by the display hardware. The compositor
//! hands both to the server while a viewer watches ([`Cast::set_cursor`], [`Cast::set_videos`]).
//! The cursor is drawn into the tiles sent. Each new video picture is sent as it is, I420 and
//! reduced to at most [`VIDEO_MAX_W`] wide (a converted 1080p picture would be 8 MB: the
//! network could not carry 15 a second), and the viewer composes it as the display does: under
//! the framebuffer, seen through its transparent pixels (premultiplied: `fb + video × (1 −
//! alpha)`). Pictures are read (uncached firmware memory) outside the lock the compositor copies
//! under; one the decoder overwrites meanwhile may tear in the recording, never on the screen.
//! QEMU's software cursor is already in the framebuffer.
//!
//! For debugging only: no authentication, anyone on the network who connects sees the screen
//! (and with `remote-input`, controls the mouse and keyboard).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_rt::abi::signals;
use vibe_rt::channel::Channel;
use vibe_rt::net::{TcpListener, TcpStream};
use vibe_rt::println;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::thread;
use vibe_rt::time::Instant;
use vibe_rt::vmo::Mapping;

pub const PORT: u16 = 7070;
const TILE: u32 = 64;

/// A poke asking for a full copy of the screen, and one saying input is queued.
const POKE_FULL: u8 = 1;
#[cfg(feature = "remote-input")]
const POKE_INPUT: u8 = 2;
/// Records one `POST /input` may carry, their size, and the total wait they may ask for.
#[cfg(feature = "remote-input")]
const INPUT_MAX: usize = 4096;
#[cfg(feature = "remote-input")]
const RECORD: usize = 12;
#[cfg(feature = "remote-input")]
const INPUT_WAIT_MAX_MS: u64 = 120_000;

struct Screen {
    w: u32,
    h: u32,
    pixels: Vec<u32>,
    /// One flag per tile, row-major.
    dirty: Vec<bool>,
    any: bool,
    /// A viewer is connected: the compositor copies.
    active: bool,
    /// Full copies made so far: a new viewer waits for the next one before its first frame
    /// (damage presented before the compositor saw the poke is only part of the screen).
    full_seq: u64,
    /// Remote input waiting for the compositor (`remote-input`).
    input: Vec<vibe_rt::input::InputEvent>,
    /// Videos on the display's planes, bottom first, and a counter of pictures set.
    videos: Vec<VideoLayer>,
    video_gen: u64,
    /// The hardware cursor, if shown.
    cursor: Option<CursorLayer>,
}

/// A video picture on a display plane: its buffer (I420), the part shown and where.
#[derive(Clone)]
pub struct VideoLayer {
    pub map: Arc<Mapping>,
    pub offsets: [u32; 3],
    pub pitches: [u32; 3],
    pub bt709: bool,
    /// (x, y, w, h) in the picture.
    pub src: (u32, u32, u32, u32),
    /// (x, y, w, h) on the screen.
    pub dst: (u32, u32, u32, u32),
}

/// The hardware cursor: its image's top-left corner on the screen and its pixels
/// (premultiplied), `w × h`.
#[derive(Clone)]
pub struct CursorLayer {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub pixels: Arc<Vec<u32>>,
}

impl CursorLayer {
    fn same(&self, o: &CursorLayer) -> bool {
        (self.x, self.y, self.w, self.h) == (o.x, o.y, o.w, o.h)
            && Arc::ptr_eq(&self.pixels, &o.pixels)
    }
}

impl Screen {
    fn cols(&self) -> u32 {
        self.w.div_ceil(TILE)
    }

    fn mark(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        let cols = self.cols();
        for ty in y / TILE..=(y + h - 1).min(self.h - 1) / TILE {
            for tx in x / TILE..=(x + w - 1).min(self.w - 1) / TILE {
                self.dirty[(ty * cols + tx) as usize] = true;
            }
        }
        self.any = true;
    }

    /// Marks a rectangle that may lie partly (or wholly) off the screen.
    fn mark_clipped(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let x1 = x.saturating_add(w).min(self.w as i32);
        let y1 = y.saturating_add(h).min(self.h as i32);
        if x1 > x0 && y1 > y0 {
            self.mark(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32);
        }
    }
}

type Shared = Arc<(Mutex<Screen>, Condvar)>;

pub struct Cast {
    shared: Shared,
    /// Readable when the server wants a full copy.
    poke: Channel,
    /// The cursor as last given (compared without taking the lock).
    cursor: Option<CursorLayer>,
    /// A new viewer: the cursor and videos must be given again.
    resend: bool,
}

impl Cast {
    /// Starts the server thread; `None` if it cannot listen.
    pub fn start() -> Option<Cast> {
        let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
            Ok(l) => l,
            Err(e) => {
                println!("compositor: screencast: cannot listen on {}: {:?}", PORT, e);
                return None;
            }
        };
        let (mine, theirs) = Channel::create().ok()?;
        let shared: Shared = Arc::new((
            Mutex::new(Screen {
                w: 0,
                h: 0,
                pixels: Vec::new(),
                dirty: Vec::new(),
                any: false,
                active: false,
                full_seq: 0,
                input: Vec::new(),
                videos: Vec::new(),
                video_gen: 0,
                cursor: None,
            }),
            Condvar::new(),
        ));
        let s = shared.clone();
        if thread::spawn(move || serve(listener, s, theirs)).is_err() {
            return None;
        }
        println!(
            "compositor: screencast on port {} (debug build: anyone on the network can watch)",
            PORT
        );
        Some(Cast {
            shared,
            poke: mine,
            cursor: None,
            resend: false,
        })
    }

    pub fn channel(&self) -> &Channel {
        &self.poke
    }

    /// The server poked (the channel was readable): a full copy if it asked for one. Returns
    /// the remote input queued meanwhile (`remote-input`; else nothing).
    pub fn poked(
        &mut self,
        fb: &[u32],
        w: u32,
        h: u32,
        stride: usize,
    ) -> Vec<vibe_rt::input::InputEvent> {
        let mut buf = Vec::new();
        let mut full = false;
        while self.poke.read(&mut buf, &mut Vec::new()).is_ok() {
            full |= buf.contains(&POKE_FULL);
        }
        if full {
            self.copy(fb, w, h, stride, None);
            // The cursor as last given (kept even without a viewer); the videos come from the
            // compositor right after this ([`Cast::take_resend`], then [`Cast::full_done`]).
            self.shared.0.lock().cursor = self.cursor.clone();
            self.resend = true;
        }
        core::mem::take(&mut self.shared.0.lock().input)
    }

    /// The full copy a new viewer waits for is complete (screen, cursor, videos): its first
    /// frame may go.
    pub fn full_done(&mut self) {
        let (lock, cv) = &*self.shared;
        lock.lock().full_seq += 1;
        cv.notify_all();
    }

    /// A viewer is watching (the compositor gives the cursor and videos only then).
    pub fn active(&self) -> bool {
        self.shared.0.lock().active
    }

    /// True once after a new viewer came: give the videos and the cursor again.
    pub fn take_resend(&mut self) -> bool {
        core::mem::take(&mut self.resend)
    }

    /// The videos on the display's planes now (bottom first); a new picture each video frame.
    pub fn set_videos(&mut self, layers: Vec<VideoLayer>) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock();
        if !s.active {
            return;
        }
        s.videos = layers;
        s.video_gen += 1;
        cv.notify_one();
    }

    /// The hardware cursor (`None`: hidden). Cheap when nothing changed.
    pub fn set_cursor(&mut self, c: Option<CursorLayer>) {
        let same = match (&self.cursor, &c) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same(b),
            _ => false,
        };
        if same {
            return;
        }
        self.cursor = c.clone();
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock();
        if !s.active {
            return;
        }
        for k in [s.cursor.clone(), c.clone()].into_iter().flatten() {
            s.mark_clipped(k.x, k.y, k.w as i32, k.h as i32);
        }
        s.cursor = c;
        cv.notify_one();
    }

    /// After a present: copies the damaged rectangles (x, y, w, h) while a viewer watches.
    pub fn presented(
        &mut self,
        fb: &[u32],
        w: u32,
        h: u32,
        stride: usize,
        rects: &[(u32, u32, u32, u32)],
    ) {
        if !self.shared.0.lock().active {
            return;
        }
        self.copy(fb, w, h, stride, Some(rects));
    }

    fn copy(
        &mut self,
        fb: &[u32],
        w: u32,
        h: u32,
        stride: usize,
        rects: Option<&[(u32, u32, u32, u32)]>,
    ) {
        let (lock, cv) = &*self.shared;
        let mut s = lock.lock();
        if !s.active {
            return;
        }
        let full = rects.is_none() || s.w != w || s.h != h;
        if s.w != w || s.h != h {
            s.w = w;
            s.h = h;
            s.pixels = vec![0; (w * h) as usize];
            s.dirty = vec![false; (w.div_ceil(TILE) * h.div_ceil(TILE)) as usize];
        }
        let all = [(0, 0, w, h)];
        let list = if full {
            &all[..]
        } else {
            rects.unwrap_or(&all)
        };
        for &(x, y, rw, rh) in list {
            let (x, y) = (x.min(w), y.min(h));
            let (rw, rh) = (rw.min(w - x), rh.min(h - y));
            for row in y..y + rh {
                let src = row as usize * stride + x as usize;
                let dst = (row * w + x) as usize;
                if let (Some(from), Some(to)) = (
                    fb.get(src..src + rw as usize),
                    s.pixels.get_mut(dst..dst + rw as usize),
                ) {
                    to.copy_from_slice(from);
                }
            }
            s.mark(x, y, rw, rh);
        }
        cv.notify_one();
    }
}

/// Accepts connections: input requests are answered here, a viewer gets a thread of its own
/// (one viewer at a time), so input keeps working while the screen is streamed.
fn serve(listener: TcpListener, shared: Shared, poke: Channel) {
    let poke = Arc::new(poke);
    loop {
        let Ok((mut stream, peer)) = listener.accept() else {
            vibe_rt::time::sleep(Duration::from_millis(100));
            continue;
        };
        let Some(req) = request(&mut stream) else {
            continue;
        };
        let (fps, once) = match req {
            Req::View { fps, once } => (fps, once),
            #[cfg(feature = "remote-input")]
            Req::Input(recs) => {
                let n = recs.len();
                let mut batch = Vec::new();
                for (ev, wait_ms) in recs {
                    if wait_ms > 0 {
                        vibe_rt::time::sleep(Duration::from_millis(wait_ms as u64));
                    }
                    let syn = ev.ev_type == vibe_rt::input::EV_SYN;
                    batch.push(vibe_rt::input::InputEvent {
                        time_ns: Instant::now().as_nanos(),
                        ..ev
                    });
                    if syn {
                        shared.0.lock().input.append(&mut batch);
                        let _ = poke.write(&[POKE_INPUT], &mut Vec::new());
                    }
                }
                if !batch.is_empty() {
                    shared.0.lock().input.append(&mut batch);
                    let _ = poke.write(&[POKE_INPUT], &mut Vec::new());
                }
                let _ = stream.write_all(
                    alloc::format!("HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\n{n}\n")
                        .as_bytes(),
                );
                continue;
            }
        };
        if shared.0.lock().active {
            let _ = stream.write_all(b"HTTP/1.0 503 Busy\r\n\r\none viewer at a time\n");
            continue;
        }
        if stream
            .write_all(
                b"HTTP/1.0 200 OK\r\nContent-Type: application/x-vibeos-screencast\r\n\r\nVSC1",
            )
            .is_err()
        {
            continue;
        }
        println!("compositor: screencast viewer {:?} ({} fps)", peer, fps);
        {
            let mut s = shared.0.lock();
            s.active = true;
            s.any = false;
            s.dirty.iter_mut().for_each(|d| *d = false);
        }
        let (shared, poke) = (shared.clone(), poke.clone());
        let viewer = move || {
            let want = shared.0.lock().full_seq + 1;
            let _ = poke.write(&[POKE_FULL], &mut Vec::new());
            let r = if wait_full(&shared, want) {
                stream_to(&mut stream, &shared, fps, once)
            } else {
                Err(vibe_rt::Error::TIMED_OUT)
            };
            shared.0.lock().active = false;
            println!("compositor: screencast viewer left ({:?})", r.err());
        };
        if thread::spawn(viewer).is_err() {
            println!("compositor: screencast: no thread for the viewer");
        }
    }
}

/// What a connection asks for.
enum Req {
    /// The screen: a stream at `fps`, or one frame.
    View { fps: u32, once: bool },
    /// Events to inject, each with the milliseconds to wait before it (`remote-input`).
    #[cfg(feature = "remote-input")]
    Input(Vec<(vibe_rt::input::InputEvent, u32)>),
}

/// Reads the HTTP request: `GET /stream?fps=N`, `GET /screen` (one frame), or with
/// `remote-input` `POST /input`.
fn request(stream: &mut TcpStream) -> Option<Req> {
    stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut req = Vec::new();
    let mut b = [0u8; 512];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 4096 {
        match stream.read(&mut b) {
            Ok(0) | Err(_) => return None,
            Ok(n) => req.extend_from_slice(&b[..n]),
        }
    }
    let head_end = req.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let text = core::str::from_utf8(&req[..head_end]).ok()?;
    let line = text.lines().next()?;
    let path = line.split_whitespace().nth(1)?;
    #[cfg(feature = "remote-input")]
    if line.starts_with("POST ") && path == "/input" {
        let len = text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if len % RECORD != 0 || len / RECORD > INPUT_MAX {
            let _ = stream.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n");
            return None;
        }
        let mut body = req[head_end..].to_vec();
        while body.len() < len {
            match stream.read(&mut b) {
                Ok(0) | Err(_) => return None,
                Ok(n) => body.extend_from_slice(&b[..n]),
            }
        }
        let recs: Vec<(vibe_rt::input::InputEvent, u32)> = body[..len]
            .as_chunks::<RECORD>()
            .0
            .iter()
            .map(|e| {
                let value = i32::from_le_bytes([e[4], e[5], e[6], e[7]]);
                let ev = vibe_rt::input::InputEvent {
                    ev_type: u16::from_le_bytes([e[0], e[1]]),
                    code: u16::from_le_bytes([e[2], e[3]]),
                    value,
                    raw: value,
                    ..Default::default()
                };
                (ev, u32::from_le_bytes([e[8], e[9], e[10], e[11]]))
            })
            .collect();
        let total: u64 = recs.iter().map(|r| r.1 as u64).sum();
        if total > INPUT_WAIT_MAX_MS {
            let _ = stream.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\nwaits over 120 s\n");
            return None;
        }
        return Some(Req::Input(recs));
    }
    let once = path.starts_with("/screen");
    let fps = path
        .split_once("fps=")
        .and_then(|(_, v)| v.split('&').next()?.parse::<u32>().ok())
        .unwrap_or(10)
        .clamp(1, 30);
    Some(Req::View { fps, once })
}

/// Waits (2 s at most) for the compositor's full copy number `want`.
fn wait_full(shared: &Shared, want: u64) -> bool {
    let (lock, cv) = &**shared;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut s = lock.lock();
    while s.full_seq < want {
        if Instant::now() >= deadline {
            return false;
        }
        s = cv.wait_deadline(s, Some(deadline)).0;
    }
    true
}

fn stream_to(stream: &mut TcpStream, shared: &Shared, fps: u32, once: bool) -> vibe_rt::Result<()> {
    let start = Instant::now();
    let period = Duration::from_micros(1_000_000 / fps as u64);
    let mut tiles: Vec<(u32, u32, u32, u32, Vec<u8>)> = Vec::new();
    // The picture number last sent (`u64::MAX`: none yet, so the first frame says), and when.
    let mut sent_gen = u64::MAX;
    let mut sent_at: Option<Instant> = None;
    // Where the videos sent last show: a change of layout goes at once (only new pictures in
    // the same places wait for their turn), else the viewer would compose the old layout under
    // the new framebuffer for a moment.
    let mut sent_layout: Vec<(u32, u32, u32, u32)> = Vec::new();
    let picture_period = Duration::from_millis(1000 / VIDEO_MAX_FPS);
    // For the line logged when the viewer leaves: frames, bytes, pictures, time packing them.
    let mut stats = (0u64, 0u64, 0u64, 0u64);
    loop {
        let t0 = Instant::now();
        let (w, h, videos) = {
            let (lock, cv) = &**shared;
            let mut s = lock.lock();
            while !s.any && s.video_gen == sent_gen {
                let (g, _) = cv.wait_deadline(s, Some(Instant::now() + Duration::from_secs(1)));
                s = g;
                if !s.any && s.video_gen == sent_gen {
                    // Nothing changed for a while: an empty frame tells the viewer we are alive.
                    break;
                }
            }
            take_dirty(&mut s, &mut tiles);
            let moved = s.videos.len() != sent_layout.len()
                || s.videos.iter().zip(&sent_layout).any(|(v, d)| v.dst != *d);
            let due = moved || sent_at.is_none_or(|t| t.elapsed() >= picture_period);
            let v = (s.video_gen != sent_gen && due).then(|| s.videos.clone());
            if v.is_some() {
                sent_gen = s.video_gen;
                sent_at = Some(Instant::now());
                sent_layout = s.videos.iter().map(|v| v.dst).collect();
            }
            (s.w, s.h, v)
        };
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(b"FRM2");
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&(start.elapsed().as_micros() as u64).to_le_bytes());
        out.extend_from_slice(&(tiles.len() as u32).to_le_bytes());
        for (x, y, tw, th, raw) in tiles.drain(..) {
            let z = vibe_flate::deflate::deflate_to_vec(&raw, vibe_flate::Level::FAST);
            for v in [x, y, tw, th] {
                out.extend_from_slice(&(v as u16).to_le_bytes());
            }
            out.extend_from_slice(&(z.len() as u32).to_le_bytes());
            out.extend_from_slice(&z);
        }
        // The videos: new pictures, read and packed outside the lock the compositor copies
        // under (uncached firmware memory: slow), or "the same as before".
        match videos {
            None => out.extend_from_slice(&u32::MAX.to_le_bytes()),
            Some(v) => {
                let t = Instant::now();
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                for l in &v {
                    pack_video(l, &mut out);
                }
                stats.2 += v.len() as u64;
                stats.3 += t.elapsed().as_micros() as u64;
            }
        }
        stats.0 += 1;
        stats.1 += out.len() as u64;
        if let Err(e) = stream.write_all(&out) {
            let secs = start.elapsed().as_secs_f64().max(0.001);
            println!(
                "compositor: screencast: {} frames in {:.0} s ({:.1}/s, {} KB each), {} video pictures ({} ms to read and pack each)",
                stats.0,
                secs,
                stats.0 as f64 / secs,
                stats.1 / stats.0.max(1) / 1000,
                stats.2,
                stats.3 / stats.2.max(1) / 1000
            );
            return Err(e);
        }
        if once {
            return Ok(());
        }
        if let Some(rest) = period.checked_sub(t0.elapsed()) {
            vibe_rt::time::sleep(rest);
        }
    }
}

/// Widest video picture sent: a 100 Mbit/s link carries about 15 such pictures a second.
const VIDEO_MAX_W: u32 = 960;
/// At most this many new video pictures a second in a recording (each is a read of uncached
/// memory and about half a megabyte on the network).
const VIDEO_MAX_FPS: u64 = 10;

/// One video record: where it shows (x, y, w, h: u16), the picture sent (w, h: u16, flags u32:
/// bit 0 BT.709), the compressed length (u32) and DEFLATE of the picture as I420 (Y w×h, then U
/// and V (w/2)×(h/2)). The picture is the shown part, reduced by a whole factor to at most its
/// width on the screen and [`VIDEO_MAX_W`] (the viewer scales it to its rectangle).
fn pack_video(v: &VideoLayer, out: &mut Vec<u8>) {
    let (sx0, sy0, sw, sh) = v.src;
    let limit = v.dst.2.clamp(2, VIDEO_MAX_W);
    let f = sw.div_ceil(limit).max(1);
    let (pw, ph) = ((sw / f) & !1, (sh / f) & !1);
    // SAFETY: the mapping lives as long as the `Arc`; the firmware may be writing the picture
    // (a tear in the recording at worst), the bytes are plain data.
    let buf = unsafe { v.map.as_slice() };
    let mut pic = Vec::with_capacity((pw * ph * 3 / 2) as usize);
    // Source rows are copied out of the uncached buffer whole (bulk loads), then subsampled.
    let mut row = vec![0u8; sw as usize + 1];
    let mut take = |plane: usize, x0: u32, y: u32, n: u32, pic: &mut Vec<u8>| {
        let off = v.offsets[plane] as usize + y as usize * v.pitches[plane] as usize + x0 as usize;
        let len = ((n.max(1) - 1) * f + 1) as usize;
        match buf.get(off..off + len) {
            Some(src) => {
                row[..len].copy_from_slice(src);
                pic.extend((0..n).map(|i| row[(i * f) as usize]));
            }
            None => pic.extend(core::iter::repeat_n(0x80u8, n as usize)),
        }
    };
    if pw >= 2 && ph >= 2 {
        for y in 0..ph {
            take(0, sx0, sy0 + y * f, pw, &mut pic);
        }
        for plane in [1, 2] {
            for y in 0..ph / 2 {
                take(plane, sx0 / 2, sy0 / 2 + y * f, pw / 2, &mut pic);
            }
        }
    }
    let z = vibe_flate::deflate::deflate_to_vec(&pic, vibe_flate::Level::FAST);
    for n in [v.dst.0, v.dst.1, v.dst.2, v.dst.3, pw, ph] {
        out.extend_from_slice(&(n as u16).to_le_bytes());
    }
    out.extend_from_slice(&u32::from(v.bt709).to_le_bytes());
    out.extend_from_slice(&(z.len() as u32).to_le_bytes());
    out.extend_from_slice(&z);
}

/// `under` seen through the premultiplied `over` (`over + under × (1 − alpha)`), opaque.
#[inline]
fn under(over: u32, under: u32) -> u32 {
    let a = over >> 24;
    if a == 255 {
        return over;
    }
    let inv = 255 - a;
    let ch = |sh: u32| {
        let c = ((over >> sh) & 0xff) + (((under >> sh) & 0xff) * inv + 127) / 255;
        c.min(255) << sh
    };
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

/// The cursor drawn over `out`, the framebuffer's pixels on `row` from `x` (elsewhere they
/// keep their alpha: the viewer shows videos through it).
fn compose_row(s: &Screen, x: u32, row: u32, out: &mut [u32]) {
    let Some(c) = &s.cursor else { return };
    let w = out.len() as i32;
    let cy = row as i32 - c.y;
    if cy < 0 || cy >= c.h as i32 {
        return;
    }
    let from = (x as i32).max(c.x).max(0);
    let to = (x as i32 + w).min(c.x + c.w as i32);
    for sx in from..to {
        let p = c.pixels[(cy as u32 * c.w + (sx - c.x) as u32) as usize];
        if p >> 24 != 0 {
            let o = &mut out[(sx - x as i32) as usize];
            *o = under(p, *o);
        }
    }
}

/// Moves the dirty tiles (merged into runs along each tile row) out of the shared screen, with
/// the cursor drawn in.
fn take_dirty(s: &mut Screen, out: &mut Vec<(u32, u32, u32, u32, Vec<u8>)>) {
    if !s.any {
        return;
    }
    let cols = s.cols();
    let rows = s.h.div_ceil(TILE);
    for ty in 0..rows {
        let mut tx = 0;
        while tx < cols {
            if !s.dirty[(ty * cols + tx) as usize] {
                tx += 1;
                continue;
            }
            let first = tx;
            while tx < cols && s.dirty[(ty * cols + tx) as usize] {
                s.dirty[(ty * cols + tx) as usize] = false;
                tx += 1;
            }
            let x = first * TILE;
            let y = ty * TILE;
            let w = (tx * TILE).min(s.w) - x;
            let h = TILE.min(s.h - y);
            let mut raw = Vec::with_capacity((w * h * 4) as usize);
            let mut line = vec![0u32; w as usize];
            for row in y..y + h {
                let i = (row * s.w + x) as usize;
                line.copy_from_slice(&s.pixels[i..i + w as usize]);
                compose_row(s, x, row, &mut line);
                for p in &line {
                    raw.extend_from_slice(&p.to_le_bytes());
                }
            }
            out.push((x, y, w, h, raw));
        }
    }
    s.any = false;
}

/// The wait signal for [`Cast::channel`].
pub const SIGNALS: u32 = signals::READABLE;
