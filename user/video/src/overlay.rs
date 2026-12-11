//! The controls drawn over the picture: a darkening band at the bottom with the progress bar,
//! play/pause, volume, the time, open and fullscreen; the title at the top; a short sign in
//! the middle after a key (play, pause, a seek, the volume); the list of keys (`?`).
//!
//! They fade in on any pointer move or key and out after a while of playing (never while
//! paused or while the pointer is on them). Over the display's video plane they are drawn
//! into transparent canvas pixels and the display blends them over the picture: no per-frame
//! work. Layout and hit testing are functions of the canvas size alone.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Color, Point, Rect, TextStyle, draw_text, measure};
use vibe_ui::{CanvasDraw, Icon, Theme};

/// A part of the window a pointer can be over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Bar,
    Play,
    Volume,
    Open,
    Fullscreen,
    /// The bottom band outside a control (keeps the controls up).
    Band,
    Picture,
}

/// The sign in the middle.
#[derive(Clone, Debug, PartialEq)]
pub enum Sign {
    Play,
    Pause,
    Text(String),
}

/// What the controls show.
pub struct View {
    pub playing: bool,
    pub pos_us: i64,
    pub dur_us: i64,
    pub title: String,
    pub muted: bool,
    pub fullscreen: bool,
}

pub struct Overlay {
    /// 0 hidden ... 255 shown (fading towards `target`).
    pub alpha: u8,
    pub target: u8,
    pub hover: Option<Hit>,
    /// Dragging the progress bar: where it is (0..1).
    pub scrub: Option<f32>,
    pub sign: Option<Sign>,
    /// The list of keys is up.
    pub help: bool,
}

impl Overlay {
    pub fn new() -> Overlay {
        Overlay {
            alpha: 255,
            target: 255,
            hover: None,
            scrub: None,
            sign: None,
            help: false,
        }
    }
}

const KEYS: [(&str, &str); 11] = [
    ("Space, K", "play / pause"),
    ("Left, Right", "back / forward 5 s"),
    ("J, L", "back / forward 10 s"),
    ("Home, End", "start / end"),
    ("0 \u{2026} 9", "jump to 0 \u{2026} 90 %"),
    ("Up, Down", "volume"),
    ("M", "mute"),
    ("O", "sound output"),
    ("F, double click", "fullscreen"),
    ("Esc", "leave fullscreen"),
    ("Ctrl+O", "open a video"),
];

/// Where everything goes in a `w x h` canvas (`px`: logical units to pixels).
pub struct Layout {
    pub bottom: Rect,
    pub top: Rect,
    /// The bar as drawn (its line), and where it takes clicks (taller).
    pub bar: Rect,
    pub bar_hit: Rect,
    pub play: Rect,
    pub volume: Rect,
    pub open: Rect,
    pub fullscreen: Rect,
    /// Left end of the time text, its baseline.
    pub time: Point,
    pub sign: Rect,
    pub help: Rect,
}

impl Layout {
    pub fn new(w: i32, h: i32, px: impl Fn(i32) -> i32) -> Layout {
        let band = px(92).min(h);
        let bottom = Rect::new(0, h - band, w, band);
        let top = Rect::new(0, 0, w, px(56).min(h / 3));
        let m = px(16);
        let bar_y = h - px(50);
        let bar = Rect::new(m, bar_y, (w - 2 * m).max(0), px(3));
        let bar_hit = Rect::new(m - px(6), bar_y - px(8), bar.w + px(12), px(19));
        let b = px(36);
        let row = h - px(42);
        let play = Rect::new(m - px(6), row, b, b);
        let volume = Rect::new(play.right() + px(4), row, b, b);
        let fullscreen = Rect::new(w - m + px(6) - b, row, b, b);
        let open = Rect::new(fullscreen.x - px(4) - b, row, b, b);
        let time = Point::new(volume.right() + px(10), row + px(23));
        let s = px(76);
        let sign = Rect::new((w - s * 2) / 2, (h - s) / 2, s * 2, s);
        let (hw, hh) = (px(360).min(w - 2 * m), px(26) * (KEYS.len() as i32 + 1) + px(24));
        let help = Rect::new((w - hw) / 2, ((h - hh) / 2).max(top.bottom()), hw, hh.min(h));
        Layout { bottom, top, bar, bar_hit, play, volume, open, fullscreen, time, sign, help }
    }

    pub fn hit(&self, p: Point) -> Hit {
        for (r, h) in [
            (self.bar_hit, Hit::Bar),
            (self.play, Hit::Play),
            (self.volume, Hit::Volume),
            (self.open, Hit::Open),
            (self.fullscreen, Hit::Fullscreen),
        ] {
            if r.contains(p) {
                return h;
            }
        }
        if self.bottom.contains(p) { Hit::Band } else { Hit::Picture }
    }

    /// The bar's fraction (0..1) at `x`.
    pub fn bar_at(&self, x: i32) -> f32 {
        ((x - self.bar.x) as f32 / self.bar.w.max(1) as f32).clamp(0.0, 1.0)
    }

    /// The canvas areas the controls can paint (repainted when they change).
    pub fn areas(&self) -> Vec<Rect> {
        alloc::vec![self.top, self.bottom, self.sign, self.help]
    }
}

pub fn fmt_time(us: i64) -> String {
    let s = (us.max(0) / 1_000_000) as u64;
    if s >= 3600 {
        alloc::format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        alloc::format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Paints the controls (over whatever the canvas holds there: transparent over a video plane,
/// the picture otherwise).
pub fn draw(d: &mut CanvasDraw<'_>, o: &Overlay, v: &View) {
    let size = d.size();
    let theme: &Theme = d.theme;
    let px = |x: i32| theme.px(x);
    let l = Layout::new(size.w, size.h, px);
    let white = Color::rgb(255, 255, 255);
    if o.alpha > 0 {
        let a = o.alpha;
        // Darkening bands, deeper towards the edges: the controls read over any picture.
        gradient(d, l.bottom, 0, 170, a);
        gradient(d, l.top, 120, 0, a);
        let style = TextStyle::new(theme.fonts.ui, theme.font_size, white.fade(a));
        draw_text(&mut d.canvas, d.glyphs, &style, Point::new(px(16), l.top.y + px(30)), &v.title);
        // The bar: played part in the accent colour, a knob while it is pointed at or dragged.
        let frac = o.scrub.unwrap_or(if v.dur_us > 0 { v.pos_us as f32 / v.dur_us as f32 } else { 0.0 }).clamp(0.0, 1.0);
        let active = o.scrub.is_some() || o.hover == Some(Hit::Bar);
        let bar = if active { Rect::new(l.bar.x, l.bar.y - px(1), l.bar.w, l.bar.h + px(2)) } else { l.bar };
        d.canvas.fill_rect(bar, Color::rgba(255, 255, 255, 80).fade(a));
        let done = (bar.w as f32 * frac) as i32;
        let accent = theme.colors.accent;
        d.canvas.fill_rect(Rect::new(bar.x, bar.y, done, bar.h), accent.fade(a));
        if active {
            let r = px(7) as f32;
            d.canvas.fill_circle((bar.x + done) as f32, bar.y as f32 + bar.h as f32 / 2.0, r, accent.fade(a));
        }
        let icon = px(22);
        let button = |d: &mut CanvasDraw<'_>, r: Rect, hit: Hit| {
            if o.hover == Some(hit) {
                d.canvas.fill_rounded_rect(r, px(18) as f32, Color::rgba(255, 255, 255, 36).fade(a));
            }
        };
        button(d, l.play, Hit::Play);
        d.icons.draw_centered(&mut d.canvas, if v.playing { Icon::Pause } else { Icon::Play }, l.play, icon, white.fade(a));
        button(d, l.volume, Hit::Volume);
        d.icons.draw_centered(&mut d.canvas, if v.muted { Icon::VolumeMute } else { Icon::Volume }, l.volume, icon, white.fade(a));
        button(d, l.open, Hit::Open);
        d.icons.draw_centered(&mut d.canvas, Icon::Folder, l.open, icon, white.fade(a));
        button(d, l.fullscreen, Hit::Fullscreen);
        corners(d, l.fullscreen, px(16), px(2), v.fullscreen, white.fade(a));
        let pos = o.scrub.map_or(v.pos_us, |f| (f as f64 * v.dur_us as f64) as i64);
        let t = alloc::format!("{} / {}", fmt_time(pos), fmt_time(v.dur_us));
        let small = TextStyle::new(theme.fonts.ui, theme.small_size, white.fade(a));
        draw_text(&mut d.canvas, d.glyphs, &small, l.time, &t);
    }
    if let Some(s) = &o.sign {
        let r = l.sign;
        d.canvas.fill_rounded_rect(r, px(16) as f32, Color::rgba(0, 0, 0, 140));
        match s {
            Sign::Play => d.icons.draw_centered(&mut d.canvas, Icon::Play, r, px(36), white),
            Sign::Pause => d.icons.draw_centered(&mut d.canvas, Icon::Pause, r, px(36), white),
            Sign::Text(t) => {
                let style = TextStyle::new(theme.fonts.ui, theme.heading_size, white);
                let w = measure(&style, t) as i32;
                draw_text(&mut d.canvas, d.glyphs, &style, Point::new(r.x + (r.w - w) / 2, r.y + r.h / 2 + px(7)), t);
            }
        }
    }
    if o.help {
        let r = l.help;
        d.canvas.fill_rounded_rect(r, px(12) as f32, Color::rgba(16, 16, 16, 220));
        let key = TextStyle::new(theme.fonts.ui, theme.small_size, white);
        let what = TextStyle::new(theme.fonts.ui, theme.small_size, Color::rgb(200, 200, 200));
        let head = TextStyle::new(theme.fonts.ui, theme.font_size, white);
        let mut y = r.y + px(30);
        draw_text(&mut d.canvas, d.glyphs, &head, Point::new(r.x + px(18), y), "Keys");
        for (k, w) in KEYS {
            y += px(26);
            draw_text(&mut d.canvas, d.glyphs, &key, Point::new(r.x + px(18), y), k);
            draw_text(&mut d.canvas, d.glyphs, &what, Point::new(r.x + px(160), y), w);
        }
    }
}

/// Black rows from alpha `from` (top) to `to` (bottom), scaled by `a`.
fn gradient(d: &mut CanvasDraw<'_>, r: Rect, from: u32, to: u32, a: u8) {
    let n = r.h.max(1) as u32;
    for i in 0..r.h {
        // Eased: the band fades out smoothly into the picture.
        let t = i as u32 * 255 / n;
        let t = t * t / 255;
        let al = (from * (255 - t) + to * t) / 255;
        let al = al * a as u32 / 255;
        if al > 0 {
            d.canvas.fill_rect(Rect::new(r.x, r.y + i, r.w, 1), Color::rgba(0, 0, 0, al as u8));
        }
    }
}

/// The fullscreen sign: four corner brackets, pointing out (enter) or in (leave).
fn corners(d: &mut CanvasDraw<'_>, r: Rect, s: i32, t: i32, inward: bool, c: Color) {
    let (x0, y0) = (r.x + (r.w - s) / 2, r.y + (r.h - s) / 2);
    let arm = s * 3 / 8;
    // The rectangle between two corners (in any order).
    let span = |x0: i32, x1: i32, y0: i32, y1: i32| Rect::new(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs());
    // (corner, direction towards the middle) for the four corners.
    for (cx, cy, dx, dy) in [(x0, y0, 1, 1), (x0 + s, y0, -1, 1), (x0, y0 + s, 1, -1), (x0 + s, y0 + s, -1, -1)] {
        let (h, v) = if inward {
            // The bracket's bend `arm` in from the corner, its arms back towards the edges:
            // the four point at the middle.
            let (vx, vy) = (cx + dx * arm, cy + dy * arm);
            (span(cx, vx, vy, vy - dy * t), span(vx, vx - dx * t, cy, vy))
        } else {
            // The bend in the corner itself, the arms along the edges.
            (span(cx, cx + dx * arm, cy, cy + dy * t), span(cx, cx + dx * t, cy, cy + dy * arm))
        };
        d.canvas.fill_rect(h, c);
        d.canvas.fill_rect(v, c);
    }
}
