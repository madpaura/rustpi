//! pwm: the Raspberry Pi's hardware PWM from the shell (`vibe_rt::pwm`; channel 0 on GPIO 18 =
//! header pin 12, channel 1 on GPIO 19 = pin 35). A channel runs while `pwm` runs (closing it
//! stops it): Ctrl-C ends it, or `-t SECONDS`.
//!
//! ```text
//! pwm set CH HZ DUTY% [-t SECONDS]   a square wave (an LED's brightness, a fan's speed)
//! pwm servo CH MICROSECONDS [-t S]   a servo's 50 Hz pulse (about 1000..2000 us)
//! pwm test [CH]                      checks the duty cycle by sampling the pin, no wiring
//! ```

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::process;
use vibe_rt::pwm::Pwm;
use vibe_rt::time::{Duration, Instant, sleep};

vibe_rt::entry!(main);

const USAGE: &str = "usage: pwm set CH HZ DUTY% [-t SECONDS] | servo CH MICROSECONDS [-t SECONDS] | test [CH]
  (channel 0: GPIO 18, header pin 12; channel 1: GPIO 19, pin 35; runs until Ctrl-C)\n";

fn why(e: Error) -> &'static str {
    match e {
        Error::UNSUPPORTED => "no PWM here (not a Raspberry Pi)",
        Error::BUSY => "in use (another program, sound playing on the Pi, or the pin opened as GPIO)",
        Error::INVALID => "invalid argument (channel 0 or 1; duty 0..100; HZ from 1 to 4.8 MHz)",
        _ => "error",
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let (args, secs) = match args.as_slice() {
        [rest @ .., "-t", s] => match s.parse::<u64>() {
            Ok(s) => (rest, Some(s)),
            Err(_) => return usage(&mut io),
        },
        rest => (rest, None),
    };
    let r = match args {
        ["set", ch, hz, duty] => match (ch.parse(), hz.parse::<u32>(), duty.trim_end_matches('%').parse::<u32>()) {
            (Ok(ch), Ok(hz), Ok(d)) => run(&mut io, ch, secs, |p| p.set_frequency(hz, d)),
            _ => return usage(&mut io),
        },
        ["servo", ch, us] => match (ch.parse(), us.parse::<u32>()) {
            (Ok(ch), Ok(us)) => run(&mut io, ch, secs, |p| p.set_servo_us(us)),
            _ => return usage(&mut io),
        },
        ["test"] => test(&mut io, 0),
        ["test", ch] => match ch.parse() {
            Ok(ch) => test(&mut io, ch),
            Err(_) => return usage(&mut io),
        },
        ["-h" | "--help" | "help"] => {
            let _ = io.out.write_str(USAGE);
            return 0;
        }
        _ => return usage(&mut io),
    };
    match r {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io.err(), "pwm: {}", why(e));
            2
        }
    }
}

fn usage(io: &mut Io) -> i32 {
    let _ = io.err().write_str(USAGE);
    2
}

/// Opens `ch`, applies `f`, and keeps it running (`secs`, else until Ctrl-C).
fn run(io: &mut Io, ch: u32, secs: Option<u64>, f: impl Fn(&Pwm) -> vibe_rt::Result<()>) -> vibe_rt::Result<i32> {
    let p = Pwm::open(ch)?;
    f(&p)?;
    let _ = writeln!(io.out, "pwm: channel {ch} on GPIO {} running{}", p.pin(), if secs.is_some() { "" } else { " (Ctrl-C stops it)" });
    io.out.flush();
    match secs {
        Some(s) => sleep(Duration::from_secs(s)),
        None => loop {
            sleep(Duration::from_secs(3600));
        },
    }
    Ok(0)
}

/// The fraction of `n` samples of the pin's level that read high.
fn duty_seen(pin: u32, n: u32) -> u32 {
    let mut high = 0;
    for k in 0..n {
        if vibe_rt::gpio::info(pin).is_ok_and(|i| i.level.is_high()) {
            high += 1;
        }
        // Spread the samples over the waveform's phases.
        if k % 64 == 63 {
            sleep(Duration::from_micros(137));
        }
    }
    high * 100 / n.max(1)
}

/// Sets 25, 50 and 75 % at 997 Hz and checks the pin is high about that share of the time.
fn test(io: &mut Io, ch: u32) -> vibe_rt::Result<i32> {
    let p = Pwm::open(ch)?;
    let mut failed = false;
    for duty in [25u32, 50, 75, 0, 100] {
        p.set_frequency(997, duty)?;
        sleep(Duration::from_millis(20));
        let t = Instant::now();
        let seen = duty_seen(p.pin(), 6000);
        let ok = seen.abs_diff(duty) <= 8;
        failed |= !ok;
        let _ = writeln!(io.out, "{} {duty:3} % set, the pin high {seen:3} % of {} samples ({} ms)", if ok { "ok  " } else { "FAIL" }, 6000, t.elapsed().as_millis());
    }
    p.stop()?;
    let _ = writeln!(io.out, "{}", if failed { "pwm test: FAILED" } else { "pwm test: passed" });
    Ok(failed as i32)
}
