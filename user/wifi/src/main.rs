//! wifi: the WiFi radio from a terminal.
//!
//! `wifi` alone is interactive (the launcher's "WiFi" entry): it scans, lists the networks and
//! joins the one picked, asking for its password with typing hidden. Commands: `wifi status`,
//! `wifi scan`, `wifi join NAME` (asks for the password; `--open` for a network without one),
//! `wifi leave` (the saved network stays), `wifi forget` (and deletes it).
//!
//! Joining and leaving need the launcher's `network` capability (a resource reduced to
//! `NET_ADMIN`, which the terminal moves into the program it starts); a shell's programs do not
//! have it. The password goes to the kernel (and the WiFi chip's firmware, which runs the
//! WPA2 handshake) and is erased here once sent. The kernel saves the joined network in its own
//! part of the secret store (`/data`; no program can read it back) and joins it at every start.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::time::Duration;

use vibe_rt::abi::{WifiNetwork, obj, wifi as w};
use vibe_rt::cli::Io;
use vibe_rt::handle::Handle;
use vibe_rt::{net, process, time, wifi};

vibe_rt::entry!(main);

fn security_name(s: u8) -> &'static str {
    match s {
        w::SECURITY_OPEN => "open",
        w::SECURITY_WEP => "WEP",
        w::SECURITY_WPA2 => "WPA2",
        w::SECURITY_WPA3 => "WPA3",
        _ => "802.1X",
    }
}

fn ssid_text(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b {
        if (0x20..0x7f).contains(&c) {
            s.push(c as char);
        } else {
            let _ = write!(s, "\\x{c:02x}");
        }
    }
    s
}

fn bars(rssi: i32) -> &'static str {
    match rssi {
        r if r >= -55 => "▂▄▆█",
        r if r >= -67 => "▂▄▆ ",
        r if r >= -78 => "▂▄  ",
        _ => "▂   ",
    }
}

struct App {
    io: Io,
    res: Option<Handle>,
}

impl App {
    fn flush(&mut self) {
        self.io.out.flush();
    }

    /// One byte of input; `None` at the end of input.
    fn byte(&mut self) -> Option<u8> {
        let input = self.io.input.as_mut()?;
        let mut b = [0u8; 1];
        match input.read(&mut b) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }

    /// Reads a line; `hidden`: nothing is echoed. Escape sequences (arrows...) are skipped.
    fn line(&mut self, hidden: bool, max: usize) -> Option<Vec<u8>> {
        self.flush();
        let mut s = Vec::with_capacity(max);
        let mut esc = 0u8;
        loop {
            let b = self.byte()?;
            if esc == 1 {
                esc = if b == b'[' || b == b'O' { 2 } else { 0 };
                continue;
            }
            if esc == 2 {
                if (0x40..=0x7e).contains(&b) {
                    esc = 0;
                }
                continue;
            }
            match b {
                0x1b => esc = 1,
                b'\r' | b'\n' => {
                    self.io.out.write_bytes(b"\r\n");
                    self.flush();
                    return Some(s);
                }
                0x7f | 0x08 => {
                    if s.pop().is_some() && !hidden {
                        self.io.out.write_bytes(b"\x08 \x08");
                        self.flush();
                    }
                }
                0x15 => {
                    // Ctrl-U: the whole line.
                    if !hidden {
                        for _ in 0..s.len() {
                            self.io.out.write_bytes(b"\x08 \x08");
                        }
                        self.flush();
                    }
                    erase(&mut s);
                }
                c if c >= 0x20 && s.len() < max => {
                    s.push(c);
                    if !hidden {
                        self.io.out.write_bytes(&[c]);
                        self.flush();
                    }
                }
                _ => {}
            }
        }
    }

    fn status(&mut self) {
        let st = match wifi::status() {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(self.io.err(), "wifi: {}", wifi::error_text(e));
                return;
            }
        };
        let name = ssid_text(&st.ssid[..st.ssid_len as usize]);
        let o = &mut self.io.out;
        match st.state {
            w::STATE_ABSENT => {
                let _ = writeln!(o, "wlan0: no WiFi hardware");
            }
            w::STATE_IDLE => {
                let _ = writeln!(o, "wlan0: not connected");
            }
            w::STATE_JOINING => {
                let _ = writeln!(o, "wlan0: connecting to {name}...");
            }
            w::STATE_CONNECTED => {
                let _ = write!(o, "wlan0: connected to {name}, channel {}", st.channel);
                if let Ok(i) = net::interface()
                    && i.mac == st.mac
                {
                    match i.addr {
                        Some((a, p)) => {
                            let _ = write!(o, ", address {a}/{p}");
                        }
                        None => {
                            let _ = write!(o, ", waiting for an address");
                        }
                    }
                } else {
                    let _ = write!(o, " (the wired interface is in use)");
                }
                let _ = writeln!(o);
            }
            _ => {
                let why = match st.reason {
                    w::REASON_NOT_FOUND => "network not found",
                    w::REASON_AUTH => "authentication failed (wrong password?)",
                    w::REASON_TIMEOUT => "timed out",
                    w::REASON_LOST => "connection lost, reconnecting",
                    _ => "failed",
                };
                let _ = writeln!(o, "wlan0: {name}: {why}");
            }
        }
    }

    fn scan(&mut self) -> Vec<WifiNetwork> {
        // "Scanning..." then erased with `\r`: in a terminal only (a terminal session has a
        // control channel); in a pipe or over SSH without a pty the rows would follow it on
        // the same line.
        let interactive = self.io.interrupt_handle().is_some();
        if interactive {
            let _ = write!(self.io.out, "Scanning...");
            self.flush();
        }
        let r = wifi::scan();
        if interactive {
            self.io.out.write_bytes(b"\r           \r");
        }
        match r {
            Ok(v) => {
                for (i, n) in v.iter().enumerate() {
                    let _ = writeln!(
                        self.io.out,
                        "{:>3}  {}  {:>4} dBm  ch {:>2}  {:<6} {}",
                        i + 1,
                        bars(n.rssi),
                        n.rssi,
                        n.channel,
                        security_name(n.security),
                        ssid_text(&n.ssid[..n.ssid_len as usize])
                    );
                }
                if v.is_empty() {
                    let _ = writeln!(self.io.out, "no networks found");
                }
                v
            }
            Err(e) => {
                let _ = writeln!(self.io.err(), "wifi: scan: {}", wifi::error_text(e));
                Vec::new()
            }
        }
    }

    /// Joins `ssid`, asking for the password unless `open`. Returns the exit status.
    fn join(&mut self, ssid: &[u8], open: bool) -> i32 {
        let Some(res) = self
            .res
            .as_ref()
            .and_then(|r| r.duplicate(wifi::ADMIN_RIGHTS).ok())
        else {
            let _ = writeln!(
                self.io.err(),
                "wifi: joining needs the launcher's WiFi entry (a shell's programs may not \
                 change the network)"
            );
            return 1;
        };
        let mut psk = Vec::new();
        if !open {
            let _ = write!(
                self.io.out,
                "Password for {} (typing is hidden): ",
                ssid_text(ssid)
            );
            match self.line(true, w::PSK_MAX + 1) {
                Some(p) => psk = p,
                None => return 1,
            }
            if !(8..=w::PSK_MAX).contains(&psk.len()) {
                erase(&mut psk);
                let _ = writeln!(self.io.err(), "wifi: a password has 8 to 63 characters");
                return 2;
            }
        }
        let _ = write!(self.io.out, "Connecting to {}...", ssid_text(ssid));
        self.flush();
        let r = wifi::join(&res, ssid, &psk);
        erase(&mut psk);
        match r {
            Ok(saved) => {
                let _ = writeln!(
                    self.io.out,
                    " connected{}",
                    if saved {
                        " (saved: joined again at every start)."
                    } else {
                        " (not saved: no /data disk)."
                    }
                );
                self.wait_address();
                0
            }
            Err(e) => {
                let _ = writeln!(self.io.out, " failed: {}.", wifi::error_text(e));
                1
            }
        }
    }

    /// Shows the address once DHCP has one (up to 15 s).
    fn wait_address(&mut self) {
        let Ok(st) = wifi::status() else { return };
        let _ = write!(self.io.out, "Getting an address...");
        self.flush();
        for _ in 0..150 {
            if let Ok(i) = net::interface()
                && i.mac == st.mac
                && let Some((a, p)) = i.addr
            {
                let _ = writeln!(self.io.out, " {a}/{p}");
                return;
            }
            time::sleep(Duration::from_millis(100));
        }
        let _ = writeln!(
            self.io.out,
            " none yet (the wired connection may be in use: Settings, Network, Connect with)"
        );
    }

    fn interactive(&mut self) -> i32 {
        let _ = writeln!(self.io.out, "\x1b]0;WiFi\x07WiFi");
        loop {
            self.status();
            let nets = self.scan();
            let _ = write!(
                self.io.out,
                "\nJoin which network? number, r rescan, d disconnect, q quit: "
            );
            let Some(l) = self.line(false, 16) else {
                return 0;
            };
            let l = core::str::from_utf8(&l).unwrap_or("").trim();
            match l {
                "q" | "quit" => return 0,
                "" | "r" => {}
                "d" => match self.res.as_ref() {
                    Some(r) => {
                        if let Err(e) = wifi::leave(r) {
                            let _ = writeln!(self.io.err(), "wifi: {}", wifi::error_text(e));
                        }
                    }
                    None => {
                        let _ = writeln!(self.io.err(), "wifi: not permitted here");
                    }
                },
                n => match n
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| nets.get(i.wrapping_sub(1)))
                {
                    Some(net) => {
                        let ssid: Vec<u8> = net.ssid[..net.ssid_len as usize].to_vec();
                        match net.security {
                            w::SECURITY_OPEN => {
                                self.join(&ssid, true);
                            }
                            w::SECURITY_WPA2 => {
                                self.join(&ssid, false);
                            }
                            s => {
                                let _ = writeln!(
                                    self.io.out,
                                    "{} networks are not supported",
                                    security_name(s)
                                );
                            }
                        }
                    }
                    None => {
                        let _ = writeln!(self.io.out, "no network {n}");
                    }
                },
            }
            let _ = writeln!(self.io.out);
        }
    }
}

fn erase(v: &mut Vec<u8>) {
    for b in v.iter_mut() {
        // SAFETY: a valid byte of `v`; volatile so the erasure stays.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    v.clear();
}

fn main() -> i32 {
    let io = Io::take();
    let res = process::take_startup_handle_of_type(obj::RESOURCE);
    let mut app = App { io, res };
    let args: Vec<String> = process::args().skip(1).map(String::from).collect();
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let code = match a.as_slice() {
        [] => app.interactive(),
        ["status"] => {
            app.status();
            0
        }
        ["scan"] => {
            app.scan();
            0
        }
        ["join", name] => app.join(name.as_bytes(), false),
        ["join", "--open", name] | ["join", name, "--open"] => app.join(name.as_bytes(), true),
        ["forget"] => match app.res.as_ref().map(wifi::forget) {
            Some(Ok(())) => 0,
            Some(Err(e)) => {
                let _ = writeln!(app.io.err(), "wifi: {}", wifi::error_text(e));
                1
            }
            None => {
                let _ = writeln!(app.io.err(), "wifi: not permitted here");
                1
            }
        },
        ["leave"] => match app.res.as_ref().map(wifi::leave) {
            Some(Ok(())) => 0,
            Some(Err(e)) => {
                let _ = writeln!(app.io.err(), "wifi: {}", wifi::error_text(e));
                1
            }
            None => {
                let _ = writeln!(app.io.err(), "wifi: not permitted here");
                1
            }
        },
        ["--help"] | ["-h"] => {
            let _ = writeln!(
                app.io.out,
                "usage: wifi [status | scan | join NAME [--open] | leave | forget]\n\
                 without arguments: pick a network from a list"
            );
            0
        }
        _ => {
            let _ = writeln!(
                app.io.err(),
                "usage: wifi [status | scan | join NAME [--open] | leave | forget]"
            );
            2
        }
    };
    app.flush();
    code
}
