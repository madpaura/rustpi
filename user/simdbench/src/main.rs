//! gfxbench: the graphics row kernels, scalar against NEON, on full 1920x1080 frames.
//!
//! First checks that the NEON kernels give exactly the scalar results (random premultiplied
//! rows), then times each kernel both ways and prints megapixels per second and the speedup.
//! `gfxbench [FRAMES]` (default 20 frames per measurement).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_gfx::kernels as k;
use vibe_rt::cli::Io;
use vibe_rt::process;
use vibe_rt::time::Instant;

vibe_rt::entry!(main);

/// A row kernel: (dst, src, mask, color, use NEON).
type Kernel = fn(&mut [u32], &[u32], &[u8], u32, bool);

const W: usize = 1920;
const H: usize = 1080;

/// Premultiplied pixels with mixed alpha (no all-opaque or all-transparent groups, so the
/// kernels' shortcuts do not hide the blending).
fn pixels(seed: u32) -> Vec<u32> {
    let mut s = seed;
    (0..W * H)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let a = 64 + (s >> 24) % 160;
            let ch = |v: u32| (v & 0xff) * a / 255;
            a << 24 | ch(s >> 16) << 16 | ch(s >> 8) << 8 | ch(s)
        })
        .collect()
}

fn main() -> i32 {
    let mut io = Io::take();
    let frames: u32 = process::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(20)
        .max(1);
    let _ = writeln!(
        io.out,
        "gfxbench: NEON {}",
        if k::NEON {
            "built in"
        } else {
            "not available (scalar only)"
        }
    );
    io.out.flush();
    match k::neon_check(2000) {
        Ok(()) => {
            let _ = writeln!(
                io.out,
                "gfxbench: check: NEON == scalar on 2000 random rows"
            );
        }
        Err(e) => {
            let _ = writeln!(io.out, "gfxbench: check FAILED: {e}");
            return 1;
        }
    }
    io.out.flush();
    let src = pixels(1);
    let base = pixels(2);
    let mask: Vec<u8> = (0..W * H).map(|i| (i * 37 % 251) as u8).collect();
    let mut dst = vec![0u32; W * H];
    let color = 0xC0_A0_3C_28u32; // translucent
    let kernels: [(&str, Kernel); 5] = [
        ("blend over (windows)", |d, s, _, _, n| {
            k::blend_over_span_with(d, s, n)
        }),
        ("blend over, 50% opacity", |d, s, _, _, n| {
            k::blend_over_opacity_span_with(d, s, 128, n)
        }),
        ("solid translucent fill", |d, _, _, c, n| {
            k::blend_solid_with(d, c, n)
        }),
        ("text/mask, translucent", |d, _, m, c, n| {
            k::blend_mask_span_with(d, m, c, n)
        }),
        ("text/mask, opaque", |d, _, m, _, n| {
            k::blend_mask_span_with(d, m, 0xFF_DE_33_25, n)
        }),
    ];
    // Full frames (memory bound), then a 256x128 area that stays in the L2 cache (512 KiB),
    // repeated so the work matches (compute bound: what most drawing is).
    for (label, rows, cols, reps) in [
        ("frame", H, W, frames as usize),
        ("in-cache", 128, 256, frames as usize * 63),
    ] {
        let _ = writeln!(io.out, "gfxbench --- {label} ({cols}x{rows}) ---");
        for (name, f) in kernels {
            let mut rate = [0f64; 2];
            for (i, neon) in [false, true].into_iter().enumerate() {
                if neon && !k::NEON {
                    continue;
                }
                dst.copy_from_slice(&base);
                let t = Instant::now();
                for _ in 0..reps {
                    for y in 0..rows {
                        let r = y * W..y * W + cols;
                        f(&mut dst[r.clone()], &src[r.clone()], &mask[r], color, neon);
                    }
                }
                let s = t.elapsed().as_secs_f64().max(1e-9);
                rate[i] = (rows * cols) as f64 * reps as f64 / s / 1e6;
            }
            let _ = writeln!(
                io.out,
                "gfxbench {:<26} scalar {:>7.1} Mpx/s   NEON {:>7.1} Mpx/s   {:.2}x",
                name,
                rate[0],
                rate[1],
                if rate[0] > 0.0 {
                    rate[1] / rate[0]
                } else {
                    0.0
                }
            );
            io.out.flush();
        }
    }
    0
}
