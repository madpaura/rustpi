//! bench: how fast this machine is, measured from a user program — the numbers to compare
//! between builds, boards and changes.
//!
//! `bench [GROUP...] [--quick] [--dir DIR] [--size MIB] [--peer HOST:PORT]`, groups (default:
//! all but `gfx`):
//! * `cpu`    — one core on real work (SHA-256, deflate/inflate, sorting, f32 multiply-add),
//!   then SHA-256 on every core at once (scaling);
//! * `mem`    — copy, fill and read bandwidth, load latency at L1/L2/RAM working sets, copy
//!   bandwidth with every core busy;
//! * `sys`    — kernel paths: null system call, channel round trips (same and cross CPU), futex
//!   hand-off and yield switches, thread and process start;
//! * `disk`   — the filesystem under `--dir` (default `/data/tmp`): sequential write (synced)
//!   and read, random 4 KiB reads, small files created/deleted, sync latency; its files are
//!   removed afterwards (the kernel's block cache is 8 MiB per volume, so reads of the
//!   default 64 MiB file mostly reach the device);
//! * `net`    — the TCP stack over loopback (throughput, round trips, connections); with
//!   `--peer HOST:PORT` also download, upload and round trips to `cargo xtask bench-peer` on
//!   another machine (the real link: Ethernet, WiFi, QEMU's user network);
//! * `crypto` — what TLS and SSH spend their time on: AEADs on records/packets, X25519,
//!   Ed25519;
//! * `gfx`    — runs `/bin/simdbench` (graphics kernels, NEON vs scalar).
//!
//! `--quick` makes every measurement small (the test suite uses it: numbers are then only
//! indicative). `--size` sets the disk file, memory buffers and network transfers (MiB).
//! Output: one line per result, `GROUP NAME VALUE UNIT`, after a header naming the machine.
//! Ctrl-C stops between measurements (and removes the disk files).
//!
//! `--progress` prints for a program instead (the Benchmark app, whose `benchmark::proto`
//! reads it): one record per line, fields separated by tabs (never inside a field):
//! `H text` (the header), `P group=expected...` (the plan: each group and how many results
//! it should give), `G group` (a group starts), `R group name value unit` (a result),
//! `N group text` (a note), `F group ok|stopped` or `F group error text` (a group ended:
//! complete, cut short by Ctrl-C, or failed), and last
//! `D count seconds stopped|done`.

#![no_std]
#![no_main]

extern crate alloc;

mod cpu;
mod crypto;
mod disk;
mod mem;
mod net;
mod sysb;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_rt::cli::Io;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, process, sysinfo, thread};

vibe_rt::entry!(main);

const GROUPS: [&str; 7] = ["cpu", "mem", "sys", "disk", "net", "crypto", "gfx"];

const USAGE: &str = "usage: bench [cpu|mem|sys|disk|net|crypto|gfx ...] [--quick] [--dir DIR] \
                     [--size MIB] [--peer HOST:PORT]\n";

/// What to run and how big.
pub struct Opts {
    pub quick: bool,
    pub dir: String,
    /// Disk file, memory buffers and network transfers, in bytes.
    pub size: usize,
    pub peer: Option<String>,
    pub cpus: u32,
}

impl Opts {
    /// The time each rate measurement runs for at least.
    pub fn min_time(&self) -> Duration {
        Duration::from_millis(if self.quick { 30 } else { 400 })
    }
}

/// The output: aligned result lines (or `--progress` records); Ctrl-C noticed between them.
pub struct Report {
    io: Io,
    stopped: bool,
    /// `--progress`: tab-separated records for a program.
    machine: bool,
    pub count: u32,
}

/// A field of a `--progress` record: no tab or line break inside.
struct Field<'a>(&'a str);

impl core::fmt::Display for Field<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for c in self.0.chars() {
            f.write_char(if c == '\t' || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            })?;
        }
        Ok(())
    }
}

impl Report {
    /// One result.
    pub fn add(&mut self, group: &str, name: &str, value: f64, unit: &str) {
        if self.machine {
            let _ = writeln!(self.io.out, "R\t{group}\t{}\t{value}\t{unit}", Field(name));
        } else {
            let prec = if value >= 100.0 {
                0
            } else if value >= 10.0 {
                1
            } else {
                2
            };
            let _ = writeln!(
                self.io.out,
                "{group:<6} {name:<38} {value:>10.prec$} {unit}"
            );
        }
        self.io.out.flush();
        self.count += 1;
    }

    /// A line of context (what was measured, why one was skipped).
    pub fn note(&mut self, group: &str, text: &str) {
        if self.machine {
            let _ = writeln!(self.io.out, "N\t{group}\t{}", Field(text));
        } else {
            let _ = writeln!(self.io.out, "{group:<6} ({text})");
        }
        self.io.out.flush();
    }

    /// A program reading `--progress` learns which groups will run and their sizes.
    fn plan(&mut self, groups: &[(&str, u32)]) {
        if self.machine {
            let _ = write!(self.io.out, "P");
            for (g, n) in groups {
                let _ = write!(self.io.out, "\t{g}={n}");
            }
            let _ = writeln!(self.io.out);
            self.io.out.flush();
        }
    }

    fn begin(&mut self, group: &str) {
        if self.machine {
            let _ = writeln!(self.io.out, "G\t{group}");
            self.io.out.flush();
        }
    }

    fn end(&mut self, group: &str, res: &Result<(), String>) {
        let stopped = self.stop();
        match (self.machine, res) {
            (true, Ok(())) => {
                let how = if stopped { "stopped" } else { "ok" };
                let _ = writeln!(self.io.out, "F\t{group}\t{how}");
            }
            (true, Err(e)) => {
                let _ = writeln!(self.io.out, "F\t{group}\terror {}", Field(e));
            }
            (false, Ok(())) => {}
            (false, Err(e)) => {
                let _ = writeln!(self.io.err(), "bench: {group}: {e}");
            }
        }
        self.io.out.flush();
    }

    /// Ctrl-C since the last call (or earlier): stop measuring.
    pub fn stop(&mut self) -> bool {
        if !self.stopped && self.io.interrupted() {
            self.stopped = true;
        }
        self.stopped
    }

    pub fn out(&mut self) -> &mut vibe_rt::cli::Out {
        &mut self.io.out
    }
}

/// Runs `f` until at least `min` has passed; `f` returns the units it processed. Units per
/// second.
pub fn rate(min: Duration, mut f: impl FnMut() -> u64) -> f64 {
    let t = Instant::now();
    let mut units = 0u64;
    loop {
        units += f();
        let e = t.elapsed();
        if e >= min {
            return units as f64 / e.as_secs_f64().max(1e-9);
        }
    }
}

/// Runs `f(cpu)` on a thread pinned to each of the first `cpus` CPUs, all started together;
/// returns their results in CPU order.
pub fn on_each_cpu<F>(cpus: u32, f: F) -> Vec<f64>
where
    F: Fn(u32) -> f64 + Send + Sync + 'static,
{
    let f = Arc::new(f);
    let ready = Arc::new(AtomicU32::new(0));
    let mut threads = Vec::new();
    for c in 0..cpus {
        let (f, go) = (f.clone(), ready.clone());
        let t = thread::Builder::new().cpu(c).spawn(move || {
            let ready = go;
            ready.fetch_add(1, Ordering::AcqRel);
            while ready.load(Ordering::Acquire) < cpus {
                core::hint::spin_loop();
            }
            f(c)
        });
        if let Ok(t) = t {
            threads.push(t);
        } else {
            // Fewer threads than asked: release the others.
            ready.fetch_add(1, Ordering::AcqRel);
        }
    }
    threads.into_iter().filter_map(|t| t.join().ok()).collect()
}

/// A deterministic pseudo-random stream (xorshift64*), for data and access patterns.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let info = sysinfo::system().ok();
    let mut o = Opts {
        quick: false,
        dir: String::from("/data/tmp"),
        size: 0,
        peer: None,
        cpus: info.as_ref().map_or(1, |i| i.cpu_count.max(1)),
    };
    let mut size_mib = None;
    let mut machine = false;
    let mut groups: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    while let Some(a) = args.next() {
        match a {
            "--quick" => o.quick = true,
            "--progress" => machine = true,
            "--dir" | "--size" | "--peer" => {
                let Some(v) = args.next() else {
                    let _ = write!(io.err(), "bench: {a} needs a value\n{USAGE}");
                    return 2;
                };
                match a {
                    "--dir" => o.dir = String::from(v),
                    "--peer" => o.peer = Some(String::from(v)),
                    _ => match v.parse::<usize>() {
                        Ok(n) if (1..=4096).contains(&n) => size_mib = Some(n),
                        _ => {
                            let _ = writeln!(io.err(), "bench: --size: 1..4096 MiB");
                            return 2;
                        }
                    },
                }
            }
            "-h" | "--help" => {
                let _ = write!(io.out, "{USAGE}");
                return 0;
            }
            "all" => groups.extend(GROUPS.iter().filter(|g| **g != "gfx")),
            g if GROUPS.contains(&g) => groups.push(g),
            other => {
                let _ = write!(io.err(), "bench: unknown argument {other}\n{USAGE}");
                return 2;
            }
        }
    }
    if groups.is_empty() {
        groups.extend(GROUPS.iter().filter(|g| **g != "gfx"));
    }
    o.size = size_mib.unwrap_or(if o.quick { 4 } else { 64 }) << 20;
    io.catch_interrupts();
    header(&mut io, &o, info.as_ref(), machine);
    let mut r = Report {
        io,
        stopped: false,
        machine,
        count: 0,
    };
    let plan: Vec<(&str, u32)> = groups.iter().map(|g| (*g, expected(g, &o))).collect();
    r.plan(&plan);
    let start = Instant::now();
    let mut failed = false;
    for g in groups {
        if r.stop() {
            break;
        }
        r.begin(g);
        let res = match g {
            "cpu" => cpu::run(&mut r, &o),
            "mem" => mem::run(&mut r, &o),
            "sys" => sysb::run(&mut r, &o),
            "disk" => disk::run(&mut r, &o),
            "net" => net::run(&mut r, &o),
            "crypto" => crypto::run(&mut r, &o),
            _ => gfx(&mut r, &o),
        };
        failed |= res.is_err();
        r.end(g, &res);
    }
    let stopped = r.stop();
    let secs = start.elapsed().as_secs_f64();
    if machine {
        let _ = writeln!(
            r.io.out,
            "D\t{}\t{secs:.1}\t{}",
            r.count,
            if stopped { "stopped" } else { "done" }
        );
    } else {
        let _ = writeln!(
            r.io.out,
            "bench: {} results in {secs:.1} s{}",
            r.count,
            if stopped { " (stopped by Ctrl-C)" } else { "" }
        );
    }
    r.io.out.flush();
    if stopped {
        130
    } else if failed {
        1
    } else {
        0
    }
}

/// What the numbers belong to: version, board, CPUs, memory, build.
fn header(io: &mut Io, o: &Opts, info: Option<&vibe_rt::abi::SysInfo>, machine: bool) {
    let board = sysinfo::hardware()
        .ok()
        .and_then(|h| h.into_iter().find(|(k, _)| k == "board.model"))
        .map(|(_, v)| v)
        .unwrap_or_else(|| String::from("unknown board"));
    let _ = writeln!(
        io.out,
        "{}RustPi {}, {}, {} CPU{}, {} MiB RAM ({} MiB free){}{}",
        if machine { "H\t" } else { "bench: " },
        vibe_rt::version!(),
        board,
        o.cpus,
        if o.cpus == 1 { "" } else { "s" },
        info.map_or(0, |i| i.total_ram >> 20),
        info.map_or(0, |i| i.free_ram >> 20),
        if cfg!(debug_assertions) {
            ", debug assertions on"
        } else {
            ""
        },
        if o.quick {
            ", --quick (indicative only)"
        } else {
            ""
        }
    );
    io.out.flush();
}

/// How many results `group` gives with these options (the `--progress` plan; the Benchmark
/// app's progress bars). `bench::tool` checks these against the results printed.
fn expected(group: &str, o: &Opts) -> u32 {
    let multi = u32::from(o.cpus > 1);
    match group {
        "cpu" => 5 + 2 * multi,
        "mem" => 6 + multi,
        "sys" => 7 + multi,
        "disk" => 8,
        "net" => 3 + if o.peer.is_some() { 3 } else { 0 },
        "crypto" => 6,
        _ => 24,
    }
}

/// The graphics kernels: `/bin/simdbench`'s measurements, as results, each as soon as it
/// prints it; Ctrl-C ends it.
fn gfx(r: &mut Report, o: &Opts) -> Result<(), String> {
    use vibe_rt::abi::signals;
    use vibe_rt::process::Command;
    use vibe_rt::session::Session;

    let frames = if o.quick { "1" } else { "10" };
    let mut s = Session::spawn(Command::new("/bin/simdbench").arg(frames), None)
        .map_err(|e| alloc::format!("/bin/simdbench: {e:?}"))?;
    let mut pending: Vec<u8> = Vec::new();
    let mut parser = SimdLines::default();
    let mut last = String::new();
    while !s.output_closed() {
        // Short waits: Ctrl-C is looked at between them.
        let _ = s.output().as_handle().wait(
            signals::READABLE | signals::PEER_CLOSED,
            Some(Instant::after(Duration::from_millis(200))),
        );
        if r.stop() {
            s.kill();
            return Ok(());
        }
        s.read_output(64 << 10, |b| pending.extend_from_slice(b));
        while let Some(n) = pending.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&pending[..n]).into_owned();
            pending.drain(..=n);
            for (name, value, unit) in parser.parse(&line) {
                r.add("gfx", &name, value, &unit);
            }
            last = line;
        }
    }
    match s.wait() {
        Ok(0) => Ok(()),
        Ok(c) => Err(alloc::format!("/bin/simdbench ended with {c}: {last}")),
        Err(e) => Err(alloc::format!("/bin/simdbench: {e:?}")),
    }
}

/// Reads simdbench's lines: `NAME(26 columns) LABEL VALUE UNIT LABEL VALUE UNIT RATIOx`
/// under `--- SECTION (...) ---` headings; each measurement becomes a `NAME, SECTION, LABEL`
/// result (two per line).
#[derive(Default)]
struct SimdLines {
    section: String,
}

impl SimdLines {
    fn parse(&mut self, l: &str) -> Vec<(String, f64, String)> {
        let mut out = Vec::new();
        let Some(l) = l.strip_prefix("simdbench ") else {
            return out;
        };
        if let Some(h) = l.strip_prefix("--- ") {
            let h = h.split(" (").next().unwrap_or(h).trim_end_matches(" ---");
            self.section = String::from(h);
            return out;
        }
        if l.len() <= 26 || !l.is_char_boundary(26) {
            return out;
        }
        let (name, rest) = l.split_at(26);
        let name = name.trim();
        let mut label = String::new();
        let mut toks = rest.split_whitespace().peekable();
        while let Some(t) = toks.next() {
            match (t.parse::<f64>(), toks.peek()) {
                (Ok(v), Some(unit)) if unit.ends_with("/s") => {
                    out.push((
                        alloc::format!("{name}, {}, {label}", self.section),
                        v,
                        String::from(*unit),
                    ));
                    toks.next();
                    label.clear();
                }
                _ => {
                    if !label.is_empty() {
                        label.push(' ');
                    }
                    label.push_str(t);
                }
            }
        }
        out
    }
}
