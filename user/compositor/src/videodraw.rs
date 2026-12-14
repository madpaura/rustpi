//! Videos the display could not put on a plane (its budget: the Raspberry Pi's HVS fetches
//! only so much per output line), drawn by the compositor instead of left black.
//!
//! The kernel places planes from the top down and stops at the first that does not fit, so
//! the ones left out are the lowest of the list it was given (after its stable sort by
//! `VIDEO_ABOVE`). Each frame, after the engine has drawn the windows (whose video areas are
//! transparent holes), [`draw`] fills the not-opaque pixels of each such video's area from its
//! current picture: nearest-neighbour scaling, limited-range BT.601/BT.709 to RGB, the client's
//! translucent controls (premultiplied) kept over it. A picture is `VC_BUFFER` memory, which
//! this process sees uncached: each source row used is copied once into a cached row buffer
//! (wide sequential reads) before its pixels are picked. (The Amlogic boards' NV12 pictures
//! are ordinary cached memory and take the same path.)

use alloc::vec::Vec;

use vibe_rt::abi::vm;
use vibe_rt::vmo::Mapping;
use vibe_wm::ClientId;

use crate::clients::VideoBuffer;

/// A video drawn here this frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fallback {
    pub client: ClientId,
    pub window: u32,
    pub index: u8,
    pub dst: vibe_gfx::Rect,
    pub crop: vibe_gfx::Rect,
    /// The areas of the videos above it (windows higher in the stack): their transparent
    /// pixels are theirs, not this video's (a fullscreen video over it, say).
    pub above: Vec<vibe_gfx::Rect>,
}

/// Copies `out.len()` bytes from `src`, memory this process sees uncached (normal
/// non-cacheable): every load waits for memory. Measured on the Pi 4: about 50 MB/s with the
/// plain copy's 8-byte loads; NEON's 64-byte loads were three times slower. This is what a
/// video drawn here costs: a row of a 1080p picture's three planes, about 75 us.
///
/// # Safety
/// `src..src + out.len()` must be readable.
unsafe fn copy_uncached(out: &mut [u8], src: *const u8) {
    // SAFETY: the caller vouches for `src`; `out` is ours.
    unsafe { core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), out.len()) };
}

/// Maps `b` (read only) for drawing; `None` if it cannot be.
pub fn map(b: &VideoBuffer) -> Option<Mapping> {
    let size = b.vmo.info().ok()?.size as usize;
    b.vmo.map(0, size, vm::READ).ok()
}

/// Draws `f` (crop of the picture in `b`, mapped at `m`) into `fb` (`stride` pixels a row,
/// `w x h`), only where the framebuffer is not opaque. `rows`: scratch, kept between calls.
pub fn draw(
    fb: &mut [u32],
    stride: usize,
    (w, h): (i32, i32),
    f: &Fallback,
    b: &VideoBuffer,
    m: &Mapping,
    rows: &mut Vec<u8>,
) {
    let dst = f.dst.intersect(&vibe_gfx::Rect::new(0, 0, w, h));
    let c = f.crop;
    if dst.w <= 0 || dst.h <= 0 || c.w <= 0 || c.h <= 0 {
        return;
    }
    let len = m.len();
    let base = m.as_ptr();
    // Limited range: Y 16..235, Cb/Cr 16..240, in 1/256 fixed point.
    let (rv, gu, gv, bu) = if b.bt709 {
        (459, 55, 136, 541)
    } else {
        (409, 100, 208, 516)
    };
    let (cw, cx) = (c.w as usize, c.x as usize);
    let half = cw / 2 + 1;
    rows.resize(cw + 2 * half, 0);
    let (ry, rest) = rows.split_at_mut(cw);
    let (ru, rv_row) = rest.split_at_mut(half);
    let src = |plane: usize, row: usize, x0: usize, out: &mut [u8]| {
        let off = b.offsets[plane] as usize + row * b.pitches[plane] as usize + x0;
        if off + out.len() <= len {
            // SAFETY: `off + out.len()` is inside the mapping (checked); the decoder may be
            // writing other pictures of the buffer pool meanwhile, never this one while it is
            // the window's current picture (the client keeps it until a newer one is shown).
            unsafe { copy_uncached(out, base.add(off)) };
        }
    };
    let mut last_sy = usize::MAX;
    let mut seg = Vec::new();
    let mut above: Vec<vibe_gfx::Rect> = Vec::with_capacity(f.above.len());
    for y in dst.y..dst.bottom() {
        let sy = c.y as usize + (y - f.dst.y) as usize * c.h as usize / f.dst.h.max(1) as usize;
        let row = &mut fb[y as usize * stride..y as usize * stride + w as usize];
        // The areas above it that cross this row.
        above.clear();
        above.extend(
            f.above
                .iter()
                .filter(|r| y >= r.y && y < r.bottom())
                .copied(),
        );
        // Only rows with a pixel of this video to draw need the picture (reading it is the
        // expensive part: a covered video reads nothing).
        let mine = |x: i32| {
            row[x as usize] >> 24 != 0xff && !above.iter().any(|r| x >= r.x && x < r.right())
        };
        if !(dst.x..dst.right()).any(mine) {
            continue;
        }
        if sy != last_sy {
            if b.format == vibe_proto::VIDEO_I420 {
                src(0, sy, cx, ry);
                src(1, sy / 2, cx / 2, ru);
                src(2, sy / 2, cx / 2, rv_row);
            } else if b.format == vibe_proto::VIDEO_NV12 {
                // Y, then one plane of Cb, Cr pairs: the pairs from the one holding `cx`.
                src(0, sy, cx, ry);
                seg.clear();
                seg.resize(2 * half, 0);
                src(1, sy / 2, cx & !1, &mut seg[..]);
                for (j, (u, v)) in ru.iter_mut().zip(rv_row.iter_mut()).enumerate() {
                    *u = seg[2 * j];
                    *v = seg[2 * j + 1];
                }
            } else {
                let sand = Sand {
                    base,
                    len,
                    col_bytes: b.pitches[0] as usize * 128,
                    ten: b.format == vibe_proto::VIDEO_SAND10,
                };
                sand.row(b.offsets[0] as usize, sy, cx, ry, None, &mut seg);
                sand.row(
                    b.offsets[1] as usize,
                    sy / 2,
                    cx,
                    ru,
                    Some(rv_row),
                    &mut seg,
                );
            }
            last_sy = sy;
        }
        for x in dst.x..dst.right() {
            let p = row[x as usize];
            let a = p >> 24;
            if a == 0xff || above.iter().any(|r| x >= r.x && x < r.right()) {
                continue;
            }
            let sx = (x - f.dst.x) as usize * cw / f.dst.w.max(1) as usize;
            let yy = (ry[sx.min(cw - 1)] as i32 - 16) * 298;
            let u = ru[(sx / 2).min(half - 1)] as i32 - 128;
            let v = rv_row[(sx / 2).min(half - 1)] as i32 - 128;
            let clamp = |c: i32| ((c + 128) >> 8).clamp(0, 255) as u32;
            let r = clamp(yy + rv * v);
            let g = clamp(yy - gu * u - gv * v);
            let bl = clamp(yy + bu * u);
            // The client's pixel (premultiplied) over the picture.
            let k = 255 - a;
            let ch = |s: u32, shift: u32| ((p >> shift) & 0xff) + s * k / 255;
            row[x as usize] = 0xff00_0000 | ch(r, 16) << 16 | ch(g, 8) << 8 | ch(bl, 0);
        }
    }
}

/// A SAND picture as the compositor sees it (uncached memory): 128-byte columns of
/// `col_bytes` each, 8-bit samples or three 10-bit ones per word.
struct Sand {
    base: *const u8,
    len: usize,
    col_bytes: usize,
    ten: bool,
}

impl Sand {
    /// Row `row` of the rows starting at `off` (in each column), from pixel `x0`: luma samples
    /// into `a`, or (with `b`) interleaved chroma samples, U into `a` and V into `b`, as 8-bit
    /// values. The columns the row crosses are copied into `seg` first (one bulk read each).
    fn row(
        &self,
        off: usize,
        row: usize,
        x0: usize,
        a: &mut [u8],
        b: Option<&mut [u8]>,
        seg: &mut Vec<u8>,
    ) {
        let per_col = if self.ten { 96 } else { 128 };
        // Samples along the row: luma one per pixel; chroma U V U V... (two per pair).
        let (first, count) = match &b {
            None => (x0, a.len()),
            Some(_) => (x0 & !1, 2 * a.len()),
        };
        if count == 0 {
            return;
        }
        let (c0, c1) = (first / per_col, (first + count - 1) / per_col);
        seg.resize((c1 - c0 + 1) * 128, 0);
        for (i, c) in (c0..=c1).enumerate() {
            let at = c * self.col_bytes + off + row * 128;
            if at + 128 <= self.len {
                // SAFETY: `at + 128` is inside the mapping (checked); see `draw` for who else
                // writes the picture.
                unsafe { copy_uncached(&mut seg[i * 128..(i + 1) * 128], self.base.add(at)) };
            }
        }
        let sample = |i: usize| -> u8 {
            let (c, k) = (i / per_col - c0, i % per_col);
            if self.ten {
                let w = &seg[c * 128 + (k / 3) * 4..][..4];
                let w = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                (((w >> (10 * (k % 3))) & 0x3ff) >> 2) as u8
            } else {
                seg[c * 128 + k]
            }
        };
        match b {
            None => {
                for (j, o) in a.iter_mut().enumerate() {
                    *o = sample(first + j);
                }
            }
            Some(b) => {
                for (j, (u, v)) in a.iter_mut().zip(b.iter_mut()).enumerate() {
                    *u = sample(first + 2 * j);
                    *v = sample(first + 2 * j + 1);
                }
            }
        }
    }
}
