//! The floating pan/tilt panel drawn over the enlarged camera's picture (translucent: the
//! display blends it over the video plane), the keyboard help, and the ONVIF/PTZ badges. One
//! layout function serves drawing and hit testing, so what is drawn is what is clicked.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Color, Point, Rect};
use vibe_ui::{CanvasDraw, Icon, TextRole};

/// What a press on the panel hits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    /// The header: drags the panel.
    Header,
    Hide,
    /// A direction: velocity signs (right and up positive).
    Dir(f32, f32),
    Stop,
    Slower,
    Faster,
    Preset(usize),
    Save,
}

pub struct Layout {
    pub frame: Rect,
    header: Rect,
    hide: Rect,
    dirs: [(Rect, (f32, f32), Icon); 4],
    stop: Rect,
    slower: Rect,
    faster: Rect,
    speed: Rect,
    chips: Vec<Rect>,
    save: Rect,
}

/// Presets shown at most (and saved: 1..9 on the keyboard).
pub const PRESETS_MAX: usize = 9;

/// The panel's size for `presets` presets.
pub fn size(presets: usize, px: &dyn Fn(i32) -> i32) -> (i32, i32) {
    let l = layout(Point::new(0, 0), presets, px);
    (l.frame.w, l.frame.h)
}

pub fn layout(at: Point, presets: usize, px: &dyn Fn(i32) -> i32) -> Layout {
    let (w, pad, head, cell, small) = (px(184), px(8), px(26), px(40), px(28));
    let (x, y) = (at.x, at.y);
    let header = Rect::new(x, y, w, head);
    let hide = Rect::new(x + w - head, y, head, head);
    let (ox, y1) = (x + (w - 3 * cell) / 2, y + head + pad / 2);
    let c = |cx: i32, cy: i32| Rect::new(ox + cx * cell, y1 + cy * cell, cell, cell);
    let dirs = [
        (c(1, 0), (0.0, 1.0), Icon::ChevronUp),
        (c(0, 1), (-1.0, 0.0), Icon::ChevronLeft),
        (c(2, 1), (1.0, 0.0), Icon::ChevronRight),
        (c(1, 2), (0.0, -1.0), Icon::ChevronDown),
    ];
    let stop = c(1, 1);
    let y2 = y1 + 3 * cell + pad / 2;
    let slower = Rect::new(x + pad, y2, small, small);
    let faster = Rect::new(x + w - pad - small, y2, small, small);
    let speed = Rect::new(slower.right(), y2, faster.x - slower.right(), small);
    let y3 = y2 + small + pad;
    let n = presets.min(PRESETS_MAX);
    let (cw, ch, gap) = ((w - 3 * pad) / 2, px(26), px(6));
    let chip = |k: usize| Rect::new(x + pad + (k as i32 % 2) * (cw + pad), y3 + (k as i32 / 2) * (ch + gap), cw, ch);
    let chips: Vec<Rect> = (0..n).map(chip).collect();
    let save = chip(n);
    let frame = Rect::new(x, y, w, save.bottom() + pad - y);
    Layout { frame, header, hide, dirs, stop, slower, faster, speed, chips, save }
}

pub fn hit(l: &Layout, p: Point) -> Option<Hit> {
    if !l.frame.contains(p) {
        return None;
    }
    if l.hide.contains(p) {
        return Some(Hit::Hide);
    }
    if l.header.contains(p) {
        return Some(Hit::Header);
    }
    if let Some((_, v, _)) = l.dirs.iter().find(|(r, _, _)| r.contains(p)) {
        return Some(Hit::Dir(v.0, v.1));
    }
    if l.stop.contains(p) {
        return Some(Hit::Stop);
    }
    if l.slower.contains(p) {
        return Some(Hit::Slower);
    }
    if l.faster.contains(p) {
        return Some(Hit::Faster);
    }
    if let Some(k) = l.chips.iter().position(|r| r.contains(p)) {
        return Some(Hit::Preset(k));
    }
    if l.save.contains(p) {
        return Some(Hit::Save);
    }
    // Elsewhere on the panel: dragging it is the friendliest reading.
    Some(Hit::Header)
}

/// `s` cut to fit `w` pixels (an ellipsis when cut).
fn fit_text(d: &CanvasDraw<'_>, s: &str, w: i32) -> String {
    if TextRole::Small.measure(d.theme, s) as i32 <= w {
        return String::from(s);
    }
    let mut out = String::new();
    for c in s.chars() {
        let mut t = out.clone();
        t.push(c);
        t.push('\u{2026}');
        if TextRole::Small.measure(d.theme, &t) as i32 > w {
            break;
        }
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

const BG: Color = Color(0xC014_1414);
const KEY: Color = Color(0x3838_3838);
const WHITE: Color = Color::WHITE;

/// What the panel shows.
pub struct View<'a> {
    pub presets: &'a [String],
    pub speed: u32,
    /// The direction held (its button shows pressed).
    pub held: Option<(f32, f32)>,
    /// The preset waiting for a second click to be removed.
    pub confirm: Option<usize>,
    pub busy: bool,
}

pub fn draw(d: &mut CanvasDraw<'_>, l: &Layout, v: &View<'_>) {
    let scale = d.theme.scale;
    let px = move |n: i32| scale.px(n);
    let accent = d.theme.colors.accent;
    let r6 = px(10) as f32;
    d.canvas.fill_rounded_rect(l.frame, r6, BG);
    let base = |r: Rect| r.y + r.h / 2 + px(4);
    d.text(TextRole::Small, Point::new(l.header.x + px(10), base(l.header)), "Pan / tilt", WHITE.fade(220));
    let (hide, glyph, small) = (l.hide, px(14), px(16));
    d.icons.draw_centered(&mut d.canvas, Icon::Close, hide, glyph, WHITE.fade(200));
    for (r, dir, icon) in &l.dirs {
        let held = v.held.is_some_and(|h| (h.0.signum(), h.1.signum()) == (dir.0, dir.1));
        let c = r.w as f32 / 2.0 - px(2) as f32;
        d.canvas.fill_circle(r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0, c, if held { accent } else { KEY });
        d.icons.draw_centered(&mut d.canvas, *icon, *r, px(22), WHITE);
    }
    // Stop: a square in the middle.
    let s = px(12);
    let st = l.stop;
    d.canvas.fill_rounded_rect(Rect::new(st.x + (st.w - s) / 2, st.y + (st.h - s) / 2, s, s), px(2) as f32, WHITE.fade(220));
    for (r, icon) in [(l.slower, Icon::Minus), (l.faster, Icon::Plus)] {
        d.canvas.fill_rounded_rect(r, px(6) as f32, KEY);
        d.icons.draw_centered(&mut d.canvas, icon, r, small, WHITE);
    }
    let sp = alloc::format!("Speed {}%", v.speed);
    let tw = TextRole::Small.measure(d.theme, &sp) as i32;
    d.text(TextRole::Small, Point::new(l.speed.x + (l.speed.w - tw) / 2, base(l.speed)), &sp, WHITE.fade(230));
    for (k, r) in l.chips.iter().enumerate() {
        let confirm = v.confirm == Some(k);
        d.canvas.fill_rounded_rect(*r, px(6) as f32, if confirm { Color(0xE0B0_2020) } else { KEY });
        let label = if confirm {
            String::from("Remove?")
        } else {
            let name = v.presets.get(k).map_or("", String::as_str);
            fit_text(d, &alloc::format!("{} {}", k + 1, name), r.w - px(12))
        };
        d.text(TextRole::Small, Point::new(r.x + px(6), base(*r)), &label, WHITE);
    }
    let full = v.presets.len() >= PRESETS_MAX;
    d.canvas.fill_rounded_rect(l.save, px(6) as f32, if full { KEY.fade(120) } else { accent.fade(200) });
    let save = if v.busy { "Working\u{2026}" } else if full { "Full" } else { "+ Save here" };
    d.text(TextRole::Small, Point::new(l.save.x + px(6), base(l.save)), save, WHITE);
}

/// Small labels ("ONVIF", "PTZ") at the top-left of a picture.
pub fn badges(d: &mut CanvasDraw<'_>, pic: Rect, labels: &[&str]) {
    let (pad, h) = (d.px(6), d.px(20));
    let mut x = pic.x + pad;
    for l in labels {
        let w = TextRole::Small.measure(d.theme, l) as i32 + 2 * pad;
        if x + w > pic.right() - pad {
            break;
        }
        let r = Rect::new(x, pic.y + pad, w, h);
        d.canvas.fill_rounded_rect(r, d.px(4) as f32, Color(0xA000_0000));
        d.text(TextRole::Small, Point::new(r.x + pad, r.y + h / 2 + d.px(4)), l, Color::WHITE.fade(230));
        x = r.right() + d.px(4);
    }
}

/// The keyboard help, centred in `area`.
pub fn help(d: &mut CanvasDraw<'_>, area: Rect, lines: &[(&str, &str)]) {
    let line = d.px(22);
    let (pad, col) = (d.px(16), d.px(120));
    let w = d.px(420).min(area.w - 2 * pad);
    let h = pad * 2 + line * (lines.len() as i32 + 1);
    let r = Rect::new(area.x + (area.w - w) / 2, area.y + (area.h - h) / 2, w, h);
    d.canvas.fill_rounded_rect(r, d.px(12) as f32, Color(0xD810_1010));
    let mut y = r.y + pad + line - d.px(6);
    d.text(TextRole::Body, Point::new(r.x + pad, y), "Keyboard", Color::WHITE);
    for (k, what) in lines {
        y += line;
        d.text(TextRole::Small, Point::new(r.x + pad, y), k, d.theme.colors.accent);
        d.text(TextRole::Small, Point::new(r.x + pad + col, y), what, Color::WHITE.fade(230));
    }
}
