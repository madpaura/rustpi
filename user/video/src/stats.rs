//! Playback statistics for a measurement run (`videomeasure`): pictures shown, dropped (taken
//! out of the queue unshown because a later one was already due) and late (shown more than half a
//! picture period after their time), the rate held between the first and the last picture shown,
//! and CPU use from the kernel's idle counters.

use alloc::format;
use alloc::string::String;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Playback {
    /// The stream's picture period.
    pub frame_us: i64,
    pub shown: u32,
    pub dropped: u32,
    pub late: u32,
    /// The latest a picture was shown after its time.
    pub worst_late_us: i64,
    /// Monotonic microseconds of the first and the last picture shown.
    first_at: Option<u64>,
    last_at: u64,
    /// The longest time between two pictures shown.
    pub longest_gap_us: u64,
}

impl Playback {
    pub fn new(frame_us: i64) -> Playback {
        Playback {
            frame_us: frame_us.max(1),
            ..Playback::default()
        }
    }

    /// A picture went on screen `lateness_us` after its time (negative: early), at `at_us`.
    pub fn shown(&mut self, lateness_us: i64, at_us: u64) {
        self.shown += 1;
        if lateness_us * 2 > self.frame_us {
            self.late += 1;
        }
        self.worst_late_us = self.worst_late_us.max(lateness_us);
        match self.first_at {
            None => self.first_at = Some(at_us),
            Some(_) => {
                self.longest_gap_us = self.longest_gap_us.max(at_us.saturating_sub(self.last_at))
            }
        }
        self.last_at = at_us;
    }

    pub fn dropped(&mut self) {
        self.dropped += 1;
    }

    /// Pictures per second held between the first and the last picture shown, in thousandths.
    pub fn rate_milli(&self) -> u64 {
        let Some(first) = self.first_at else { return 0 };
        let span = self.last_at.saturating_sub(first);
        if self.shown < 2 || span == 0 {
            return 0;
        }
        (self.shown as u64 - 1) * 1_000_000_000 / span
    }

    /// The stream's rate in thousandths of a picture per second.
    pub fn nominal_milli(&self) -> u64 {
        1_000_000_000 / self.frame_us as u64
    }

    /// One log line.
    pub fn summary(&self) -> String {
        let r = self.rate_milli();
        let n = self.nominal_milli();
        format!(
            "{} shown, {} dropped, {} late (> half a picture), at most {} us late, rate {}.{:03}/s (stream {}.{:03}/s), longest gap {} ms",
            self.shown,
            self.dropped,
            self.late,
            self.worst_late_us.max(0),
            r / 1000,
            r % 1000,
            n / 1000,
            n % 1000,
            self.longest_gap_us / 1000
        )
    }
}

/// CPU use in percent of all `cpus` over `wall_ns`, from the growth of the idle counters.
pub fn cpu_percent(idle_ns: u64, wall_ns: u64, cpus: u32) -> u32 {
    let total = wall_ns.saturating_mul(cpus.max(1) as u64).max(1);
    100 - (idle_ns.min(total) * 100 / total) as u32
}
