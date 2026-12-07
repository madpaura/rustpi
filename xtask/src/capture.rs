//! `cargo xtask capture`: screenshots and videos of a running vibeOS built with `--screencast`
//! (the compositor's debug capture server, port 7070; see `user/compositor/src/screencast.rs`).

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
The capture server has no authentication: debug builds only.
";

struct Opts {
    host: String,
    png: Option<PathBuf>,
    video: Option<PathBuf>,
    fps: u32,
    seconds: u64,
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut o = Opts {
        host: String::new(),
        png: None,
        video: None,
        fps: 15,
        seconds: 30,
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
    let addr = if o.host.contains(':') {
        o.host.clone()
    } else {
        format!("{}:7070", o.host)
    };
    let mut s = TcpStream::connect(&addr).map_err(|e| {
        format!("capture: cannot connect to {addr}: {e} (was the image built with --screencast?)")
    })?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let path = if o.png.is_some() {
        "/screen".to_string()
    } else {
        format!("/stream?fps={}", o.fps)
    };
    write!(s, "GET {path} HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
    let mut r = std::io::BufReader::new(s);
    // HTTP header, then the magic.
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("capture: connection closed".into());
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
    let screen = Arc::new(Mutex::new(Screen::default()));
    if let Some(png) = &o.png {
        read_frame(&mut r, &mut screen.lock().unwrap())?;
        let sc = screen.lock().unwrap();
        std::fs::write(png, encode_png(sc.w, sc.h, &sc.px)).map_err(|e| e.to_string())?;
        eprintln!("xtask: {}x{} screenshot in {}", sc.w, sc.h, png.display());
        return Ok(ExitCode::SUCCESS);
    }
    // Video: frames are received in a thread; the main loop feeds ffmpeg at a fixed rate
    // (repeating the last picture while the screen is still).
    let video = o.video.clone().unwrap_or_default();
    read_frame(&mut r, &mut screen.lock().unwrap())?;
    let (w, h) = {
        let sc = screen.lock().unwrap();
        (sc.w, sc.h)
    };
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (screen, stop) = (screen.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let mut f = Screen::default();
                {
                    let sc = screen.lock().unwrap();
                    f.w = sc.w;
                    f.h = sc.h;
                    f.px.clone_from(&sc.px);
                }
                if let Err(e) = read_frame(&mut r, &mut f) {
                    eprintln!("xtask: capture: {e}");
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                *screen.lock().unwrap() = f;
            }
        });
    }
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
        .args(["-r", &o.fps.to_string(), "-i", "-"])
        .args(codec_args(&video))
        .arg(&video)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("capture: ffmpeg: {e}"))?;
    let mut pipe = ff.stdin.take().ok_or("capture: ffmpeg stdin")?;
    eprintln!(
        "xtask: recording {}x{} at {} fps into {} (Enter stops, at most {} s)",
        w,
        h,
        o.fps,
        video.display(),
        o.seconds
    );
    let period = Duration::from_micros(1_000_000 / o.fps as u64);
    let start = Instant::now();
    let mut frames = 0u64;
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    while !stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(o.seconds) {
        {
            let sc = screen.lock().unwrap();
            if sc.w != w || sc.h != h {
                eprintln!("xtask: the screen changed size: recording stops");
                break;
            }
            bytes.clear();
            for p in &sc.px {
                bytes.extend_from_slice(&p.to_le_bytes());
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
    eprintln!(
        "xtask: {} frames ({:.1} s) in {}{}",
        frames,
        frames as f64 / o.fps as f64,
        video.display(),
        if st.success() { "" } else { " (ffmpeg failed)" }
    );
    Ok(if st.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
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

#[derive(Default)]
struct Screen {
    w: u32,
    h: u32,
    px: Vec<u32>,
}

fn rd<const N: usize>(r: &mut impl Read) -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)
        .map_err(|e| format!("stream ended: {e}"))?;
    Ok(b)
}

/// One `FRM1` record applied to `sc`.
fn read_frame(r: &mut impl Read, sc: &mut Screen) -> Result<(), String> {
    if &rd::<4>(r)? != b"FRM1" {
        return Err("bad frame".into());
    }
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
    Ok(())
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
