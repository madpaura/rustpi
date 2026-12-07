//! Kernel paths: system calls, IPC, scheduling, thread and process start.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::hint::black_box;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_rt::abi::{ReadResult, signals};
use vibe_rt::channel::Channel;
use vibe_rt::process::Command;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, sys, thread};

use crate::{Opts, Report};

fn per_ns(t: Duration, n: u64) -> f64 {
    t.as_nanos() as f64 / n.max(1) as f64
}

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    let n = if o.quick { 20_000 } else { 500_000 };
    let t = Instant::now();
    for _ in 0..n {
        black_box(sys::nop());
    }
    r.add("sys", "null system call", per_ns(t.elapsed(), n), "ns");
    let t = Instant::now();
    for _ in 0..n {
        black_box(Instant::now());
    }
    r.add(
        "sys",
        "clock read (Instant::now)",
        per_ns(t.elapsed(), n),
        "ns",
    );
    if r.stop() {
        return Ok(());
    }

    let rounds = if o.quick { 1000 } else { 20_000 };
    r.add(
        "sys",
        "channel round trip, same CPU",
        rtt(0, 0, rounds)? / 1000.0,
        "us",
    );
    if o.cpus > 1 {
        r.add(
            "sys",
            "channel round trip, across CPUs",
            rtt(0, 1, rounds)? / 1000.0,
            "us",
        );
    }
    if r.stop() {
        return Ok(());
    }

    let switches = if o.quick { 2000 } else { 50_000 };
    r.add(
        "sys",
        "futex hand-off (block + wake + switch)",
        futex_handoff(switches)?,
        "ns",
    );
    r.add(
        "sys",
        "yield switch between 2 threads",
        yields(switches)?,
        "ns",
    );
    if r.stop() {
        return Ok(());
    }

    let k = if o.quick { 20 } else { 300 };
    let t = Instant::now();
    for _ in 0..k {
        let h = thread::spawn(|| black_box(1u32)).map_err(|e| format!("thread: {e:?}"))?;
        h.join().map_err(|e| format!("join: {e:?}"))?;
    }
    r.add(
        "sys",
        "thread start + join",
        per_ns(t.elapsed(), k) / 1000.0,
        "us",
    );

    let k = if o.quick { 5 } else { 50 };
    let t = Instant::now();
    for _ in 0..k {
        let p = Command::new("/bin/true")
            .spawn()
            .map_err(|e| format!("/bin/true: {e:?}"))?;
        p.wait().map_err(|e| format!("wait: {e:?}"))?;
    }
    r.add(
        "sys",
        "process start + exit + wait (/bin/true)",
        per_ns(t.elapsed(), k) / 1e6,
        "ms",
    );
    Ok(())
}

/// Blocks on `c` until a message is there, then reads it into `buf`.
fn recv(c: &Channel, buf: &mut [u8]) -> Result<(), String> {
    let h = c.as_handle().raw();
    let mut rr = ReadResult::default();
    loop {
        match sys::channel_read(h, buf, &mut [], &mut rr) {
            Ok(_) => return Ok(()),
            Err(vibe_rt::Error::SHOULD_WAIT) => {
                c.as_handle()
                    .wait(signals::READABLE | signals::PEER_CLOSED, None)
                    .map_err(|e| format!("wait: {e:?}"))?;
            }
            Err(e) => return Err(format!("read: {e:?}")),
        }
    }
}

/// Nanoseconds per 8-byte message round trip between threads pinned to `a` and `b`.
fn rtt(a: u32, b: u32, n: u64) -> Result<f64, String> {
    let (mine, theirs) = Channel::create().map_err(|e| format!("channel: {e:?}"))?;
    let echo = thread::Builder::new()
        .cpu(b)
        .spawn(move || {
            let mut buf = [0u8; 8];
            while recv(&theirs, &mut buf).is_ok() {
                if sys::channel_write(theirs.as_handle().raw(), &buf, &[]).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("thread: {e:?}"))?;
    let me = thread::Builder::new()
        .cpu(a)
        .spawn(move || -> Result<f64, String> {
            let h = mine.as_handle().raw();
            let mut buf = [0u8; 8];
            let mut round = |i: u64| -> Result<(), String> {
                sys::channel_write(h, &i.to_le_bytes(), &[]).map_err(|e| format!("{e:?}"))?;
                recv(&mine, &mut buf)
            };
            for i in 0..100 {
                round(i)?;
            }
            let t = Instant::now();
            for i in 0..n {
                round(i)?;
            }
            Ok(per_ns(t.elapsed(), n))
            // `mine` drops here: the echo thread sees PEER_CLOSED and ends.
        })
        .map_err(|e| format!("thread: {e:?}"))?;
    let res = me.join().map_err(|e| format!("join: {e:?}"))?;
    let _ = echo.join();
    res
}

/// Two threads on CPU 0 pass a token through a futex: nanoseconds per hand-off.
fn futex_handoff(n: u32) -> Result<f64, String> {
    let word = Arc::new(AtomicU32::new(0));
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
        .map_err(|e| format!("thread: {e:?}"))?;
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
        .map_err(|e| format!("thread: {e:?}"))?;
    let el = me.join().map_err(|e| format!("join: {e:?}"))?;
    let _ = other.join();
    Ok(per_ns(el, 2 * n as u64))
}

/// Two runnable threads on CPU 0 yielding to each other: nanoseconds per switch.
fn yields(n: u32) -> Result<f64, String> {
    let stop = Arc::new(AtomicU32::new(0));
    let s2 = stop.clone();
    let y = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            while s2.load(Ordering::Relaxed) == 0 {
                sys::thread_yield();
            }
        })
        .map_err(|e| format!("thread: {e:?}"))?;
    let me = thread::Builder::new()
        .cpu(0)
        .spawn(move || {
            let t = Instant::now();
            for _ in 0..n {
                sys::thread_yield();
            }
            t.elapsed()
        })
        .map_err(|e| format!("thread: {e:?}"));
    let el = me.and_then(|m| m.join().map_err(|e| format!("join: {e:?}")));
    stop.store(1, Ordering::Relaxed);
    let _ = y.join();
    Ok(per_ns(el?, 2 * n as u64))
}
