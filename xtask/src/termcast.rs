//! A terminal session on this machine, rendered to video with RustPi's own terminal
//! (`vibe_term`, the same renderer as the board's Terminal app): commands are typed at a human
//! pace after a prompt, run with `bash -c`, and their output appears as it comes. For the demo's
//! developer scenes (`cargo xtask demo`: `term`, `$ COMMAND`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_gfx::{GlyphCache, Surface};
use vibe_term::{Config, Terminal};

const PROMPT: &str = "\x1b[1;32mdev\x1b[0m:\x1b[1;34m~/vibeOS\x1b[0m$ ";

pub struct TermCast {
    term: Arc<Mutex<Terminal>>,
    surface: Surface<'static>,
    glyphs: GlyphCache,
    ff: Child,
    pipe: ChildStdin,
    fps: u32,
    start: Instant,
    frames: u64,
    root: PathBuf,
    /// Environment for the commands (the demo's `$PI`, `BASH_ENV`).
    env: Vec<(String, String)>,
    pub path: PathBuf,
}

/// LF → CRLF: commands write to a pipe, not a terminal, so nothing translated their newlines.
fn crlf(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(b.len() + b.len() / 16);
    for &c in b {
        if c == b'\n' {
            v.push(b'\r');
        }
        v.push(c);
    }
    v
}

impl TermCast {
    /// Starts a `w × h` video at `fps` with text of `font` pixels; commands run in `root`.
    pub fn start(
        path: &Path,
        w: i32,
        h: i32,
        fps: u32,
        font: f32,
        root: &Path,
    ) -> Result<TermCast, String> {
        let config = Config {
            font_size: font,
            padding: 16,
            cursor_blink: false,
            ..Config::default()
        };
        let mut term = Terminal::new(80, 24, config);
        term.resize_to_fit(vibe_gfx::Size::new(w, h));
        term.feed(PROMPT.as_bytes());
        let mut ff = Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgra", "-s"])
            .arg(format!("{w}x{h}"))
            .args(["-r", &fps.to_string(), "-i", "-"])
            .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg: {e}"))?;
        let pipe = ff.stdin.take().ok_or("ffmpeg stdin")?;
        Ok(TermCast {
            term: Arc::new(Mutex::new(term)),
            surface: Surface::new(w, h),
            glyphs: GlyphCache::new(2 << 20),
            ff,
            pipe,
            fps: fps.clamp(1, 60),
            start: Instant::now(),
            frames: 0,
            root: root.to_path_buf(),
            env: Vec::new(),
            path: path.to_path_buf(),
        })
    }

    /// Writes frames until `until` (real time: the video plays at the speed things happened).
    fn frames_until(&mut self, until: Instant) -> Result<(), String> {
        let period = Duration::from_micros(1_000_000 / self.fps as u64);
        loop {
            let due = self.start + period * self.frames as u32;
            if due > until {
                return Ok(());
            }
            if let Some(d) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
            {
                let mut t = self.term.lock().unwrap();
                let now = self.start.elapsed().as_millis() as u64;
                t.paint(&mut self.surface.canvas(), &mut self.glyphs, now);
            }
            let mut bytes = Vec::with_capacity(self.surface.pixels().len() * 4);
            for p in self.surface.pixels() {
                bytes.extend_from_slice(&(p | 0xff00_0000).to_le_bytes());
            }
            self.pipe
                .write_all(&bytes)
                .map_err(|e| format!("ffmpeg: {e}"))?;
            self.frames += 1;
        }
    }

    /// Sets a variable for the commands run from now on.
    pub fn env(&mut self, key: &str, value: &str) {
        self.env.push((key.to_string(), value.to_string()));
    }

    /// Keeps the picture going for `ms`.
    pub fn idle(&mut self, ms: u64) -> Result<(), String> {
        self.frames_until(Instant::now() + Duration::from_millis(ms))
    }

    /// Types `cmd` after the prompt (`pace` ms a key, a little varied), presses Enter, runs it
    /// and shows its output as it comes; the prompt comes back when it ends (or after
    /// `timeout`, the command then killed).
    pub fn command(&mut self, cmd: &str, pace: u64, timeout: Duration) -> Result<(), String> {
        let mut seed = 0x2545_f491u32;
        for ch in cmd.chars() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let jitter = if pace >= 30 { (seed as u64 % (pace / 2)) as i64 - (pace / 4) as i64 } else { 0 };
            self.idle((pace as i64 + jitter).max(0) as u64)?;
            let mut b = [0u8; 4];
            self.term.lock().unwrap().feed(ch.encode_utf8(&mut b).as_bytes());
        }
        self.idle(350)?;
        self.term.lock().unwrap().feed(b"\r\n");
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.root)
            .env("CARGO_TERM_QUIET", "true")
            .env("TERM", "dumb")
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{cmd}: {e}"))?;
        let mut readers = Vec::new();
        let outs: [Box<dyn Read + Send>; 2] = [
            Box::new(child.stdout.take().ok_or("stdout")?),
            Box::new(child.stderr.take().ok_or("stderr")?),
        ];
        for mut r in outs {
            let term = self.term.clone();
            readers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    term.lock().unwrap().feed(&crlf(&buf[..n]));
                }
            }));
        }
        let deadline = Instant::now() + timeout;
        loop {
            self.idle(1000 / self.fps as u64)?;
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                self.term.lock().unwrap().feed(b"\r\n^C (stopped: it ran too long)\r\n");
                break;
            }
        }
        for r in readers {
            let _ = r.join();
        }
        self.idle(300)?;
        self.term.lock().unwrap().feed(PROMPT.as_bytes());
        Ok(())
    }

    /// Ends the video.
    pub fn finish(mut self) -> Result<u64, String> {
        self.idle(800)?;
        drop(self.pipe);
        let st = self.ff.wait().map_err(|e| e.to_string())?;
        if st.success() {
            Ok(self.frames)
        } else {
            Err(format!("ffmpeg failed on {}", self.path.display()))
        }
    }
}
