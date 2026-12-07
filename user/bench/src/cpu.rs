//! One core on real work, then every core at once.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::hint::black_box;

use vibe_crypto::hash::{Hash, Sha256};
use vibe_flate::deflate::{Level, deflate_to_vec};
use vibe_flate::inflate::inflate_to_vec;

use crate::{Opts, Report, Rng, on_each_cpu, rate};

/// Text-like data (words from a small vocabulary), so compression has something to find.
pub fn text(len: usize) -> Vec<u8> {
    const WORDS: [&str; 16] = [
        "the ", "kernel ", "maps ", "a ", "page ", "for ", "each ", "window ", "and ", "sends ",
        "frames ", "to ", "display ", "while ", "rust ", "pi\n",
    ];
    let mut r = Rng::new(42);
    let mut v = Vec::with_capacity(len + 16);
    while v.len() < len {
        v.extend_from_slice(WORDS[r.below(WORDS.len())].as_bytes());
    }
    v.truncate(len);
    v
}

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    let min = o.min_time();
    let len = if o.quick { 256 << 10 } else { 1 << 20 };
    let data = text(len);

    let sha = rate(min, || {
        black_box(Sha256::digest(black_box(&data)));
        len as u64
    });
    r.add("cpu", "SHA-256, 1 core", sha / 1e6, "MB/s");
    if r.stop() {
        return Ok(());
    }

    let packed = deflate_to_vec(&data, Level::DEFAULT);
    let def = rate(min, || {
        black_box(deflate_to_vec(black_box(&data), Level::DEFAULT));
        len as u64
    });
    r.add("cpu", "deflate level 6 (input), 1 core", def / 1e6, "MB/s");
    let inf = rate(min, || {
        let (v, _) = inflate_to_vec(black_box(&packed), len + 1).unwrap_or_default();
        black_box(v.len()) as u64
    });
    r.add("cpu", "inflate (output), 1 core", inf / 1e6, "MB/s");
    r.note(
        "cpu",
        &format!(
            "deflate: {} KiB of text to {} KiB",
            len >> 10,
            packed.len() >> 10
        ),
    );
    if r.stop() {
        return Ok(());
    }

    // Sorting: branchy integer work and memory traffic in the caches.
    let n = if o.quick { 1 << 16 } else { 1 << 20 };
    let mut keys: Vec<u32> = {
        let mut g = Rng::new(7);
        (0..n).map(|_| g.next_u64() as u32).collect()
    };
    let orig = keys.clone();
    let sorted = rate(min, || {
        keys.copy_from_slice(&orig);
        keys.sort_unstable();
        black_box(keys[n / 2]);
        n as u64
    });
    r.add(
        "cpu",
        &format!("sort {}K u32 keys, 1 core", n >> 10),
        sorted / 1e6,
        "Mkeys/s",
    );

    // f32 multiply-add over L1-resident vectors (the AAC decoder's kind of work); eight
    // accumulators so the loop is not one long dependency chain.
    let a: Vec<f32> = (0..1024).map(|i| (i % 7) as f32 * 0.25 + 0.5).collect();
    let b: Vec<f32> = (0..1024).map(|i| (i % 5) as f32 * 0.125 + 1.0).collect();
    let flops = rate(min, || {
        let mut acc = [0f32; 8];
        for _ in 0..64 {
            for (x, y) in black_box(&a)
                .as_chunks::<8>()
                .0
                .iter()
                .zip(black_box(&b).as_chunks::<8>().0)
            {
                for k in 0..8 {
                    acc[k] += x[k] * y[k];
                }
            }
        }
        black_box(acc);
        2 * 1024 * 64
    });
    r.add("cpu", "f32 multiply-add, 1 core", flops / 1e9, "GFLOP/s");
    if r.stop() || o.cpus < 2 {
        return Ok(());
    }

    // Every core at once: the same SHA-256 per core.
    let per = on_each_cpu(o.cpus, move |_| {
        let d = vec![0x5au8; 256 << 10];
        let t = vibe_rt::time::Instant::now();
        let mut n = 0u64;
        while t.elapsed() < min {
            black_box(Sha256::digest(black_box(&d)));
            n += d.len() as u64;
        }
        n as f64 / t.elapsed().as_secs_f64().max(1e-9)
    });
    let total: f64 = per.iter().sum();
    r.add(
        "cpu",
        &format!("SHA-256, {} cores together", per.len()),
        total / 1e6,
        "MB/s",
    );
    r.add("cpu", "scaling over 1 core", total / sha.max(1.0), "x");
    Ok(())
}
