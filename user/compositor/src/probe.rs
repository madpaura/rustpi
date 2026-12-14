//! Pointer measurements: the statistics `perf` logs (pointer latency, frames per second while
//! the pointer moves, missed vertical syncs) and `perfpointer`, a synthetic mouse for judging
//! frame pacing without a person at the board.
//!
//! `perfpointer` starts [`START_DELAY_NS`] after the first frame is on screen and moves the
//! pointer along a rectangle around the screen's centre at 125 Hz (a USB mouse's rate),
//! [`PHASE_EVENTS`] events per phase: phase 0 ("pointer") moves the pointer only; phase 1
//! ("launcher") moves it the same way while the Logo key is tapped once a second, so the
//! launcher opens and closes (heavy frames) during the motion. The events go through the input
//! decoder like the kernel's (absolute positions, each with its own timestamp: when it was
//! due), and a summary line is logged per phase.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::input::{self, InputEvent};

/// One synthetic event per this (125 Hz).
pub const STEP_NS: u64 = 8_000_000;
/// From the first frame on screen to the first event.
const START_DELAY_NS: u64 = 3_000_000_000;
/// Events per phase (4 s).
const PHASE_EVENTS: u64 = 500;
/// Steps without events between the phases.
const GAP_EVENTS: u64 = 62;
const TOTAL: u64 = 2 * PHASE_EVENTS + GAP_EVENTS;
/// Frames completing this long after a phase's last event still count for it.
const TAIL_NS: u64 = 100_000_000;
/// The Logo key is tapped every this many events in phase 1 (once a second).
const TAP_EVERY: u64 = 125;
/// Pixels the pointer moves per event (750 px/s).
const SPEED: i32 = 6;
/// Phase names in the summary lines.
pub const PHASES: [&str; 2] = ["pointer", "launcher"];

/// Pointer statistics over a period (a `perf` window or a `perfpointer` phase).
#[derive(Clone, Copy, Default)]
pub struct PtrStats {
    /// Frames completed.
    pub frames: u32,
    /// Flip completion minus the arrival of the newest pointer event the frame showed.
    lat_n: u32,
    lat_sum: u64,
    lat_max: u64,
    /// Intervals between consecutive completed frames that both showed pointer motion.
    intervals: u32,
    span_ns: u64,
    /// Missed vertical syncs (displays with `FLAG_VSYNC`).
    pub misses: u32,
    /// Longest frame: render start to the present returning.
    pub cost_max: u64,
    /// `perfpointer`'s Logo taps: the tap to the completion of the first frame after it.
    tap_n: u32,
    tap_sum: u64,
    tap_max: u64,
}

impl PtrStats {
    pub fn latency(&mut self, ns: u64) {
        self.lat_n += 1;
        self.lat_sum += ns;
        self.lat_max = self.lat_max.max(ns);
    }

    pub fn tap(&mut self, ns: u64) {
        self.tap_n += 1;
        self.tap_sum += ns;
        self.tap_max = self.tap_max.max(ns);
    }

    pub fn motion_interval(&mut self, ns: u64) {
        self.intervals += 1;
        self.span_ns += ns;
    }

    /// `pointer N x avg A us max M us, motion F fps, K missed vsyncs`.
    pub fn text(&self) -> String {
        let avg = self.lat_sum / (self.lat_n.max(1) as u64);
        let fps = match (self.intervals as u64 * 100_000_000_000).checked_div(self.span_ns) {
            Some(c) => format!("{}.{:02}", c / 100, c % 100),
            None => String::from("-"),
        };
        let taps = if self.tap_n > 0 {
            format!(
                ", Logo tap to photon {} x avg {} us max {} us",
                self.tap_n,
                self.tap_sum / self.tap_n as u64 / 1000,
                self.tap_max / 1000
            )
        } else {
            String::new()
        };
        format!(
            "pointer {} x avg {} us max {} us, motion {} fps, {} missed vsyncs{}",
            self.lat_n,
            avg / 1000,
            self.lat_max / 1000,
            fps,
            self.misses,
            taps
        )
    }
}

/// The synthetic pointer of `perfpointer`.
pub struct Probe {
    t0: u64,
    next: u64,
    centre: (i32, i32),
    size: (i32, i32),
    pub stats: [PtrStats; 2],
    /// A Logo tap handed over and not yet rendered (its time).
    pub tap: Option<u64>,
    done: bool,
}

impl Probe {
    /// Starts [`START_DELAY_NS`] after `first_frame` (ns) on a `w x h` screen.
    pub fn new(first_frame: u64, w: i32, h: i32) -> Probe {
        Probe {
            t0: first_frame + START_DELAY_NS,
            next: 0,
            centre: (w / 2, h / 2),
            size: ((w / 2).clamp(8, 600), (h / 3).clamp(8, 300)),
            stats: [PtrStats::default(); 2],
            tap: None,
            done: false,
        }
    }

    fn time(&self, k: u64) -> u64 {
        self.t0 + k * STEP_NS
    }

    /// Event `k`'s phase and its index in it (`None`: the gap).
    fn slot(k: u64) -> Option<(usize, u64)> {
        if k < PHASE_EVENTS {
            Some((0, k))
        } else if (PHASE_EVENTS + GAP_EVENTS..TOTAL).contains(&k) {
            Some((1, k - PHASE_EVENTS - GAP_EVENTS))
        } else {
            None
        }
    }

    fn end(&self) -> u64 {
        self.time(TOTAL) + TAIL_NS
    }

    /// When the probe next needs [`Probe::step`] (ns), `None` once finished.
    pub fn deadline(&self) -> Option<u64> {
        if self.done {
            None
        } else if self.next < TOTAL {
            Some(self.time(self.next))
        } else {
            Some(self.end())
        }
    }

    /// The phase whose statistics a frame completing at `t` counts for.
    pub fn phase_at(&self, t: u64) -> Option<usize> {
        if t >= self.time(0) && t < self.time(PHASE_EVENTS) + TAIL_NS {
            Some(0)
        } else if t >= self.time(PHASE_EVENTS + GAP_EVENTS) && t < self.end() {
            Some(1)
        } else {
            None
        }
    }

    /// The position of the `j`th event of a phase: along a rectangle around the centre.
    fn position(&self, j: u64) -> (i32, i32) {
        let (w, h) = self.size;
        let perimeter = 2 * (w + h);
        let d = ((j as i64 * SPEED as i64) % perimeter as i64) as i32;
        let (x0, y0) = (self.centre.0 - w / 2, self.centre.1 - h / 2);
        if d < w {
            (x0 + d, y0)
        } else if d < w + h {
            (x0 + w, y0 + d - w)
        } else if d < 2 * w + h {
            (x0 + w - (d - w - h), y0 + h)
        } else {
            (x0, y0 + h - (d - 2 * w - h))
        }
    }

    /// Appends the events due by `now` (ns, the loop's advanced clock) to `out`; true when the
    /// run has just ended (log the summaries).
    pub fn step(&mut self, now: u64, out: &mut Vec<InputEvent>) -> bool {
        while self.next < TOTAL && self.time(self.next) <= now {
            let k = self.next;
            self.next += 1;
            let Some((phase, j)) = Self::slot(k) else {
                continue;
            };
            let t = self.time(k);
            let ev = |ev_type, code, value| InputEvent {
                time_ns: t,
                ev_type,
                code,
                value,
                ..InputEvent::default()
            };
            let (x, y) = self.position(j);
            out.push(ev(input::EV_ABS, input::ABS_X, x));
            out.push(ev(input::EV_ABS, input::ABS_Y, y));
            out.push(ev(input::EV_SYN, input::SYN_REPORT, 0));
            if phase == 1 && j % TAP_EVERY == TAP_EVERY / 2 {
                for v in [input::KEY_PRESSED, input::KEY_RELEASED] {
                    out.push(ev(input::EV_KEY, input::KEY_LEFTMETA, v));
                    out.push(ev(input::EV_SYN, input::SYN_REPORT, 0));
                }
                self.tap = Some(t);
            }
        }
        if !self.done && self.next >= TOTAL && now >= self.end() {
            self.done = true;
            return true;
        }
        false
    }
}
