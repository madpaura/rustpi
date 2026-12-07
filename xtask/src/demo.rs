//! `cargo xtask demo`: scripted demo videos of a board built with `--remote-input` (the
//! compositor's capture and input server): a scene file says what to set up, when to record and
//! what to do, at a human pace; the result is `OUT/SCENE.mp4` (and the screenshots it asks for).
//! The same scene gives the same video every time, so demos are re-recorded after changes.
//!
//! Scene files (`demo/scenes/NAME.demo`), one directive per line, `#` comments:
//! * input commands (`move`, `glide`, `click`, `doubleclick`, `drag`, `scroll`, `type`, `key`,
//!   `pace`, `sleep`: see `cargo xtask input --help`), played on the board; consecutive lines
//!   go in one script, so their timing is the board's;
//! * `record` starts recording (lines before it are setup, not filmed); the end of the scene
//!   (or `stop`) ends it;
//! * `ssh COMMAND` runs `sh -c COMMAND` on the board over SSH (preparing files, say); a failure
//!   stops the scene;
//! * `shot NAME` saves a screenshot `OUT/SCENE-NAME.png` (for checking a scene's state);
//! * `clean` closes every window (Escape, then Alt+F4 until none is left) and puts the pointer
//!   in the middle of the screen;
//! * `pause MS` waits on this side (the board idles);
//! * `term` films a terminal on this machine instead (RustPi's own terminal renderer:
//!   `termcast`), `term split` the same beside the board's screen (recorded at the same
//!   time); then `$ COMMAND` types COMMAND at a human pace, runs it here and shows its output.
//!
//! `cargo xtask demo stitch [SCENE...] -o FILE` joins recorded scenes (all, by name order, if
//! none are given) into one video.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::capture::{self, Recording};
use crate::input::Player;
use crate::termcast::TermCast;

const HELP: &str = "\
usage: cargo xtask demo --pi HOST [options] SCENE...     record scenes (demo/scenes/SCENE.demo)
       cargo xtask demo --list                           the scenes
       cargo xtask demo stitch [SCENE...] [-o FILE]      join recorded scenes into one video

options:
  --out DIR          where videos and screenshots go (default target/demo)
  --fps N            recording rate (default 15)
  --size WxH         video size (default: the screen's when recording starts)
  --ssh-key FILE     key for `ssh` lines (default ~/.ssh/id_ed25519_rustpi)
  --ssh-opt OPT      extra ssh option (repeatable), e.g. -o HostKeyAlias=NAME
  --gap MS           pause after each input command (default 120)
The board needs --remote-input (debug builds: its capture/input server has no authentication).
";

struct Opts {
    host: String,
    out: PathBuf,
    fps: u32,
    size: Option<(u32, u32)>,
    ssh_key: PathBuf,
    ssh_opts: Vec<String>,
    gap: u64,
}

fn scenes_dir() -> PathBuf {
    crate::root().join("demo").join("scenes")
}

/// The scene names, in order.
fn scene_names() -> Result<Vec<String>, String> {
    let mut v: Vec<String> = std::fs::read_dir(scenes_dir())
        .map_err(|e| format!("demo/scenes: {e}"))?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            n.strip_suffix(".demo").map(String::from)
        })
        .collect();
    v.sort();
    Ok(v)
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    if args.first().map(String::as_str) == Some("stitch") {
        return stitch(&args[1..]);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut o = Opts {
        host: String::new(),
        out: crate::root().join("target").join("demo"),
        fps: 15,
        size: None,
        ssh_key: PathBuf::from(home).join(".ssh").join("id_ed25519_rustpi"),
        ssh_opts: Vec::new(),
        gap: 120,
    };
    let mut scenes = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |n: &str| it.next().cloned().ok_or(format!("{n} needs a value"));
        match a.as_str() {
            "--pi" | "--host" => o.host = val("--pi")?,
            "--out" => o.out = PathBuf::from(val("--out")?),
            "--fps" => o.fps = val("--fps")?.parse().map_err(|_| "bad --fps")?,
            "--size" => o.size = Some(capture::parse_size(&val("--size")?)?),
            "--ssh-key" => o.ssh_key = PathBuf::from(val("--ssh-key")?),
            "--ssh-opt" => o.ssh_opts.push(val("--ssh-opt")?),
            "--gap" => o.gap = val("--gap")?.parse().map_err(|_| "bad --gap")?,
            "--list" => {
                for n in scene_names()? {
                    println!("{n}");
                }
                return Ok(ExitCode::SUCCESS);
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            "all" => scenes.extend(scene_names()?),
            s if !s.starts_with('-') => scenes.push(s.to_string()),
            x => return Err(format!("demo: unknown option {x}\n{HELP}")),
        }
    }
    if o.host.is_empty() || scenes.is_empty() {
        return Err(format!("demo: give --pi and scenes (or `all`)\n{HELP}"));
    }
    std::fs::create_dir_all(&o.out).map_err(|e| format!("{}: {e}", o.out.display()))?;
    let mut failed = Vec::new();
    for s in &scenes {
        let path = scenes_dir().join(format!("{s}.demo"));
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        eprintln!("xtask: demo {s}");
        if let Err(e) = run_scene(&o, s, &text) {
            eprintln!("xtask: demo {s}: {e}");
            failed.push(s.clone());
        }
    }
    if failed.is_empty() {
        eprintln!("xtask: demo: {} scene(s) in {}", scenes.len(), o.out.display());
        Ok(ExitCode::SUCCESS)
    } else {
        Err(format!("demo: failed: {}", failed.join(", ")))
    }
}

/// A recording running in its own thread.
struct Rec {
    stop: Arc<AtomicBool>,
    shots: Arc<std::sync::Mutex<Vec<PathBuf>>>,
    thread: std::thread::JoinHandle<Result<u64, String>>,
}

fn run_scene(o: &Opts, name: &str, text: &str) -> Result<(), String> {
    let mut player = Player::new(&o.host, o.gap);
    let mut batch = String::new();
    let mut rec: Option<Rec> = None;
    let mut term: Option<TermCast> = None;
    let mut split = false;
    // The board video's start, for lining it up with the terminal's (`term split`).
    let mut board_t0: Option<std::time::Instant> = None;
    let mut lead = Duration::ZERO;
    let flush = |player: &mut Player, batch: &mut String| -> Result<(), String> {
        if !batch.trim().is_empty() {
            player.run_lines(batch)?;
        }
        batch.clear();
        Ok(())
    };
    let result = (|| -> Result<(), String> {
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
            let rest = rest.trim();
            let at = |e: String| format!("line {}: {e}", n + 1);
            match word {
                "record" | "stop" | "ssh" | "shot" | "clean" | "pause" | "term" | "$" => {
                    flush(&mut player, &mut batch).map_err(at)?
                }
                _ => {
                    batch.push_str(line);
                    batch.push('\n');
                    continue;
                }
            }
            match word {
                "record" => {
                    if rec.is_none() {
                        rec = Some(start_recording(o, name)?);
                    }
                }
                "stop" => {
                    if let Some(r) = rec.take() {
                        finish(r)?;
                    }
                }
                "ssh" => ssh(o, rest).map_err(at)?,
                "shot" => {
                    let png = o.out.join(format!("{name}-{rest}.png"));
                    match &rec {
                        // The recording's next frame (the board serves one viewer).
                        Some(r) => r.shots.lock().unwrap().push(png),
                        None => {
                            capture::screenshot(&o.host, &png).map_err(at)?;
                        }
                    }
                }
                "clean" => clean(&mut player).map_err(at)?,
                "pause" => {
                    let ms: u64 = rest.parse().map_err(|_| at(format!("pause MS, not '{rest}'")))?;
                    match &mut term {
                        Some(t) => t.idle(ms).map_err(at)?,
                        None => std::thread::sleep(Duration::from_millis(ms)),
                    }
                }
                "term" => {
                    split = rest == "split";
                    if split && rec.is_none() {
                        rec = Some(start_recording(o, &format!("{name}-board"))?);
                        // start_recording returns 600 ms into the video.
                        board_t0 = std::time::Instant::now().checked_sub(Duration::from_millis(600));
                    }
                    let (w, h, font) = if split { (960, 1080, 19.0) } else { (1920, 1080, 26.0) };
                    let file = if split {
                        format!("{name}-term.mp4")
                    } else {
                        format!("{name}.mp4")
                    };
                    term = Some(TermCast::start(&o.out.join(file), w, h, o.fps, font, &crate::root())?);
                    if let Some(t0) = board_t0 {
                        lead = t0.elapsed();
                    }
                    let t = term.as_mut().unwrap();
                    t.env("PI", o.host.split(':').next().unwrap_or(&o.host));
                    t.env("BASH_ENV", &shell_env(o)?.display().to_string());
                    term.as_mut().unwrap().idle(800)?;
                }
                "$" => {
                    let t = term.as_mut().ok_or_else(|| at("`$` before `term`".into()))?;
                    t.command(rest, 70, Duration::from_secs(180)).map_err(at)?;
                    t.idle(1500)?;
                }
                _ => unreachable!(),
            }
        }
        flush(&mut player, &mut batch)
    })();
    let t = term.take().map(|t| t.finish());
    let r = rec.take().map(finish);
    result?;
    if let Some(t) = t {
        t?;
    }
    if let Some(r) = r {
        r?;
    }
    if split {
        side_by_side(o, name, lead)?;
    }
    Ok(())
}

/// `NAME-term.mp4` (960 wide) beside `NAME-board.mp4` scaled to 960 × 540, as `NAME.mp4`,
/// the board's first `lead` cut so both start together.
fn side_by_side(o: &Opts, name: &str, lead: Duration) -> Result<(), String> {
    let t = o.out.join(format!("{name}-term.mp4"));
    let b = o.out.join(format!("{name}-board.mp4"));
    let st = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-i"])
        .arg(&t)
        // The board's video began `lead` earlier: skip that much of it.
        .arg("-ss")
        .arg(format!("{:.3}", lead.as_secs_f64()))
        .arg("-i")
        .arg(&b)
        .args([
            "-filter_complex",
            "[1]scale=960:540,pad=960:1080:0:270:black[r];[0][r]hstack=inputs=2:shortest=1",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(o.out.join(format!("{name}.mp4")))
        .status()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !st.success() {
        return Err("ffmpeg could not put the two side by side".into());
    }
    let _ = std::fs::remove_file(t);
    let _ = std::fs::remove_file(b);
    Ok(())
}

fn start_recording(o: &Opts, name: &str) -> Result<Rec, String> {
    let r = Recording {
        host: o.host.clone(),
        path: o.out.join(format!("{name}.mp4")),
        fps: o.fps,
        size: o.size,
        max: Duration::from_secs(600),
        shots: Arc::default(),
    };
    let shots = r.shots.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = stop.clone();
    let thread = std::thread::spawn(move || {
        r.run(&s, move |w, h| {
            let _ = tx.send((w, h));
        })
    });
    // Recording starts once the first frame is in (the scene must not run ahead of it).
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok((w, h)) => eprintln!("xtask: demo: recording {w}x{h}"),
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            return Err(match thread.join() {
                Ok(Err(e)) => e,
                _ => "the recording did not start".into(),
            });
        }
    }
    // A moment of the starting state.
    std::thread::sleep(Duration::from_millis(600));
    Ok(Rec {
        stop,
        shots,
        thread,
    })
}

fn finish(r: Rec) -> Result<(), String> {
    // A moment of the end state.
    std::thread::sleep(Duration::from_millis(800));
    r.stop.store(true, Ordering::Relaxed);
    r.thread.join().map_err(|_| "recording thread panicked")?.map(|_| ())
}

/// Closes every window: Escape (launcher, menus), then Alt+F4 a few times, pointer centred.
fn clean(p: &mut Player) -> Result<(), String> {
    let mut s = String::from("key esc; sleep 200; move 960 540; click; sleep 200\n");
    for _ in 0..6 {
        s.push_str("key alt+f4; sleep 350\n");
    }
    s.push_str("key esc; sleep 200; move 960 540\n");
    p.run(&s)
}

/// A file `bash` reads before each `$ COMMAND` (`BASH_ENV`): `ssh` with the scene's key and
/// options, so the commands shown stay short (`ssh vibe@$PI ...`).
fn shell_env(o: &Opts) -> Result<PathBuf, String> {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let mut opts = vec![
        "-i".to_string(),
        quote(&o.ssh_key.display().to_string()),
        "-o IdentitiesOnly=yes".into(),
    ];
    opts.extend(o.ssh_opts.iter().map(|s| quote(s)));
    let text = format!(
        "# Written by cargo xtask demo.\nssh() {{ command ssh {} \"$@\"; }}\n",
        opts.join(" ")
    );
    let path = o.out.join("demo-env.sh");
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

fn ssh(o: &Opts, cmd: &str) -> Result<(), String> {
    let host = o.host.split(':').next().unwrap_or(&o.host);
    let out = Command::new("ssh")
        .arg("-i")
        .arg(&o.ssh_key)
        .args(["-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
        .args(&o.ssh_opts)
        .arg(format!("vibe@{host}"))
        .arg(cmd)
        .output()
        .map_err(|e| format!("ssh: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh {cmd}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// Joins recorded scenes with ffmpeg's concat demuxer (same size and codec: no re-encode).
fn stitch(args: &[String]) -> Result<ExitCode, String> {
    let dir = crate::root().join("target").join("demo");
    let mut out = dir.join("walkthrough.mp4");
    let mut names = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" => out = PathBuf::from(it.next().ok_or("-o needs a file")?),
            s => names.push(s.to_string()),
        }
    }
    if names.is_empty() {
        names = scene_names()?;
    }
    let files: Vec<PathBuf> = names
        .iter()
        .map(|n| dir.join(format!("{n}.mp4")))
        .filter(|p| p.exists())
        .collect();
    if files.is_empty() {
        return Err("demo stitch: no recorded scenes".into());
    }
    let list = dir.join("stitch.txt");
    let text: String = files
        .iter()
        .map(|f| format!("file '{}'\n", f.display()))
        .collect();
    std::fs::write(&list, text).map_err(|e| e.to_string())?;
    let st = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-c", "copy"])
        .arg(&out)
        .status()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !st.success() {
        return Err("demo stitch: ffmpeg failed".into());
    }
    eprintln!("xtask: {} scenes in {}", files.len(), display(&out));
    Ok(ExitCode::SUCCESS)
}

fn display(p: &Path) -> String {
    p.display().to_string()
}
