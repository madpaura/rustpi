//! Micro-benchmarks (always pass; print `bench <name>: <value>` lines).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_rt::abi::{ReadResult, signals};
use vibe_rt::channel::Channel;
use vibe_rt::process::Process;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, println, sys, thread};

use crate::{Test, check, check_eq, child};

pub static TESTS: &[Test] = &[
    Test {
        name: "bench::syscall",
        f: syscall,
    },
    Test {
        name: "bench::pingpong",
        f: pingpong,
    },
    Test {
        name: "bench::spawn_exit",
        f: spawn_exit,
    },
    Test {
        name: "bench::context_switch",
        f: context_switch,
    },
    Test {
        name: "bench::memory_overhead",
        f: memory,
    },
    Test {
        name: "bench::tool",
        f: tool,
    },
];

fn per(total: Duration, n: u64) -> u64 {
    (total.as_nanos() / n as u128) as u64
}

fn syscall() {
    let n = 200_000;
    let t = Instant::now();
    for _ in 0..n {
        core::hint::black_box(sys::nop());
    }
    println!("bench null_syscall: {} ns", per(t.elapsed(), n));
    let t = Instant::now();
    for _ in 0..n {
        core::hint::black_box(sys::clock_get());
    }
    println!("bench clock_get: {} ns", per(t.elapsed(), n));
}

/// Round trips with a `pong` child pinned to `peer_cpu`, driven from a thread on `my_cpu`.
fn rtt(my_cpu: u32, peer_cpu: u32, n: u64) -> u64 {
    let (a, b) = Channel::create().unwrap();
    let kid = child("pong", &[], vec![b.into_handle()], Some(peer_cpu));
    let d = thread::Builder::new()
        .cpu(my_cpu)
        .spawn(move || {
            let h = a.as_handle().raw();
            let mut buf = [0u8; 64];
            let mut rr = ReadResult::default();
            let mut round = |i: u64| {
                sys::channel_write(h, &i.to_le_bytes(), &[]).unwrap();
                loop {
                    match sys::channel_read(h, &mut buf, &mut [], &mut rr) {
                        Ok(_) => break,
                        Err(vibe_rt::Error::SHOULD_WAIT) => {
                            a.as_handle().wait(signals::READABLE, None).unwrap();
                        }
                        Err(e) => panic!("pingpong read: {:?}", e),
                    }
                }
            };
            for i in 0..100 {
                round(i);
            }
            let t = Instant::now();
            for i in 0..n {
                round(i);
            }
            per(t.elapsed(), n)
        })
        .unwrap();
    let r = d.join().unwrap();
    check_eq!(kid.wait().unwrap(), 0);
    r
}

fn pingpong() {
    let n = 5000;
    println!("bench channel_rtt_same_cpu: {} ns", rtt(0, 0, n));
    if crate::cpus() > 1 {
        println!("bench channel_rtt_cross_cpu: {} ns", rtt(0, 1, n));
    }
}

fn spawn_exit() {
    let n = 40;
    let t = Instant::now();
    for _ in 0..n {
        let p = child("exit", &["0"], Vec::new(), None);
        check_eq!(p.wait().unwrap(), 0);
    }
    println!("bench spawn_wait_exit: {} us", per(t.elapsed(), n) / 1000);
}

fn context_switch() {
    // Two threads on one CPU hand a token back and forth through a futex: every hand-off is
    // a block + wake + switch.
    let word = Arc::new(AtomicU32::new(0));
    let n = 20_000u32;
    let w2 = word.clone();
    let other = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            for i in 0..n {
                while w2.load(Ordering::Acquire) != i * 2 + 1 {
                    let _ = sys::futex_wait(w2.as_ptr(), i * 2, u64::MAX);
                }
                w2.store(i * 2 + 2, Ordering::Release);
                let _ = sys::futex_wake(w2.as_ptr(), 1);
            }
        })
        .unwrap();
    let me = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            let t = Instant::now();
            for i in 0..n {
                word.store(i * 2 + 1, Ordering::Release);
                let _ = sys::futex_wake(word.as_ptr(), 1);
                while word.load(Ordering::Acquire) != i * 2 + 2 {
                    let _ = sys::futex_wait(word.as_ptr(), i * 2 + 1, u64::MAX);
                }
            }
            t.elapsed()
        })
        .unwrap();
    let el = me.join().unwrap();
    other.join().unwrap();
    println!(
        "bench futex_handoff_same_cpu: {} ns per switch",
        per(el, 2 * n as u64)
    );
    // Pure yield between two runnable threads on one CPU.
    let stop = Arc::new(AtomicU32::new(0));
    let s2 = stop.clone();
    let y = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            while s2.load(Ordering::Relaxed) == 0 {
                sys::thread_yield();
            }
        })
        .unwrap();
    let m = 20_000u64;
    let me = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            let t = Instant::now();
            for _ in 0..m {
                sys::thread_yield();
            }
            t.elapsed()
        })
        .unwrap();
    let el = me.join().unwrap();
    stop.store(1, Ordering::Relaxed);
    y.join().unwrap();
    println!("bench yield_switch: {} ns per switch", per(el, 2 * m));
}

fn memory() {
    vibe_rt::time::sleep(Duration::from_millis(5));
    let before = crate::free_ram();
    let n = 16u64;
    let mut ps: Vec<(Process, Channel)> = Vec::new();
    for _ in 0..n {
        let (r, theirs) = Channel::create().unwrap();
        let p = child("idle", &[], vec![theirs.into_handle()], None);
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        r.recv(&mut buf, &mut hs, None).unwrap();
        ps.push((p, r));
    }
    let during = crate::free_ram();
    let rss: u64 = ps
        .iter()
        .map(|(p, _)| p.info().unwrap().mem_bytes)
        .sum::<u64>()
        / n;
    println!(
        "bench memory_per_process: {} KiB total ({} KiB resident user pages)",
        (before - during) / n / 1024,
        rss / 1024
    );
    for (p, r) in ps {
        drop(r);
        check_eq!(p.wait().unwrap(), 0);
    }
    vibe_rt::time::sleep(Duration::from_millis(5));
    let before = crate::free_ram();
    let stop = Arc::new(AtomicU32::new(0));
    let m = 32u64;
    let hs: Vec<_> = (0..m)
        .map(|_| {
            let s = stop.clone();
            thread::spawn(move || {
                while s.load(Ordering::Acquire) == 0 {
                    let _ = sys::futex_wait(s.as_ptr(), 0, u64::MAX);
                }
            })
            .unwrap()
        })
        .collect();
    vibe_rt::time::sleep(Duration::from_millis(5));
    let during = crate::free_ram();
    println!(
        "bench memory_per_thread: {} KiB (kernel stack + user stack pages touched)",
        (before - during) / m / 1024
    );
    stop.store(1, Ordering::Release);
    sys::futex_wake(stop.as_ptr(), u32::MAX).unwrap();
    for h in hs {
        h.join().unwrap();
    }
    check!(true);
}

/// `/bin/bench --progress --quick` on every group, read with the Benchmark app's own record
/// reader and run model (`benchmark::proto`, `benchmark::run`), against `cargo xtask test`'s
/// bench peer when there is one (`benchpeer=PORT`, guest side 10.0.2.2): every group ends
/// well with exactly the results its plan announced (the app's progress bars rely on it),
/// the real-link measurements work, the human format still reads, and Stop (Ctrl-C through a
/// session's control channel, as the app sends it) ends a run early and removes its files.
fn tool() {
    use alloc::string::String;
    use benchmark::proto::parse;
    use benchmark::run::{Run, State};
    use vibe_rt::process::Command;
    use vibe_rt::session::capture;

    let peer = vibe_rt::sysinfo::cmdline().ok().and_then(|c| {
        c.split_whitespace()
            .find_map(|t| t.strip_prefix("benchpeer="))
            .map(String::from)
    });
    let peer =
        peer.filter(|_| vibe_rt::net::interface().is_ok_and(|i| i.present && i.addr.is_some()));
    let groups = ["cpu", "mem", "sys", "disk", "net", "crypto", "gfx"];
    let mut cmd = Command::new("/bin/bench")
        .arg("--progress")
        .arg("--quick")
        .args(groups);
    let to = peer.as_ref().map(|p| alloc::format!("10.0.2.2:{p}"));
    if let Some(t) = &to {
        cmd = cmd.arg("--peer").arg(t);
    }
    let c = capture(
        cmd,
        b"",
        64 << 10,
        Some(Instant::after(Duration::from_secs(600))),
    )
    .unwrap();
    let out = String::from_utf8_lossy(&c.output);
    check!(!c.timed_out, "bench timed out");
    check_eq!(c.code, 0);
    let mut run = Run::new(&groups);
    for l in out.lines() {
        match parse(l) {
            Some(r) => {
                run.apply(r);
            }
            None => println!("  not a record: {l:?}"),
        }
        if l.starts_with("R\t") {
            println!("  {}", l.replace('\t', "  "));
        }
    }
    check!(out.lines().all(|l| parse(l).is_some()), "stray output");
    for g in &run.groups {
        check_eq!(g.state, State::Done);
        check!(
            g.got == g.expected,
            "{}: {} results, {} planned",
            g.key,
            g.got,
            g.expected
        );
    }
    check!(run.done.is_some_and(|d| !d.2 && d.0 == run.results));
    check!(out.contains("sequential write + sync"));
    check!(out.contains("NEON"));
    if to.is_some() {
        check!(out.contains("TCP download from the peer"));
        check!(out.contains("TCP upload to the peer"));
        check!(out.contains("TCP round trip to the peer"));
    } else {
        println!("  (no bench peer: the real-link part was not run)");
    }

    // The human format.
    let c = capture(
        Command::new("/bin/bench").args(["--quick", "crypto"]),
        b"",
        16 << 10,
        Some(Instant::after(Duration::from_secs(120))),
    )
    .unwrap();
    let out = String::from_utf8_lossy(&c.output);
    check_eq!(c.code, 0);
    check!(out.starts_with("bench: RustPi "), "{out}");
    check_eq!(out.lines().filter(|l| l.starts_with("crypto ")).count(), 6);
    check!(
        out.lines()
            .last()
            .is_some_and(|l| l.starts_with("bench: 6 results in"))
    );

    // Stop: a Ctrl-C while the disk group runs.
    stop_during_disk();
    // No scratch directory is left behind.
    let left = vibe_rt::fs::read_dir("/data/tmp")
        .map(|d| d.flatten().filter(|e| e.name.starts_with("bench.")).count())
        .unwrap_or(0);
    check_eq!(left, 0);
}

/// Starts `bench --progress disk` the way the Benchmark app does (a session with a control
/// channel), interrupts it once the disk group has begun, and expects a clean early end.
fn stop_during_disk() {
    use alloc::string::String;
    use vibe_rt::process::Command;
    use vibe_rt::session::{Interrupted, Session};
    use vibe_rt::tty::WinSize;

    let size = WinSize {
        cols: 80,
        rows: 24,
        width_px: 0,
        height_px: 0,
    };
    let mut s = Session::spawn(
        Command::new("/bin/bench").args(["--progress", "--size", "16", "disk"]),
        Some(size),
    )
    .unwrap();
    let deadline = Instant::after(Duration::from_secs(120));
    let mut text = String::new();
    let mut sent = false;
    while !s.output_closed() {
        let _ = s
            .output()
            .as_handle()
            .wait(signals::READABLE | signals::PEER_CLOSED, Some(deadline));
        check!(Instant::now() < deadline, "bench did not end: {text}");
        s.read_output(64 << 10, |b| text.push_str(&String::from_utf8_lossy(b)));
        if !sent && text.contains("G\tdisk\n") {
            // It asked to catch Ctrl-C before printing anything, so this is delivered.
            check_eq!(s.interrupt(), Interrupted::Delivered);
            sent = true;
        }
    }
    check!(sent, "the disk group never began: {text}");
    check_eq!(s.wait().unwrap(), 130);
    check!(text.contains("F\tdisk\tstopped\n"), "{text}");
    check!(text.trim_end().ends_with("\tstopped"), "{text}");
}
