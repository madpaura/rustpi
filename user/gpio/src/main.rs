//! gpio: the Raspberry Pi's header pins from the shell (`vibe_rt::gpio`). Pins are BCM numbers
//! (2..=27); `gpio info` also shows where each is on the 40-pin header.
//!
//! ```text
//! gpio [info [PIN]]            every header pin (or one): mode, level, who has it
//! gpio get PIN [up|down|none]  its level (with a pull: as an input with that pull first)
//! gpio set PIN 0|1             drives it (it stays so after gpio exits)
//! gpio toggle PIN
//! gpio blink PIN [MS [COUNT]]  on and off every MS ms (500), COUNT times (until Ctrl-C)
//! gpio wait PIN EDGE [SECONDS] waits for one rising|falling|both edge (exit 1 at the timeout)
//! gpio watch PIN EDGE          prints every edge until Ctrl-C
//! gpio test [PIN]              checks the GPIO stack on a free pin (21, header pin 40), no wiring
//! ```
//!
//! Exit status: 0 done, 1 timed out or a test failed, 2 usage or the pin could not be had.

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::gpio::{self, Edges, Level, Pin, Pull};
use vibe_rt::process;
use vibe_rt::time::{Duration, Instant, sleep};

vibe_rt::entry!(main);

const USAGE: &str = "usage: gpio [info [PIN]] | get PIN [up|down|none] | set PIN 0|1 | toggle PIN
       | blink PIN [MS [COUNT]] | wait PIN rising|falling|both [SECONDS]
       | watch PIN rising|falling|both | test [PIN]
PIN is a BCM number, 2..27 (`gpio info` shows them on the header).\n";

/// Where BCM pin `n` is on the 40-pin header.
fn header(n: u32) -> u32 {
    const MAP: [(u32, u32); 28] = [
        (0, 27), (1, 28), (2, 3), (3, 5), (4, 7), (5, 29), (6, 31), (7, 26), (8, 24), (9, 21),
        (10, 19), (11, 23), (12, 32), (13, 33), (14, 8), (15, 10), (16, 36), (17, 11), (18, 12),
        (19, 35), (20, 38), (21, 40), (22, 15), (23, 16), (24, 18), (25, 22), (26, 37), (27, 13),
    ];
    MAP.iter().find(|(b, _)| *b == n).map_or(0, |(_, h)| *h)
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: alloc::vec::Vec<&str> = process::args().skip(1).collect();
    let r = match args.as_slice() {
        [] | ["info"] => info(&mut io, None),
        ["info", p] => pin_arg(p).map_or(Err(Usage), |n| info(&mut io, Some(n))),
        ["get", p, rest @ ..] => get(&mut io, p, rest),
        ["set", p, v] => set(&mut io, p, v),
        ["toggle", p] => toggle(&mut io, p),
        ["blink", p, rest @ ..] => blink(&mut io, p, rest),
        ["wait", p, e, rest @ ..] => wait(&mut io, p, e, rest),
        ["watch", p, e] => watch(&mut io, p, e),
        ["test", rest @ ..] => test(&mut io, rest),
        ["-h" | "--help" | "help"] => {
            let _ = io.out.write_str(USAGE);
            Ok(0)
        }
        _ => Err(Usage),
    };
    match r {
        Ok(s) => s,
        Err(Usage) => {
            let _ = io.err().write_str(USAGE);
            2
        }
    }
}

/// A usage error (the message is the usage text).
struct Usage;

fn pin_arg(s: &str) -> Option<u32> {
    s.parse().ok()
}

fn edges_arg(s: &str) -> Option<Edges> {
    match s {
        "rising" => Some(Edges::RISING),
        "falling" => Some(Edges::FALLING),
        "both" => Some(Edges::BOTH),
        _ => None,
    }
}

/// Opens pin `p`, or says why not (status 2).
fn open(io: &mut Io, p: &str) -> Result<Result<Pin, i32>, Usage> {
    let n = pin_arg(p).ok_or(Usage)?;
    Ok(Pin::open(n).map_err(|e| {
        let _ = writeln!(io.err(), "gpio: pin {n}: {}", gpio::error_text(e));
        2
    }))
}

/// Why edges cannot be watched (`UNSUPPORTED` here means the interrupt is not described, as on
/// QEMU's raspi3b).
fn edge_error(e: Error) -> &'static str {
    if e == Error::UNSUPPORTED { "edge detection is not available on this machine" } else { gpio::error_text(e) }
}

fn level_text(l: Level) -> &'static str {
    if l.is_high() { "1" } else { "0" }
}

fn info(io: &mut Io, one: Option<u32>) -> Result<i32, Usage> {
    if !gpio::available() {
        let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(Error::UNSUPPORTED));
        return Ok(2);
    }
    let _ = writeln!(io.out, "PIN  HEADER  MODE    LEVEL  STATE");
    let pins = match one {
        Some(n) => n..=n,
        None => gpio::FIRST..=gpio::LAST,
    };
    for n in pins {
        let Ok(i) = gpio::info(n) else {
            let _ = writeln!(io.err(), "gpio: pin {n}: {}", gpio::error_text(Error::INVALID));
            return Ok(2);
        };
        let state = if i.reserved {
            "system"
        } else if i.owned {
            "in use"
        } else {
            "free"
        };
        let hp = header(n);
        let _ = if hp > 0 {
            writeln!(io.out, "{n:3}  {hp:6}  {:6}  {:5}  {state}", i.function_name(), level_text(i.level))
        } else {
            writeln!(io.out, "{n:3}  {:>6}  {:6}  {:5}  {state}", "-", i.function_name(), level_text(i.level))
        };
    }
    Ok(0)
}

fn get(io: &mut Io, p: &str, rest: &[&str]) -> Result<i32, Usage> {
    let pull = match rest {
        [] => None,
        ["up"] => Some(Pull::Up),
        ["down"] => Some(Pull::Down),
        ["none"] => Some(Pull::None),
        _ => return Err(Usage),
    };
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    if let Some(pull) = pull {
        let _ = pin.set_input(pull);
        // The pull needs a moment to charge the pin.
        sleep(Duration::from_millis(1));
    }
    match pin.read() {
        Ok(l) => {
            let _ = writeln!(io.out, "{}", level_text(l));
            Ok(0)
        }
        Err(e) => {
            let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(e));
            Ok(2)
        }
    }
}

fn set(io: &mut Io, p: &str, v: &str) -> Result<i32, Usage> {
    let level = match v {
        "1" | "high" | "on" => Level::High,
        "0" | "low" | "off" => Level::Low,
        _ => return Err(Usage),
    };
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    Ok(match pin.set_output(level) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(e));
            2
        }
    })
}

fn toggle(io: &mut Io, p: &str) -> Result<i32, Usage> {
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    let r = pin.read().and_then(|l| pin.set_output(!l).map(|()| !l));
    Ok(match r {
        Ok(l) => {
            let _ = writeln!(io.out, "{}", level_text(l));
            0
        }
        Err(e) => {
            let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(e));
            2
        }
    })
}

fn blink(io: &mut Io, p: &str, rest: &[&str]) -> Result<i32, Usage> {
    let (ms, count) = match rest {
        [] => (500, None),
        [ms] => (ms.parse().map_err(|_| Usage)?, None),
        [ms, n] => (ms.parse().map_err(|_| Usage)?, Some(n.parse::<u32>().map_err(|_| Usage)?)),
        _ => return Err(Usage),
    };
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    if pin.set_output(Level::High).is_err() {
        return Ok(2);
    }
    let half = Duration::from_millis(ms.max(1));
    let mut done = 0u32;
    loop {
        sleep(half);
        let _ = pin.set_low();
        sleep(half);
        done += 1;
        if count.is_some_and(|c| done >= c) {
            return Ok(0);
        }
        let _ = pin.set_high();
    }
}

fn wait(io: &mut Io, p: &str, e: &str, rest: &[&str]) -> Result<i32, Usage> {
    let edges = edges_arg(e).ok_or(Usage)?;
    let deadline = match rest {
        [] => None,
        [s] => Some(Instant::after(Duration::from_secs(s.parse().map_err(|_| Usage)?))),
        _ => return Err(Usage),
    };
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    if let Err(e) = pin.watch(edges) {
        let _ = writeln!(io.err(), "gpio: edges: {}", edge_error(e));
        return Ok(2);
    }
    Ok(match pin.wait(deadline) {
        Ok(ev) => {
            let _ = writeln!(io.out, "{}", level_text(ev.level));
            0
        }
        Err(Error::TIMED_OUT) => 1,
        Err(e) => {
            let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(e));
            2
        }
    })
}

fn watch(io: &mut Io, p: &str, e: &str) -> Result<i32, Usage> {
    let edges = edges_arg(e).ok_or(Usage)?;
    let pin = match open(io, p)? {
        Ok(p) => p,
        Err(s) => return Ok(s),
    };
    if let Err(e) = pin.watch(edges) {
        let _ = writeln!(io.err(), "gpio: edges: {}", edge_error(e));
        return Ok(2);
    }
    let start = Instant::now();
    loop {
        match pin.wait(None) {
            Ok(ev) => {
                let at = ev.last.map_or(0, |t| t.as_nanos().saturating_sub(start.as_nanos()) / 1_000_000);
                let _ = writeln!(io.out, "{at} ms: {} ({} edge{})", level_text(ev.level), ev.count, if ev.count == 1 { "" } else { "s" });
                io.out.flush();
            }
            Err(e) => {
                let _ = writeln!(io.err(), "gpio: {}", gpio::error_text(e));
                return Ok(2);
            }
        }
    }
}

/// Checks the whole stack on one free pin, with nothing connected to it: the pulls pull it,
/// an output reads back what it drives, edges are counted and wake a waiter.
fn test(io: &mut Io, rest: &[&str]) -> Result<i32, Usage> {
    let n = match rest {
        [] => 21,
        [p] => pin_arg(p).ok_or(Usage)?,
        _ => return Err(Usage),
    };
    let pin = match Pin::open(n) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(io.err(), "gpio test: pin {n}: {}", gpio::error_text(e));
            return Ok(2);
        }
    };
    let mut failed = 0;
    let mut check = |io: &mut Io, what: &str, ok: bool| {
        let _ = writeln!(io.out, "{} {what}", if ok { "ok  " } else { "FAIL" });
        failed += !ok as u32;
    };
    let settle = || sleep(Duration::from_millis(2));
    let _ = pin.set_input(Pull::Up);
    settle();
    check(io, "input with pull-up reads 1", pin.read() == Ok(Level::High));
    let _ = pin.set_input(Pull::Down);
    settle();
    check(io, "input with pull-down reads 0", pin.read() == Ok(Level::Low));
    let _ = pin.set_output(Level::High);
    check(io, "output high reads 1", pin.read() == Ok(Level::High));
    let _ = pin.set_low();
    check(io, "output low reads 0", pin.read() == Ok(Level::Low));
    // Pin busy for a second opener.
    check(io, "a second open is refused (busy)", matches!(Pin::open(n), Err(Error::BUSY)));
    match pin.watch(Edges::BOTH) {
        Ok(()) => {
            for _ in 0..10 {
                let _ = pin.toggle();
                sleep(Duration::from_micros(200));
            }
            let ev = pin.events();
            check(io, "10 toggles are 10 edges", ev.map(|e| e.count) == Ok(10));
            // A waiter wakes for an edge made after it starts waiting (from this thread: the
            // edge is latched, so the wait returns at once).
            let _ = pin.toggle();
            let woke = pin.wait(Some(Instant::after(Duration::from_secs(1))));
            check(io, "an edge wakes a waiter", woke.map(|e| e.count) == Ok(1));
            check(io, "no edge: the wait times out", pin.wait(Some(Instant::after(Duration::from_millis(50)))) == Err(Error::TIMED_OUT));
            let _ = pin.watch(Edges::NONE);
        }
        Err(e) => {
            let _ = writeln!(io.out, "skip edges: {}", edge_error(e));
        }
    }
    let _ = pin.set_input(Pull::None);
    let _ = writeln!(io.out, "{}", if failed == 0 { "gpio test: passed" } else { "gpio test: FAILED" });
    Ok((failed > 0) as i32)
}
