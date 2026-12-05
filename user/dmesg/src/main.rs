//! dmesg: the kernel log — its last 64 KiB, oldest first (what the console showed since boot,
//! programs' console lines included).
//!
//! `dmesg` prints it; `-w` / `--warnings` only warnings and errors (`W`/`E` lines);
//! `-g PATTERN` lines containing PATTERN; `-t` without the `[ time CPU]` prefixes.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::{process, sysinfo};

vibe_rt::entry!(main);

/// `[   1.234567 W0] text`: the level letter after the time.
fn level(line: &str) -> Option<char> {
    let inner = line.strip_prefix('[')?.split_once(']')?.0;
    let tag = inner.split_whitespace().nth(1)?;
    tag.chars().next()
}

fn strip_prefix(line: &str) -> &str {
    if line.starts_with('[')
        && let Some((_, rest)) = line.split_once("] ")
    {
        return rest;
    }
    line
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<String> = process::args().skip(1).map(String::from).collect();
    let (mut warnings, mut no_time, mut grep) = (false, false, None::<String>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-w" | "--warnings" => warnings = true,
            "-t" | "--notime" => no_time = true,
            "-g" | "--grep" => match it.next() {
                Some(p) => grep = Some(p.clone()),
                None => {
                    let _ = writeln!(io.err(), "dmesg: -g needs a pattern");
                    return 2;
                }
            },
            "-h" | "--help" => {
                let _ = writeln!(
                    io.out,
                    "usage: dmesg [-w] [-t] [-g PATTERN]\n  the kernel log (last 64 KiB)\n  \
                     -w  warnings and errors only\n  -t  no time prefix\n  -g  lines containing PATTERN"
                );
                return 0;
            }
            x => {
                let _ = writeln!(io.err(), "dmesg: unknown option {x}");
                return 2;
            }
        }
    }
    let log = match sysinfo::kernel_log() {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(io.err(), "dmesg: cannot read the kernel log: {e:?}");
            return 1;
        }
    };
    // The oldest line may be cut by the ring: skip it unless the log is the whole history.
    let mut lines = log.lines();
    if log.len() >= 64 * 1024 {
        lines.next();
    }
    for l in lines {
        if warnings && !matches!(level(l), Some('W' | 'E')) {
            continue;
        }
        if let Some(g) = &grep
            && !l.contains(g.as_str())
        {
            continue;
        }
        let _ = writeln!(io.out, "{}", if no_time { strip_prefix(l) } else { l });
    }
    0
}
