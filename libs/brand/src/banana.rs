//! The Banana Pi identity's fruit: a banana where the Raspberry Pi's logo has its raspberry,
//! built the same way (pieces outlined in the ground colour, a colour ramp from Rust orange
//! into the fruit's own colour, green where the plant was) and drawn from plain geometry.
//!
//! **Shape.** The banana's centre line is an arc of a circle (centre [`O`], radius [`R`]) from
//! the tip (`s = 0`) to where the body meets the stalk (`s = 1`), the stalk continuing on the
//! same arc to `s = 1 + STALK`. Across the line the body reaches `±half(s)`: a quarter ellipse
//! from the blunt tip to the fullest point ([`PEAK`]), then a smooth taper into the neck
//! ([`NECK`] of the full thickness) where the stalk starts. Offsets away from the arc's centre
//! (`w > 0`) are the convex back, towards it the belly; a ridge just inside the middle
//! ([`RIDGE`]) separates the two faces, the way a banana's edge catches the light. The whole
//! thing is turned by [`TILT`] about the cog's centre, so the stalk rises to the upper right.
//!
//! **Pieces.** [`SEGMENTS`] slices along the length times the two faces: ten pieces, which
//! the boot animation pops in on the drupelets' timings (from the stalk to the tip). Each is
//! outlined in the ground colour, like the drupelets. The backs go from amber at the stalk to
//! banana yellow at the tip; the bellies are the same colours drawn towards Rust orange (the
//! fruit's shadow side: the ramp from Rust into the fruit runs across it, as the raspberry's
//! runs down it). A brown nub marks the tip, a green stalk (the Pi leaves' green) with a brown
//! cut end the other end.
//!
//! The same geometry answers "which part of the banana is here" ([`hit`]) for the wallpaper,
//! whose banana is made of the dot field's dots.

use vibe_gfx::{Color, Path, PointF, Transform};

/// The centre line's circle (view box units, y down) and its radius.
const O: (f32, f32) = (100.0, 84.0);
const R: f32 = 50.0;
/// Angles (degrees from +x, y down) of the centre line at the tip (`s = 0`) and where the
/// body meets the stalk (`s = 1`): 140° of arc, a clear curve.
const TH_TIP: f32 = 165.0;
const TH_NECK: f32 = 25.0;
/// The stalk's length, in `s` beyond 1.
const STALK: f32 = 0.14;
/// Half the thickness at the fullest point (about a quarter of the radius: a slender fruit,
/// some five times as long as it is thick), and where along the length that is.
const H: f32 = 13.5;
const PEAK: f32 = 0.45;
/// The neck's half thickness as a fraction of [`H`]; the stalk is a little thinner.
const NECK: f32 = 0.36;
const STALK_HALF: f32 = 0.30;
/// The ridge between back and belly: an offset across the line, as a fraction of `half(s)`.
const RIDGE: f32 = -0.1;
/// The turn of the whole fruit about the cog's centre (degrees; negative raises the stalk).
const TILT: f32 = -10.0;
/// The cog's centre (the logo's).
const CENTER: (f32, f32) = (100.0, 110.0);

/// Slices along the length.
pub(crate) const SEGMENTS: usize = 5;
/// Pieces: two faces per slice.
pub(crate) const PIECES: usize = 2 * SEGMENTS;

/// The slices' backs, stalk end first: amber into banana yellow. Their bellies are a shade
/// towards Rust orange ([`piece_colour`]), so the orange is the fruit's shadow side.
pub const RAMP: [Color; SEGMENTS] = [
    Color::hex(0xFAA21E),
    Color::hex(0xFDBA2B),
    Color::hex(0xFFC936),
    Color::hex(0xFFD23F),
    Color::hex(0xFFDA4E),
];
/// The tip's nub.
pub const TIP: Color = Color::hex(0x6B4321);
/// The stalk (the Pi leaves' green) and its cut end (brown, as a cut stalk dries).
pub const STALK_GREEN: Color = crate::palette::LEAF;
pub const STALK_END: Color = Color::hex(0x6B4321);

/// sin and cos of `deg` degrees.
fn unit(deg: f32) -> (f32, f32) {
    let p = Transform::rotate(deg * core::f32::consts::PI / 180.0).apply(PointF::new(1.0, 0.0));
    (p.x, p.y)
}

fn sqrt(x: f32) -> f32 {
    if !(x > 0.0) {
        return 0.0;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fbd_1df5);
    for _ in 0..3 {
        y = 0.5 * (y + x / y);
    }
    y
}

fn theta(s: f32) -> f32 {
    TH_TIP + (TH_NECK - TH_TIP) * s
}

/// Half the thickness at `s` (0 at the tip; the stalk's beyond 1).
pub(crate) fn half(s: f32) -> f32 {
    if s < 0.0 {
        0.0
    } else if s <= PEAK {
        let t = (PEAK - s) / PEAK;
        H * sqrt(1.0 - t * t)
    } else if s <= 1.0 {
        let t = (s - PEAK) / (1.0 - PEAK);
        let smooth = t * t * (3.0 - 2.0 * t);
        H * (NECK + (1.0 - NECK) * (1.0 - smooth))
    } else if s <= 1.0 + STALK {
        H * STALK_HALF
    } else {
        0.0
    }
}

/// The untilted point at `s` along the line, `w` across it (positive: the back).
fn local(s: f32, w: f32) -> PointF {
    let (c, sn) = unit(theta(s));
    PointF::new(O.0 + (R + w) * c, O.1 + (R + w) * sn)
}

/// The tilt about the cog's centre.
fn tilt() -> Transform {
    Transform::translate(-CENTER.0, -CENTER.1)
        .then(&Transform::rotate(TILT * core::f32::consts::PI / 180.0))
        .then(&Transform::translate(CENTER.0, CENTER.1))
}

/// The region between offsets `lo(s)` and `hi(s)` for `s` from `a` to `b`, as a closed path.
fn band(a: f32, b: f32, lo: impl Fn(f32) -> f32, hi: impl Fn(f32) -> f32) -> Path {
    const STEPS: usize = 10;
    let mut p = Path::new();
    for i in 0..=STEPS {
        let s = a + (b - a) * i as f32 / STEPS as f32;
        let q = local(s, hi(s));
        if i == 0 {
            p.move_to(q.x, q.y);
        } else {
            p.line_to(q.x, q.y);
        }
    }
    for i in (0..=STEPS).rev() {
        let s = a + (b - a) * i as f32 / STEPS as f32;
        let q = local(s, lo(s));
        p.line_to(q.x, q.y);
    }
    p.close();
    p
}

/// Piece `i` (0 the back of the slice at the stalk, 1 its belly, 2 the next slice's back...):
/// its outline (untilted view box units), colour and centre.
pub(crate) fn piece(i: usize) -> (Path, Color, PointF) {
    let seg = i / 2;
    let back = i % 2 == 0;
    // Slice `seg` from the stalk: s from b down to a.
    let b = 1.0 - seg as f32 / SEGMENTS as f32;
    let a = 1.0 - (seg + 1) as f32 / SEGMENTS as f32;
    let ridge = |s: f32| RIDGE * half(s);
    let path = if back {
        band(a, b, ridge, half)
    } else {
        band(a, b, |s| -half(s), ridge)
    };
    let mid = (a + b) * 0.5;
    let wc = if back { (RIDGE + 1.0) * 0.5 } else { (RIDGE - 1.0) * 0.5 } * half(mid);
    (path, piece_colour(seg, back), local(mid, wc))
}

/// A slice's colour on the back or the belly (a shade deeper, towards Rust orange).
pub(crate) fn piece_colour(seg: usize, back: bool) -> Color {
    let c = RAMP[seg.min(SEGMENTS - 1)];
    if back { c } else { mix(c, crate::palette::RUST_ORANGE, 0.38) }
}

/// The tip's nub: a small round end (untilted units) and its centre.
pub(crate) fn tip() -> (Path, PointF) {
    let c = local(0.035, RIDGE * half(0.035));
    let mut p = Path::new();
    p.circle(c.x, c.y, NUB);
    (p, c)
}

/// The nub's radius.
const NUB: f32 = 3.6;

/// The stalk (from inside the neck to its end) and its cut end.
pub(crate) fn stalk() -> (Path, Path) {
    let w = |_: f32| H * STALK_HALF;
    let body = band(0.985, 1.0 + STALK, |s| -w(s), w);
    let end = band(1.0 + STALK - 0.03, 1.0 + STALK, |s| -w(s) - 0.4, |s| w(s) + 0.4);
    (body, end)
}

/// Where the stalk meets the body: the point the stalk grows from.
pub(crate) fn stalk_root() -> PointF {
    tilt().apply(local(1.0, 0.0))
}

/// The tilt, for drawing (untilted units to view box units).
pub(crate) fn placement() -> Transform {
    tilt()
}

/// `a` → `b` by `t` (opaque colours).
pub(crate) fn mix(a: Color, b: Color, t: f32) -> Color {
    let ch = |k: u32| {
        let (x, y) = (((a.0 >> k) & 0xff) as f32, ((b.0 >> k) & 0xff) as f32);
        ((x + (y - x) * t + 0.5) as u32).min(255) << k
    };
    Color(0xff00_0000 | ch(16) | ch(8) | ch(0))
}

/// What is at view box point `(x, y)`: a piece of the body, the tip, the stalk or its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Piece { seg: usize, back: bool },
    Tip,
    Stalk,
    StalkEnd,
}

/// The part of the banana at view box point `(x, y)` (`None`: outside it). `grow` widens the
/// test (units), for dots whose centre is just outside the outline.
pub(crate) fn hit(x: f32, y: f32, grow: f32) -> Option<Part> {
    // Untilt, then find the nearest point of the centre line by its angle about `O`.
    let inv = Transform::translate(-CENTER.0, -CENTER.1)
        .then(&Transform::rotate(-TILT * core::f32::consts::PI / 180.0))
        .then(&Transform::translate(CENTER.0, CENTER.1));
    let p = inv.apply(PointF::new(x, y));
    // The nub is small: not widened, or it would swallow the tip.
    let tc = tip().1;
    if (p.x - tc.x) * (p.x - tc.x) + (p.y - tc.y) * (p.y - tc.y) <= NUB * NUB {
        return Some(Part::Tip);
    }
    let (dx, dy) = (p.x - O.0, p.y - O.1);
    let r = sqrt(dx * dx + dy * dy);
    if r < 1e-3 {
        return None;
    }
    // s from the angle: the unit vectors at the tip and the neck span the arc (< 180°).
    let (u, v) = (dx / r, dy / r);
    let (ct, st) = unit(TH_TIP);
    // Angle from the tip direction, measured towards the neck (clockwise in y-down terms is
    // decreasing degrees here): via the cross and dot products.
    let cross = ct * v - st * u; // sin(angle(u) - TH_TIP)
    let dot = ct * u + st * v; // cos(...)
    let ang = -atan2(cross, dot) * 180.0 / core::f32::consts::PI; // degrees towards the neck
    let s = ang / (TH_TIP - TH_NECK);
    let w = r - R;
    if !(0.0..=1.0 + STALK).contains(&s) {
        return None;
    }
    let h = half(s) + grow;
    if w.abs() > h {
        return None;
    }
    if s > 1.0 + STALK - 0.03 {
        return Some(Part::StalkEnd);
    }
    // The last bit of the tip is the nub's, so that a coarse lattice still shows it.
    if s < 0.06 {
        return Some(Part::Tip);
    }
    if s > 1.0 {
        return Some(Part::Stalk);
    }
    let seg = (((1.0 - s) * SEGMENTS as f32) as usize).min(SEGMENTS - 1);
    Some(Part::Piece { seg, back: w >= RIDGE * half(s) })
}

/// atan2 without libm: a minimax polynomial on [0, 1] with octant folding (error ~1e-5 rad).
fn atan2(y: f32, x: f32) -> f32 {
    use core::f32::consts::{FRAC_PI_2, PI};
    let (ax, ay) = (x.abs(), y.abs());
    if ax == 0.0 && ay == 0.0 {
        return 0.0;
    }
    let (a, swap) = if ay > ax { (ax / ay, true) } else { (ay / ax, false) };
    let s = a * a;
    let mut r = ((-0.046_496_475 * s + 0.159_314_22) * s - 0.327_622_76) * s * a + a;
    if swap {
        r = FRAC_PI_2 - r;
    }
    if x < 0.0 {
        r = PI - r;
    }
    if y < 0.0 { -r } else { r }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atan2_matches() {
        for k in 0..72 {
            let a = (k as f32 * 5.0 - 179.0) * core::f32::consts::PI / 180.0;
            let p = Transform::rotate(a).apply(PointF::new(2.0, 0.0));
            let got = atan2(p.y, p.x);
            let mut d = (got - a).abs();
            if d > core::f32::consts::PI {
                d = 2.0 * core::f32::consts::PI - d;
            }
            assert!(d < 1e-3, "{a} {got}");
        }
    }

    #[test]
    fn crescent_with_a_stalk_and_a_tip() {
        // Thickest in the middle, thin at both ends: a crescent.
        assert!(half(PEAK) > 3.0 * half(0.02));
        assert!(half(PEAK) > 2.5 * half(1.0));
        // Every piece's centre is in that piece.
        for i in 0..PIECES {
            let c = tilt().apply(piece(i).2);
            assert_eq!(hit(c.x, c.y, 0.0), Some(Part::Piece { seg: i / 2, back: i % 2 == 0 }), "piece {i}");
        }
        let s = tilt().apply(local(1.0 + STALK * 0.5, 0.0));
        assert_eq!(hit(s.x, s.y, 0.0), Some(Part::Stalk));
        let t = tilt().apply(tip().1);
        assert_eq!(hit(t.x, t.y, 0.0), Some(Part::Tip));
        // The cog's centre is below the belly: inside the curve, not on the fruit.
        assert_eq!(hit(100.0, 60.0, 0.0), None);
        // The body stays inside the ring's inner edge (radius 55); the stalk's end may reach
        // into the ring a little, as the raspberry's leaves do, not past its middle (62).
        for i in 0..=40 {
            let s = (1.0 + STALK) * i as f32 / 40.0;
            for w in [-half(s), half(s)] {
                let p = tilt().apply(local(s, w));
                let (dx, dy) = (p.x - CENTER.0, p.y - CENTER.1);
                let d = sqrt(dx * dx + dy * dy);
                assert!(d < if s <= 1.0 { 55.0 } else { 60.0 }, "s {s} w {w}: {d}");
            }
        }
    }
}
