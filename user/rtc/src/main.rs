//! rtc: a DS3231 / DS1307 real-time clock on the header's I2C bus (address 0x68), which keeps
//! the time without power or network (the Pi has no clock of its own).
//!
//! ```text
//! rtc            the chip's time (UTC) and the system's
//! rtc set        writes the system's time (UTC) into the chip
//! rtc --boot     init, at boot: sets the system clock from the chip if it is not set yet
//!                (needs the resource init gives it), then lets the bus go
//! ```
//!
//! Exit status: 0 done, 1 no chip or no valid time on it, 2 usage or the bus could not be had.

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write;

use rtc::{ADDR, DS3231_OSF, DS3231_STATUS, decode, encode};
use vibe_rt::abi::obj;
use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::i2c::I2c;
use vibe_rt::time::{self, DateTime};
use vibe_rt::{process, start};

vibe_rt::entry!(main);

fn show(io: &mut Io, what: &str, unix: u64) {
    let d = DateTime::from_unix_ns(unix * 1_000_000_000);
    let _ = writeln!(io.out, "{what:7} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC", d.year, d.month, d.day, d.hour, d.minute, d.second);
}

/// The chip's time, `Ok(None)` if it answers but holds no valid time (never set, battery
/// flat: a DS3231 also flags a stopped oscillator).
fn read(bus: &I2c) -> vibe_rt::Result<Option<u64>> {
    let mut r = [0u8; 7];
    bus.read_regs(ADDR, 0x00, &mut r)?;
    let stopped = bus.read_reg(ADDR, DS3231_STATUS).is_ok_and(|s| s & DS3231_OSF != 0);
    Ok(if stopped { None } else { decode(&r) })
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: alloc::vec::Vec<&str> = process::args().skip(1).collect();
    let bus = match I2c::open() {
        Ok(b) => b,
        Err(e) => {
            if args.first() != Some(&"--boot") || e != Error::UNSUPPORTED {
                let _ = writeln!(io.err(), "rtc: I2C: {}", vibe_rt::gpio::error_text(e));
            }
            return 2;
        }
    };
    match args.as_slice() {
        [] => match read(&bus) {
            Ok(Some(t)) => {
                show(&mut io, "chip", t);
                if let Ok(ns) = time::wall_clock_ns() {
                    show(&mut io, "system", ns / 1_000_000_000);
                }
                0
            }
            Ok(None) => {
                let _ = writeln!(io.out, "rtc: the chip holds no valid time (set it with `rtc set`)");
                1
            }
            Err(e) => no_chip(&mut io, e),
        },
        ["set"] => {
            let Ok(ns) = time::wall_clock_ns() else {
                let _ = writeln!(io.err(), "rtc: the system clock is not set");
                return 1;
            };
            let Some(regs) = encode(ns / 1_000_000_000) else { return 1 };
            let mut msg = [0u8; 8];
            msg[1..].copy_from_slice(&regs);
            match bus.write(ADDR, &msg) {
                Ok(()) => {
                    // A DS3231: clear "oscillator stopped" now that the time is good.
                    if let Ok(s) = bus.read_reg(ADDR, DS3231_STATUS) {
                        let _ = bus.write_reg(ADDR, DS3231_STATUS, s & !DS3231_OSF);
                    }
                    show(&mut io, "chip", ns / 1_000_000_000);
                    0
                }
                Err(e) => no_chip(&mut io, e),
            }
        }
        ["--boot"] => boot(&mut io, &bus),
        _ => {
            let _ = io.err().write_str("usage: rtc [set | --boot]\n");
            2
        }
    }
}

fn no_chip(io: &mut Io, e: Error) -> i32 {
    let why = match e {
        Error::NOT_FOUND => "nothing answers",
        Error::TIMED_OUT => "the bus timed out",
        _ => "I2C error",
    };
    let _ = writeln!(io.err(), "rtc: no clock chip at 0x68 ({why})");
    1
}

/// Boot: the chip's time becomes the system's if the system has none (exit 0 when set).
fn boot(io: &mut Io, bus: &I2c) -> i32 {
    if time::wall_clock_ns().is_ok() {
        return 1;
    }
    let Ok(Some(t)) = read(bus) else { return 1 };
    let Some(resource) = start::take_startup_handle_of_type(obj::RESOURCE) else { return 2 };
    match time::set_wall_clock(&resource, t * 1_000_000_000) {
        Ok(_) => {
            show(io, "rtc:", t);
            0
        }
        Err(_) => 2,
    }
}
