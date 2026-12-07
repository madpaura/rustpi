//! `cargo xtask capture`: screenshots and videos of a running vibeOS built with `--screencast`
//! (the compositor's debug capture server, port 7070; see `user/compositor/src/screencast.rs`).

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELP: &str = "\
usage: cargo xtask capture --pi HOST[:PORT] (--png FILE | --video FILE) [--fps N] [--seconds N]

Connects to a vibeOS built with --screencast (e.g. cargo xtask rpi3-jtag boot --release
--system --screencast) and saves what its screen shows:
  --png FILE      one screenshot (PNG)
  --video FILE    a video through the host's ffmpeg (.mp4: H.264; .gif and .webm work too),
                  until --seconds (default 30) or Enter
  --fps N         frames per second, 1..30 (default 15)
  --size WxH      video size (default: the screen's when the recording starts); a screen of
                  another size (a resolution change) is scaled into it, letterboxed
The capture server has no authentication: debug builds only.
";

struct Opts {
    host: String,
    png: Option<PathBuf>,
    video: Option<PathBuf>,
    fps: u32,
    seconds: u64,
    size: Option<(u32, u32)>,
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut o = Opts {
        host: String::new(),
        png: None,
        video: None,
        fps: 15,
        seconds: 30,
        size: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |n: &str| it.next().cloned().ok_or(format!("{n} needs a value"));
        match a.as_str() {
            "--pi" | "--host" => o.host = val("--pi")?,
            "--png" => o.png = Some(PathBuf::from(val("--png")?)),
            "--video" => o.video = Some(PathBuf::from(val("--video")?)),
            "--fps" => o.fps = val("--fps")?.parse().map_err(|_| "bad --fps")?,
            "--seconds" => o.seconds = val("--seconds")?.parse().map_err(|_| "bad --seconds")?,
            "--size" => o.size = Some(parse_size(&val("--size")?)?),
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            x => return Err(format!("capture: unknown argument {x}\n{HELP}")),
        }
    }
    if o.host.is_empty() || o.png.is_none() == o.video.is_none() {
        return Err(format!(
            "capture: give --pi and one of --png / --video\n{HELP}"
        ));
    }
    o.fps = o.fps.clamp(1, 30);
    if let Some(png) = &o.png {
        let (w, h) = screenshot(&o.host, png)?;
        eprintln!("xtask: {w}x{h} screenshot in {}", png.display());
        return Ok(ExitCode::SUCCESS);
    }
    let video = o.video.clone().unwrap_or_default();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            // Enter stops; no terminal (end of input) does not.
            if std::io::stdin()
                .lock()
                .read_line(&mut String::new())
                .is_ok_and(|n| n > 0)
            {
                stop.store(true, Ordering::Relaxed);
            }
        });
    }
    let rec = Recording {
        host: o.host.clone(),
        path: video,
        fps: o.fps,
        size: o.size,
        max: Duration::from_secs(o.seconds),
        shots: Arc::default(),
    };
    rec.run(&stop, |w, h| {
        eprintln!(
            "xtask: recording {w}x{h} at {} fps into {} (Enter stops, at most {} s)",
            o.fps,
            rec.path.display(),
            o.seconds
        )
    })
    .map(|_| ExitCode::SUCCESS)
}

/// `WxH`.
pub fn parse_size(v: &str) -> Result<(u32, u32), String> {
    let (w, h) = v.split_once('x').ok_or(format!("bad size {v} (WxH)"))?;
    let (w, h): (u32, u32) = (
        w.parse().map_err(|_| format!("bad size {v}"))?,
        h.parse().map_err(|_| format!("bad size {v}"))?,
    );
    if !(16..=8192).contains(&w) || !(16..=8192).contains(&h) || w % 2 != 0 || h % 2 != 0 {
        return Err(format!("bad size {v} (even, 16..8192)"));
    }
    Ok((w, h))
}

/// Opens the capture stream at `path` (`/screen` or `/stream?fps=N`) past its header.
fn connect(host: &str, path: &str) -> Result<std::io::BufReader<TcpStream>, String> {
    let addr = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:7070")
    };
    let mut s = TcpStream::connect(&addr).map_err(|e| {
        format!("capture: cannot connect to {addr}: {e} (was the image built with --screencast?)")
    })?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    write!(s, "GET {path} HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
    let mut r = std::io::BufReader::new(s);
    // HTTP header, then the magic.
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("capture: connection closed (another viewer is connected?)".into());
        }
        if line.starts_with("HTTP/1.0 503") {
            return Err("capture: the board serves one viewer at a time".into());
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != b"VSC1" {
        return Err("capture: not a vibeOS screencast".into());
    }
    Ok(r)
}

/// One screenshot of the board's screen.
pub fn screenshot(host: &str, png: &std::path::Path) -> Result<(u32, u32), String> {
    let mut r = connect(host, "/screen")?;
    let mut sc = Screen::default();
    read_frame(&mut r, &mut sc)?;
    std::fs::write(png, encode_png(sc.w, sc.h, &sc.composed())).map_err(|e| e.to_string())?;
    Ok((sc.w, sc.h))
}

/// A video of the board's screen (`cargo xtask capture --video`, `cargo xtask demo`).
pub struct Recording {
    pub host: String,
    pub path: PathBuf,
    pub fps: u32,
    /// The video's size (default: the screen's at the start).
    pub size: Option<(u32, u32)>,
    pub max: Duration,
    /// Screenshots asked for while recording (the board serves one viewer): each is written
    /// from the next frame, then removed.
    pub shots: Arc<Mutex<Vec<PathBuf>>>,
}

impl Recording {
    /// Records until `stop` is set or `max` passes; `started(w, h)` once the first frame is in.
    /// Returns the frames written.
    pub fn run(
        &self,
        stop: &Arc<AtomicBool>,
        started: impl FnOnce(u32, u32),
    ) -> Result<u64, String> {
        let fps = self.fps.clamp(1, 30);
        let mut r = connect(&self.host, &format!("/stream?fps={fps}"))?;
        // Frames are received in a thread; this loop feeds ffmpeg at a fixed rate (repeating
        // the last picture while the screen is still).
        let screen = Arc::new(Mutex::new(Screen::default()));
        read_frame(&mut r, &mut screen.lock().unwrap())?;
        let (w, h) = self.size.unwrap_or_else(|| {
            let sc = screen.lock().unwrap();
            (sc.w & !1, sc.h & !1)
        });
        let ended = Arc::new(AtomicBool::new(false));
        // Frames received and new video pictures among them (the board's side of the rate).
        let got = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
        {
            let (screen, stop, ended, got) =
                (screen.clone(), stop.clone(), ended.clone(), got.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    // Frames carry changes: start from the last one (pixels and videos).
                    let mut f = screen.lock().unwrap().clone();
                    match read_frame(&mut r, &mut f) {
                        Ok(pictures) => {
                            got.0.fetch_add(1, Ordering::Relaxed);
                            got.1.fetch_add(pictures as u64, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("xtask: capture: {e}");
                            ended.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                    *screen.lock().unwrap() = f;
                }
            });
        }
        let mut ff = Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
                "-s",
            ])
            .arg(format!("{w}x{h}"))
            .args(["-r", &fps.to_string(), "-i", "-"])
            .args(codec_args(&self.path))
            .arg(&self.path)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("capture: ffmpeg: {e}"))?;
        let mut pipe = ff.stdin.take().ok_or("capture: ffmpeg stdin")?;
        started(w, h);
        let period = Duration::from_micros(1_000_000 / fps as u64);
        let start = Instant::now();
        let mut frames = 0u64;
        let mut bytes = Vec::with_capacity((w * h * 4) as usize);
        let mut resized = false;
        while !stop.load(Ordering::Relaxed)
            && !ended.load(Ordering::Relaxed)
            && start.elapsed() < self.max
        {
            {
                let sc = screen.lock().unwrap();
                if (sc.w, sc.h) != (w, h) && !resized {
                    eprintln!(
                        "xtask: the screen is {}x{}: scaled into the {w}x{h} video",
                        sc.w, sc.h
                    );
                }
                resized = (sc.w, sc.h) != (w, h);
                fit(&sc, w, h, &mut bytes);
                for png in self.shots.lock().unwrap().drain(..) {
                    if let Err(e) = std::fs::write(&png, encode_png(sc.w, sc.h, &sc.composed())) {
                        eprintln!("xtask: {}: {e}", png.display());
                    }
                }
            }
            if pipe.write_all(&bytes).is_err() {
                break;
            }
            frames += 1;
            let next = start + period * frames as u32;
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        stop.store(true, Ordering::Relaxed);
        drop(pipe);
        let st = ff.wait().map_err(|e| e.to_string())?;
        let secs = start.elapsed().as_secs_f64().max(0.001);
        eprintln!(
            "xtask: {} frames ({:.1} s) in {}{}; the board sent {:.1} frames/s, {:.1} video pictures/s",
            frames,
            frames as f64 / fps as f64,
            self.path.display(),
            if st.success() { "" } else { " (ffmpeg failed)" },
            got.0.load(Ordering::Relaxed) as f64 / secs,
            got.1.load(Ordering::Relaxed) as f64 / secs,
        );
        if st.success() {
            Ok(frames)
        } else {
            Err(format!("capture: ffmpeg failed on {}", self.path.display()))
        }
    }
}

/// The screen as `w × h` BGRA bytes: as is when it has that size, else scaled to fit
/// (nearest neighbour), centred on black.
fn fit(sc: &Screen, w: u32, h: u32, out: &mut Vec<u8>) {
    out.clear();
    let px = sc.composed();
    if (sc.w, sc.h) == (w, h) {
        for p in px.iter() {
            out.extend_from_slice(&p.to_le_bytes());
        }
        return;
    }
    out.resize((w * h * 4) as usize, 0);
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    if sc.w == 0 || sc.h == 0 {
        return;
    }
    let (sw, sh) = (sc.w as u64, sc.h as u64);
    let (fw, fh) = if w as u64 * sh <= h as u64 * sw {
        (w as u64, (w as u64 * sh / sw).max(1))
    } else {
        ((h as u64 * sw / sh).max(1), h as u64)
    };
    let (ox, oy) = ((w as u64 - fw) / 2, (h as u64 - fh) / 2);
    for y in 0..fh {
        let sy = (y * sh / fh) as usize;
        let row = &px[sy * sc.w as usize..][..sc.w as usize];
        for x in 0..fw {
            let p = row[(x * sw / fw) as usize];
            let i = (((oy + y) * w as u64 + ox + x) * 4) as usize;
            out[i..i + 4].copy_from_slice(&p.to_le_bytes());
        }
    }
}

fn codec_args(path: &std::path::Path) -> Vec<&'static str> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("gif") => vec!["-vf", "split[a][b];[a]palettegen[p];[b][p]paletteuse"],
        Some("webm") => vec!["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "35"],
        _ => vec![
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p",
        ],
    }
}

#[derive(Default, Clone)]
struct Screen {
    w: u32,
    h: u32,
    /// The framebuffer as sent (premultiplied: transparent where a video shows through).
    px: Vec<u32>,
    /// The videos under it, converted to RGB at their size on the screen.
    videos: Vec<Video>,
}

#[derive(Clone)]
struct Video {
    /// (x, y, w, h) on the screen.
    dst: (u32, u32, u32, u32),
    px: Vec<u32>,
}

impl Screen {
    /// What the display shows: the videos seen through the framebuffer's transparent pixels
    /// (`fb + video × (1 − alpha)`), as the Pi's display hardware blends its planes.
    fn composed(&self) -> std::borrow::Cow<'_, [u32]> {
        if self.videos.is_empty() {
            return std::borrow::Cow::Borrowed(&self.px);
        }
        let mut out = self.px.clone();
        // Each video goes *under* what is there already: the topmost first (the board lists
        // them bottom first), so a lower one shows only where the upper one does not cover it.
        for v in self.videos.iter().rev() {
            let (x0, y0, w, h) = v.dst;
            for y in 0..h.min(self.h.saturating_sub(y0)) {
                for x in 0..w.min(self.w.saturating_sub(x0)) {
                    let o = &mut out[((y0 + y) * self.w + x0 + x) as usize];
                    *o = under(*o, v.px[(y * w + x) as usize]);
                }
            }
        }
        std::borrow::Cow::Owned(out)
    }
}

/// `under` seen through the premultiplied `over`, opaque.
fn under(over: u32, under: u32) -> u32 {
    let a = over >> 24;
    if a == 255 {
        return over;
    }
    let inv = 255 - a;
    let ch = |sh: u32| {
        (((over >> sh) & 0xff) + (((under >> sh) & 0xff) * inv + 127) / 255).min(255) << sh
    };
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

/// An I420 picture `pw × ph` converted to RGB and scaled (bilinear on luma, nearest on chroma)
/// to `w × h`.
fn i420_to_rgb(pic: &[u8], pw: u32, ph: u32, w: u32, h: u32, bt709: bool) -> Vec<u32> {
    let (pw_, ph_) = (pw as usize, ph as usize);
    let ysz = pw_ * ph_;
    let csz = (pw_ / 2) * (ph_ / 2);
    let mut out = vec![0xff00_0000u32; (w * h) as usize];
    if pw < 2 || ph < 2 || pic.len() < ysz + 2 * csz || w == 0 || h == 0 {
        return out;
    }
    let (yp, up, vp) = (
        &pic[..ysz],
        &pic[ysz..ysz + csz],
        &pic[ysz + csz..ysz + 2 * csz],
    );
    let k = if bt709 {
        (459, 55, 136, 541)
    } else {
        (409, 100, 208, 516)
    };
    for oy in 0..h as usize {
        // Source position of the pixel's centre, in 1/256ths.
        let fy = ((oy * 2 + 1) * ph_ * 128 / h as usize).saturating_sub(128);
        let (y0, ty) = ((fy >> 8).min(ph_ - 1), (fy & 255) as i32);
        let y1 = (y0 + 1).min(ph_ - 1);
        for ox in 0..w as usize {
            let fx = ((ox * 2 + 1) * pw_ * 128 / w as usize).saturating_sub(128);
            let (x0, tx) = ((fx >> 8).min(pw_ - 1), (fx & 255) as i32);
            let x1 = (x0 + 1).min(pw_ - 1);
            let l = |x: usize, y: usize| yp[y * pw_ + x] as i32;
            let top = l(x0, y0) * (256 - tx) + l(x1, y0) * tx;
            let bot = l(x0, y1) * (256 - tx) + l(x1, y1) * tx;
            let luma = (top * (256 - ty) + bot * ty) >> 16;
            let ci = (y0 / 2).min(ph_ / 2 - 1) * (pw_ / 2) + (x0 / 2).min(pw_ / 2 - 1);
            let (u, v) = (up[ci] as i32 - 128, vp[ci] as i32 - 128);
            let c = 298 * (luma - 16);
            let r = ((c + k.0 * v + 128) >> 8).clamp(0, 255) as u32;
            let g = ((c - k.1 * u - k.2 * v + 128) >> 8).clamp(0, 255) as u32;
            let b = ((c + k.3 * u + 128) >> 8).clamp(0, 255) as u32;
            out[oy * w as usize + ox] = 0xff00_0000 | r << 16 | g << 8 | b;
        }
    }
    out
}

fn rd<const N: usize>(r: &mut impl Read) -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)
        .map_err(|e| format!("stream ended: {e}"))?;
    Ok(b)
}

/// One `FRM1` or `FRM2` record (with videos) applied to `sc`; returns the video pictures it
/// brought.
fn read_frame(r: &mut impl Read, sc: &mut Screen) -> Result<u32, String> {
    let v2 = match &rd::<4>(r)? {
        b"FRM1" => false,
        b"FRM2" => true,
        _ => return Err("bad frame".into()),
    };
    let w = u32::from_le_bytes(rd(r)?);
    let h = u32::from_le_bytes(rd(r)?);
    let _t = u64::from_le_bytes(rd(r)?);
    let n = u32::from_le_bytes(rd(r)?);
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return Err(format!("bad size {w}x{h}"));
    }
    if sc.w != w || sc.h != h {
        sc.w = w;
        sc.h = h;
        sc.px = vec![0; (w * h) as usize];
    }
    for _ in 0..n {
        let x = u16::from_le_bytes(rd(r)?) as u32;
        let y = u16::from_le_bytes(rd(r)?) as u32;
        let tw = u16::from_le_bytes(rd(r)?) as u32;
        let th = u16::from_le_bytes(rd(r)?) as u32;
        let zl = u32::from_le_bytes(rd(r)?) as usize;
        let mut z = vec![0u8; zl];
        r.read_exact(&mut z).map_err(|e| e.to_string())?;
        let want = (tw * th * 4) as usize;
        let (raw, _) =
            vibe_flate::inflate::inflate_to_vec(&z, want).map_err(|e| format!("tile: {e:?}"))?;
        if raw.len() != want || x + tw > w || y + th > h {
            return Err("bad tile".into());
        }
        for row in 0..th {
            let src = &raw[(row * tw * 4) as usize..((row + 1) * tw * 4) as usize];
            let dst = ((y + row) * w + x) as usize;
            for (i, c) in src.as_chunks::<4>().0.iter().enumerate() {
                sc.px[dst + i] = u32::from_le_bytes(*c);
            }
        }
    }
    if !v2 {
        return Ok(0);
    }
    let count = u32::from_le_bytes(rd(r)?);
    if count == u32::MAX {
        return Ok(0); // the same pictures
    }
    if count > 16 {
        return Err(format!("bad video count {count}"));
    }
    sc.videos.clear();
    for _ in 0..count {
        let mut f = [0u32; 6];
        for v in &mut f {
            *v = u16::from_le_bytes(rd(r)?) as u32;
        }
        let flags = u32::from_le_bytes(rd(r)?);
        let zl = u32::from_le_bytes(rd(r)?) as usize;
        if zl > 64 << 20 {
            return Err("bad video record".into());
        }
        let mut z = vec![0u8; zl];
        r.read_exact(&mut z).map_err(|e| e.to_string())?;
        let [dx, dy, dw, dh, pw, ph] = f;
        let want = (pw * ph + 2 * (pw / 2) * (ph / 2)) as usize;
        let (pic, _) =
            vibe_flate::inflate::inflate_to_vec(&z, want).map_err(|e| format!("video: {e:?}"))?;
        if dx + dw > w || dy + dh > h {
            return Err("bad video rectangle".into());
        }
        sc.videos.push(Video {
            dst: (dx, dy, dw, dh),
            px: i420_to_rgb(&pic, pw, ph, dw, dh, flags & 1 != 0),
        });
    }
    Ok(count)
}

/// An RGB PNG of `px` (0xAARRGGBB, alpha dropped).
pub(crate) fn encode_png(w: u32, h: u32, px: &[u32]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w * h * 3 + h) as usize);
    for row in px.chunks_exact(w as usize) {
        raw.push(0); // filter: none
        for p in row {
            raw.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = vibe_flate::crc32::crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(
        &mut out,
        b"IDAT",
        &vibe_flate::zlib::compress(&raw, vibe_flate::Level::DEFAULT),
    );
    chunk(&mut out, b"IEND", &[]);
    out
}
