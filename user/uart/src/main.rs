//! uart: a serial port from the shell (`vibe_rt::uart`): the header's (TXD GPIO 14 = header pin
//! 8, RXD GPIO 15 = pin 10, 8N1, 3.3 V), with `-u N` the SoC's UART N on its header pins (on a
//! Pi 4, 2..5: TXD/RXD on GPIO 0/1, 4/5, 8/9, 12/13), or with `-p N` USB serial adapter N (an
//! FTDI, CP210x or CH340 cable, an Arduino, a Pico...).
//!
//! ```text
//! uart [-p N] [-b BAUD] send TEXT...   sends the text and a newline (115200 by default)
//! uart [-p N] [-b BAUD] listen         prints what arrives until Ctrl-C
//! uart [-p N] [-b BAUD] test           the baud rate from the time bytes take to leave, and with
//!                                      TXD wired to RXD: the data
//! ```

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::process;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::uart::Uart;

vibe_rt::entry!(main);

const USAGE: &str = "usage: uart [-p PORT | -u UART] [-b BAUD] send TEXT... | listen | test
  port 0: TXD GPIO 14, RXD GPIO 15 (default); 1, 2...: USB serial adapters (hwinfo lists them)
  -u 2..5 (Pi 4): UART2..5, TXD/RXD on GPIO 0/1, 4/5, 8/9, 12/13\n";

fn why(e: Error) -> &'static str {
    match e {
        Error::UNSUPPORTED => "no serial port here (not a Raspberry Pi)",
        Error::BUSY => "in use (another program, or GPIO 14/15 opened as GPIO)",
        Error::ACCESS => "GPIO 14/15 are the serial console (Bluetooth is off)",
        Error::INVALID => "invalid baud rate (300 to 1000000), or no such UART on this board",
        Error::NOT_FOUND => "no USB serial adapter with that number",
        Error::PEER_CLOSED => "the adapter was unplugged",
        _ => "error",
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let all: Vec<&str> = process::args().skip(1).collect();
    let (mut baud, mut port_no, mut args) = (115_200u32, 0u32, all.as_slice());
    let mut header: Option<u32> = None;
    loop {
        match args {
            ["-b", b, rest @ ..] => match b.parse() {
                Ok(b) => (baud, args) = (b, rest),
                Err(_) => return usage(&mut io),
            },
            ["-p" | "--port", p, rest @ ..] => match p.parse() {
                Ok(p) => (port_no, args) = (p, rest),
                Err(_) => return usage(&mut io),
            },
            ["-u" | "--uart", u, rest @ ..] => match u.parse() {
                Ok(u) => (header, args) = (Some(u), rest),
                Err(_) => return usage(&mut io),
            },
            _ => break,
        }
    }
    if matches!(args, [] | ["-h" | "--help" | "help"]) {
        let _ = io.out.write_str(USAGE);
        return if args.is_empty() { 2 } else { 0 };
    }
    let opened = match header {
        Some(n) => Uart::open_header(n, baud),
        None => Uart::open_port(port_no, baud),
    };
    let port = match opened {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(io.err(), "uart: {}", why(e));
            return 2;
        }
    };
    match args {
        ["send", text @ ..] if !text.is_empty() => {
            let mut s = text.join(" ");
            s.push('\n');
            match port.write_all(s.as_bytes()).and_then(|()| port.flush()) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "uart: {}", why(e));
                    2
                }
            }
        }
        ["listen"] => {
            let mut buf = [0u8; 512];
            loop {
                match port.read(&mut buf, None) {
                    Ok(n) => {
                        let _ = io.out.write_str(&alloc::string::String::from_utf8_lossy(&buf[..n]));
                        io.out.flush();
                    }
                    Err(e) => {
                        let _ = writeln!(io.err(), "uart: {}", why(e));
                        return 2;
                    }
                }
            }
        }
        ["test"] => test(&mut io, &port),
        _ => usage(&mut io),
    }
}

fn usage(io: &mut Io) -> i32 {
    let _ = io.err().write_str(USAGE);
    2
}

/// 1000 bytes: the time they take to leave against the baud rate (10 bits a byte), and with
/// TXD wired to RXD whether they came back.
fn test(io: &mut Io, port: &Uart) -> i32 {
    let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 + 7) as u8).collect();
    let mut back = Vec::new();
    let t = Instant::now();
    if let Err(e) = port.write_all(&data).and_then(|()| port.flush()) {
        let _ = writeln!(io.out, "FAIL sending: {}", why(e));
        return 1;
    }
    let us = t.elapsed().as_micros() as u64;
    let wire = data.len() as u64 * 10 * 1_000_000 / port.baud() as u64;
    let ok = us >= wire * 9 / 10 && us <= wire * 13 / 10 + 5_000;
    let _ = writeln!(io.out, "{} 1000 bytes at {} baud left in {} ms (the wire: {} ms)", if ok { "ok  " } else { "FAIL" }, port.baud(), us / 1000, wire / 1000);
    let mut buf = [0u8; 1024];
    let until = Instant::now() + Duration::from_millis(200);
    while Instant::now() < until && back.len() < data.len() {
        if let Ok(n) = port.read(&mut buf, Some(until)) {
            back.extend_from_slice(&buf[..n]);
        }
    }
    let mut failed = !ok;
    if back == data {
        let _ = writeln!(io.out, "ok   loopback: RXD read back every byte TXD sent");
    } else if back.is_empty() {
        let _ = writeln!(io.out, "skip loopback: nothing came back (wire TXD, pin 8, to RXD, pin 10, to test the data)");
    } else {
        let _ = writeln!(io.out, "FAIL loopback: {} of 1000 bytes came back, {} differ", back.len(), back.iter().zip(&data).filter(|(a, b)| a != b).count());
        failed = true;
    }
    let _ = writeln!(io.out, "{}", if failed { "uart test: FAILED" } else { "uart test: passed" });
    failed as i32
}
