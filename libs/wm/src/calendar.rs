//! The calendar popup: clicking the panel clock shows today's date and a month grid
//! (weeks start on Monday), with buttons (and keys) to page through months.
//!
//! The date comes from the clock face, so the popup knows "today" only when the host gave a
//! wall clock; without one it says so instead of guessing.

use vibe_gfx::{draw_text, measure, Canvas, Color, GlyphCache, Point, Rect, Size, Surface, TextStyle};
use vibe_ui::{Icon, IconCache, Scale};

use crate::look::Look;
use crate::shell::{baseline, civil, style, text_centered, Buf};
use core::fmt::Write;

/// Something clickable in the popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CalHit {
    /// The previous month.
    Prev,
    /// The next month.
    Next,
    /// The month's title: back to today's month.
    Month,
}

// Geometry, logical units.
const PAD: i32 = 14;
const CELL_W: i32 = 36;
const CELL_H: i32 = 32;
const W: i32 = 7 * CELL_W + 2 * PAD;
const HEAD_H: i32 = 46;
const SEP: i32 = 17;
const MONTH_H: i32 = 32;
const DAYS_H: i32 = 24;
const BOTTOM: i32 = 10;
const NAV: i32 = 30;

const MONTHS: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
/// Monday first.
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const DAY_INITIALS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];

/// Days since 1970-01-01 of a proleptic Gregorian date (the inverse of [`civil`]).
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Day of the week, Monday = 0 (1970-01-01 was a Thursday).
pub(crate) fn weekday(days: i64) -> usize {
    (days + 3).rem_euclid(7) as usize
}

/// The month after (`d = 1`) or before (`d = -1`) `(y, m)`.
fn step((y, m): (i64, u32), d: i32) -> (i64, u32) {
    let k = y * 12 + m as i64 - 1 + d as i64;
    (k.div_euclid(12), (k.rem_euclid(12) + 1) as u32)
}

pub(crate) struct Calendar {
    pub open: bool,
    pub rect: Rect,
    pub cache: Surface<'static>,
    pub dirty: bool,
    /// The UI scale its geometry is computed for.
    pub s: Scale,
    /// The month shown: (year, month 1..=12).
    pub view: (i64, u32),
    /// Today, in days since the epoch (local); `None` without a wall clock.
    pub today: Option<i64>,
    pub hover: Option<CalHit>,
    /// Scrolling not yet turned into a page (pixels).
    pub scroll: i32,
}

impl Calendar {
    pub fn new() -> Calendar {
        Calendar {
            open: false,
            rect: Rect::EMPTY,
            cache: Surface::new(0, 0),
            dirty: true,
            s: Scale::ONE,
            view: (1970, 1),
            today: None,
            hover: None,
            scroll: 0,
        }
    }

    pub fn size(s: Scale) -> Size {
        Size::new(s.px(W), s.px(PAD + HEAD_H + SEP + MONTH_H + DAYS_H + 6 * CELL_H + BOTTOM))
    }

    /// Opens on today's month, above `anchor` (screen rect), right-aligned with it.
    pub fn place(&mut self, anchor: Rect, screen: Size, scale: Scale) {
        self.s = scale;
        let s = Calendar::size(scale);
        let m = scale.px(4);
        let x = (anchor.right() - s.w).clamp(m, (screen.w - s.w - m).max(m));
        let y = if anchor.y < screen.h / 2 { anchor.bottom() + scale.px(6) } else { anchor.y - scale.px(10) - s.h };
        self.rect = Rect::new(x, y, s.w, s.h);
    }

    /// The month containing today (January 1970 without a clock: never shown, the popup
    /// then has no grid).
    pub fn today_month(&self) -> (i64, u32) {
        self.today.map_or((1970, 1), |t| {
            let (y, m, _) = civil(t);
            (y, m)
        })
    }

    /// Changes today's date (the clock passed midnight, or got set). Returns true if the
    /// popup's look changed.
    pub fn set_today(&mut self, today: Option<i64>) -> bool {
        if today == self.today {
            return false;
        }
        // Following today only if the user was looking at today's month.
        let follow = self.today.is_none() || self.view == self.today_month();
        self.today = today;
        if follow && today.is_some() {
            self.view = self.today_month();
        }
        self.dirty = true;
        true
    }

    /// Pages `d` months forward (negative: back).
    pub fn page(&mut self, d: i32) {
        if self.today.is_some() {
            self.view = step(self.view, d);
            self.dirty = true;
        }
    }

    /// Back to today's month.
    pub fn home(&mut self) {
        let t = self.today_month();
        if self.view != t {
            self.view = t;
            self.dirty = true;
        }
    }

    fn month_row(s: Scale) -> Rect {
        Rect::new(s.px(PAD), s.px(PAD + HEAD_H + SEP), s.px(7 * CELL_W), s.px(MONTH_H))
    }

    fn nav_btn(s: Scale, next: bool) -> Rect {
        let r = Calendar::month_row(s);
        let (n, gap) = (s.px(NAV), s.px(2));
        let x = if next { r.right() - n } else { r.right() - 2 * n - gap };
        Rect::new(x, r.y + (r.h - n) / 2, n, n)
    }

    fn title_rect(&self, look: &Look) -> Rect {
        let r = Calendar::month_row(self.s);
        let w = measure(&title_style(look, look.ui.colors.text), self.title().as_str()) as i32;
        Rect::new(r.x - self.s.px(6), r.y, (w + self.s.px(12)).min(r.w - 2 * self.s.px(NAV)), r.h)
    }

    fn title(&self) -> Buf<24> {
        let mut b = Buf::new();
        let _ = write!(b, "{} {}", MONTHS[(self.view.1 as usize + 11) % 12], self.view.0);
        b
    }

    /// `Some(None)`: inside the popup, on nothing clickable.
    pub fn hit(&self, p: Point, look: &Look) -> Option<Option<CalHit>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        if self.today.is_none() {
            return Some(None);
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        let h = if Calendar::nav_btn(self.s, false).contains(l) {
            Some(CalHit::Prev)
        } else if Calendar::nav_btn(self.s, true).contains(l) {
            Some(CalHit::Next)
        } else if self.view != self.today_month() && self.title_rect(look).contains(l) {
            Some(CalHit::Month)
        } else {
            None
        };
        Some(h)
    }
}

fn title_style(look: &Look, c: Color) -> TextStyle<'static> {
    style(look, 14.5, c)
}

pub(crate) fn render_calendar(cal: &mut Calendar, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    cal.dirty = false;
    let size = cal.rect.size();
    if cal.cache.size() != size {
        cal.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let title_r = cal.title_rect(look);
    let title = cal.title();
    let (s, view, today, hover) = (cal.s, cal.view, cal.today, cal.hover);
    let mut c: Canvas<'_> = cal.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, pxf(14.0), look.popup_bg);
    c.stroke_rounded_rect(full, pxf(14.0), look.line as f32, look.popup_border);
    let x0 = px(PAD);
    let inner_w = px(7 * CELL_W);

    // Today's date, large.
    let Some(t) = today else {
        let st = style(look, 14.0, colors.text_dim);
        text_centered(&mut c, g, &st, Rect::new(x0, px(PAD), inner_w, size.h - px(2 * PAD)), "The date is not set");
        return;
    };
    let (y, m, d) = civil(t);
    let st = style(look, 12.5, colors.accent);
    draw_text(&mut c, g, &st, Point::new(x0, baseline(&st, px(PAD), px(18))), WEEKDAYS[weekday(t)]);
    let mut line: Buf<32> = Buf::new();
    let _ = write!(line, "{} {} {}", d, MONTHS[(m as usize + 11) % 12], y);
    let big = TextStyle::new(look.ui.fonts.light, pxf(22.0), colors.text);
    draw_text(&mut c, g, &big, Point::new(x0, baseline(&big, px(PAD + 18), px(28))), line.as_str());
    let sep_y = px(PAD + HEAD_H) + (px(SEP) - look.line) / 2;
    c.fill_rect(Rect::new(x0, sep_y, inner_w, look.line), look.border);

    // Month title and paging buttons.
    let row = Calendar::month_row(s);
    if hover == Some(CalHit::Month) {
        c.fill_rounded_rect(title_r, pxf(8.0), look.btn_hover);
    }
    let ts = title_style(look, colors.text);
    draw_text(&mut c, g, &ts, Point::new(row.x, baseline(&ts, row.y, row.h)), title.as_str());
    for (next, hit, icon) in [(false, CalHit::Prev, Icon::ChevronLeft), (true, CalHit::Next, Icon::ChevronRight)] {
        let b = Calendar::nav_btn(s, next);
        if hover == Some(hit) {
            c.fill_rounded_rect(b, pxf(8.0), look.btn_hover);
        }
        icons.draw_centered(&mut c, icon, b, px(16), colors.text_dim);
    }

    // Weekday initials.
    let days_y = row.bottom();
    let ds = style(look, 11.5, colors.text_dim);
    for (k, name) in DAY_INITIALS.iter().enumerate() {
        let r = Rect::new(x0 + px(k as i32 * CELL_W), days_y, px(CELL_W), px(DAYS_H));
        text_centered(&mut c, g, &ds, r, name);
    }

    // The grid: six weeks from the Monday on or before the 1st.
    let first = days_from_civil(view.0, view.1, 1);
    let start = first - weekday(first) as i64;
    let grid_y = days_y + px(DAYS_H);
    let mut num: Buf<4> = Buf::new();
    for i in 0..42 {
        let day = start + i as i64;
        let (_, dm, dd) = civil(day);
        let r = Rect::new(x0 + px((i % 7) * CELL_W), grid_y + px((i / 7) * CELL_H), px(CELL_W), px(CELL_H));
        let is_today = day == t;
        let fg = if is_today {
            colors.on_accent
        } else if dm != view.1 {
            colors.text_disabled
        } else {
            colors.text
        };
        if is_today {
            let (cx, cy) = (r.x as f32 + r.w as f32 * 0.5, r.y as f32 + r.h as f32 * 0.5);
            c.fill_circle(cx, cy, pxf(14.0), colors.accent);
        }
        num.clear();
        let _ = write!(num, "{}", dd);
        text_centered(&mut c, g, &style(look, 13.5, fg), r, num.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        for d in [-800_000, -1, 0, 59, 11_016, 20_793, 2_000_000] {
            let (y, m, dd) = civil(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        // 2026-12-06 is a Sunday; 1970-01-01 a Thursday.
        assert_eq!(weekday(days_from_civil(2026, 12, 6)), 6);
        assert_eq!(weekday(0), 3);
        assert_eq!(step((2026, 12), 1), (2027, 1));
        assert_eq!(step((2026, 1), -1), (2025, 12));
        assert_eq!(step((2026, 5), -17), (2024, 12));
    }

    #[test]
    fn follows_today_only_on_its_month() {
        let mut c = Calendar::new();
        let dec6 = days_from_civil(2026, 12, 6);
        assert!(c.set_today(Some(dec6)));
        assert_eq!(c.view, (2026, 12));
        // Midnight into January while looking at December: follows.
        c.set_today(Some(days_from_civil(2027, 1, 1)));
        assert_eq!(c.view, (2027, 1));
        // Looking at another month: stays.
        c.page(-3);
        assert_eq!(c.view, (2026, 10));
        c.set_today(Some(days_from_civil(2027, 1, 2)));
        assert_eq!(c.view, (2026, 10));
        c.home();
        assert_eq!(c.view, (2027, 1));
        // No clock: no paging.
        c.set_today(None);
        c.page(1);
        assert_eq!(c.view, (2027, 1));
    }
}
