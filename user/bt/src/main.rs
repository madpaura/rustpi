//! bt: Bluetooth from a terminal (LE keyboards and mice).
//!
//! `bt` alone is interactive (the launcher's "Bluetooth" entry): it scans for 10 s, lists what
//! it found and pairs the one picked, showing the passkey to type on a keyboard. Commands:
//! `bt status`, `bt list`, `bt scan [SECS]`, `bt pair ADDR`, `bt forget ADDR`.
//!
//! Scanning, pairing and forgetting need the launcher's `network` capability (as `wifi`). Paired
//! devices are kept by the kernel (`/data`, its part of the secret store) and come back on
//! their own: press a key or move the mouse.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::time::Duration;

use vibe_rt::abi::{BtAddr, BtDevice, bt as b, obj};
use vibe_rt::bt;
use vibe_rt::cli::Io;
use vibe_rt::handle::Handle;
use vibe_rt::{process, time};

vibe_rt::entry!(main);

struct App {
    io: Io,
    res: Option<Handle>,
}

fn name_of(d: &BtDevice) -> String {
    let n = &d.name[..(d.name_len as usize).min(d.name.len())];
    let mut s = String::new();
    for c in String::from_utf8_lossy(n).chars() {
        if !c.is_control() {
            s.push(c);
        }
    }
    s
}

impl App {
    fn flush(&mut self) {
        self.io.out.flush();
    }

    fn line(&mut self) -> Option<String> {
        self.flush();
        let mut s = String::new();
        let mut c = [0u8; 1];
        loop {
            match self.io.input.as_mut()?.read(&mut c) {
                Ok(1) => match c[0] {
                    b'\r' | b'\n' => {
                        self.io.out.write_bytes(b"\r\n");
                        return Some(s);
                    }
                    0x7f | 0x08 => {
                        if s.pop().is_some() {
                            self.io.out.write_bytes(b"\x08 \x08");
                            self.io.out.flush();
                        }
                    }
                    ch if (0x20..0x7f).contains(&ch) && s.len() < 32 => {
                        s.push(ch as char);
                        self.io.out.write_bytes(&[ch]);
                        self.io.out.flush();
                    }
                    _ => {}
                },
                _ => return None,
            }
        }
    }

    fn res(&mut self) -> Option<&Handle> {
        if self.res.is_none() {
            let _ = writeln!(
                self.io.err(),
                "bt: not permitted here (use the launcher's Bluetooth entry)"
            );
        }
        self.res.as_ref()
    }

    fn status(&mut self) -> i32 {
        let st = match bt::status() {
            Ok(s) if s.state == b::STATE_READY => s,
            _ => {
                let _ = writeln!(self.io.out, "Bluetooth: off (boot with bt=on)");
                return 1;
            }
        };
        let _ = writeln!(
            self.io.out,
            "Bluetooth: ready, address {}, {} connected{}",
            bt::addr_text(&st.addr),
            st.connected,
            if st.flags & b::STATUS_SCANNING != 0 {
                ", scanning"
            } else {
                ""
            }
        );
        0
    }

    fn list(&mut self, numbered: bool) -> Vec<BtDevice> {
        let v = bt::devices().unwrap_or_default();
        if v.is_empty() {
            let _ = writeln!(self.io.out, "  (no devices)");
        }
        for (i, d) in v.iter().enumerate() {
            let name = name_of(d);
            let mut state = String::new();
            if d.flags & b::DEVICE_PAIRED != 0 {
                state.push_str("paired");
            }
            if d.flags & b::DEVICE_INPUT != 0 {
                state.push_str(", in use");
            } else if d.flags & b::DEVICE_CONNECTED != 0 {
                state.push_str(", connected");
            }
            let _ = writeln!(
                self.io.out,
                "  {}{}  {:<24} {:<9} {}{}",
                if numbered {
                    alloc::format!("{:>2}. ", i + 1)
                } else {
                    String::new()
                },
                bt::addr_text(&d.addr),
                if name.is_empty() { "(no name)" } else { &name },
                bt::kind_name(d.kind),
                if d.rssi != 0 {
                    alloc::format!("{} dBm ", d.rssi)
                } else {
                    String::new()
                },
                state
            );
        }
        v
    }

    fn scan(&mut self, secs: u64) -> i32 {
        let Some(res) = self.res() else { return 1 };
        if let Err(e) = bt::scan(res, true) {
            let _ = writeln!(self.io.err(), "bt: {}", bt::error_text(e));
            return 1;
        }
        let _ = write!(
            self.io.out,
            "Scanning for {secs} s (put the device in pairing mode)"
        );
        for _ in 0..secs {
            self.flush();
            time::sleep(Duration::from_secs(1));
            self.io.out.write_bytes(b".");
        }
        let _ = writeln!(self.io.out);
        if let Some(res) = self.res.as_ref() {
            let _ = bt::scan(res, false);
        }
        0
    }

    /// Pairs with `a`, following the progress; shows the passkey when there is one.
    fn pair(&mut self, a: BtAddr) -> i32 {
        let Some(res) = self.res() else { return 1 };
        if let Err(e) = bt::pair(res, &a) {
            let _ = writeln!(self.io.err(), "bt: {}", bt::error_text(e));
            return 1;
        }
        let _ = writeln!(self.io.out, "Connecting to {}...", bt::addr_text(&a));
        let mut shown = b::PAIR_CONNECTING;
        // The kernel has no change notification for this: look twice a second, bounded.
        for _ in 0..240 {
            self.flush();
            time::sleep(Duration::from_millis(250));
            let Ok(st) = bt::status() else { break };
            if st.pair_phase == shown {
                continue;
            }
            shown = st.pair_phase;
            match st.pair_phase {
                b::PAIR_PAIRING => {
                    let _ = writeln!(self.io.out, "Pairing...");
                }
                b::PAIR_PASSKEY => {
                    let _ = writeln!(
                        self.io.out,
                        "\r\n  On the keyboard, type   \x1b[1m{:06}\x1b[0m   then press Enter.\r\n",
                        st.passkey
                    );
                }
                b::PAIR_DISCOVERING => {
                    let _ = writeln!(self.io.out, "Paired. Setting it up...");
                }
                b::PAIR_DONE => {
                    let _ = writeln!(
                        self.io.out,
                        "Done: it works now, and reconnects by itself (press a key or move it)."
                    );
                    return 0;
                }
                b::PAIR_FAILED => {
                    let _ = writeln!(
                        self.io.out,
                        "Pairing failed: {}.",
                        bt::reason_text(st.reason)
                    );
                    return 1;
                }
                _ => {}
            }
        }
        let _ = writeln!(
            self.io.out,
            "Still not done after a minute: giving up watching."
        );
        1
    }

    /// The device named by `s` (an address; its type from the device list).
    fn find(&mut self, s: &str) -> Option<BtAddr> {
        let Some(mut a) = bt::parse_addr(s) else {
            let _ = writeln!(self.io.err(), "bt: not an address: {s} (AA:BB:CC:DD:EE:FF)");
            return None;
        };
        match bt::devices()
            .unwrap_or_default()
            .iter()
            .find(|d| d.addr.addr == a.addr)
        {
            Some(d) => a.addr_type = d.addr.addr_type,
            // Most LE keyboards and mice use a random (static) address.
            None => a.addr_type = 1,
        }
        Some(a)
    }

    fn interactive(&mut self) -> i32 {
        if self.status() != 0 {
            return 1;
        }
        let _ = writeln!(self.io.out, "\nPaired devices:");
        let paired = bt::devices()
            .unwrap_or_default()
            .iter()
            .any(|d| d.flags & b::DEVICE_PAIRED != 0);
        if paired {
            self.list(false);
        } else {
            let _ = writeln!(self.io.out, "  (none)");
        }
        let _ = writeln!(self.io.out);
        if self.scan(10) != 0 {
            return 1;
        }
        let v = self.list(true);
        if v.is_empty() {
            let _ = writeln!(self.io.out, "Nothing found. Is the device in pairing mode?");
            return 1;
        }
        let _ = write!(self.io.out, "\nPair which one (number, Enter to quit)? ");
        let Some(l) = self.line() else { return 0 };
        let Ok(i) = l.trim().parse::<usize>() else {
            return 0;
        };
        let Some(d) = v.get(i.wrapping_sub(1)) else {
            let _ = writeln!(self.io.out, "No device {i}.");
            return 1;
        };
        let code = self.pair(d.addr);
        let _ = write!(self.io.out, "\nPress Enter to close.");
        let _ = self.line();
        code
    }
}

fn main() -> i32 {
    let io = Io::take();
    let res = process::take_startup_handle_of_type(obj::RESOURCE);
    let mut app = App { io, res };
    let args: Vec<String> = process::args().skip(1).map(String::from).collect();
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let code = match a.as_slice() {
        [] => app.interactive(),
        ["status"] => app.status(),
        ["list"] => {
            app.list(false);
            0
        }
        ["scan"] => app.scan(10).max({
            app.list(false);
            0
        }),
        ["scan", secs] => match secs.parse::<u64>() {
            Ok(s) => {
                let r = app.scan(s.clamp(1, 30));
                app.list(false);
                r
            }
            Err(_) => 2,
        },
        ["pair", addr] => match app.find(addr) {
            Some(a) => app.pair(a),
            None => 2,
        },
        ["forget", addr] => match app.find(addr) {
            Some(a) => match app.res().map(|r| bt::forget(r, &a)) {
                Some(Ok(())) => 0,
                Some(Err(e)) => {
                    let _ = writeln!(app.io.err(), "bt: {}", bt::error_text(e));
                    1
                }
                None => 1,
            },
            None => 2,
        },
        _ => {
            let _ = writeln!(
                app.io.out,
                "usage: bt [status | list | scan [SECS] | pair ADDR | forget ADDR]"
            );
            2
        }
    };
    app.flush();
    code
}
