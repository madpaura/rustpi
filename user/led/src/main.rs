//! led: the board's LEDs from the shell (`vibe_rt::led`).
//!
//! ```text
//! led                        both LEDs and their modes
//! led act heartbeat          ACT (green): off | on | disk | heartbeat | keep
//! led pwr off                PWR (red): the same
//! ```
//!
//! The choice lasts until the next boot; `actled=` / `pwrled=` in the card's `cmdline.txt` set
//! the boot defaults (ACT: disk, PWR: keep).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::led;
use vibe_rt::process;

vibe_rt::entry!(main);

const USAGE: &str = "usage: led [act|pwr off|on|disk|heartbeat|keep]\n";

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let which = |s: &str| match s {
        "act" | "ACT" | "green" => Some(led::ACT),
        "pwr" | "PWR" | "red" => Some(led::PWR),
        _ => None,
    };
    match args.as_slice() {
        [] => {
            for (name, w) in [("act", led::ACT), ("pwr", led::PWR)] {
                match led::get(w) {
                    Ok(m) => {
                        let _ = writeln!(io.out, "{name}  {}", led::mode_name(m));
                    }
                    Err(Error::NOT_FOUND) => {
                        let _ = writeln!(io.out, "{name}  (none on this machine)");
                    }
                    Err(e) => {
                        let _ = writeln!(io.err(), "led: {e:?}");
                        return 1;
                    }
                }
            }
            0
        }
        [w, m] => {
            let (Some(w), Some(m)) = (which(w), led::parse_mode(m)) else {
                let _ = io.err().write_str(USAGE);
                return 2;
            };
            match led::set(w, m) {
                Ok(_) => 0,
                Err(Error::NOT_FOUND) => {
                    let _ = writeln!(io.err(), "led: no such LED on this machine");
                    1
                }
                Err(e) => {
                    let _ = writeln!(io.err(), "led: {e:?}");
                    1
                }
            }
        }
        ["-h" | "--help" | "help"] => {
            let _ = io.out.write_str(USAGE);
            0
        }
        _ => {
            let _ = io.err().write_str(USAGE);
            2
        }
    }
}
