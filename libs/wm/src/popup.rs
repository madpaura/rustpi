//! The Bay style's popup menus: one at a time, built from rows when opened (the top bar's app
//! and Window menus, the dock's right-click menu, the Control Centre). Rows are items (a label,
//! an action, an optional mark), separators, headings and a slider.

use alloc::string::String;
use alloc::vec::Vec;
use vibe_gfx::{draw_text_elided, measure, Color, GlyphCache, Point, Rect, Size, Surface};
use vibe_ui::{Icon, IconCache, Scale};

use crate::look::Look;
use crate::shell::{baseline, style};

/// What an item does ([`crate::Engine`] performs it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Dark,
    Motion,
    Layout,
    Style,
    Volume,
    /// Sends sound to `vibe_proto::SOUND_*`.
    Output(u8),
    /// Moves sound to the next output.
    NextOutput,
    /// Starts apps-list entry `k` (or brings its window forward).
    Open(usize),
    /// The launcher's app with this icon (System Settings, About).
    OpenIcon(Icon),
    /// Settings at its Network page (`--page 3`).
    NetworkSettings,
    Focus(u32),
    Minimize(u32),
    Zoom(u32),
    TileLeft(u32),
    TileRight(u32),
    Close(u32),
    /// Minimizes every window of dock item `key`.
    Hide(u32),
    /// Minimizes every window but dock item `key`'s.
    HideOthers(u32),
    /// Closes every window of dock item `key`.
    Quit(u32),
    /// Pins / unpins apps-list entry `k`.
    Pin(usize),
    Unpin(usize),
    /// Switches the WiFi radio on / off.
    WifiPower(bool),
    /// A row that only informs (a state, an address): drawn like an item, never highlighted
    /// or chosen.
    Nothing,
}

/// The right-hand side of an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    None,
    Check(bool),
    Switch(bool),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Item { label: String, icon: Option<Icon>, act: Act, enabled: bool, mark: Mark },
    Sep,
    Heading(String),
    /// A 0..=100 slider (`act` gets the value from where it is clicked).
    Slider { icon: Icon, value: u8, act: Act },
}

impl Row {
    pub fn item(label: impl Into<String>, act: Act) -> Row {
        Row::Item { label: label.into(), icon: None, act, enabled: true, mark: Mark::None }
    }
    pub fn with_icon(self, i: Icon) -> Row {
        match self {
            Row::Item { label, act, enabled, mark, .. } => Row::Item { label, icon: Some(i), act, enabled, mark },
            r => r,
        }
    }
    pub fn mark(self, m: Mark) -> Row {
        match self {
            Row::Item { label, icon, act, enabled, .. } => Row::Item { label, icon, act, enabled, mark: m },
            r => r,
        }
    }
    pub fn enabled(self, e: bool) -> Row {
        match self {
            Row::Item { label, icon, act, mark, .. } => Row::Item { label, icon, act, enabled: e, mark },
            r => r,
        }
    }
    fn selectable(&self) -> bool {
        matches!(self, Row::Item { enabled: true, act, .. } if *act != Act::Nothing) || matches!(self, Row::Slider { .. })
    }
}

/// Which popup is open (so the button that opened it toggles it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    App,
    Window,
    Control,
    /// The speaker icon's: the volume and where sound goes.
    Sound,
    /// The WiFi icon's: the switch and the connection.
    Wifi,
    /// The wired network icon's: the cable's state.
    Wired,
    Dock(u32),
}

const ROW: i32 = 28;
const SEP: i32 = 9;
const HEAD: i32 = 26;
const SLIDER: i32 = 38;
const PAD: i32 = 5;
const MIN_W: i32 = 200;

pub(crate) struct Popup {
    pub open: bool,
    pub kind: Kind,
    pub rows: Vec<Row>,
    pub rect: Rect,
    pub hover: Option<usize>,
    pub sel: Option<usize>,
    pub cache: Surface<'static>,
    pub dirty: bool,
    pub s: Scale,
}

impl Popup {
    pub fn new() -> Popup {
        Popup {
            open: false,
            kind: Kind::App,
            rows: Vec::new(),
            rect: Rect::EMPTY,
            hover: None,
            sel: None,
            cache: Surface::new(0, 0),
            dirty: true,
            s: Scale::ONE,
        }
    }

    fn row_h(&self, r: &Row) -> i32 {
        self.s.px(match r {
            Row::Item { .. } => ROW,
            Row::Sep => SEP,
            Row::Heading(_) => HEAD,
            Row::Slider { .. } => SLIDER,
        })
    }

    /// Row rects (popup coordinates).
    pub fn row_rects(&self) -> Vec<Rect> {
        let pad = self.s.px(PAD);
        let mut y = pad;
        self.rows
            .iter()
            .map(|r| {
                let h = self.row_h(r);
                let rr = Rect::new(pad, y, self.rect.w - 2 * pad, h);
                y += h;
                rr
            })
            .collect()
    }

    /// Opens with `rows` next to `anchor` (screen): below it in the top half of the screen,
    /// above it otherwise; at its left in the left half, right-aligned otherwise; `centre`
    /// centres it on the anchor instead (the dock's menus).
    pub fn show(&mut self, kind: Kind, rows: Vec<Row>, anchor: Rect, screen: Size, look: &Look, centre: bool) {
        let scale = look.s;
        self.s = scale;
        self.kind = kind;
        let st = style(look, 13.5, Color::TRANSPARENT);
        let widest = rows
            .iter()
            .map(|r| match r {
                Row::Item { label, mark, .. } => {
                    let extra = match mark {
                        Mark::Text(t) => measure(&st, t) + scale.pxf(24.0),
                        Mark::Switch(_) => scale.pxf(48.0),
                        _ => 0.0,
                    };
                    measure(&st, label) + extra
                }
                Row::Heading(t) => measure(&st, t),
                _ => 0.0,
            })
            .fold(0.0f32, f32::max);
        let w = (widest as i32 + scale.px(64)).max(scale.px(MIN_W));
        self.rows = rows;
        self.rect = Rect::new(0, 0, w, 0);
        let h: i32 = self.rows.iter().map(|r| self.row_h(r)).sum::<i32>() + 2 * scale.px(PAD);
        let m = scale.px(4);
        let x = if centre {
            anchor.x + anchor.w / 2 - w / 2
        } else if anchor.x < screen.w / 2 {
            anchor.x
        } else {
            anchor.right() - w
        };
        let x = x.clamp(m, (screen.w - w - m).max(m));
        let y = if anchor.y < screen.h / 2 { anchor.bottom() + scale.px(4) } else { anchor.y - scale.px(8) - h };
        self.rect = Rect::new(x, y, w, h);
        self.open = true;
        self.hover = None;
        self.sel = None;
        self.dirty = true;
    }

    /// `None`: outside; `Some(None)`: inside, on nothing that acts.
    pub fn hit(&self, p: Point) -> Option<Option<usize>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        let rects = self.row_rects();
        Some(self.rows.iter().zip(&rects).position(|(r, rr)| r.selectable() && rr.contains(l)))
    }

    /// A slider row's value for a pointer at screen `x`.
    pub fn slider_value(&self, i: usize, x: i32) -> u8 {
        let Some(rr) = self.row_rects().get(i).copied() else { return 0 };
        let t = self.track(rr);
        ((x - self.rect.x - t.x).clamp(0, t.w) * 100 / t.w.max(1)) as u8
    }

    fn track(&self, rr: Rect) -> Rect {
        let s = self.s;
        let x0 = rr.x + s.px(40);
        Rect::new(x0, rr.y + rr.h / 2 - s.px(3), rr.right() - s.px(14) - x0, s.px(6))
    }

    pub fn nav(&mut self, d: i32) {
        let n = self.rows.len() as i32;
        if n == 0 {
            return;
        }
        let mut i = self.sel.map_or(if d > 0 { -1 } else { n }, |s| s as i32);
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if self.rows[i as usize].selectable() {
                break;
            }
        }
        self.sel = Some(i as usize);
        self.dirty = true;
    }
}

pub(crate) fn render_popup(p: &mut Popup, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    let size = p.rect.size();
    if p.cache.size() != size {
        p.cache = Surface::new(size.w, size.h);
    }
    p.dirty = false;
    let rects = p.row_rects();
    let tracks: Vec<Rect> = rects.iter().map(|r| p.track(*r)).collect();
    let (hot, s) = (p.hover.or(p.sel), p.s);
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| s.px(v), |v: f32| s.pxf(v));
    let mut c = p.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, pxf(10.0), look.popup_bg);
    c.stroke_rounded_rect(full, pxf(10.0), look.line as f32, look.popup_border);
    for (i, (row, rr)) in p.rows.iter().zip(&rects).enumerate() {
        match row {
            Row::Sep => {
                c.fill_rect(Rect::new(rr.x + px(8), rr.y + rr.h / 2, rr.w - px(16), look.line), look.border);
            }
            Row::Heading(t) => {
                let st = style(look, 12.0, colors.text_dim);
                draw_text_elided(&mut c, g, &st, Point::new(rr.x + px(10), baseline(&st, rr.y, rr.h)), t, (rr.w - px(20)) as f32);
            }
            Row::Item { label, icon, enabled, mark, act } => {
                let lit = hot == Some(i) && *enabled && *act != Act::Nothing;
                if lit {
                    c.fill_rounded_rect(*rr, pxf(6.0), colors.accent);
                }
                let fg = if !enabled {
                    colors.text_disabled
                } else if lit {
                    colors.on_accent
                } else {
                    colors.text
                };
                let mut x = rr.x + px(10);
                if let Some(ic) = icon {
                    icons.draw_centered(&mut c, *ic, Rect::new(x, rr.y, px(16), rr.h), px(15), fg);
                    x += px(24);
                }
                let st = style(look, 13.5, fg);
                let right = match mark {
                    Mark::None => rr.right() - px(10),
                    Mark::Check(on) => {
                        if *on {
                            icons.draw_centered(&mut c, Icon::Check, Rect::new(rr.right() - px(26), rr.y, px(16), rr.h), px(14), fg);
                        }
                        rr.right() - px(30)
                    }
                    Mark::Switch(on) => {
                        let sw = Rect::new(rr.right() - px(44), rr.y + (rr.h - px(18)) / 2, px(34), px(18));
                        let track = if *on { if lit { colors.on_accent.fade(90) } else { colors.accent } } else { look.btn_press };
                        c.fill_rounded_rect(sw, sw.h as f32 / 2.0, track);
                        let k = sw.h - px(4);
                        let kx = if *on { sw.right() - px(2) - k } else { sw.x + px(2) };
                        c.fill_rounded_rect(Rect::new(kx, sw.y + px(2), k, k), k as f32 / 2.0, Color::hex(0xFFFFFF));
                        sw.x - px(8)
                    }
                    Mark::Text(t) => {
                        let ms = style(look, 13.0, if lit { colors.on_accent } else { colors.text_dim });
                        let w = measure(&ms, t) as i32;
                        draw_text_elided(&mut c, g, &ms, Point::new(rr.right() - px(10) - w, baseline(&ms, rr.y, rr.h)), t, w as f32 + 1.0);
                        rr.right() - px(18) - w
                    }
                };
                draw_text_elided(&mut c, g, &st, Point::new(x, baseline(&st, rr.y, rr.h)), label, (right - x).max(0) as f32);
            }
            Row::Slider { icon, value, .. } => {
                if hot == Some(i) {
                    c.fill_rounded_rect(*rr, pxf(6.0), look.btn_hover);
                }
                icons.draw_centered(&mut c, *icon, Rect::new(rr.x + px(10), rr.y, px(18), rr.h), px(16), colors.text);
                let t = tracks[i];
                c.fill_rounded_rect(t, t.h as f32 / 2.0, look.btn_press);
                let w = t.w * (*value).min(100) as i32 / 100;
                c.fill_rounded_rect(Rect::new(t.x, t.y, w.max(t.h), t.h), t.h as f32 / 2.0, colors.accent);
                let k = px(16);
                let kx = (t.x + w - k / 2).clamp(t.x - k / 2, t.right() - k / 2);
                c.fill_rounded_rect(Rect::new(kx, t.y + t.h / 2 - k / 2, k, k), k as f32 / 2.0, Color::hex(0xFFFFFF));
                c.stroke_rounded_rect(Rect::new(kx, t.y + t.h / 2 - k / 2, k, k), k as f32 / 2.0, look.line as f32, look.border);
            }
        }
    }
}
