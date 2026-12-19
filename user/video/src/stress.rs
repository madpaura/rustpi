//! `videostress=MINUTES[,pause][,seek][,end][,seed=N]` (a kernel command-line token, for the bench):
//! the window plays its film and, at random intervals of 30..730 ms, pauses or resumes, seeks to
//! a random place (past the end included), seeks to just before the end, or plays again from the
//! start, for MINUTES minutes, logging what it did every 10 s; then it quits. `pause` or `seek`
//! alone limit it to that kind of step (the film still starts again from the start when it
//! ends: a seek to 0). Each seek is a decoder flush on the Amlogic boards (the firmware stopped,
//! the decoder powered down and up), so this is the decoder's power sequence at a high rate, with
//! the video plane switched off and on around it and the window repainted. `end` does one thing
//! instead: 3 s after the start, a seek 10 s past the end of the film (the right-arrow key near
//! the end), then nothing for 5 s, then it quits: the last picture must show.

use alloc::string::String;

use vibe_rt::time::{Duration, Instant};
use vibe_rt::{println, sysinfo};

/// What the window should do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Pause if playing, else resume.
    Toggle,
    Seek(i64),
    /// Nothing this time.
    Wait,
    /// The time is over: log and quit.
    Done,
}

pub struct Stress {
    end_at: Instant,
    started: Instant,
    rng: u64,
    pause: bool,
    seek: bool,
    /// `end`: the one seek past the end, then quit (`Some(when)` once it was made).
    end: Option<Option<Instant>>,
    pub toggles: u32,
    pub seeks: u32,
    pub past_end: u32,
    pub restarts: u32,
    last_log: Instant,
}

/// Parses the token's value.
pub fn parse(v: &str, now: Instant, entropy: u64) -> Result<Stress, String> {
    let mut words = v.split(',');
    let minutes: u64 = words
        .next()
        .and_then(|m| m.parse().ok())
        .filter(|m| (1..=24 * 60).contains(m))
        .ok_or_else(|| alloc::format!("videostress: \"{}\": MINUTES (1..1440) first", v))?;
    let (mut pause, mut seek, mut seed, mut end) = (false, false, None, None);
    for w in words {
        match w.split_once('=') {
            None if w == "pause" => pause = true,
            None if w == "seek" => seek = true,
            None if w == "end" => end = Some(None),
            Some(("seed", n)) => {
                seed = Some(
                    n.parse::<u64>()
                        .map_err(|_| alloc::format!("videostress: bad seed \"{}\"", n))?,
                )
            }
            _ => return Err(alloc::format!("videostress: unknown word \"{}\"", w)),
        }
    }
    if !pause && !seek {
        pause = true;
        seek = true;
    }
    Ok(Stress {
        end_at: now + Duration::from_secs(minutes * 60),
        started: now,
        rng: seed.unwrap_or(entropy) | 1,
        pause,
        seek,
        end,
        toggles: 0,
        seeks: 0,
        past_end: 0,
        restarts: 0,
        last_log: now,
    })
}

/// The token from the kernel command line (`None` without it; a bad one is logged).
pub fn from_cmdline() -> Option<Stress> {
    let line = sysinfo::cmdline().ok()?;
    let v = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("videostress="))?;
    let mut seed = [0u8; 8];
    let entropy = if vibe_rt::random::fill(&mut seed).is_ok() {
        u64::from_le_bytes(seed)
    } else {
        Instant::now().as_nanos()
    };
    match parse(v, Instant::now(), entropy) {
        Ok(s) => {
            println!(
                "video: stress: {} for {} min (seed {})",
                match (s.pause, s.seek) {
                    (true, true) => "pauses, resumes and seeks",
                    (true, false) => "pauses and resumes",
                    _ => "seeks",
                },
                (s.end_at - s.started).as_secs() / 60,
                s.rng
            );
            Some(s)
        }
        Err(e) => {
            println!("{}", e);
            None
        }
    }
}

impl Stress {
    fn next(&mut self) -> u64 {
        // xorshift64*: plenty for picking steps.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Milliseconds until the next step.
    pub fn delay_ms(&mut self) -> u64 {
        match self.end {
            Some(None) => 3000,
            Some(Some(_)) => 1000,
            None => 30 + self.next() % 700,
        }
    }

    /// The next step for a film of `duration` us, `playing` or not, at `now`.
    pub fn step(&mut self, duration: i64, playing: bool, now: Instant) -> Act {
        match self.end {
            Some(None) => {
                self.end = Some(Some(now));
                self.seeks += 1;
                self.past_end += 1;
                println!("video: stress: a seek 10 s past the end");
                return Act::Seek(duration + 10_000_000);
            }
            Some(Some(at)) if now - at >= Duration::from_secs(5) => return Act::Done,
            Some(Some(_)) => return Act::Wait,
            None => {}
        }
        if now >= self.end_at {
            return Act::Done;
        }
        let r = self.next() % 100;
        if !playing || (self.pause && (!self.seek || r < 30)) {
            self.toggles += 1;
            return Act::Toggle;
        }
        let d = duration.max(1);
        let to = match r {
            30..=64 => (self.next() % (d as u64 * 11 / 10 + 1)) as i64,
            65..=84 => {
                // Just before the end, or past it.
                d - 500_000 + (self.next() % 1_000_000) as i64
            }
            _ => {
                self.restarts += 1;
                0
            }
        };
        if to >= d {
            self.past_end += 1;
        }
        self.seeks += 1;
        Act::Seek(to)
    }

    /// The summary every 10 s (and at the end).
    pub fn log_due(&mut self, now: Instant, force: bool) {
        if !force && now - self.last_log < Duration::from_secs(10) {
            return;
        }
        self.last_log = now;
        println!(
            "video: stress: {} s: {} seeks ({} to the start, {} past the end), {} pauses/resumes",
            (now - self.started).as_secs(),
            self.seeks,
            self.restarts,
            self.past_end,
            self.toggles
        );
    }
}
