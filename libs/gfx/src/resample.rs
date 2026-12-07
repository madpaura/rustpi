//! Picture scaling for wallpapers and thumbnails: a source of `src` pixels made to **cover** a
//! `dst` surface (scaled by the larger of the two ratios, the overflow cropped evenly from both
//! sides), streamed row by row.
//!
//! Separable triangle filter whose width follows the scale: bilinear when enlarging, an
//! area-weighted average when reducing (a 4K photo to a 160-pixel thumbnail keeps no aliasing).
//! Works on premultiplied channels, so transparent edges do not bleed dark fringes. Memory: the
//! output, the per-axis weights and a ring of horizontally scaled rows as tall as the vertical
//! filter (a handful of rows) — never the source picture, so a decoder can feed it a picture of
//! any size as it decodes ([`Resampler::push_row`]).

use alloc::vec;
use alloc::vec::Vec;

use crate::math;
use crate::{Size, Surface, View};

/// One axis: for each output index, its source range and normalized weights.
struct Taps {
    /// First source index of each output index.
    first: Vec<u32>,
    /// Where each output index's weights start in `weights` (`len + 1` entries).
    at: Vec<u32>,
    weights: Vec<f32>,
}

impl Taps {
    /// `n_out` outputs over `n_src` sources at `scale` output pixels per source pixel,
    /// starting `offset` source pixels in (the crop).
    fn new(n_src: u32, n_out: u32, scale: f32, offset: f32) -> Taps {
        let r = (1.0 / scale).max(1.0);
        let mut t = Taps {
            first: Vec::with_capacity(n_out as usize),
            at: Vec::with_capacity(n_out as usize + 1),
            weights: Vec::new(),
        };
        t.at.push(0);
        let last = n_src as i64 - 1;
        for i in 0..n_out {
            let u = (i as f32 + 0.5) / scale + offset;
            let lo = (math::ceil(u - r - 0.5) as i64).clamp(0, last);
            let hi = (math::floor(u + r - 0.5) as i64).clamp(lo, last);
            let start = t.weights.len();
            let mut sum = 0.0;
            for j in lo..=hi {
                let w = (1.0 - ((j as f32 + 0.5 - u).abs() / r)).max(0.0);
                t.weights.push(w);
                sum += w;
            }
            if sum <= 0.0 {
                // Only at the edges of a tiny source: take the nearest pixel.
                for w in &mut t.weights[start..] {
                    *w = 0.0;
                }
                let near = (math::round(u - 0.5) as i64).clamp(lo, hi);
                t.weights[start + (near - lo) as usize] = 1.0;
                sum = 1.0;
            }
            for w in &mut t.weights[start..] {
                *w /= sum;
            }
            t.first.push(lo as u32);
            t.at.push(t.weights.len() as u32);
        }
        t
    }

    fn range(&self, i: usize) -> (usize, &[f32]) {
        (self.first[i] as usize, &self.weights[self.at[i] as usize..self.at[i + 1] as usize])
    }

    /// The last source index output `i` needs.
    fn last(&self, i: usize) -> usize {
        self.first[i] as usize + (self.at[i + 1] - self.at[i]) as usize - 1
    }

    /// The most sources any output needs.
    fn widest(&self) -> usize {
        self.at.windows(2).map(|w| (w[1] - w[0]) as usize).max().unwrap_or(1)
    }
}

#[inline(always)]
fn channels(p: u32) -> [f32; 4] {
    [(p >> 24) as f32, (p >> 16 & 0xff) as f32, (p >> 8 & 0xff) as f32, (p & 0xff) as f32]
}

#[inline(always)]
fn pack(c: [f32; 4]) -> u32 {
    let a = (c[0] + 0.5).clamp(0.0, 255.0) as u32;
    // Premultiplied: no colour channel above alpha (rounding could push one over).
    let ch = |v: f32| ((v + 0.5).clamp(0.0, 255.0) as u32).min(a);
    a << 24 | ch(c[1]) << 16 | ch(c[2]) << 8 | ch(c[3])
}

/// Scales a picture to cover a surface, fed one source row at a time, top to bottom.
pub struct Resampler {
    src: Size,
    dst: Size,
    h: Taps,
    v: Taps,
    /// Horizontally scaled rows, `dst.w` pixels each, by source row modulo `ring_rows`.
    ring: Vec<[f32; 4]>,
    ring_rows: usize,
    /// The source row as channels.
    line: Vec<[f32; 4]>,
    /// Source rows pushed so far.
    pushed: usize,
    /// Output rows done so far.
    done: usize,
    out: Surface<'static>,
}

impl Resampler {
    /// Covers `dst` with a `src`-sized picture (both at least 1 × 1; larger than
    /// [`crate::MAX_DIM`] is clamped).
    pub fn cover(src: Size, dst: Size) -> Resampler {
        let src = Size::new(src.w.clamp(1, crate::MAX_DIM), src.h.clamp(1, crate::MAX_DIM));
        let dst = Size::new(dst.w.clamp(1, crate::MAX_DIM), dst.h.clamp(1, crate::MAX_DIM));
        let scale = (dst.w as f32 / src.w as f32).max(dst.h as f32 / src.h as f32);
        let ox = (src.w as f32 - dst.w as f32 / scale) / 2.0;
        let oy = (src.h as f32 - dst.h as f32 / scale) / 2.0;
        let h = Taps::new(src.w as u32, dst.w as u32, scale, ox);
        let v = Taps::new(src.h as u32, dst.h as u32, scale, oy);
        let ring_rows = v.widest();
        Resampler {
            src,
            dst,
            h,
            v,
            ring: vec![[0.0; 4]; ring_rows * dst.w as usize],
            ring_rows,
            line: vec![[0.0; 4]; src.w as usize],
            pushed: 0,
            done: 0,
            out: Surface::new(dst.w, dst.h),
        }
    }

    /// The next source row (`src.w` pixels, premultiplied `0xAARRGGBB`; a shorter row is
    /// padded with transparency, extra rows are ignored).
    pub fn push_row(&mut self, row: &[u32]) {
        let j = self.pushed;
        if j >= self.src.h as usize {
            return;
        }
        self.pushed += 1;
        // Rows above the crop (or between the needs of two output rows when reducing a lot)
        // need no horizontal pass.
        let needed = self.done < self.dst.h as usize && j >= self.v.first[self.done] as usize;
        if needed {
            for (d, &p) in self.line.iter_mut().zip(row.iter().chain(core::iter::repeat(&0))) {
                *d = channels(p);
            }
            let w = self.dst.w as usize;
            let slot = (j % self.ring_rows) * w;
            for x in 0..w {
                let (first, ws) = self.h.range(x);
                let mut acc = [0.0f32; 4];
                for (k, &wt) in ws.iter().enumerate() {
                    let s = self.line[first + k];
                    for c in 0..4 {
                        acc[c] += wt * s[c];
                    }
                }
                self.ring[slot + x] = acc;
            }
        }
        while self.done < self.dst.h as usize && self.v.last(self.done) <= j {
            self.emit_row(self.done);
            self.done += 1;
        }
    }

    fn emit_row(&mut self, y: usize) {
        let w = self.dst.w as usize;
        let (first, ws) = self.v.range(y);
        let stride = self.out.stride();
        let out = &mut self.out.pixels_mut()[y * stride..y * stride + w];
        for (x, o) in out.iter_mut().enumerate() {
            let mut acc = [0.0f32; 4];
            for (k, &wt) in ws.iter().enumerate() {
                let s = self.ring[((first + k) % self.ring_rows) * w + x];
                for c in 0..4 {
                    acc[c] += wt * s[c];
                }
            }
            *o = pack(acc);
        }
    }

    /// The scaled picture (rows never pushed stay transparent).
    pub fn finish(self) -> Surface<'static> {
        self.out
    }
}

/// `src` scaled to cover a `dst`-sized surface.
pub fn cover(src: &View<'_>, dst: Size) -> Surface<'static> {
    let s = Size::new(src.width(), src.height());
    let mut r = Resampler::cover(s, dst);
    for y in 0..s.h {
        r.push_row(src.row(y, 0, s.w));
    }
    r.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: i32, h: i32, p: u32) -> Surface<'static> {
        let mut s = Surface::new(w, h);
        s.pixels_mut().fill(p);
        s
    }

    #[test]
    fn a_solid_colour_stays_solid() {
        for (sw, sh, dw, dh) in [(1, 1, 7, 5), (3840, 4, 160, 1), (100, 100, 30, 60), (5, 3, 1920, 1080), (640, 480, 640, 480)] {
            let s = solid(sw, sh, 0xff20_8040);
            let out = cover(&s.view(), Size::new(dw, dh));
            assert_eq!(out.size(), Size::new(dw, dh));
            assert!(out.pixels().iter().all(|&p| p == 0xff20_8040), "{sw}x{sh} -> {dw}x{dh}");
        }
    }

    #[test]
    fn same_size_is_identity() {
        let mut s = Surface::new(9, 7);
        for (i, p) in s.pixels_mut().iter_mut().enumerate() {
            let v = (i * 29 % 256) as u32;
            *p = 0xff00_0000 | v << 16 | (255 - v) << 8 | (v / 2);
        }
        assert_eq!(cover(&s.view(), Size::new(9, 7)).pixels(), s.pixels());
    }

    #[test]
    fn cover_crops_the_overflow_evenly() {
        // 4:3 onto 16:9 crops top and bottom: the left/right halves keep their colours, the
        // top band (red, the first fifth) is cut off.
        let mut s = Surface::new(400, 300);
        for y in 0..300 {
            for x in 0..400 {
                let p = if y < 30 { 0xffff_0000 } else if x < 200 { 0xff00_00ff } else { 0xff00_ff00 };
                s.pixels_mut()[y * 400 + x] = p;
            }
        }
        let out = cover(&s.view(), Size::new(160, 90));
        assert_eq!(out.pixel(5, 0), Some(0xff00_00ff));
        assert_eq!(out.pixel(150, 89), Some(0xff00_ff00));
        assert!(!out.pixels().contains(&0xffff_0000));
    }

    #[test]
    fn reducing_averages_areas() {
        // A 1-pixel checkerboard reduced 4x is a flat grey, not a moire.
        let mut s = Surface::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                s.pixels_mut()[y * 64 + x] = if (x + y) % 2 == 0 { 0xffff_ffff } else { 0xff00_0000 };
            }
        }
        let out = cover(&s.view(), Size::new(16, 16));
        for &p in out.pixels() {
            let g = p & 0xff;
            assert!((120..=135).contains(&g), "{p:08x}");
        }
    }

    #[test]
    fn premultiplied_stays_valid() {
        let mut s = Surface::new(10, 10);
        for (i, p) in s.pixels_mut().iter_mut().enumerate() {
            *p = if i % 3 == 0 { 0 } else { 0x80ff_ffff & 0x8080_8080 };
        }
        for p in cover(&s.view(), Size::new(23, 17)).pixels() {
            let a = p >> 24;
            assert!((p >> 16 & 0xff) <= a && (p >> 8 & 0xff) <= a && (p & 0xff) <= a, "{p:08x}");
        }
    }

    #[test]
    fn streaming_needs_only_a_few_rows() {
        let r = Resampler::cover(Size::new(3840, 2160), Size::new(1920, 1080));
        assert!(r.ring_rows <= 5, "{}", r.ring_rows);
        let r = Resampler::cover(Size::new(3840, 2160), Size::new(160, 90));
        assert!(r.ring_rows <= 50, "{}", r.ring_rows);
    }
}
