//! Progress on stderr for long host-side jobs: numbered steps and a byte progress bar.
//!
//! On a terminal the bar is redrawn in place; otherwise (a log, a pipe) it prints a line at
//! every 10 %, so captured output stays short and readable.

use std::io::{IsTerminal, Write};
use std::time::Instant;

/// "[2/5] Loading over JTAG" headers, each with the time the previous step took.
pub struct Steps {
    n: usize,
    total: usize,
    started: Instant,
    step_started: Instant,
}

impl Steps {
    pub fn new(total: usize) -> Steps {
        let now = Instant::now();
        Steps {
            n: 0,
            total,
            started: now,
            step_started: now,
        }
    }

    /// Starts the next step.
    pub fn next(&mut self, what: &str) {
        self.n += 1;
        self.step_started = Instant::now();
        eprintln!("xtask: [{}/{}] {what}", self.n, self.total);
    }

    /// Ends the current step with a short result.
    pub fn done(&self, result: &str) {
        eprintln!(
            "xtask: [{}/{}] {result} ({:.1} s)",
            self.n,
            self.total,
            self.step_started.elapsed().as_secs_f64()
        );
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
}

/// A byte progress bar.
pub struct Bar {
    total: u64,
    done: u64,
    tty: bool,
    /// The last tenth printed (not a terminal).
    tenth: u64,
    started: Instant,
}

const WIDTH: usize = 30;

impl Bar {
    pub fn new(total: u64) -> Bar {
        let b = Bar {
            total: total.max(1),
            done: 0,
            tty: std::io::stderr().is_terminal(),
            tenth: 0,
            started: Instant::now(),
        };
        b.draw();
        b
    }

    pub fn set(&mut self, done: u64) {
        self.done = done.min(self.total);
        if self.tty {
            self.draw();
        } else {
            let tenth = self.done * 10 / self.total;
            if tenth > self.tenth {
                self.tenth = tenth;
                self.draw();
            }
        }
    }

    /// Leaves the bar at its final state on its own line.
    pub fn finish(&mut self) {
        if self.tty {
            self.draw();
            eprintln!();
        } else if self.tenth < 10 {
            self.tenth = 10;
            self.draw();
        }
    }

    fn draw(&self) {
        let frac = self.done as f64 / self.total as f64;
        let filled = ((frac * WIDTH as f64) as usize).min(WIDTH);
        let secs = self.started.elapsed().as_secs_f64();
        let rate = if secs > 0.2 {
            self.done as f64 / secs
        } else {
            0.0
        };
        let eta = if rate > 0.0 && self.done < self.total {
            format!(", {:.0} s left", (self.total - self.done) as f64 / rate)
        } else {
            String::new()
        };
        let line = format!(
            "xtask:       {}{} {:3.0} %  {:.1} / {:.1} MiB  {:.0} KiB/s{eta}",
            "\u{2588}".repeat(filled),
            "\u{2591}".repeat(WIDTH - filled),
            frac * 100.0,
            self.done as f64 / 1048576.0,
            self.total as f64 / 1048576.0,
            rate / 1024.0,
        );
        let mut e = std::io::stderr().lock();
        if self.tty {
            // Clear to the end of the line: the ETA text gets shorter.
            let _ = write!(e, "\r{line}\x1b[K");
        } else {
            let _ = writeln!(e, "{line}");
        }
        let _ = e.flush();
    }
}
