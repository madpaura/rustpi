//! htop: processes and load, live, in the terminal.
//!
//! Per-CPU load bars (idle time deltas), memory, then the processes sorted by CPU (or memory,
//! or pid): CPU% is of one CPU over the last interval, MEM the private memory plus a share of
//! shared buffers (as `ps` and the System Monitor count it). Keys: `q` (or Ctrl-C) quits, `c`
//! / `m` / `p` sort by CPU / memory / pid, `+` / `-` change the interval (0.5..5 s).
//! Waits on the keyboard and a deadline: no wake-ups in between.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::time::Duration;

use vibe_rt::abi::{ProcInfo, SysInfo, signals, state};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::io::Stream;
use vibe_rt::time::Instant;
use vibe_rt::tty::{Control, Notice};
use vibe_rt::{process, sysinfo};

vibe_rt::entry!(main);

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Cpu,
    Mem,
    Pid,
}

struct Sample {
    at: Instant,
    sys: SysInfo,
    cpu: BTreeMap<u64, u64>,
}

fn state_char(s: u32) -> char {
    match s {
        state::RUNNING => 'R',
        state::BLOCKED => 'S',
        state::READY => 'r',
        state::EXITED => 'Z',
        _ => '?',
    }
}

fn mib(b: u64) -> String {
    if b >= 10 << 20 {
        alloc::format!("{}M", b >> 20)
    } else {
        alloc::format!("{}K", b >> 10)
    }
}

fn duration(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    let cs = ns / 10_000_000 % 100;
    alloc::format!("{}:{:02}.{:02}", s / 60, s % 60, cs)
}

/// A bar of `width` cells, `frac` full, with the label right-aligned inside.
fn bar(out: &mut String, frac: f32, width: usize, label: &str) {
    let fill = ((frac.clamp(0.0, 1.0) * width as f32) + 0.5) as usize;
    out.push('[');
    let colour = if frac > 0.85 {
        "\x1b[31m"
    } else if frac > 0.5 {
        "\x1b[33m"
    } else {
        "\x1b[32m"
    };
    out.push_str(colour);
    let lab: Vec<char> = label.chars().collect();
    for i in 0..width {
        let c = if i + lab.len() >= width {
            lab[i + lab.len() - width]
        } else if i < fill {
            '|'
        } else {
            ' '
        };
        if i == fill {
            out.push_str("\x1b[0m");
        }
        if i + lab.len() == width {
            out.push_str("\x1b[0m\x1b[1m");
        }
        out.push(c);
    }
    out.push_str("\x1b[0m]");
}

struct App {
    out: Stream,
    input: Option<Stream>,
    ctl: Option<Control>,
    cols: usize,
    rows: usize,
    sort: Sort,
    interval: Duration,
    last: Option<Sample>,
}

impl App {
    fn sample(&self) -> Option<(Sample, Vec<ProcInfo>)> {
        let sys = sysinfo::system().ok()?;
        let ps = sysinfo::processes().ok()?;
        let cpu = ps.iter().map(|p| (p.pid, p.cpu_ns)).collect();
        Some((
            Sample {
                at: Instant::now(),
                sys,
                cpu,
            },
            ps,
        ))
    }

    fn draw(&mut self) {
        let Some((now, ps)) = self.sample() else {
            return;
        };
        let mut o = String::with_capacity(8192);
        o.push_str("\x1b[H");
        let s = &now.sys;
        let up = s.uptime_ns / 1_000_000_000;
        let _ = write!(
            o,
            "\x1b[1mRustPi htop\x1b[0m  up {}:{:02}:{:02}  {} processes, {} threads, {} context switches, {} IRQs\x1b[K\r\n",
            up / 3600,
            up / 60 % 60,
            up % 60,
            s.process_count,
            s.thread_count,
            s.context_switches,
            s.irqs
        );
        // CPU bars: busy = 1 - idle delta / wall delta.
        let ncpu = (s.cpu_count as usize).clamp(1, 8);
        let half = (self.cols.saturating_sub(4)) / 2;
        let bw = half.saturating_sub(9).max(10);
        for i in 0..ncpu {
            let frac = match &self.last {
                Some(l) => {
                    let wall = (now.at - l.at).as_nanos() as f32;
                    let idle = s.idle_ns[i].saturating_sub(l.sys.idle_ns[i]) as f32;
                    if wall > 0.0 { 1.0 - idle / wall } else { 0.0 }
                }
                None => 0.0,
            };
            let _ = write!(o, "  {:>3} ", i);
            bar(
                &mut o,
                frac,
                bw,
                &alloc::format!("{:.1}%", frac.clamp(0.0, 1.0) * 100.0),
            );
            o.push_str(if i % 2 == 1 || i + 1 == ncpu {
                "\x1b[K\r\n"
            } else {
                "  "
            });
        }
        let used = s.total_ram.saturating_sub(s.free_ram);
        o.push_str("  Mem ");
        bar(
            &mut o,
            used as f32 / s.total_ram.max(1) as f32,
            bw * 2 + 7,
            &alloc::format!("{}/{} MiB", used >> 20, s.total_ram >> 20),
        );
        o.push_str("\x1b[K\r\n\x1b[K\r\n");
        // Processes.
        let wall = self
            .last
            .as_ref()
            .map_or(0.0, |l| (now.at - l.at).as_nanos() as f32);
        let mut rows: Vec<(f32, &ProcInfo)> = ps
            .iter()
            .filter(|p| p.state != state::EXITED)
            .map(|p| {
                let prev = self
                    .last
                    .as_ref()
                    .and_then(|l| l.cpu.get(&p.pid))
                    .copied()
                    .unwrap_or(p.cpu_ns);
                let pct = if wall > 0.0 {
                    p.cpu_ns.saturating_sub(prev) as f32 / wall * 100.0
                } else {
                    0.0
                };
                (pct, p)
            })
            .collect();
        match self.sort {
            Sort::Cpu => rows.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(core::cmp::Ordering::Equal)
                    .then(b.1.cpu_ns.cmp(&a.1.cpu_ns))
            }),
            Sort::Mem => rows.sort_by_key(|a| core::cmp::Reverse(a.1.pss_bytes)),
            Sort::Pid => rows.sort_by_key(|a| a.1.pid),
        }
        let head = |name: &str, s: Sort| {
            if self.sort == s {
                alloc::format!("\x1b[4m{name}\x1b[24m")
            } else {
                String::from(name)
            }
        };
        let _ = write!(
            o,
            "\x1b[7m  {:>5} {:>5} S THR  {}   {}     TIME+  COMMAND\x1b[K\x1b[0m\r\n",
            head("PID", Sort::Pid),
            "PPID",
            head(" CPU%", Sort::Cpu),
            head("  MEM", Sort::Mem),
        );
        let room = self.rows.saturating_sub(ncpu.div_ceil(2) + 5);
        for (pct, p) in rows.iter().take(room) {
            let name = sysinfo::name_str(&p.name);
            let _ = write!(
                o,
                "  {:>5} {:>5} {} {:>3} {:>5.1} {:>6} {:>9}  {}\x1b[K\r\n",
                p.pid,
                p.parent,
                state_char(p.state),
                p.threads,
                pct,
                mib(p.pss_bytes),
                duration(p.cpu_ns),
                name
            );
        }
        o.push_str("\x1b[J");
        let _ = write!(
            o,
            "\x1b[{};1H\x1b[7m q quit  c CPU  m memory  p pid  +/- interval ({:.1} s) \x1b[K\x1b[0m",
            self.rows,
            self.interval.as_secs_f32()
        );
        let _ = self.out.write(o.as_bytes());
        self.last = Some(now);
    }

    /// Notices from the terminal: size, Ctrl-C. Returns false to quit.
    fn notices(&mut self) -> bool {
        let Some(c) = &mut self.ctl else { return true };
        loop {
            match c.try_recv() {
                Ok(Some(Notice::WinSize(w))) => {
                    self.cols = (w.cols as usize).max(40);
                    self.rows = (w.rows as usize).max(10);
                }
                Ok(Some(Notice::Interrupt)) | Err(_) => return false,
                Ok(Some(_)) => {}
                Ok(None) => return true,
            }
        }
    }

    /// Keys typed: false to quit.
    fn keys(&mut self) -> bool {
        let Some(input) = &mut self.input else {
            return true;
        };
        let mut b = [0u8; 64];
        loop {
            match input.try_read(&mut b) {
                Ok(0) => return false,
                Ok(n) => {
                    for &k in &b[..n] {
                        match k {
                            b'q' | b'Q' | 3 => return false,
                            b'c' => self.sort = Sort::Cpu,
                            b'm' => self.sort = Sort::Mem,
                            b'p' => self.sort = Sort::Pid,
                            b'+' => {
                                self.interval = (self.interval + Duration::from_millis(500))
                                    .min(Duration::from_secs(5))
                            }
                            b'-' => {
                                self.interval = self
                                    .interval
                                    .saturating_sub(Duration::from_millis(500))
                                    .max(Duration::from_millis(500))
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => return true, // nothing more for now
            }
        }
    }

    fn run(&mut self) {
        let _ = self
            .out
            .write(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b]0;htop\x07");
        if let Some(c) = &self.ctl {
            let _ = c.send(Notice::CatchInterrupt(true));
        }
        let mut next = Instant::now();
        loop {
            if !self.notices() || !self.keys() {
                break;
            }
            if Instant::now() >= next {
                self.draw();
                next = Instant::now() + self.interval;
            }
            let mut items = Vec::new();
            if let Some(i) = &self.input {
                items.push(wait_item(
                    i.handle(),
                    signals::READABLE | signals::PEER_CLOSED,
                ));
            }
            if let Some(c) = &self.ctl {
                items.push(wait_item(c, Control::SIGNALS));
            }
            let _ = wait_many(&mut items, Some(next));
            // A key redraws at once (sort changes show immediately).
            if items
                .first()
                .is_some_and(|i| i.observed & signals::READABLE != 0)
            {
                next = Instant::now();
            }
        }
        let _ = self.out.write(b"\x1b[0m\x1b[?25h\x1b[?1049l");
    }
}

fn main() -> i32 {
    let input = process::take_startup_handle(0).and_then(|h| Stream::new(h).ok());
    let Some(out) = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok()) else {
        return 2;
    };
    let ctl = Control::from_startup();
    let mut app = App {
        out,
        input,
        ctl,
        cols: 80,
        rows: 24,
        sort: Sort::Cpu,
        interval: Duration::from_millis(1500),
        last: None,
    };
    app.notices();
    app.run();
    0
}
