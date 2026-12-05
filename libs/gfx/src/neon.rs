//! NEON versions of the row kernels in [`crate::span`] (aarch64 with NEON: vibeOS programs).
//!
//! Sixteen pixels at a time: `vld4q_u8` splits them into B, G, R and A planes, the blend is done
//! per plane on 8-bit lanes widened to 16 bits for the products, `vst4q_u8` interleaves them
//! back. The arithmetic is exactly [`crate::color::mul_alpha`]'s (`p = x·a + 128`,
//! `(p + (p >> 8)) >> 8`), and premultiplied pixels never carry between channels, so the results
//! are bit-identical to the scalar kernels for every valid (premultiplied) input; the leftover
//! pixels of a row (fewer than 16) go through the scalar code. `check` compares both on random
//! premultiplied data (run by `/bin/gfxbench` and the userspace tests).

use core::arch::aarch64::*;

/// Pixels per NEON step.
pub(crate) const LANES: usize = 16;

/// `x · a / 255` per lane, rounded exactly as `mul_alpha`.
#[inline]
#[target_feature(enable = "neon")]
fn mul8(x: uint8x16_t, a: uint8x16_t) -> uint8x16_t {
    #[inline]
    #[target_feature(enable = "neon")]
    fn div255(p: uint16x8_t) -> uint8x8_t {
        let q = vaddq_u16(p, vdupq_n_u16(128));
        vshrn_n_u16::<8>(vsraq_n_u16::<8>(q, q))
    }
    let lo = div255(vmull_u8(vget_low_u8(x), vget_low_u8(a)));
    let hi = div255(vmull_high_u8(x, a));
    vcombine_u8(lo, hi)
}

#[inline]
#[target_feature(enable = "neon")]
fn load(p: &[u32]) -> uint8x16x4_t {
    debug_assert!(p.len() >= LANES);
    // SAFETY: `p` holds at least 16 pixels (64 bytes); `vld4q_u8` has no alignment requirement.
    unsafe { vld4q_u8(p.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "neon")]
fn store(p: &mut [u32], v: uint8x16x4_t) {
    debug_assert!(p.len() >= LANES);
    // SAFETY: as `load`, for writing 64 bytes into `p`.
    unsafe { vst4q_u8(p.as_mut_ptr().cast(), v) }
}

/// `d = s + d · (255 - s.a)` on planes.
#[inline]
#[target_feature(enable = "neon")]
fn over(d: uint8x16x4_t, s: uint8x16x4_t) -> uint8x16x4_t {
    let ia = vmvnq_u8(s.3);
    uint8x16x4_t(
        vaddq_u8(s.0, mul8(d.0, ia)),
        vaddq_u8(s.1, mul8(d.1, ia)),
        vaddq_u8(s.2, mul8(d.2, ia)),
        vaddq_u8(s.3, mul8(d.3, ia)),
    )
}

/// Planes of one color repeated.
#[inline]
#[target_feature(enable = "neon")]
fn splat(c: u32) -> uint8x16x4_t {
    uint8x16x4_t(
        vdupq_n_u8(c as u8),
        vdupq_n_u8((c >> 8) as u8),
        vdupq_n_u8((c >> 16) as u8),
        vdupq_n_u8((c >> 24) as u8),
    )
}

/// Source-over of `src` onto `dst`, whole 16-pixel groups; returns how many pixels it did.
#[target_feature(enable = "neon")]
pub(crate) fn blend_over(dst: &mut [u32], src: &[u32]) -> usize {
    let n = dst.len().min(src.len()) / LANES * LANES;
    for (d, s) in dst[..n]
        .as_chunks_mut::<LANES>()
        .0
        .iter_mut()
        .zip(src[..n].as_chunks::<LANES>().0.iter())
    {
        let v = over(load(d), load(s));
        store(d, v);
    }
    n
}

/// Source-over of `src` scaled by `opacity` onto `dst` (whole groups; returns pixels done).
#[target_feature(enable = "neon")]
pub(crate) fn blend_over_opacity(dst: &mut [u32], src: &[u32], opacity: u32) -> usize {
    let n = dst.len().min(src.len()) / LANES * LANES;
    let op = vdupq_n_u8(opacity as u8);
    for (d, s) in dst[..n]
        .as_chunks_mut::<LANES>()
        .0
        .iter_mut()
        .zip(src[..n].as_chunks::<LANES>().0.iter())
    {
        let s = load(s);
        let s = uint8x16x4_t(mul8(s.0, op), mul8(s.1, op), mul8(s.2, op), mul8(s.3, op));
        let v = over(load(d), s);
        store(d, v);
    }
    n
}

/// Source-over of a solid translucent color (whole groups; returns pixels done).
#[target_feature(enable = "neon")]
pub(crate) fn blend_solid(dst: &mut [u32], c: u32) -> usize {
    let n = dst.len() / LANES * LANES;
    let s = splat(c);
    for d in dst[..n].as_chunks_mut::<LANES>().0.iter_mut() {
        let v = over(load(d), s);
        store(d, v);
    }
    n
}

/// Color `c` through an 8-bit coverage mask, as `span::blend_mask_span` (whole groups; returns
/// pixels done). `opaque`: `c` is opaque, so the destination keeps `255 - m` (the scalar
/// kernel's two cases, kept apart so both stay bit-identical).
#[target_feature(enable = "neon")]
pub(crate) fn blend_mask(dst: &mut [u32], mask: &[u8], c: u32, opaque: bool) -> usize {
    let n = dst.len().min(mask.len()) / LANES * LANES;
    let col = splat(c);
    for (d, m) in dst[..n]
        .as_chunks_mut::<LANES>()
        .0
        .iter_mut()
        .zip(mask[..n].as_chunks::<LANES>().0.iter())
    {
        // SAFETY: `m` holds exactly 16 bytes.
        let mv = unsafe { vld1q_u8(m.as_ptr()) };
        let s = uint8x16x4_t(
            mul8(col.0, mv),
            mul8(col.1, mv),
            mul8(col.2, mv),
            mul8(col.3, mv),
        );
        let ia = if opaque { vmvnq_u8(mv) } else { vmvnq_u8(s.3) };
        let dv = load(d);
        let v = uint8x16x4_t(
            vaddq_u8(s.0, mul8(dv.0, ia)),
            vaddq_u8(s.1, mul8(dv.1, ia)),
            vaddq_u8(s.2, mul8(dv.2, ia)),
            vaddq_u8(s.3, mul8(dv.3, ia)),
        );
        store(d, v);
    }
    n
}

/// A row kernel under test: (dst, src, mask, color, opacity, use NEON).
type Kernel = fn(&mut [u32], &[u32], &[u8], u32, u32, bool);

/// Compares every NEON kernel with its scalar original on `rounds` rows of random
/// premultiplied pixels (odd lengths, so the scalar tails run too). `Err` names the first
/// difference.
pub fn check(rounds: u32) -> Result<(), alloc::string::String> {
    use crate::color::mul_alpha;
    use alloc::format;
    use alloc::vec::Vec;
    let mut seed = 0x1234_5678u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let premul = |x: u32| -> u32 {
        // Random alpha, channels scaled under it; extremes (0, 255) often.
        let a = match x & 7 {
            0 => 0,
            1 => 255,
            _ => (x >> 24) & 0xff,
        };
        let ch = |v: u32| mul_alpha(v & 0xff, a) & 0xff;
        a << 24 | ch(x >> 16) << 16 | ch(x >> 8) << 8 | ch(x)
    };
    for r in 0..rounds {
        let len = 1 + (rnd() % 97) as usize + if r % 3 == 0 { 64 } else { 0 };
        let src: Vec<u32> = (0..len).map(|_| premul(rnd())).collect();
        let dst: Vec<u32> = (0..len).map(|_| premul(rnd())).collect();
        let mask: Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
        let c = premul(rnd());
        let opq = c | 0xff00_0000;
        let opacity = rnd() & 0xff;
        let cases: [(&str, Kernel); 5] = [
            ("blend_over", |d, s, _, _, _, neon| {
                crate::span::blend_over_span_with(d, s, neon)
            }),
            ("blend_over_opacity", |d, s, _, _, o, neon| {
                crate::span::blend_over_opacity_span_with(d, s, o, neon)
            }),
            ("blend_solid", |d, _, _, c, _, neon| {
                crate::span::blend_solid_with(d, c, neon)
            }),
            ("blend_mask", |d, _, m, c, _, neon| {
                crate::span::blend_mask_span_with(d, m, c, neon)
            }),
            ("blend_mask_opaque", |d, _, m, c, _, neon| {
                crate::span::blend_mask_span_with(d, m, c | 0xff00_0000, neon)
            }),
        ];
        for (name, f) in cases {
            let col = if name == "blend_mask_opaque" { opq } else { c };
            let mut a = dst.clone();
            let mut b = dst.clone();
            f(&mut a, &src, &mask, col, opacity, false);
            f(&mut b, &src, &mask, col, opacity, true);
            if let Some(i) = (0..len).find(|&i| a[i] != b[i]) {
                return Err(format!(
                    "{name}: round {r}, pixel {i} of {len}: scalar {:08x}, NEON {:08x} (dst {:08x}, src {:08x}, mask {}, color {:08x}, opacity {})",
                    a[i], b[i], dst[i], src[i], mask[i], col, opacity
                ));
            }
        }
    }
    Ok(())
}
