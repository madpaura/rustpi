//! hwinfo: what the machine is (the kernel's hardware report, `SYS_INFO` `info::HARDWARE`),
//! grouped by section. `hwinfo -r` prints the raw `section.key=value` lines.

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::{process, sysinfo};

vibe_rt::entry!(main);

fn main() -> i32 {
    let mut io = Io::take();
    let raw = process::args().nth(1).is_some_and(|a| a == "-r");
    let facts = match sysinfo::hardware() {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(io.err(), "hwinfo: {e:?}");
            return 1;
        }
    };
    let mut section = "";
    for (k, v) in &facts {
        if raw {
            let _ = writeln!(io.out, "{k}={v}");
            continue;
        }
        let (s, key) = k.split_once('.').unwrap_or(("", k));
        if s != section {
            let _ = writeln!(
                io.out,
                "{}{}",
                if section.is_empty() { "" } else { "\n" },
                s
            );
            section = s;
        }
        let _ = writeln!(io.out, "  {:<22} {}", key.replace('_', " "), v);
    }
    0
}
