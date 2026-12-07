//! Memory: bandwidth with one and every core, and load latency by working-set size.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::hint::black_box;

use vibe_rt::time::Instant;

use crate::{Opts, Report, Rng, on_each_cpu, rate};

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    let min = o.min_time();
    // Two buffers of the requested size, but never more than a quarter of free memory.
    let free = vibe_rt::sysinfo::system().map_or(256 << 20, |i| i.free_ram as usize);
    let size = o.size.min(free / 8).max(1 << 20) & !0xfff;
    let src: Vec<u8> = (0..size).map(|i| (i * 31 + (i >> 12)) as u8).collect();
    let mut dst = vec![0u8; size];
    let mib = size >> 20;

    let copy = rate(min, || {
        dst.copy_from_slice(black_box(&src));
        black_box(&dst);
        size as u64
    });
    r.add(
        "mem",
        &format!("copy {mib} MiB, 1 core"),
        copy / 1e9,
        "GB/s",
    );
    let fill = rate(min, || {
        dst.fill(black_box(0x33));
        black_box(&dst);
        size as u64
    });
    r.add(
        "mem",
        &format!("fill {mib} MiB, 1 core"),
        fill / 1e9,
        "GB/s",
    );
    let read = rate(min, || {
        let mut s = [0u64; 4];
        for c in black_box(&src).as_chunks::<32>().0 {
            for k in 0..4 {
                s[k] =
                    s[k].wrapping_add(u64::from_le_bytes(c[k * 8..k * 8 + 8].try_into().unwrap()));
            }
        }
        black_box(s);
        size as u64
    });
    r.add(
        "mem",
        &format!("read {mib} MiB, 1 core"),
        read / 1e9,
        "GB/s",
    );
    drop(dst);
    drop(src);
    if r.stop() {
        return Ok(());
    }

    // Load latency: a chase through a random cycle, so every load waits for the last one and
    // the prefetcher cannot guess. 16 KiB fits the L1 of a Cortex-A53, 256 KiB its 512 KiB L2.
    let ram = if o.quick { 8 << 20 } else { size.max(32 << 20) };
    for (label, bytes) in [("L1", 16 << 10), ("L2", 256 << 10), ("RAM", ram)] {
        let ns = chase(bytes, if o.quick { 200_000 } else { 2_000_000 });
        r.add(
            "mem",
            &format!("load latency, {} KiB ({label})", bytes >> 10),
            ns,
            "ns",
        );
    }
    if r.stop() || o.cpus < 2 {
        return Ok(());
    }

    // Every core copying its own buffers: the memory system's total.
    let each = if o.quick { 2 << 20 } else { 16 << 20 };
    let per = on_each_cpu(o.cpus, move |_| {
        let s = vec![1u8; each];
        let mut d = vec![0u8; each];
        let t = Instant::now();
        let mut n = 0u64;
        while t.elapsed() < min {
            d.copy_from_slice(black_box(&s));
            black_box(&d);
            n += each as u64;
        }
        n as f64 / t.elapsed().as_secs_f64().max(1e-9)
    });
    let total: f64 = per.iter().sum();
    r.add(
        "mem",
        &format!("copy, {} cores together", per.len()),
        total / 1e9,
        "GB/s",
    );
    Ok(())
}

/// Nanoseconds per dependent load through a random cycle over `bytes` of memory.
fn chase(bytes: usize, steps: usize) -> f64 {
    let n = (bytes / core::mem::size_of::<u32>()).max(2);
    // Sattolo's algorithm: one cycle through every slot.
    let mut next: Vec<u32> = (0..n as u32).collect();
    let mut g = Rng::new(n as u64);
    for i in (1..n).rev() {
        let j = g.below(i);
        next.swap(i, j);
    }
    let mut p = 0u32;
    for _ in 0..n.min(steps) {
        p = next[p as usize]; // warm the caches and TLB
    }
    let t = Instant::now();
    for _ in 0..steps {
        p = next[black_box(p) as usize];
    }
    black_box(p);
    t.elapsed().as_nanos() as f64 / steps as f64
}
