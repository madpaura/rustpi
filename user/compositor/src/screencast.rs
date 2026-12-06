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
//! frame): `VSC1`, then frames: `FRM1`, width u32, height u32, time us u64, tile count u32, and
//! per tile x, y, w, h (u16 each), compressed length u32, DEFLATE of w*h pixels (u32 LE,
//! 0xAARRGGBB: B G R A bytes). All little-endian.
//!
//! With the `remote-input` feature, `POST /input` hands evdev events to the compositor as if a
//! device sent them (`cargo xtask input`). Body: records of 12 bytes, type u16, code u16, value
//! i32, then the milliseconds to wait before the event u32, all little-endian; at most 4096
//! records and 120 s of waits. The server plays them with that timing (a script is one
//! connection: the network's own timing does not matter), handing over each `SYN_REPORT`'s
//! batch, and answers `200` when done.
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
}

type Shared = Arc<(Mutex<Screen>, Condvar)>;

pub struct Cast {
    shared: Shared,
    /// Readable when the server wants a full copy.
    poke: Channel,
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
        Some(Cast { shared, poke: mine })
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
        }
        core::mem::take(&mut self.shared.0.lock().input)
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
        if full {
            s.full_seq += 1;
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
    loop {
        let t0 = Instant::now();
        let (w, h) = {
            let (lock, cv) = &**shared;
            let mut s = lock.lock();
            while !s.any {
                let (g, _) = cv.wait_deadline(s, Some(Instant::now() + Duration::from_secs(1)));
                s = g;
                if !s.any {
                    // Nothing changed for a while: an empty frame tells the viewer we are alive.
                    break;
                }
            }
            take_dirty(&mut s, &mut tiles);
            (s.w, s.h)
        };
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(b"FRM1");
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
        stream.write_all(&out)?;
        if once {
            return Ok(());
        }
        if let Some(rest) = period.checked_sub(t0.elapsed()) {
            vibe_rt::time::sleep(rest);
        }
    }
}

/// Moves the dirty tiles (merged into runs along each tile row) out of the shared screen.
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
            for row in y..y + h {
                let i = (row * s.w + x) as usize;
                for p in &s.pixels[i..i + w as usize] {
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
