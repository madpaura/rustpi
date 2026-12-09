//! "Ember": warm layered bands (wine, crimson, coral, orange) flowing across the screen under
//! a low glow, like dunes at the end of the day. Each band is the region under a slow wave; a
//! band darkens where it slips behind the next one and catches a thin rim of light on its
//! edge; a faint grain keeps the long gradients from banding. Drawn pixel by pixel once per
//! size and theme: one pass, a few multiply-adds per pixel and layer.

use alloc::vec::Vec;
use vibe_gfx::{Filter, Size, Surface};

/// sin(x) without libm: range-reduced to [-π, π], then a 9th-order odd polynomial (error
/// below 4e-6, far finer than a pixel here).
fn sin(x: f32) -> f32 {
    use core::f32::consts::{PI, TAU};
    let mut x = x % TAU;
    if x > PI {
        x -= TAU;
    } else if x < -PI {
        x += TAU;
    }
    // Fold into [-π/2, π/2], where the series converges fast.
    if x > PI / 2.0 {
        x = PI - x;
    } else if x < -PI / 2.0 {
        x = -PI - x;
    }
    let x2 = x * x;
    x * (1.0 + x2 * (-1.0 / 6.0 + x2 * (1.0 / 120.0 + x2 * (-1.0 / 5040.0 + x2 / 362_880.0))))
}

/// One band: its edge is `base + Σ amp·sin(freq·u + phase)` (fractions of the height, `u` the
/// x position from 0 to 1); its colour goes from `top` at the edge to `bottom` lower down.
struct Band {
    base: f32,
    waves: [(f32, f32, f32); 3],
    top: [f32; 3],
    bottom: [f32; 3],
    /// How far below the edge (fraction of the height) the colour reaches `bottom`.
    depth: f32,
}

const fn rgb(c: u32) -> [f32; 3] {
    [((c >> 16) & 0xff) as f32, ((c >> 8) & 0xff) as f32, (c & 0xff) as f32]
}

/// Back to front.
fn bands() -> [Band; 5] {
    [
        Band { base: 0.34, waves: [(0.07, 1.1, 0.4), (0.03, 2.7, 1.9), (0.012, 6.1, 0.3)], top: rgb(0xC2265A), bottom: rgb(0x6A0D35), depth: 0.45 },
        Band { base: 0.47, waves: [(0.09, 0.9, 2.6), (0.035, 2.3, 0.2), (0.01, 5.3, 1.1)], top: rgb(0xE5413F), bottom: rgb(0x8E1426), depth: 0.40 },
        Band { base: 0.60, waves: [(0.08, 1.3, 4.1), (0.03, 3.1, 2.2), (0.012, 7.0, 0.8)], top: rgb(0xFF7A4A), bottom: rgb(0xC0331F), depth: 0.35 },
        Band { base: 0.73, waves: [(0.07, 1.0, 1.2), (0.028, 2.9, 3.3), (0.01, 6.6, 2.0)], top: rgb(0xF2504A), bottom: rgb(0x9A1530), depth: 0.30 },
        Band { base: 0.86, waves: [(0.06, 1.2, 5.0), (0.025, 2.5, 0.9), (0.01, 5.9, 2.8)], top: rgb(0xB51D44), bottom: rgb(0x4C0820), depth: 0.22 },
    ]
}

fn edge(b: &Band, u: f32) -> f32 {
    b.base + b.waves.iter().map(|&(a, f, p)| a * sin(f * core::f32::consts::TAU * u + p)).sum::<f32>()
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// A small integer hash for the grain (the same picture every time).
fn hash(x: u32, y: u32) -> u32 {
    let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^ (h >> 12)
}

/// Ember at `size`; the dark version is deeper and quieter. The picture is all smooth
/// shapes, so it is drawn at half the size and scaled up (a quarter of the work); the grain is
/// added at full size, where it belongs.
pub fn render(size: Size, dark: bool) -> Surface<'static> {
    let half = Size::new((size.w + 1) / 2, (size.h + 1) / 2);
    let small = draw(half, dark);
    let mut s = Surface::new(size.w, size.h);
    let full = s.bounds();
    s.canvas().blit_scaled(&small.view(), small.bounds(), full, Filter::Bilinear);
    let (w, stride) = (size.w.max(0) as usize, s.stride());
    for (y, row) in s.pixels_mut().chunks_mut(stride.max(1)).enumerate() {
        for (x, p) in row[..w].iter_mut().enumerate() {
            // ±2 levels, the same in every channel (grain, not colour noise).
            let n = (hash(x as u32, y as u32) % 5) as i32 - 2;
            let ch = |k: u32| ((((*p >> k) & 0xff) as i32 + n).clamp(0, 255) as u32) << k;
            *p = 0xff00_0000 | ch(16) | ch(8) | ch(0);
        }
    }
    s
}

/// The picture itself at `size`, without grain.
fn draw(size: Size, dark: bool) -> Surface<'static> {
    let mut s = Surface::new(size.w, size.h);
    let (w, h) = (size.w.max(1), size.h.max(1));
    let (wf, hf) = (w as f32, h as f32);
    let bands = bands();
    // Each band's edge per column, in pixels.
    let edges: Vec<Vec<f32>> = bands.iter().map(|b| (0..w).map(|x| edge(b, (x as f32 + 0.5) / wf) * hf).collect()).collect();
    let (sky_top, sky_bottom) = (rgb(0x3A0A24), rgb(0x9C1F3A));
    // The glow: low, right of centre.
    let (gx, gy, gr) = (wf * 0.64, hf * 0.42, wf.max(hf) * 0.42);
    let glow = rgb(0xFF9A5C);
    let (shade, rim) = (hf * 0.05, hf * 0.006);
    let dim = if dark { 0.55 } else { 1.0 };
    let stride = s.stride();
    let px = s.pixels_mut();
    for y in 0..h {
        let yf = y as f32 + 0.5;
        let row = &mut px[y as usize * stride..y as usize * stride + w as usize];
        for (x, out) in row.iter_mut().enumerate() {
            // Only the frontmost band covering the pixel whole is seen, plus any band whose
            // edge crosses the pixel (antialiasing): start from it, not from the sky.
            let full = (0..bands.len()).rev().find(|&k| yf - edges[k][x] >= 0.5);
            let band = |k: usize| {
                let (b, e) = (&bands[k], edges[k][x]);
                let t = ((yf - e) / (b.depth * hf)).clamp(0.0, 1.0);
                let mut bc = mix(b.top, b.bottom, t * (2.0 - t));
                // Light on the edge, fading within a few pixels.
                let r = (yf - e).max(0.0) / rim;
                if r < 12.0 {
                    bc = mix(bc, [255.0, 214.0, 190.0], 0.32 / (1.0 + r * r));
                }
                // Shade where the next band passes in front, just above its edge.
                if let Some(next) = edges.get(k + 1) {
                    let d = (next[x] - yf).max(0.0) / shade;
                    if d < 8.0 {
                        bc = mix(bc, [40.0, 0.0, 12.0], 0.38 / (1.0 + d * d));
                    }
                }
                bc
            };
            let mut c = match full {
                Some(k) => band(k),
                None => {
                    let sky = mix(sky_top, sky_bottom, (yf / hf).min(1.0));
                    let (dx, dy) = ((x as f32 + 0.5 - gx) / gr, (yf - gy) / (gr * 0.7));
                    let g = (1.0 - (dx * dx + dy * dy)).max(0.0);
                    mix(sky, glow, g * g * 0.55)
                }
            };
            for (k, e) in edges.iter().enumerate().skip(full.map_or(0, |k| k + 1)) {
                let cover = (yf - e[x] + 0.5).clamp(0.0, 1.0);
                if cover > 0.0 {
                    c = mix(c, band(k), cover);
                }
            }
            let ch = |v: f32| ((v * dim + 0.5).clamp(0.0, 255.0)) as u32;
            *out = 0xff00_0000 | ch(c[0]) << 16 | ch(c[1]) << 8 | ch(c[2]);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_is_accurate() {
        for k in -40..=40 {
            let x = k as f32 * 0.37;
            let want = vibe_gfx::Transform::rotate(x).apply(vibe_gfx::PointF::new(1.0, 0.0)).y;
            assert!((sin(x) - want).abs() < 1e-4, "sin({x}) = {} vs {want}", sin(x));
        }
    }

    #[test]
    fn warm_opaque_and_darker_at_night() {
        let size = Size::new(320, 200);
        let day = render(size, false);
        let night = render(size, true);
        let lum = |s: &Surface<'_>| s.pixels().iter().map(|p| ((p >> 16) & 0xff) + ((p >> 8) & 0xff) + (p & 0xff)).sum::<u32>();
        assert!(day.pixels().iter().all(|p| p >> 24 == 0xff));
        assert!(lum(&night) < lum(&day) * 7 / 10);
        // Warm: red dominates on average.
        let (r, b) = day.pixels().iter().fold((0u64, 0u64), |(r, b), p| (r + ((p >> 16) & 0xff) as u64, b + (p & 0xff) as u64));
        assert!(r > 2 * b, "{r} {b}");
    }
}
