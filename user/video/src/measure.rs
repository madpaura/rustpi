//! `videomeasure` (a kernel command-line token, for the bench): the window plays the film it was
//! started on without hands and logs what a judge needs. The decode thread first decodes the
//! whole film as fast as it goes (`hw`: time per picture); then the film plays from the start,
//! pauses at 3/8 of its length for a second, seeks back from 5/8 to 1/8, plays to the end; the
//! film named by `videomeasure=PATH` plays next the same way, then the app quits. Logged:
//! pictures decoded, shown, dropped and late, the rate held after the seek, how long the seek
//! took to show a picture, and CPU use while playing (the whole machine from the kernel's idle
//! counters, the app and the compositor from their CPU time).

use alloc::string::String;

use vibe_rt::time::Instant;
use vibe_rt::{println, sysinfo};
use video::stats::{Playback, cpu_percent};

/// What the script does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Playing towards the pause.
    Play1,
    /// Paused (for a second).
    Paused,
    /// Playing towards the seek.
    Play2,
    /// Sought: waiting for the first picture.
    Seeking,
    /// Playing to the end (the steady part: the rate and CPU use are measured here).
    Play3,
    Done,
}

/// What the window should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Pause,
    Seek(i64),
    /// Play this film next.
    Next(String),
    Quit,
}

/// CPU time at a moment: the machine's idle time, the app's and the compositor's.
#[derive(Clone, Copy, Default)]
struct Mark {
    at_ns: u64,
    idle_ns: u64,
    cpus: u32,
    me_ns: u64,
    compositor_ns: u64,
}

fn mark() -> Mark {
    let mut m = Mark {
        at_ns: Instant::now().as_nanos(),
        ..Mark::default()
    };
    if let Ok(s) = sysinfo::system() {
        let n = (s.cpu_count as usize).clamp(1, s.idle_ns.len());
        m.idle_ns = s.idle_ns[..n].iter().sum();
        m.cpus = n as u32;
    }
    if let Ok(ps) = sysinfo::processes() {
        let me = vibe_rt::start::pid();
        for p in ps {
            if p.pid == me {
                m.me_ns = p.cpu_ns;
            } else if sysinfo::name_str(&p.name) == "compositor" {
                m.compositor_ns = p.cpu_ns;
            }
        }
    }
    m
}

pub struct Measure {
    pub step: Step,
    film: String,
    /// The film after this one (`videomeasure=PATH`), taken once.
    second: Option<String>,
    total: Playback,
    steady: Playback,
    seek_at: Option<Instant>,
    shown_at_pause: u32,
    cpu: Option<Mark>,
    /// The window started playing (the clock's start).
    started: Instant,
}

/// The token from the kernel command line: `None` without it; `Some(second film)` with it.
pub fn from_cmdline() -> Option<Option<String>> {
    let line = sysinfo::cmdline().ok()?;
    line.split_whitespace()
        .find_map(|w| match w.split_once('=') {
            Some(("videomeasure", path)) if !path.is_empty() => Some(Some(String::from(path))),
            None if w == "videomeasure" => Some(None),
            _ => None,
        })
}

impl Measure {
    pub fn new(second: Option<String>) -> Measure {
        Measure {
            step: Step::Done,
            film: String::new(),
            second,
            total: Playback::new(33_333),
            steady: Playback::new(33_333),
            seek_at: None,
            shown_at_pause: 0,
            cpu: None,
            started: Instant::now(),
        }
    }

    /// A film starts playing.
    pub fn start(&mut self, film: &str) {
        self.film = String::from(film);
        self.step = Step::Play1;
        self.total = Playback::new(33_333);
        self.steady = Playback::new(33_333);
        self.seek_at = None;
        self.cpu = None;
        self.started = Instant::now();
        println!("video: measure: playing {}", film);
    }

    /// The stream's picture period, once known.
    pub fn set_frame_us(&mut self, frame_us: i64) {
        if self.total.frame_us != frame_us {
            self.total.frame_us = frame_us.max(1);
            self.steady.frame_us = frame_us.max(1);
        }
    }

    /// A picture went on screen, `lateness_us` after its time.
    pub fn shown(&mut self, pts: i64, lateness_us: i64) {
        let now = Instant::now().as_nanos() / 1000;
        self.total.shown(lateness_us, now);
        match self.step {
            Step::Seeking => {
                if let Some(t) = self.seek_at.take() {
                    println!(
                        "video: measure: seek: picture at {} ms on screen {} ms after the seek",
                        pts / 1000,
                        t.elapsed().as_millis()
                    );
                }
                self.step = Step::Play3;
                self.cpu = Some(mark());
                self.steady.shown(0, now);
            }
            Step::Play3 => self.steady.shown(lateness_us, now),
            _ => {}
        }
    }

    /// A picture due at `pts` was dropped at position `pos` (a later one was due too).
    pub fn dropped(&mut self, pts: i64, pos: i64) {
        println!(
            "video: measure: dropped the picture at {} ms (position {} ms, {:?}, {} ms after the start)",
            pts / 1000,
            pos / 1000,
            self.step,
            self.started.elapsed().as_millis()
        );
        self.total.dropped();
        if self.step == Step::Play3 {
            self.steady.dropped();
        }
    }

    /// While playing, at position `pos` of `duration`: the pause and the seek.
    pub fn due(&mut self, pos: i64, duration: i64) -> Option<Action> {
        if duration <= 0 {
            return None;
        }
        match self.step {
            Step::Play1 if pos >= duration * 3 / 8 => {
                self.step = Step::Paused;
                self.shown_at_pause = self.total.shown;
                println!(
                    "video: measure: pause at {} ms ({} ms after the start)",
                    pos / 1000,
                    self.started.elapsed().as_millis()
                );
                Some(Action::Pause)
            }
            Step::Play2 if pos >= duration * 5 / 8 => {
                self.step = Step::Seeking;
                self.seek_at = Some(Instant::now());
                let to = duration / 8;
                println!(
                    "video: measure: seek from {} ms to {} ms",
                    pos / 1000,
                    to / 1000
                );
                Some(Action::Seek(to))
            }
            _ => None,
        }
    }

    /// The pause's second is over: true to resume.
    pub fn resume(&mut self) -> bool {
        if self.step != Step::Paused {
            return false;
        }
        println!(
            "video: measure: resume: {} picture(s) shown while paused",
            self.total.shown - self.shown_at_pause
        );
        self.step = Step::Play2;
        true
    }

    /// The film ended (its last picture on screen); `decoded` pictures came from the decoder.
    pub fn end(&mut self, decoded: u32) -> Action {
        self.step = Step::Done;
        println!(
            "video: measure: end of {}: {} pictures decoded; all: {}",
            self.film,
            decoded,
            self.total.summary()
        );
        println!("video: measure: after the seek: {}", self.steady.summary());
        if let Some(a) = self.cpu.take() {
            let b = mark();
            let wall = b.at_ns.saturating_sub(a.at_ns).max(1);
            let pct = |ns: u64| ns.saturating_mul(1000) / wall;
            let (me, comp) = (
                pct(b.me_ns.saturating_sub(a.me_ns)),
                pct(b.compositor_ns.saturating_sub(a.compositor_ns)),
            );
            println!(
                "video: measure: CPU while playing ({} ms, {} CPUs): machine {} %, video {}.{} % of one CPU, compositor {}.{} % of one CPU",
                wall / 1_000_000,
                b.cpus,
                cpu_percent(b.idle_ns.saturating_sub(a.idle_ns), wall, b.cpus),
                me / 10,
                me % 10,
                comp / 10,
                comp % 10
            );
        }
        match self.second.take() {
            Some(f) => Action::Next(f),
            None => Action::Quit,
        }
    }
}
