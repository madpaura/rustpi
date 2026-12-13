//! i2c: the Raspberry Pi header's I2C bus from the shell (`vibe_rt::i2c`; SDA GPIO 2 = header
//! pin 3, SCL GPIO 3 = pin 5). Numbers are hex with `0x` or decimal.
//!
//! ```text
//! i2c scan                       the addresses that answer, as a map (like i2cdetect)
//! i2c get ADDR REG [COUNT]       registers of a device (8-bit register addresses)
//! i2c set ADDR REG VALUE...      writes registers from REG on
//! i2c read ADDR COUNT            raw bytes
//! i2c write ADDR BYTE...         raw bytes
//! -s HZ (first)                  the bus clock (100000; 400000 fast mode)
//! -b N (first)                   bus N: 1 (default); on a Pi 4 also 3..6, SDA/SCL on GPIO 4/5,
//!                                8/9, 12/13, 22/23
//! ```
//!
//! Exit status: 0 done, 1 no device answered, 2 usage or the bus could not be had.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::i2c::I2c;
use vibe_rt::process;

vibe_rt::entry!(main);

const USAGE: &str = "usage: i2c [-b BUS] [-s HZ] scan | get ADDR REG [COUNT] | set ADDR REG VALUE...
       | read ADDR COUNT | write ADDR BYTE...   (numbers: 0x.. hex or decimal)
  bus 1: SDA GPIO 2, SCL GPIO 3 (default); Pi 4 also 3: 4/5, 4: 8/9, 5: 12/13, 6: 22/23\n";

fn num(s: &str) -> Option<u32> {
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u32::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

fn byte(s: &str) -> Option<u8> {
    num(s).and_then(|v| u8::try_from(v).ok())
}

fn addr(s: &str) -> Option<u8> {
    byte(s).filter(|&a| a <= 0x7f)
}

fn why(e: Error) -> &'static str {
    match e {
        Error::UNSUPPORTED => "no I2C here (not a Raspberry Pi)",
        Error::BUSY => "the bus is in use (another program, or GPIO 2/3 opened as GPIO)",
        Error::NOT_FOUND => "no answer (nothing at that address, or it refused a byte)",
        Error::TIMED_OUT => "timed out (a device held the clock low)",
        Error::INVALID => "invalid argument (or no such bus on this board)",
        _ => "error",
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let all: Vec<&str> = process::args().skip(1).collect();
    let (mut hz, mut bus_no, mut args) = (None, 1u32, all.as_slice());
    loop {
        match args {
            ["-s", v, rest @ ..] => match num(v) {
                Some(h) => (hz, args) = (Some(h), rest),
                None => return usage(&mut io),
            },
            ["-b", v, rest @ ..] => match num(v) {
                Some(b) => (bus_no, args) = (b, rest),
                None => return usage(&mut io),
            },
            _ => break,
        }
    }
    if matches!(args, [] | ["-h" | "--help" | "help"]) {
        let _ = io.out.write_str(USAGE);
        return if args.is_empty() { 2 } else { 0 };
    }
    let bus = match I2c::open_bus(bus_no) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(io.err(), "i2c: {}", why(e));
            return 2;
        }
    };
    if let Some(hz) = hz
        && let Err(e) = bus.set_speed(hz)
    {
        let _ = writeln!(io.err(), "i2c: speed {hz}: {}", why(e));
        return 2;
    }
    let r = match args {
        ["scan"] => scan(&mut io, &bus),
        ["get", a, r, rest @ ..] => match (addr(a), byte(r), rest) {
            (Some(a), Some(r), []) => get(&mut io, &bus, a, r, 1),
            (Some(a), Some(r), [n]) => match num(n).filter(|&n| (1..=256).contains(&n)) {
                Some(n) => get(&mut io, &bus, a, r, n as usize),
                None => return usage(&mut io),
            },
            _ => return usage(&mut io),
        },
        ["set", a, r, vals @ ..] if !vals.is_empty() => {
            let v: Option<Vec<u8>> = core::iter::once(*r).chain(vals.iter().copied()).map(byte).collect();
            match (addr(a), v) {
                (Some(a), Some(v)) => bus.write(a, &v).map(|()| 0),
                _ => return usage(&mut io),
            }
        }
        ["read", a, n] => match (addr(a), num(n).filter(|&n| (1..=4096).contains(&n))) {
            (Some(a), Some(n)) => {
                let mut buf = alloc::vec![0u8; n as usize];
                bus.read(a, &mut buf).map(|()| {
                    hex(&mut io, &buf);
                    0
                })
            }
            _ => return usage(&mut io),
        },
        ["write", a, vals @ ..] if !vals.is_empty() => {
            let v: Option<Vec<u8>> = vals.iter().copied().map(byte).collect();
            match (addr(a), v) {
                (Some(a), Some(v)) => bus.write(a, &v).map(|()| 0),
                _ => return usage(&mut io),
            }
        }
        _ => return usage(&mut io),
    };
    match r {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io.err(), "i2c: {}", why(e));
            if e == Error::NOT_FOUND { 1 } else { 2 }
        }
    }
}

fn usage(io: &mut Io) -> i32 {
    let _ = io.err().write_str(USAGE);
    2
}

fn hex(io: &mut Io, b: &[u8]) {
    for (k, v) in b.iter().enumerate() {
        let sep = if k + 1 == b.len() || k % 16 == 15 { "\n" } else { " " };
        let _ = write!(io.out, "0x{v:02x}{sep}");
    }
}

fn get(io: &mut Io, bus: &I2c, a: u8, reg: u8, n: usize) -> vibe_rt::Result<i32> {
    let mut buf = alloc::vec![0u8; n];
    bus.read_regs(a, reg, &mut buf)?;
    hex(io, &buf);
    Ok(0)
}

/// A map of the addresses 0x08..=0x77, `--` where nothing answers.
fn scan(io: &mut Io, bus: &I2c) -> vibe_rt::Result<i32> {
    let _ = writeln!(io.out, "     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f");
    let mut found = 0;
    for row in 0..8u8 {
        let _ = write!(io.out, "{:02x}:", row * 16);
        for col in 0..16u8 {
            let a = row * 16 + col;
            if !(0x08..=0x77).contains(&a) {
                let _ = io.out.write_str("   ");
                continue;
            }
            if bus.probe(a)? {
                found += 1;
                let _ = write!(io.out, " {a:02x}");
            } else {
                let _ = io.out.write_str(" --");
            }
        }
        let _ = io.out.write_str("\n");
    }
    let _ = writeln!(io.out, "{found} device{}", if found == 1 { "" } else { "s" });
    Ok(if found > 0 { 0 } else { 1 })
}
