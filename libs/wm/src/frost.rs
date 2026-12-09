//! Frosted glass for the Bay style's top bar and dock: a blurred, slightly more saturated copy
//! of the wallpaper under them, made once per wallpaper (not per frame). The bar and the dock
//! sit outside the work area, so what is behind them is the wallpaper; a window dragged under
//! the dock is covered by the glass rather than seen through it.

use vibe_gfx::{Canvas, Color, Filter, Rect, Surface};

/// Downscale factor before blurring (the blur then runs on 1/16 of the pixels).
const DOWN: i32 = 4;
/// Box blur radius on the downscaled picture, and passes (three boxes ≈ a Gaussian).
const RADIUS: i32 = 3;
const PASSES: usize = 3;

/// The frosted copy of `wall`'s rows `y0 .. y0 + h` (full width), `h` rows tall. Rows above and
/// below the strip feed the blur, so its edges are not darker than its middle.
pub(crate) fn strip(wall: &Surface<'_>, y0: i32, h: i32) -> Surface<'static> {
    let w = wall.width();
    let mut out = Surface::new(w, h.max(0));
    if w <= 0 || h <= 0 || wall.height() <= 0 {
        return out;
    }
    let margin = DOWN * RADIUS * PASSES as i32;
    let src = Rect::new(0, y0 - margin, w, h + 2 * margin).intersect(&wall.bounds());
    if src.is_empty() {
        return out;
    }
    // Halve twice (bilinear halving averages 2×2 pixels: a box filter, no aliasing).
    let mut half = Surface::new((src.w / 2).max(1), (src.h / 2).max(1));
    let hb = half.bounds();
    half.canvas().blit_scaled(&wall.view(), src, hb, Filter::Bilinear);
    let mut small = Surface::new((half.width() / 2).max(1), (half.height() / 2).max(1));
    let sb = small.bounds();
    small.canvas().blit_scaled(&half.view(), hb, sb, Filter::Bilinear);
    let (sw, sh) = (small.width() as usize, small.height() as usize);
    let stride = small.stride();
    {
        let px = small.pixels_mut();
        let mut tmp = alloc::vec![0u32; sw.max(sh)];
        for _ in 0..PASSES {
            for y in 0..sh {
                box_line(&mut px[y * stride..], 1, sw, RADIUS as usize, &mut tmp);
            }
            for x in 0..sw {
                box_line(&mut px[x..], stride, sh, RADIUS as usize, &mut tmp);
            }
        }
        for p in px.iter_mut() {
            *p = saturate(*p);
        }
    }
    let mut c: Canvas<'_> = out.canvas();
    c.blit_scaled(&small.view(), sb, Rect::new(0, src.y - y0, w, src.h), Filter::Bilinear);
    out
}

/// One box-blur pass over `n` pixels `step` apart, edges clamped.
fn box_line(px: &mut [u32], step: usize, n: usize, r: usize, tmp: &mut [u32]) {
    if n == 0 {
        return;
    }
    for i in 0..n {
        tmp[i] = px[i * step];
    }
    let at = |i: isize| tmp[i.clamp(0, n as isize - 1) as usize];
    let ch = |p: u32, k: u32| (p >> k) & 0xff;
    let mut sum = [0u32; 4];
    for i in -(r as isize)..=r as isize {
        let p = at(i);
        for (k, s) in sum.iter_mut().enumerate() {
            *s += ch(p, 8 * k as u32);
        }
    }
    let d = (2 * r + 1) as u32;
    for i in 0..n {
        let mut v = 0u32;
        for (k, s) in sum.iter().enumerate() {
            v |= ((s + d / 2) / d).min(255) << (8 * k);
        }
        px[i * step] = v;
        let (out, inn) = (at(i as isize - r as isize), at(i as isize + r as isize + 1));
        for (k, s) in sum.iter_mut().enumerate() {
            *s = *s + ch(inn, 8 * k as u32) - ch(out, 8 * k as u32);
        }
    }
}

/// A little more colour, as glass over a picture looks (opaque pixels).
fn saturate(p: u32) -> u32 {
    let c = Color(p);
    let (r, g, b) = (((p >> 16) & 0xff) as i32, ((p >> 8) & 0xff) as i32, (p & 0xff) as i32);
    let l = (r * 77 + g * 150 + b * 29) >> 8;
    let s = |v: i32| (l + (v - l) * 3 / 2).clamp(0, 255) as u32;
    (c.0 & 0xff00_0000) | s(r) << 16 | s(g) << 8 | s(b)
}

/// The dock's glass: `frost` (a strip whose top is at screen row `strip_y`) cut to `rect`
/// (screen coordinates) with rounded corners of `radius`, premultiplied.
pub(crate) fn rounded(frost: &Surface<'_>, strip_y: i32, rect: Rect, radius: f32) -> Surface<'static> {
    let mut out = Surface::new(rect.w.max(0), rect.h.max(0));
    if out.width() == 0 || out.height() == 0 {
        return out;
    }
    let ob = out.bounds();
    out.canvas().fill_rounded_rect(ob, radius, Color::rgba(255, 255, 255, 255));
    let (w, h) = (out.width(), out.height());
    let stride = out.stride();
    let fs = frost.stride();
    let fp = frost.pixels();
    let op = out.pixels_mut();
    for y in 0..h {
        let fy = rect.y - strip_y + y;
        for x in 0..w {
            let fx = rect.x + x;
            let o = &mut op[y as usize * stride + x as usize];
            let a = *o >> 24;
            *o = if fy < 0 || fx < 0 || fy >= frost.height() || fx >= frost.width() || a == 0 {
                0
            } else {
                let f = fp[fy as usize * fs + fx as usize];
                let m = |k: u32| ((((f >> k) & 0xff) * a + 127) / 255) << k;
                a << 24 | m(16) | m(8) | m(0)
            };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flat_wallpaper_stays_flat_and_a_stripe_spreads() {
        let mut wall = Surface::new(320, 200);
        wall.canvas().clear(Color::hex(0x808080));
        let s = strip(&wall, 0, 28);
        assert_eq!(s.size(), vibe_gfx::Size::new(320, 28));
        assert!(s.pixels().iter().all(|&p| p == 0xff80_8080), "grey is unsaturated and unblurred");
        // A white band under the strip bleeds into its bottom rows only.
        wall.canvas().fill_rect(Rect::new(0, 40, 320, 20), Color::hex(0xffffff));
        let s = strip(&wall, 0, 28);
        let px = |y: i32| s.pixels()[y as usize * s.stride() + 160] & 0xff;
        assert!(px(27) > px(0), "{} > {}", px(27), px(0));
        assert_eq!(px(0), 0x80);
    }

    #[test]
    fn rounded_glass_is_transparent_at_the_corners() {
        let mut wall = Surface::new(200, 100);
        wall.canvas().clear(Color::hex(0x336699));
        let f = strip(&wall, 40, 60);
        let g = rounded(&f, 40, Rect::new(20, 50, 100, 40), 12.0);
        assert_eq!(g.pixels()[0] >> 24, 0);
        assert_eq!(g.pixels()[20 * g.stride() + 50] >> 24, 255);
    }
}
