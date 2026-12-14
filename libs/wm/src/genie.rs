//! Window animations on the display's planes ([`crate::Engine::set_anim_planes`]): where each
//! part of a window's snapshot goes on screen at a point of its animation. The display scales
//! and fades the parts itself, so a frame of animation costs no pixel work.
//!
//! * **Zoom** (open, close, and minimize without a dock icon to go to): one part, the whole
//!   snapshot scaled about the window's centre and faded.
//! * **Genie** (minimize into the dock icon and back, as on macOS): horizontal strips of the
//!   snapshot. The window's sides bend into a funnel above the icon while it slides down into
//!   it, rows vanishing at the icon. Strips are never scaled vertically (the display's line
//!   memory would not hold so many vertically scaled planes): each keeps its rows' height and
//!   only its width follows the funnel.

use alloc::vec::Vec;

use vibe_gfx::Rect;

/// A part of a snapshot on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// In the snapshot.
    pub src: Rect,
    /// On screen (inside it).
    pub dst: Rect,
    /// Opacity, 255 opaque.
    pub alpha: u8,
}

/// Strips of a genie.
pub const STRIPS: usize = 16;

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Nearest integer (no `f32::round` without std).
fn rnd(x: f32) -> i32 {
    if x >= 0.0 { (x + 0.5) as i32 } else { (x - 0.5) as i32 }
}

/// `src` of the snapshot drawn at `dst`, cut to `screen` (the part of `src` that stays, in
/// proportion); `None` when nothing is on screen.
pub fn clip(src: Rect, dst: Rect, screen: Rect, alpha: u8) -> Option<Part> {
    let vis = dst.intersect(&screen);
    if vis.w < 1 || vis.h < 1 || src.w < 1 || src.h < 1 || dst.w < 1 || dst.h < 1 {
        return None;
    }
    let sx = |x: i32| src.x + ((x - dst.x) as i64 * src.w as i64 / dst.w as i64) as i32;
    let sy = |y: i32| src.y + ((y - dst.y) as i64 * src.h as i64 / dst.h as i64) as i32;
    let (x0, y0) = (sx(vis.x), sy(vis.y));
    let (x1, y1) = (sx(vis.right()).max(x0 + 1), sy(vis.bottom()).max(y0 + 1));
    let s = Rect::new(x0, y0, (x1 - x0).min(src.right() - x0), (y1 - y0).min(src.bottom() - y0));
    (s.w > 0 && s.h > 0).then_some(Part { src: s, dst: vis, alpha })
}

/// The whole `w x h` snapshot of a window whose frame is `frame`, scaled by `scale` about its
/// centre, at opacity `alpha`.
pub fn zoom(frame: Rect, scale: f32, alpha: u8, screen: Rect) -> Option<Part> {
    let (w, h) = ((frame.w as f32 * scale) as i32, (frame.h as f32 * scale) as i32);
    let dst = Rect::new(frame.x + (frame.w - w) / 2, frame.y + (frame.h - h) / 2, w.max(1), h.max(1));
    clip(Rect::new(0, 0, frame.w, frame.h), dst, screen, alpha)
}

/// The genie of the window at `win` into `target` (the dock icon), `p` from 0 (the window) to
/// 1 (gone into the icon), as strips. A target that is not below the window's middle has no
/// funnel to fall into: the window zooms into it instead.
pub fn genie(win: Rect, target: Rect, p: f32, screen: Rect, out: &mut Vec<Part>) {
    out.clear();
    let p = p.clamp(0.0, 1.0);
    if target.is_empty() || target.bottom() <= win.y + win.h / 2 {
        let t = smoothstep(p);
        let r = Rect::new(
            lerp(win.x as f32, target.x as f32, t) as i32,
            lerp(win.y as f32, target.y as f32, t) as i32,
            lerp(win.w as f32, target.w.max(1) as f32, t).max(1.0) as i32,
            lerp(win.h as f32, target.h.max(1) as f32, t).max(1.0) as i32,
        );
        out.extend(clip(Rect::new(0, 0, win.w, win.h), r, screen, (255.0 * (1.0 - 0.7 * t)) as u8));
        return;
    }
    // The sides bend first (into the funnel), then the window slides down through it.
    let bend = smoothstep(p / 0.45);
    let slide = smoothstep((p - 0.15) / 0.85);
    let travel = (target.bottom() - win.y) as f32;
    let offset = (slide * travel) as i32;
    let floor = target.bottom().min(screen.bottom());
    let span = (target.y - win.y).max(1) as f32;
    let n = STRIPS.min(win.h.max(1) as usize);
    for i in 0..n {
        let r0 = (win.h as i64 * i as i64 / n as i64) as i32;
        let r1 = (win.h as i64 * (i as i64 + 1) / n as i64) as i32;
        let (y0, y1) = (win.y + r0 + offset, win.y + r1 + offset);
        let (v0, v1) = (y0.max(screen.y), y1.min(floor));
        if v1 <= v0 {
            continue;
        }
        // The funnel at the strip's middle: the window's width at its top, the icon's from the
        // icon's top down.
        let yc = (v0 + v1) as f32 / 2.0;
        let t = smoothstep((yc - win.y as f32) / span);
        let left = lerp(win.x as f32, lerp(win.x as f32, target.x as f32, t), bend);
        let right = lerp(win.right() as f32, lerp(win.right() as f32, target.right() as f32, t), bend);
        let (l, r) = (rnd(left), rnd(right).max(rnd(left) + 1));
        let src = Rect::new(0, r0 + (v0 - y0), win.w, v1 - v0);
        let dst = Rect::new(l, v0, r - l, v1 - v0);
        out.extend(clip(src, dst, screen, 255));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect::new(0, 0, 1280, 800);

    #[test]
    fn zoom_scales_about_the_centre_and_clips() {
        let f = Rect::new(100, 100, 400, 300);
        assert_eq!(zoom(f, 1.0, 255, SCREEN).unwrap().dst, f);
        let z = zoom(f, 0.5, 128, SCREEN).unwrap();
        assert_eq!((z.dst, z.src, z.alpha), (Rect::new(200, 175, 200, 150), Rect::new(0, 0, 400, 300), 128));
        // Half off the left edge: the visible half of the snapshot.
        let p = zoom(Rect::new(-200, 0, 400, 300), 1.0, 255, SCREEN).unwrap();
        assert_eq!((p.dst, p.src), (Rect::new(0, 0, 200, 300), Rect::new(200, 0, 200, 300)));
        assert!(zoom(Rect::new(2000, 0, 100, 100), 1.0, 255, SCREEN).is_none());
    }

    #[test]
    fn genie_starts_as_the_window_and_ends_in_the_icon() {
        let win = Rect::new(200, 100, 640, 400);
        let icon = Rect::new(600, 730, 54, 54);
        let mut parts = Vec::new();
        genie(win, icon, 0.0, SCREEN, &mut parts);
        // Whole, unbent: the strips tile the window exactly.
        assert_eq!(parts.len(), STRIPS);
        assert!(parts.iter().all(|p| p.dst.x == win.x && p.dst.w == win.w && p.src.h == p.dst.h));
        assert_eq!(parts.iter().map(|p| p.dst.h).sum::<i32>(), win.h);
        assert_eq!(parts.first().unwrap().dst.y, win.y);
        // Halfway: bent towards the icon (lower strips narrower), never below its bottom, rows
        // never scaled vertically, everything on screen.
        genie(win, icon, 0.5, SCREEN, &mut parts);
        assert!(!parts.is_empty());
        for w in parts.windows(2) {
            assert!(w[1].dst.w <= w[0].dst.w + 1, "{:?}", parts);
        }
        assert!(parts.iter().all(|p| p.dst.bottom() <= icon.bottom() && p.src.h == p.dst.h));
        assert!(parts.iter().all(|p| SCREEN.contains_rect(&p.dst)));
        // The end: gone into the icon.
        genie(win, icon, 1.0, SCREEN, &mut parts);
        assert!(parts.is_empty());
    }

    #[test]
    fn genie_without_a_funnel_zooms_into_the_target() {
        let mut parts = Vec::new();
        let win = Rect::new(200, 400, 400, 300);
        genie(win, Rect::new(10, 2, 30, 20), 1.0, SCREEN, &mut parts);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].dst, Rect::new(10, 2, 30, 20));
        genie(win, Rect::EMPTY, 0.0, SCREEN, &mut parts);
        assert_eq!(parts[0].dst, win);
    }
}
