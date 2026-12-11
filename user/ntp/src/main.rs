//! ntp: sets the wall clock from the network on a machine without a real-time clock (the
//! Raspberry Pi), with SNTP (RFC 4330: one request, one answer, no clock discipline).
//!
//! `ntp [--once] [--rtc] [SERVER...]` (default servers: pool.ntp.org, time.cloudflare.com,
//! time.google.com). init starts it at boot with a resource carrying `MANAGE` (setting the
//! clock needs it). It waits for the network to be configured (a net watch: no polling), asks
//! the servers in turn, sets the clock, then checks again every hour; after a failure it
//! retries after 15 s, doubling up to 15 minutes.
//!
//! On a machine whose clock already runs at start (a hardware RTC: QEMU `virt`) it exits at
//! once without touching the network — test boots stay hermetic.
//!
//! An answer is accepted only if it is a server reply (mode 4) from a synchronised server
//! (stratum 1..15, leap indicator not "unsynchronised") that echoes the random 64-bit cookie
//! sent as our transmit time, from the address asked. The time set is the server's transmit
//! time plus half the round trip (less the server's processing time).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::obj;
use vibe_rt::process::Command;
use vibe_rt::net::{self, Ipv4Addr, Resolver, SocketAddr, UdpSocket};
use vibe_rt::time::{self, Instant};
use vibe_rt::{println, process, start};

vibe_rt::entry!(main);

const DEFAULT_SERVERS: [&str; 3] = ["pool.ntp.org", "time.cloudflare.com", "time.google.com"];
/// Seconds from the NTP era (1900) to the Unix epoch.
const NTP_TO_UNIX: u64 = 2_208_988_800;
const NS: u64 = 1_000_000_000;
const RESYNC: Duration = Duration::from_secs(3600);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

fn main() -> i32 {
    let args: Vec<&str> = process::args().skip(1).collect();
    let once = args.contains(&"--once");
    // `--rtc`: init set the clock from an I2C clock chip (`rtc --boot`): keep it right from the
    // network all the same, and write each answer back to the chip.
    let rtc = args.contains(&"--rtc");
    let named: Vec<&str> = args
        .iter()
        .copied()
        .filter(|a| !a.starts_with("--"))
        .collect();
    let servers: &[&str] = if named.is_empty() {
        &DEFAULT_SERVERS
    } else {
        &named
    };
    if time::wall_clock_ns().is_ok() && !rtc {
        println!("ntp: the clock already runs (hardware RTC): nothing to do");
        return 0;
    }
    let Some(resource) = start::take_startup_handle_of_type(obj::RESOURCE) else {
        println!("ntp: no resource handle: cannot set the clock");
        return 1;
    };
    let watch = match net::Watch::new() {
        Ok(w) => w,
        Err(e) => {
            println!("ntp: no network watch: {}", net::error_text(e));
            return 1;
        }
    };
    let mut backoff = Duration::from_secs(15);
    loop {
        wait_for_address(&watch);
        match sync(servers) {
            Some((unix_at, at, server, rtt)) => {
                let now = unix_at + at.elapsed().as_nanos() as u64;
                match time::set_wall_clock(&resource, now) {
                    Ok(step) => {
                        let (y, mo, d, h, mi, s) = civil(now / NS);
                        println!(
                            "ntp: {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC from {} (round trip {} ms{})",
                            y,
                            mo,
                            d,
                            h,
                            mi,
                            s,
                            server,
                            rtt / 1_000_000,
                            if step != 0 {
                                alloc::format!(", corrected by {} ms", step / 1_000_000)
                            } else {
                                alloc::string::String::new()
                            }
                        );
                        if rtc {
                            // The chip keeps what the network says.
                            let _ = Command::new("/bin/rtc").arg("set").spawn().and_then(|p| p.wait());
                        }
                    }
                    Err(vibe_rt::Error::UNSUPPORTED) => {
                        println!("ntp: a hardware clock keeps the time: nothing to do");
                        return 0;
                    }
                    Err(e) => {
                        println!("ntp: cannot set the clock: {:?}", e);
                        return 1;
                    }
                }
                if once {
                    return 0;
                }
                backoff = Duration::from_secs(15);
                time::sleep(RESYNC);
            }
            None => {
                if once {
                    println!("ntp: no server answered");
                    return 1;
                }
                time::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(900));
            }
        }
    }
}

/// Sleeps on the net watch until the interface has an address.
fn wait_for_address(watch: &net::Watch) {
    loop {
        match watch.interface() {
            Ok(i) if i.addr.is_some() => return,
            Ok(_) => {}
            Err(_) => {
                time::sleep(Duration::from_secs(10));
                continue;
            }
        }
        use vibe_rt::handle::AsHandle;
        let _ = watch.as_handle().wait(net::Watch::SIGNAL, None);
    }
}

/// Asks each server (each address it resolves to) until one answers: (Unix ns at `Instant`,
/// that instant, server name, round trip ns).
fn sync<'a>(servers: &[&'a str]) -> Option<(u64, Instant, &'a str, u64)> {
    let resolver = Resolver::system();
    for &name in servers {
        let addrs = match Ipv4Addr::parse(name) {
            Some(ip) => alloc::vec![ip],
            None => match resolver.resolve(name) {
                Ok(a) => a,
                Err(e) => {
                    println!("ntp: {}: {}", name, net::error_text(e));
                    continue;
                }
            },
        };
        for ip in addrs.into_iter().take(3) {
            match query(ip) {
                Ok((t, at, rtt)) => return Some((t, at, name, rtt)),
                Err(why) => println!("ntp: {} ({}): {}", name, ip, why),
            }
        }
    }
    None
}

fn ntp_ns(b: &[u8]) -> u64 {
    let secs = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
    let frac = u32::from_be_bytes([b[4], b[5], b[6], b[7]]) as u64;
    secs.saturating_sub(NTP_TO_UNIX) * NS + ((frac * NS) >> 32)
}

/// One SNTP exchange with `ip`.
fn query(ip: Ipv4Addr) -> Result<(u64, Instant, u64), &'static str> {
    let mut sock =
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|_| "cannot open a socket")?;
    let server = SocketAddr::v4(ip, 123);
    sock.connect(server).map_err(|_| "cannot reach it")?;
    sock.set_read_timeout(Some(ANSWER_TIMEOUT));
    let mut req = [0u8; 48];
    req[0] = 0x23; // leap 0, version 4, mode 3 (client)
    // Our transmit time: a random cookie the server must echo as its originate time.
    let mut cookie = [0u8; 8];
    vibe_rt::random::fill(&mut cookie).map_err(|_| "no randomness")?;
    req[40..48].copy_from_slice(&cookie);
    let t1 = Instant::now();
    sock.send(&req).map_err(|_| "send failed")?;
    let mut a = [0u8; 68];
    let n = loop {
        let (n, from) = sock.recv_from(&mut a).map_err(|_| "no answer")?;
        if from == server {
            break n;
        }
    };
    let at = Instant::now();
    if n < 48 {
        return Err("short answer");
    }
    if a[0] & 7 != 4 || a[0] >> 6 == 3 || !(1..=15).contains(&a[1]) {
        return Err("not a synchronised server's reply");
    }
    if a[24..32] != cookie {
        return Err("reply to someone else's request");
    }
    let (t2, t3) = (ntp_ns(&a[32..40]), ntp_ns(&a[40..48]));
    let local = at.as_nanos().saturating_sub(t1.as_nanos());
    let rtt = local.saturating_sub(t3.saturating_sub(t2));
    Ok((t3 + rtt / 2, at, rtt))
}

/// `(year, month, day, hour, minute, second)` of a Unix time (UTC, proleptic Gregorian).
fn civil(secs: u64) -> (u32, u32, u32, u32, u32, u32) {
    let dt = time::DateTime::from_unix_ns(secs * NS);
    (dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second)
}
