//! spi: the Raspberry Pi header's SPI0 from the shell (`vibe_rt::spi`; SCLK GPIO 11 = header
//! pin 23, MOSI 10 = 19, MISO 9 = 21, CE0 8 = 24, CE1 7 = 26).
//!
//! ```text
//! spi [-s HZ] [-m 0..3] [-c 0|1] xfer BYTE...   sends the bytes, prints what came back
//! spi test                                     a transfer's timing, and with a wire from
//!                                              MOSI (pin 19) to MISO (pin 21): the data
//! ```
//!
//! `-b N` picks bus N: 0 (default); on a Pi 4 also 3..6 (MISO/MOSI/SCLK on GPIO 1-3, 5-7, 13-15,
//! 19-21; CE0/CE1 on 0/24, 4/25, 12/26, 18/27). Defaults: 1 MHz, mode 0, CE0. Exit status: 0 done, 1 a test failed, 2 usage or the bus
//! could not be had.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::process;
use vibe_rt::spi::{Mode, Spi};
use vibe_rt::time::Instant;

vibe_rt::entry!(main);

const USAGE: &str = "usage: spi [-b BUS] [-s HZ] [-m 0..3] [-c 0|1] xfer BYTE... | test
  bus 0: SCLK GPIO 11, MOSI 10, MISO 9, CE0 8, CE1 7 (default); Pi 4 also 3..6:
  MISO/MOSI/SCLK 1-3, 5-7, 13-15, 19-21, CE0/CE1 0/24, 4/25, 12/26, 18/27 (numbers: 0x.. or decimal)\n";

fn num(s: &str) -> Option<u32> {
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u32::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

fn why(e: Error) -> &'static str {
    match e {
        Error::UNSUPPORTED => "no SPI here (not a Raspberry Pi)",
        Error::BUSY => "the bus is in use (another program, or one of GPIO 7..11 opened as GPIO)",
        Error::INVALID => "invalid argument (or no such bus on this board)",
        Error::TIMED_OUT => "the transfer did not finish",
        _ => "error",
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let all: Vec<&str> = process::args().skip(1).collect();
    let (mut hz, mut mode, mut cs, mut bus_no) = (1_000_000u32, Mode::Mode0, 0u8, 0u32);
    let mut args = all.as_slice();
    loop {
        match args {
            ["-b", v, rest @ ..] => {
                let Some(v) = num(v) else { return usage(&mut io) };
                bus_no = v;
                args = rest;
            }
            ["-s", v, rest @ ..] => {
                let Some(v) = num(v) else { return usage(&mut io) };
                hz = v;
                args = rest;
            }
            ["-m", v, rest @ ..] => {
                mode = match *v {
                    "0" => Mode::Mode0,
                    "1" => Mode::Mode1,
                    "2" => Mode::Mode2,
                    "3" => Mode::Mode3,
                    _ => return usage(&mut io),
                };
                args = rest;
            }
            ["-c", v, rest @ ..] => {
                cs = match *v {
                    "0" => 0,
                    "1" => 1,
                    _ => return usage(&mut io),
                };
                args = rest;
            }
            _ => break,
        }
    }
    if matches!(args, [] | ["-h" | "--help" | "help"]) {
        let _ = io.out.write_str(USAGE);
        return if args.is_empty() { 2 } else { 0 };
    }
    let spi = match Spi::open_bus(bus_no) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io.err(), "spi: {}", why(e));
            return 2;
        }
    };
    let actual = match spi.configure(hz, mode) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(io.err(), "spi: {}", why(e));
            return 2;
        }
    };
    match args {
        ["xfer", bytes @ ..] if !bytes.is_empty() => {
            let tx: Option<Vec<u8>> = bytes.iter().map(|b| num(b).and_then(|v| u8::try_from(v).ok())).collect();
            let Some(tx) = tx else { return usage(&mut io) };
            let mut rx = alloc::vec![0u8; tx.len()];
            match spi.transfer(cs, &tx, &mut rx) {
                Ok(()) => {
                    for (k, v) in rx.iter().enumerate() {
                        let _ = write!(io.out, "0x{v:02x}{}", if k + 1 == rx.len() { "\n" } else { " " });
                    }
                    0
                }
                Err(e) => {
                    let _ = writeln!(io.err(), "spi: {}", why(e));
                    2
                }
            }
        }
        ["test"] => test(&mut io, &spi, actual, cs),
        _ => usage(&mut io),
    }
}

fn usage(io: &mut Io) -> i32 {
    let _ = io.err().write_str(USAGE);
    2
}

/// 4 KiB out and in: the time it takes against the clock, and whether MISO saw MOSI.
fn test(io: &mut Io, spi: &Spi, hz: u32, cs: u8) -> i32 {
    let tx: Vec<u8> = (0..4096u32).map(|i| (i * 37 + 11) as u8).collect();
    let mut rx = alloc::vec![0u8; tx.len()];
    let t = Instant::now();
    if let Err(e) = spi.transfer(cs, &tx, &mut rx) {
        let _ = writeln!(io.out, "FAIL a 4 KiB transfer: {}", why(e));
        return 1;
    }
    let us = t.elapsed().as_micros() as u64;
    let wire_us = tx.len() as u64 * 8 * 1_000_000 / hz.max(1) as u64;
    let _ = writeln!(io.out, "ok   4096 bytes at {} kHz in {} us (the wire alone: {} us)", hz / 1000, us, wire_us);
    let timing_ok = us >= wire_us && us < wire_us * 3 + 20_000;
    let _ = writeln!(io.out, "{} the time matches the clock", if timing_ok { "ok  " } else { "FAIL" });
    let mut failed = !timing_ok;
    if rx == tx {
        let _ = writeln!(io.out, "ok   loopback: MISO read back every byte MOSI sent");
    } else if rx.iter().all(|&b| b == rx[0]) {
        let _ = writeln!(io.out, "skip loopback: MISO reads 0x{:02x} all along (connect MOSI, pin 19, to MISO, pin 21, to test the data)", rx[0]);
    } else {
        let bad = rx.iter().zip(&tx).filter(|(a, b)| a != b).count();
        let _ = writeln!(io.out, "FAIL loopback: {bad} of 4096 bytes differ");
        failed = true;
    }
    let _ = writeln!(io.out, "{}", if failed { "spi test: FAILED" } else { "spi test: passed" });
    failed as i32
}
