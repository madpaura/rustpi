//! The desktop's look: colours and metrics of window frames, panel and overlays (derived
//! from the vibe-ui "Lagoon" theme), the procedural wallpaper, and small geometry helpers.

use vibe_gfx::{Color, Point, Rect, Size};
use vibe_ui::{Fonts, Scale, Theme};

/// Colours and metrics of everything the compositor draws itself.
#[derive(Clone, Copy)]
pub(crate) struct Look {
    /// The vibe-ui theme at the desktop's scale.
    pub ui: Theme,
    pub dark: bool,
    /// The UI scale every metric here is computed for.
    pub s: Scale,
    /// Title bar height.
    pub title_h: i32,
    /// Window corner radius (normal state).
    pub radius: i32,
    /// Hairline width (window border, separators).
    pub line: i32,
    /// How far a window shadow can reach beyond its frame (for damage).
    pub reach: i32,
    /// Hairline around windows.
    pub border: Color,
    pub title_bg: Color,
    pub title_bg_idle: Color,
    pub title_fg: Color,
    pub title_fg_idle: Color,
    /// Line between title bar and content.
    pub title_sep: Color,
    /// Background shown where a window has no client pixels (resize with a slow client).
    pub content_bg: Color,
    pub shadow_focus: Color,
    pub shadow_idle: Color,
    pub btn_hover: Color,
    pub btn_press: Color,
    pub panel_bg: Color,
    pub panel_border: Color,
    pub panel_shadow: Color,
    pub popup_bg: Color,
    pub popup_border: Color,
    pub popup_shadow: Color,
}

pub(crate) const TITLE_H: i32 = 38;
pub(crate) const RADIUS: i32 = 10;
/// Shadow blur of the focused window / other windows, and their vertical offsets.
pub(crate) const SHADOW_BLUR_FOCUS: i32 = 30;
pub(crate) const SHADOW_OFF_FOCUS: i32 = 12;
pub(crate) const SHADOW_BLUR_IDLE: i32 = 18;
pub(crate) const SHADOW_OFF_IDLE: i32 = 6;
/// How far any window shadow can reach beyond the frame (for damage), plus slack.
pub(crate) const SHADOW_REACH: i32 = SHADOW_BLUR_FOCUS + SHADOW_OFF_FOCUS + 2;
/// Panel: floating bar at the bottom.
pub(crate) const PANEL_H: i32 = 48;
pub(crate) const PANEL_MARGIN: i32 = 8;
pub(crate) const PANEL_RADIUS: i32 = 14;
/// Screen space reserved at the bottom for the panel.
pub(crate) const PANEL_RESERVE: i32 = PANEL_H + 2 * PANEL_MARGIN;

impl Look {
    pub fn new(fonts: Fonts, dark: bool, s: Scale) -> Look {
        let ui = if dark { Theme::dark(fonts) } else { Theme::light(fonts) }.scaled(s);
        let c = &ui.colors;
        let (title_h, radius, line, reach) = (s.px(TITLE_H), s.px(RADIUS), s.line(), s.px(SHADOW_REACH));
        if dark {
            Look {
                ui,
                dark,
                s,
                title_h,
                radius,
                line,
                reach,
                border: Color::rgba(160, 200, 200, 40),
                title_bg: Color::hex(0x222A2C),
                title_bg_idle: Color::hex(0x1A2022),
                title_fg: c.text,
                title_fg_idle: Color::hex(0x7C8A8B),
                title_sep: Color::rgba(0, 0, 0, 90),
                content_bg: c.bg,
                shadow_focus: Color::rgba(0, 0, 0, 150),
                shadow_idle: Color::rgba(0, 0, 0, 100),
                btn_hover: Color::rgba(220, 240, 240, 22),
                btn_press: Color::rgba(220, 240, 240, 40),
                panel_bg: Color::rgba(22, 29, 31, 214),
                panel_border: Color::rgba(170, 210, 210, 34),
                panel_shadow: Color::rgba(0, 0, 0, 110),
                popup_bg: Color::hex(0x1E2527),
                popup_border: Color::rgba(170, 210, 210, 36),
                popup_shadow: Color::rgba(0, 0, 0, 150),
            }
        } else {
            Look {
                ui,
                dark,
                s,
                title_h,
                radius,
                line,
                reach,
                border: Color::rgba(20, 50, 52, 46),
                title_bg: Color::hex(0xFCFDFD),
                title_bg_idle: Color::hex(0xEEF1F1),
                title_fg: c.text,
                title_fg_idle: Color::hex(0x7D8A8B),
                title_sep: Color::rgba(20, 50, 52, 26),
                content_bg: c.bg,
                shadow_focus: Color::rgba(8, 36, 40, 112),
                shadow_idle: Color::rgba(8, 36, 40, 64),
                btn_hover: Color::rgba(20, 40, 40, 16),
                btn_press: Color::rgba(20, 40, 40, 32),
                panel_bg: Color::rgba(250, 252, 252, 206),
                panel_border: Color::rgba(255, 255, 255, 150),
                panel_shadow: Color::rgba(8, 36, 40, 60),
                popup_bg: Color::hex(0xFDFEFE),
                popup_border: Color::rgba(20, 50, 52, 30),
                popup_shadow: Color::rgba(8, 36, 40, 90),
            }
        }
    }

    /// Logical units to pixels at the desktop's scale.
    #[inline]
    pub fn px(&self, v: i32) -> i32 {
        self.s.px(v)
    }

    /// Fractional logical lengths to pixels.
    #[inline]
    pub fn pxf(&self, v: f32) -> f32 {
        self.s.pxf(v)
    }

    /// Screen space reserved at the bottom for the panel.
    pub fn panel_reserve(&self) -> i32 {
        self.px(PANEL_RESERVE)
    }
}

// ---------------------------------------------------------------------------------------------
// Geometry helpers

/// Cubic ease-out of `t` in `[0, 1]`.
pub(crate) fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    1.0 - u * u * u
}

/// Progress (0..=1) of an animation started at `start` lasting `dur` ms, at `now`.
pub(crate) fn progress(start: u64, dur: u32, now: u64) -> f32 {
    if dur == 0 || now >= start + dur as u64 {
        return 1.0;
    }
    now.saturating_sub(start) as f32 / dur as f32
}

pub(crate) fn lerp_i(a: i32, b: i32, t: f32) -> i32 {
    let v = a as f32 + (b as f32 - a as f32) * t;
    if v >= 0.0 { (v + 0.5) as i32 } else { (v - 0.5) as i32 }
}

pub(crate) fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::new(lerp_i(a.x, b.x, t), lerp_i(a.y, b.y, t), lerp_i(a.w, b.w, t), lerp_i(a.h, b.h, t))
}

/// `r` scaled by `s` about its centre.
pub(crate) fn scale_rect(r: Rect, s: f32) -> Rect {
    let w = (r.w as f32 * s + 0.5) as i32;
    let h = (r.h as f32 * s + 0.5) as i32;
    Rect::new(r.x + (r.w - w) / 2, r.y + (r.h - h) / 2, w, h)
}

/// `a − b` as at most four rectangles (top, bottom, left, right bands).
pub(crate) fn subtract(a: Rect, b: Rect, out: &mut [Rect; 4]) -> usize {
    let i = a.intersect(&b);
    if i.is_empty() {
        out[0] = a;
        return 1;
    }
    let mut n = 0;
    let mut push = |r: Rect| {
        if !r.is_empty() {
            out[n] = r;
            n += 1;
        }
    };
    push(Rect::from_ltrb(a.x, a.y, a.right(), i.y));
    push(Rect::from_ltrb(a.x, i.bottom(), a.right(), a.bottom()));
    push(Rect::from_ltrb(a.x, i.y, i.x, i.bottom()));
    push(Rect::from_ltrb(i.right(), i.y, a.right(), i.bottom()));
    n
}

pub(crate) fn center_in(size: Size, area: Rect) -> Rect {
    Rect::new(area.x + (area.w - size.w) / 2, area.y + (area.h - size.h) / 2, size.w, size.h)
}

pub(crate) fn dist2(a: Point, b: Point) -> i64 {
    let dx = a.x as i64 - b.x as i64;
    let dy = a.y as i64 - b.y as i64;
    dx * dx + dy * dy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_covers_difference() {
        let a = Rect::new(0, 0, 100, 80);
        let b = Rect::new(20, 10, 30, 200);
        let mut out = [Rect::EMPTY; 4];
        let n = subtract(a, b, &mut out);
        let area: u64 = out[..n].iter().map(|r| r.area()).sum();
        assert_eq!(area, a.area() - a.intersect(&b).area());
        for r in &out[..n] {
            assert!(a.contains_rect(r) && !r.intersects(&b));
        }
        assert_eq!(subtract(a, Rect::new(500, 0, 1, 1), &mut out), 1);
        assert_eq!(subtract(a, a, &mut out), 0);
    }


}
