//! The desktop shell built into the compositor: panel (launcher button, taskbar, status,
//! keyboard layout, clock, power), the app launcher, the quick-settings / power menu and the
//! Alt-Tab window switcher.
//!
//! Each element owns a small cached surface re-rendered only when its state changes; the
//! compositor blits it every frame it is damaged.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_gfx::{
    draw_text, draw_text_elided, measure, BlitMode, Canvas, Color, Filter, GlyphCache, Point, PointF, Rect, Size,
    Surface, TextStyle,
};
use vibe_ui::{Icon, IconCache, Scale};

use crate::appicon::{AppIcons, Tile};
use crate::keymap::Layout;
use crate::look::{Look, DOCK_H, DOCK_MARGIN, DOCK_TILE, PANEL_H, PANEL_MARGIN, TOP_H};
use crate::window::Window;
use crate::{AppEntry, Status};

// ---------------------------------------------------------------------------------------------
// Small drawing helpers

/// A fixed-capacity string for formatting without allocation.
pub(crate) struct Buf<const N: usize> {
    b: [u8; N],
    n: usize,
}

impl<const N: usize> Buf<N> {
    pub fn new() -> Self {
        Buf { b: [0; N], n: 0 }
    }
    pub fn clear(&mut self) {
        self.n = 0;
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = N - self.n;
        let take = if s.len() <= room {
            s.len()
        } else {
            // Cut on a char boundary.
            (0..=room).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0)
        };
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

/// A UI-font style; `size` is logical (scaled here).
pub(crate) fn style(look: &Look, size: f32, color: Color) -> TextStyle<'static> {
    TextStyle::new(look.ui.fonts.ui, look.pxf(size), color)
}

/// Baseline that vertically centres a line of `st` in a box of height `h` starting at `y`.
pub(crate) fn baseline(st: &TextStyle<'_>, y: i32, h: i32) -> i32 {
    let lm = st.line_metrics();
    y + ((h as f32 + lm.ascent - lm.descent) / 2.0) as i32
}

pub(crate) fn text_centered(c: &mut Canvas<'_>, g: &mut GlyphCache, st: &TextStyle<'_>, r: Rect, s: &str) {
    let e = vibe_gfx::elide(st, s, r.w as f32);
    let x = r.x + ((r.w as f32 - e.width) / 2.0) as i32;
    draw_text_elided(c, g, st, Point::new(x, baseline(st, r.y, r.h)), s, r.w as f32);
}

/// Soft tints for launcher tiles, picked by app index: (background, icon) per theme.
fn tint(i: usize, dark: bool) -> (Color, Color) {
    const LIGHT: [(u32, u32); 6] = [
        (0xD5EEEA, 0x0C877C),
        (0xDCE8F7, 0x2F6DB5),
        (0xF6E8D3, 0xB86E12),
        (0xF5DEE2, 0xB83A55),
        (0xE6E1F4, 0x6650B0),
        (0xDDEDDA, 0x3C8A3A),
    ];
    const DARK: [(u32, u32); 6] = [
        (0x173D3A, 0x4FD1C0),
        (0x1B2E45, 0x7FB2EE),
        (0x3A2E1C, 0xEAB062),
        (0x3D2129, 0xEE8BA0),
        (0x2B2642, 0xB3A2F0),
        (0x203621, 0x8BD488),
    ];
    let (a, b) = if dark { DARK[i % 6] } else { LIGHT[i % 6] };
    (Color::hex(a), Color::hex(b))
}

// ---------------------------------------------------------------------------------------------
// Clock

/// Civil date from days since 1970-01-01 (proleptic Gregorian): (year, month 1..=12, day).
pub(crate) fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// What the clock shows for a given time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockFace {
    /// Wall time: minutes since the epoch (local).
    Wall(i64),
    /// The same on a 12-hour clock ("2:05 PM").
    Wall12(i64),
    /// No real-time clock: minutes of uptime.
    Uptime(i64),
}

impl ClockFace {
    pub fn lines(self) -> (Buf<16>, Buf<24>) {
        let (mut a, mut b) = (Buf::new(), Buf::new());
        match self {
            ClockFace::Wall(min) | ClockFace::Wall12(min) => {
                let days = min.div_euclid(1440);
                let m = min.rem_euclid(1440);
                if let ClockFace::Wall12(_) = self {
                    let h = (m / 60 + 11) % 12 + 1;
                    let _ = write!(a, "{}:{:02} {}", h, m % 60, if m < 720 { "AM" } else { "PM" });
                } else {
                    let _ = write!(a, "{:02}:{:02}", m / 60, m % 60);
                }
                const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
                const MO: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                let (_, mo, d) = civil(days);
                let _ = write!(b, "{} {} {}", WD[days.rem_euclid(7) as usize], d, MO[(mo as usize - 1) % 12]);
            }
            ClockFace::Uptime(min) => {
                let _ = write!(a, "{}:{:02}", min / 60, min % 60);
                let _ = write!(b, "uptime");
            }
        }
        (a, b)
    }
}

// ---------------------------------------------------------------------------------------------
// Panel

/// Something on the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelHit {
    /// The bar itself (no item).
    Bar,
    Launcher,
    Task(u32),
    Layout,
    Status,
    Clock,
    Power,
    /// Bay's top bar: the focused app's menu, the Window menu, the WiFi and wired network
    /// status (each only with its device), sound, the Control Centre.
    AppMenu,
    WinMenu,
    /// The WiFi icon.
    Net,
    Wired,
    Volume,
    Control,
}

/// Bay: one dock tile (an app, pinned or running, or a running client no launcher entry
/// matches), keyed by [`crate::dock`]'s key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DockSlot {
    pub key: u32,
    pub tile: Tile,
    pub label: String,
    /// It has windows (the dot under it).
    pub running: bool,
    /// The focused window is one of them.
    pub focused: bool,
    /// All of them are minimized.
    pub dim: bool,
}

pub(crate) struct Panel {
    pub rect: Rect,
    pub cache: Surface<'static>,
    /// The whole cache must be re-rendered.
    pub dirty: bool,
    /// Part of the cache (local) to re-render when not `dirty`: the bands of items whose
    /// look changed (a clock tick, a status gauge, a hover), so a tick repaints its item only.
    pub part: Rect,
    pub tasks: Vec<(u32, Rect)>,
    pub hover: Option<PanelHit>,
    pub pressed: Option<PanelHit>,
    /// The UI scale its geometry is computed for.
    pub s: Scale,
    /// The Bay style: `rect`/`cache` are the dock (launcher and one tile per window, centred
    /// at the bottom) and `top`/`top_cache` the top bar (quick settings, the focused app's
    /// name, meters, layout, clock). Lagoon: one bar, `top` empty.
    pub bay: bool,
    pub screen: Size,
    pub top: Rect,
    pub top_cache: Surface<'static>,
    /// Part of the top bar's cache to re-render (like `part`).
    pub top_part: Rect,
    /// The focused app's name, shown in the top bar.
    pub app: String,
    /// Bay: the dock's app icons.
    pub app_icons: AppIcons,
    /// Bay: the dock's tiles (their rects are in `tasks`, by key).
    pub slots: Vec<DockSlot>,
    /// Bay: the width of the app menu's title in the top bar (its name, measured).
    pub app_w: i32,
    /// Bay: the hovered tile's name above it (key, screen rect, picture).
    pub label: Option<(u32, Rect, Surface<'static>)>,
    /// Bay: the top bar shows a WiFi icon / a wired network icon (the devices exist).
    pub has_wifi: bool,
    pub has_wired: bool,
}

const P_BTN: i32 = 38;
/// Bay: space around and between the dock's tiles, the launcher's separator, the top bar's
/// clock width.
const D_PAD: i32 = 8;
const D_GAP: i32 = 6;
const D_SEP: i32 = 15;
const T_CLOCK: i32 = 150;

impl Panel {
    pub fn new(screen: Size, s: Scale, bay: bool) -> Panel {
        let mut p = Panel {
            rect: Rect::EMPTY,
            cache: Surface::new(0, 0),
            dirty: true,
            part: Rect::EMPTY,
            tasks: Vec::new(),
            hover: None,
            pressed: None,
            s,
            bay,
            screen,
            top: Rect::EMPTY,
            top_cache: Surface::new(0, 0),
            top_part: Rect::EMPTY,
            app: String::new(),
            app_icons: AppIcons::new(),
            slots: Vec::new(),
            app_w: 0,
            has_wifi: false,
            has_wired: false,
            label: None,
        };
        p.place(screen, s, bay);
        p
    }

    pub fn place(&mut self, screen: Size, s: Scale, bay: bool) {
        self.s = s;
        self.bay = bay;
        self.screen = screen;
        if bay {
            self.top = Rect::new(0, 0, screen.w, s.px(TOP_H));
            self.rect = self.dock_rect(self.tasks.len() as i32);
        } else {
            self.top = Rect::EMPTY;
            let (m, h) = (s.px(PANEL_MARGIN), s.px(PANEL_H));
            self.rect = Rect::new(m, screen.h - m - h, screen.w - 2 * m, h);
        }
        self.dirty = true;
    }

    fn px(&self, v: i32) -> i32 {
        self.s.px(v)
    }

    fn y0(&self) -> i32 {
        if self.bay {
            return self.px(3);
        }
        (self.px(PANEL_H) - self.px(P_BTN)) / 2
    }

    /// Bay: the dock's width with `n` window tiles (unbounded).
    fn dock_w(&self, n: i32) -> i32 {
        let (t, g) = (self.px(DOCK_TILE), self.px(D_GAP));
        let tiles = if n > 0 { self.px(D_SEP) + n * t + (n - 1) * g } else { 0 };
        2 * self.px(D_PAD) + t + tiles
    }

    /// Bay: the dock with `n` window tiles, centred above the bottom margin.
    fn dock_rect(&self, n: i32) -> Rect {
        let w = self.dock_w(n).min(self.screen.w - 2 * self.px(DOCK_MARGIN)).max(1);
        let h = self.px(DOCK_H);
        Rect::new((self.screen.w - w) / 2, self.screen.h - self.px(DOCK_MARGIN) - h, w, h)
    }

    pub fn launcher_btn(&self) -> Rect {
        if self.bay {
            let t = self.px(DOCK_TILE);
            return Rect::new(self.px(D_PAD), self.y0(), t, t);
        }
        Rect::new(self.px(6), self.y0(), self.px(P_BTN + 4), self.px(P_BTN))
    }
    pub fn power_btn(&self) -> Rect {
        if self.bay {
            return Rect::new(self.px(6), 0, self.px(34), self.top.h);
        }
        let b = self.px(P_BTN);
        Rect::new(self.rect.w - self.px(6) - b, self.y0(), b, b)
    }
    pub fn clock_rect(&self) -> Rect {
        if self.bay {
            let w = self.px(T_CLOCK);
            return Rect::new(self.top.w - self.px(8) - w, 0, w, self.top.h);
        }
        let p = self.power_btn();
        Rect::new(p.x - self.px(4 + 84), self.y0(), self.px(84), self.px(P_BTN))
    }
    /// Bay: a top-bar icon button `k` places left of the clock (0: the Control Centre).
    fn top_icon(&self, k: i32) -> Rect {
        let (c, w) = (self.clock_rect(), self.px(30));
        Rect::new(c.x - (k + 1) * (w + self.px(2)), 0, w, self.top.h)
    }
    /// Bay: the network icons' slots (WiFi right of wired), after the Control Centre and sound.
    fn wifi_slot(&self) -> Option<i32> {
        self.has_wifi.then_some(2)
    }
    fn wired_slot(&self) -> Option<i32> {
        self.has_wired.then_some(2 + self.has_wifi as i32)
    }
    pub fn layout_rect(&self) -> Rect {
        let c = self.clock_rect();
        if self.bay {
            let n = self.top_icon(1 + self.has_wifi as i32 + self.has_wired as i32);
            return Rect::new(n.x - self.px(4 + 36), 0, self.px(36), self.top.h);
        }
        Rect::new(c.x - self.px(4 + 40), self.y0(), self.px(40), self.px(P_BTN))
    }
    pub fn status_rect(&self) -> Rect {
        let l = self.layout_rect();
        if self.bay {
            return Rect::new(l.x - self.px(4 + 58), 0, self.px(58), self.top.h);
        }
        Rect::new(l.x - self.px(4 + 64), self.y0(), self.px(64), self.px(P_BTN))
    }

    /// Bay: the app menu's title (the focused app's name) in the top bar.
    pub fn app_rect(&self) -> Rect {
        let p = self.power_btn();
        let room = (self.status_rect().x - self.px(120) - p.right()).max(0);
        Rect::new(p.right() + self.px(2), 0, (self.app_w + self.px(20)).min(room), self.top.h)
    }

    /// Bay: the Window menu's title, after the app's.
    pub fn win_menu_rect(&self) -> Rect {
        let a = self.app_rect();
        Rect::new(a.right(), 0, self.px(76), self.top.h)
    }

    /// Is item `h` in the top bar (Bay) rather than the dock / bottom panel?
    pub fn is_top(&self, h: PanelHit) -> bool {
        self.bay
            && matches!(
                h,
                PanelHit::Layout
                    | PanelHit::Status
                    | PanelHit::Clock
                    | PanelHit::Power
                    | PanelHit::AppMenu
                    | PanelHit::WinMenu
                    | PanelHit::Net
                    | PanelHit::Wired
                    | PanelHit::Volume
                    | PanelHit::Control
            )
    }

    /// Item `h` in screen coordinates (anchors for the menu and the calendar).
    pub fn item_screen(&self, h: PanelHit) -> Option<Rect> {
        let r = self.item_rect(h)?;
        let o = if self.is_top(h) { self.top } else { self.rect };
        Some(r.translate(o.x, o.y))
    }

    /// What an item draws into (panel-local): its rect, `None` for the bare bar.
    fn item_rect(&self, h: PanelHit) -> Option<Rect> {
        match h {
            PanelHit::Bar => None,
            PanelHit::Launcher => Some(self.launcher_btn()),
            PanelHit::Task(id) => self.tasks.iter().find(|(i, _)| *i == id).map(|(_, r)| *r),
            PanelHit::Layout => Some(self.layout_rect()),
            PanelHit::Status => Some(self.status_rect()),
            PanelHit::Clock => Some(self.clock_rect()),
            PanelHit::Power => Some(self.power_btn()),
            PanelHit::AppMenu if self.bay => Some(self.app_rect()),
            PanelHit::WinMenu if self.bay => Some(self.win_menu_rect()),
            PanelHit::Net if self.bay => self.wifi_slot().map(|k| self.top_icon(k)),
            PanelHit::Wired if self.bay => self.wired_slot().map(|k| self.top_icon(k)),
            PanelHit::Volume if self.bay => Some(self.top_icon(1)),
            PanelHit::Control if self.bay => Some(self.top_icon(0)),
            PanelHit::AppMenu
            | PanelHit::WinMenu
            | PanelHit::Net
            | PanelHit::Wired
            | PanelHit::Volume
            | PanelHit::Control => None,
        }
    }

    /// The panel-local band repainted when only item `h` changes: the item's columns (plus
    /// a margin for text overhang) over the full panel height (task indicators sit below
    /// the button).
    pub fn band(&self, h: PanelHit) -> Option<Rect> {
        let r = self.item_rect(h)?;
        let m = self.px(4);
        let area = if self.is_top(h) { self.top } else { self.rect };
        Some(Rect::new(r.x - m, 0, r.w + 2 * m, area.h).intersect(&Rect::new(0, 0, area.w, area.h)))
    }

    /// Lays out taskbar buttons: `items` are (window id, preferred width) in taskbar order.
    /// Buttons keep their preferred width when they fit, else share the room equally.
    pub fn layout_tasks(&mut self, items: &[(u32, i32)]) {
        self.tasks.clear();
        let x0 = self.launcher_btn().right() + self.px(10);
        let x1 = self.status_rect().x - self.px(12);
        let n = items.len() as i32;
        if n == 0 {
            return;
        }
        let gap = self.px(4);
        let room = x1 - x0 - (n - 1) * gap;
        let total: i32 = items.iter().map(|(_, w)| *w).sum();
        let fair = (room / n).max(self.px(44));
        let mut x = x0;
        for &(id, pref) in items {
            let w = if total <= room { pref } else { pref.min(fair) };
            if x + w > x1 {
                break; // no room: the switcher still lists every window
            }
            self.tasks.push((id, Rect::new(x, self.y0(), w, self.px(P_BTN))));
            x += w + gap;
        }
    }

    /// Bay: lays out the dock's tiles: as many as the screen holds (the switcher still lists
    /// every window); the dock grows and shrinks around them, centred.
    pub fn layout_dock(&mut self, mut slots: Vec<DockSlot>) {
        self.tasks.clear();
        let max_w = self.screen.w - 2 * self.px(DOCK_MARGIN);
        while !slots.is_empty() && self.dock_w(slots.len() as i32) > max_w {
            slots.pop();
        }
        self.rect = self.dock_rect(slots.len() as i32);
        let (t, g) = (self.px(DOCK_TILE), self.px(D_GAP));
        let mut x = self.launcher_btn().right() + self.px(D_SEP);
        for s in &slots {
            self.tasks.push((s.key, Rect::new(x, self.y0(), t, t)));
            x += t + g;
        }
        self.slots = slots;
    }

    /// Preferred width of a taskbar button showing `title`.
    pub fn task_width(look: &Look, title: &str) -> i32 {
        let st = style(look, 13.5, look.ui.colors.text);
        (look.px(10 + 18 + 8) + measure(&st, title) as i32 + look.px(14)).clamp(look.px(44), look.px(220))
    }

    /// Screen rect of a task button.
    pub fn task_rect(&self, id: u32) -> Option<Rect> {
        self.tasks.iter().find(|(i, _)| *i == id).map(|(_, r)| r.translate(self.rect.x, self.rect.y))
    }

    pub fn hit(&self, p: Point) -> Option<PanelHit> {
        if self.bay && self.top.contains(p) {
            let l = Point::new(p.x - self.top.x, p.y - self.top.y);
            let items = [
                PanelHit::Power,
                PanelHit::AppMenu,
                PanelHit::WinMenu,
                PanelHit::Clock,
                PanelHit::Control,
                PanelHit::Volume,
                PanelHit::Net,
                PanelHit::Wired,
                PanelHit::Layout,
                PanelHit::Status,
            ];
            return Some(items.into_iter().find(|h| self.item_rect(*h).is_some_and(|r| r.contains(l))).unwrap_or(PanelHit::Bar));
        }
        if !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        if self.launcher_btn().contains(l) {
            return Some(PanelHit::Launcher);
        }
        if self.bay {
            return Some(self.tasks.iter().find(|(_, r)| r.contains(l)).map_or(PanelHit::Bar, |(id, _)| PanelHit::Task(*id)));
        }
        if self.power_btn().contains(l) {
            return Some(PanelHit::Power);
        }
        if self.clock_rect().contains(l) {
            return Some(PanelHit::Clock);
        }
        if self.layout_rect().contains(l) {
            return Some(PanelHit::Layout);
        }
        if self.status_rect().contains(l) {
            return Some(PanelHit::Status);
        }
        Some(self.tasks.iter().find(|(_, r)| r.contains(l)).map_or(PanelHit::Bar, |(id, _)| PanelHit::Task(*id)))
    }
}

/// Everything the panel shows, gathered by the engine.
pub(crate) struct PanelState<'a> {
    pub wins: &'a [Window],
    pub focus: Option<u32>,
    pub launcher_open: bool,
    pub menu_open: bool,
    pub calendar_open: bool,
    pub status: Status,
    pub clock: ClockFace,
    pub layout: Layout,
    /// Bay: the sound volume, the network, the open popup menu.
    pub volume: u8,
    pub net: &'a crate::NetStatus,
    pub popup: Option<crate::popup::Kind>,
}

/// Re-renders the panel cache: all of it when `p.dirty` (or resized), else only `p.part`
/// (everything is drawn clipped to it, so those pixels come out exactly as in a full render).
pub(crate) fn render_panel(p: &mut Panel, st: &PanelState<'_>, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    if p.bay {
        render_top(p, st, look, g, icons);
        render_dock(p, st, look, icons);
        return;
    }
    let size = p.rect.size();
    let mut area = if p.dirty { Rect::new(0, 0, size.w, size.h) } else { p.part };
    if p.cache.size() != size {
        p.cache = Surface::new(size.w, size.h);
        area = Rect::new(0, 0, size.w, size.h);
    }
    p.dirty = false;
    p.part = Rect::EMPTY;
    if area.is_empty() {
        return;
    }
    let (hover, pressed) = (p.hover, p.pressed);
    let lb = p.launcher_btn();
    let (pw, cr, lr, sr) = (p.power_btn(), p.clock_rect(), p.layout_rect(), p.status_rect());
    let tasks = p.tasks.clone();
    let colors = look.ui.colors;
    let mut c = p.cache.canvas();
    // Nothing below resets the clip: every operation stays inside `area`.
    c.set_clip(area);
    c.clear(Color::TRANSPARENT);
    let bg_for = |h: PanelHit, active: bool| -> Option<Color> {
        if pressed == Some(h) {
            Some(look.btn_press)
        } else if active {
            Some(colors.accent_soft)
        } else if hover == Some(h) {
            Some(look.btn_hover)
        } else {
            None
        }
    };
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let l = look.line;
    // Launcher button.
    if let Some(bg) = bg_for(PanelHit::Launcher, st.launcher_open) {
        c.fill_rounded_rect(lb, pxf(11.0), bg);
    }
    icons.draw_centered(&mut c, Icon::Grid, lb, px(20), colors.accent);
    // Separator between launcher and tasks.
    c.fill_rect(Rect::new(lb.right() + px(5), px(14), l, px(PANEL_H - 28)), look.border);
    // Taskbar.
    for (id, r) in &tasks {
        let Some(w) = st.wins.iter().find(|w| w.id == *id) else { continue };
        let active = st.focus == Some(*id) && !w.minimized;
        if let Some(bg) = bg_for(PanelHit::Task(*id), active) {
            c.fill_rounded_rect(*r, pxf(10.0), bg);
        }
        let dim = w.minimized;
        let ic = if active { colors.accent } else if dim { colors.text_disabled } else { colors.text_dim };
        let tc = if dim { colors.text_dim } else { colors.text };
        let icon_r = Rect::new(r.x + px(10), r.y, px(18), r.h);
        icons.draw_centered(&mut c, w.icon, icon_r, px(18), ic);
        if r.w > px(64) {
            let s = style(look, 13.5, tc);
            let x = icon_r.right() + px(8);
            draw_text_elided(&mut c, g, &s, Point::new(x, baseline(&s, r.y, r.h)), &w.title, (r.right() - px(10) - x) as f32);
        }
        // Running indicator: a short bar, accent and wider when active.
        let (iw, col) = if active { (px(16), colors.accent) } else { (px(6), colors.border_strong) };
        let ih = px(3);
        c.fill_rounded_rect(Rect::new(r.x + (r.w - iw) / 2, r.bottom() + l, iw, ih), ih as f32 * 0.5, col);
    }
    // Status meters: CPU and memory as two slim vertical gauges.
    if let Some(bg) = bg_for(PanelHit::Status, false) {
        c.fill_rounded_rect(sr, pxf(10.0), bg);
    }
    let mem = (st.status.mem_used.min(st.status.mem_total).saturating_mul(100)).checked_div(st.status.mem_total).unwrap_or(0) as i32;
    power_bolt(&mut c, sr, st.status.power, look);
    for (k, (icon, v)) in [(Icon::Cpu, st.status.cpu.min(100) as i32), (Icon::Memory, mem)].iter().enumerate() {
        let x = sr.x + px(6) + k as i32 * px(30);
        icons.draw_centered(&mut c, *icon, Rect::new(x, sr.y, px(16), sr.h), px(16), colors.text_dim);
        let (tw, m) = (px(5), px(9));
        let track = Rect::new(x + px(19), sr.y + m, tw, sr.h - 2 * m);
        c.fill_rounded_rect(track, tw as f32 * 0.5, look.btn_press);
        let h = (track.h * v / 100).clamp(if *v > 0 { px(2) } else { 0 }, track.h);
        let col = if *v >= 90 { colors.danger } else if *v >= 70 { colors.warning } else { colors.accent };
        c.fill_rounded_rect(Rect::new(track.x, track.bottom() - h, track.w, h), tw as f32 * 0.5, col);
    }
    // Keyboard layout chip.
    if let Some(bg) = bg_for(PanelHit::Layout, false) {
        c.fill_rounded_rect(lr, pxf(10.0), bg);
    }
    let (cx5, cy9) = (px(5), px(9));
    let chip = Rect::new(lr.x + cx5, lr.y + cy9, lr.w - 2 * cx5, lr.h - 2 * cy9);
    c.stroke_rounded_rect(chip, pxf(5.0), l as f32, colors.border_strong);
    text_centered(&mut c, g, &style(look, 11.5, colors.text_dim), chip, st.layout.short_name());
    // Clock.
    if let Some(bg) = bg_for(PanelHit::Clock, st.calendar_open) {
        c.fill_rounded_rect(cr, pxf(10.0), bg);
    }
    let (l1, l2) = st.clock.lines();
    let s1 = style(look, 14.5, colors.text);
    let s2 = style(look, 11.0, colors.text_dim);
    let top = Rect::new(cr.x, cr.y + px(2), cr.w, px(19));
    let bot = Rect::new(cr.x, cr.y + px(19), cr.w, px(16));
    text_centered(&mut c, g, &s1, top, l1.as_str());
    text_centered(&mut c, g, &s2, bot, l2.as_str());
    // Power / quick settings.
    if let Some(bg) = bg_for(PanelHit::Power, st.menu_open) {
        c.fill_rounded_rect(pw, pxf(11.0), bg);
    }
    icons.draw_centered(&mut c, Icon::Power, pw, px(18), colors.text_dim);
}

/// The area of a cache to re-render: all of it when `dirty` or resized (then reallocated).
fn redraw_area(cache: &mut Surface<'static>, size: Size, dirty: bool, part: Rect) -> Rect {
    if cache.size() != size {
        *cache = Surface::new(size.w, size.h);
        return Rect::new(0, 0, size.w, size.h);
    }
    if dirty { Rect::new(0, 0, size.w, size.h) } else { part }
}

/// How a network icon looks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NetLook {
    Up,
    Down,
    Off,
}

/// Bay: the top bar's items over its glass (drawn by the compositor).
fn render_top(p: &mut Panel, st: &PanelState<'_>, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    let area = redraw_area(&mut p.top_cache, p.top.size(), p.dirty, p.top_part);
    p.top_part = Rect::EMPTY;
    if area.is_empty() {
        return;
    }
    let (hover, pressed) = (p.hover, p.pressed);
    let (pw, cr, lr, sr, ar) = (p.power_btn(), p.clock_rect(), p.layout_rect(), p.status_rect(), p.app_rect());
    let (wr, vr, ccr) = (p.win_menu_rect(), p.top_icon(1), p.top_icon(0));
    let (wifi_r, wired_r) = (p.item_rect(PanelHit::Net), p.item_rect(PanelHit::Wired));
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let mut c = p.top_cache.canvas();
    c.set_clip(area);
    c.clear(Color::TRANSPARENT);
    let pill = |c: &mut Canvas<'_>, h: PanelHit, r: Rect, active: bool| {
        let r = r.inset(0, px(3));
        let bg = if pressed == Some(h) || active {
            Some(look.btn_press)
        } else if hover == Some(h) {
            Some(look.btn_hover)
        } else {
            None
        };
        if let Some(bg) = bg {
            c.fill_rounded_rect(r, pxf(5.0), bg);
        }
    };
    let text = colors.text;
    // Quick settings, where the system menu sits on such desktops.
    pill(&mut c, PanelHit::Power, pw, st.menu_open);
    icons.draw_centered(&mut c, Icon::Power, pw, px(15), text);
    use crate::popup::Kind;
    // The app menu: the focused app's name, in a heavier weight (drawn twice, a pixel apart).
    pill(&mut c, PanelHit::AppMenu, ar, st.popup == Some(Kind::App));
    if !p.app.is_empty() {
        let s = style(look, 13.5, text);
        let y = baseline(&s, ar.y, ar.h);
        let max = (ar.w - px(20)) as f32;
        draw_text_elided(&mut c, g, &s, Point::new(ar.x + px(10), y), &p.app, max);
        let s2 = TextStyle { color: text.fade(110), ..s };
        draw_text_elided(&mut c, g, &s2, Point::new(ar.x + px(10) + 1, y), &p.app, max - 1.0);
    }
    // The Window menu.
    pill(&mut c, PanelHit::WinMenu, wr, st.popup == Some(Kind::Window));
    let s = style(look, 13.5, text);
    text_centered(&mut c, g, &s, wr, "Window");
    // Network, sound, Control Centre.
    let cc_open = st.popup == Some(Kind::Control);
    // Each network device: solid when connected, faded and struck through when not (WiFi
    // switched off: fainter still).
    let net_icon = |c: &mut Canvas<'_>, icons: &mut IconCache, icon: Icon, r: Rect, state: NetLook| {
        let col = match state {
            NetLook::Up => text,
            NetLook::Down => text.fade(110),
            NetLook::Off => text.fade(70),
        };
        icons.draw_centered(c, icon, r, px(15), col);
        if state != NetLook::Up {
            // A slash over the icon.
            let (cx, cy, h) = ((r.x + r.w / 2) as f32, (r.y + r.h / 2) as f32, pxf(8.0));
            c.draw_line(PointF::new(cx - h, cy - h), PointF::new(cx + h, cy + h), pxf(1.5), col);
        }
    };
    if let Some(nr) = wifi_r {
        pill(&mut c, PanelHit::Net, nr, st.popup == Some(Kind::Wifi));
        let w = st.net.wifi.as_ref();
        let state = match w {
            Some(w) if !w.on => NetLook::Off,
            Some(w) if w.connected => NetLook::Up,
            _ => NetLook::Down,
        };
        net_icon(&mut c, icons, Icon::Wifi, nr, state);
    }
    if let Some(er) = wired_r {
        pill(&mut c, PanelHit::Wired, er, st.popup == Some(Kind::Wired));
        let state = if st.net.wired == Some(true) { NetLook::Up } else { NetLook::Down };
        net_icon(&mut c, icons, Icon::Network, er, state);
    }
    pill(&mut c, PanelHit::Volume, vr, st.popup == Some(Kind::Sound));
    icons.draw_centered(&mut c, if st.volume == 0 { Icon::VolumeMute } else { Icon::Volume }, vr, px(15), text);
    pill(&mut c, PanelHit::Control, ccr, cc_open);
    // The Control Centre's mark: two switches, one on and one off.
    let (cx, cy) = (ccr.x + ccr.w / 2, ccr.y + ccr.h / 2);
    let (w, h) = (px(15), px(6));
    for (k, on) in [(-1, true), (1, false)] {
        let r = Rect::new(cx - w / 2, cy + k * px(4) - h / 2, w, h);
        c.stroke_rounded_rect(r, h as f32 / 2.0, pxf(1.2), text);
        let kx = if on { r.right() - h } else { r.x };
        c.fill_rounded_rect(Rect::new(kx, r.y, h, h), h as f32 / 2.0, text);
    }
    // Meters: CPU and memory as two small horizontal bars.
    pill(&mut c, PanelHit::Status, sr, false);
    let mem = (st.status.mem_used.min(st.status.mem_total).saturating_mul(100)).checked_div(st.status.mem_total).unwrap_or(0) as i32;
    power_bolt(&mut c, sr, st.status.power, look);
    for (k, (icon, v)) in [(Icon::Cpu, st.status.cpu.min(100) as i32), (Icon::Memory, mem)].iter().enumerate() {
        let x = sr.x + px(4) + k as i32 * px(28);
        icons.draw_centered(&mut c, *icon, Rect::new(x, sr.y, px(13), sr.h), px(13), text);
        let (tw, th) = (px(10), px(4));
        let track = Rect::new(x + px(15), sr.y + (sr.h - th) / 2, tw, th);
        c.fill_rounded_rect(track, th as f32 * 0.5, look.btn_press);
        let w = (track.w * v / 100).clamp(if *v > 0 { px(2) } else { 0 }, track.w);
        let col = if *v >= 90 { colors.danger } else if *v >= 70 { colors.warning } else { text };
        c.fill_rounded_rect(Rect::new(track.x, track.y, w, track.h), th as f32 * 0.5, col);
    }
    // Keyboard layout.
    pill(&mut c, PanelHit::Layout, lr, false);
    text_centered(&mut c, g, &style(look, 12.0, text), lr, st.layout.short_name());
    // Clock: date and time on one line.
    pill(&mut c, PanelHit::Clock, cr, st.calendar_open);
    let (l1, l2) = st.clock.lines();
    let mut line: Buf<48> = Buf::new();
    let _ = core::fmt::Write::write_fmt(&mut line, format_args!("{}  {}", l2.as_str(), l1.as_str()));
    let s = style(look, 13.5, text);
    let w = measure(&s, line.as_str()) as i32;
    draw_text(&mut c, g, &s, Point::new(cr.right() - px(8) - w, baseline(&s, cr.y, cr.h)), line.as_str());
}

/// Bay: the dock's tiles over its glass (drawn by the compositor): the launcher, a separator,
/// one tile per window with a dot under it.
fn render_dock(p: &mut Panel, st: &PanelState<'_>, look: &Look, icons: &mut IconCache) {
    let area = redraw_area(&mut p.cache, p.rect.size(), p.dirty, p.part);
    p.dirty = false;
    p.part = Rect::EMPTY;
    if area.is_empty() {
        return;
    }
    let (hover, pressed) = (p.hover, p.pressed);
    let lb = p.launcher_btn();
    let tasks = p.tasks.clone();
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let mut c = p.cache.canvas();
    c.set_clip(area);
    c.clear(Color::TRANSPARENT);
    let _ = (colors, pxf);
    let app_icons = &mut p.app_icons;
    // A full-bleed icon; dimmed when minimized; lit when hovered, darker when pressed.
    let mut tile = |c: &mut Canvas<'_>, h: PanelHit, r: Rect, t: Tile, dim: bool| {
        let ic = app_icons.get(t, r.w, icons);
        blit_overlay(c, ic, r.origin(), if dim { 140 } else { 255 });
        let shape = crate::appicon::outline(r.x as f32, r.y as f32, r.w as f32);
        if pressed == Some(h) {
            c.fill_path(&shape, Color::rgba(0, 0, 0, 70));
        } else if hover == Some(h) {
            c.fill_path(&shape, Color::rgba(255, 255, 255, 50));
        }
    };
    tile(&mut c, PanelHit::Launcher, lb, Tile::Launcher, false);
    if st.launcher_open {
        dot(&mut c, lb, look, true);
    }
    if !tasks.is_empty() {
        let x = lb.right() + px(D_SEP) / 2;
        c.fill_rect(Rect::new(x, px(14), look.line.max(1), p.rect.h - px(28)), look.border);
    }
    let slots = p.slots.clone();
    for (slot, (key, r)) in slots.iter().zip(&tasks) {
        tile(&mut c, PanelHit::Task(*key), *r, slot.tile, slot.dim);
        if slot.running {
            dot(&mut c, *r, look, slot.focused);
        }
    }
    let _ = st.focus;
}

/// Bay: a dock tile's name, as shown above it on hover.
pub(crate) fn render_label(look: &Look, g: &mut GlyphCache, name: &str) -> Surface<'static> {
    let st = style(look, 13.0, look.ui.colors.text);
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let w = (measure(&st, name) as i32 + px(20)).min(px(300));
    let h = px(26);
    let mut s = Surface::new(w, h);
    {
        let mut c = s.canvas();
        let r = Rect::new(0, 0, w, h);
        c.fill_rounded_rect(r, pxf(7.0), look.popup_bg);
        c.stroke_rounded_rect(r, pxf(7.0), look.line as f32, look.popup_border);
        text_centered(&mut c, g, &st, r, name);
    }
    s
}

/// A lightning bolt in the meters' top-right corner when the supply is weak: yellow when an
/// under-voltage happened since boot, red while it happens (or the CPU is throttled) now.
fn power_bolt(c: &mut Canvas<'_>, r: Rect, power: u8, look: &Look) {
    if power == 0 {
        return;
    }
    let col = if power >= 2 { look.ui.colors.danger } else { look.ui.colors.warning };
    let (s, x, y) = (look.pxf(9.0), (r.right() - look.px(9)) as f32, (r.y + look.px(3)) as f32);
    let mut p = vibe_gfx::Path::new();
    p.move_to(x + s * 0.55, y)
        .line_to(x, y + s * 0.6)
        .line_to(x + s * 0.42, y + s * 0.6)
        .line_to(x + s * 0.3, y + s * 1.1)
        .line_to(x + s * 0.9, y + s * 0.45)
        .line_to(x + s * 0.48, y + s * 0.45)
        .close();
    c.fill_path(&p, col);
}

/// The running dot under a dock tile (brighter for the focused window).
fn dot(c: &mut Canvas<'_>, tile: Rect, look: &Look, strong: bool) {
    let r = look.pxf(2.0);
    let col = if look.dark { Color::rgba(235, 235, 240, if strong { 255 } else { 150 }) } else { Color::rgba(30, 30, 34, if strong { 230 } else { 130 }) };
    c.fill_circle(tile.x as f32 + tile.w as f32 / 2.0, tile.bottom() as f32 + look.pxf(4.0), r, col);
}

// ---------------------------------------------------------------------------------------------
// Launcher

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LauncherHit {
    App(usize),
    Power,
    Inside,
}

pub(crate) struct Launcher {
    pub open: bool,
    /// Open/close fade: (start, opening).
    pub anim: Option<(u64, bool)>,
    pub rect: Rect,
    pub query: String,
    pub matches: Vec<usize>,
    pub sel: usize,
    /// The first row of tiles shown; the grid scrolls by whole rows.
    pub top: usize,
    /// Wheel movement not yet worth a row.
    pub wheel: i32,
    pub hover: Option<LauncherHit>,
    pub cache: Surface<'static>,
    pub dirty: bool,
    /// The UI scale its geometry is computed for.
    pub s: Scale,
    /// The footer's two lines (system name, desktop name).
    pub footer: (&'static str, &'static str),
    /// Bay: the app icons of the grid.
    pub app_icons: AppIcons,
}

const L_W: i32 = 572;
const L_COLS: i32 = 5;
const L_ROWS: i32 = 3;
const L_TILE: Size = Size::new(104, 104);
const L_PAD: i32 = 26;
const L_GRID_Y: i32 = 112;
const L_FOOT: i32 = 60;
pub(crate) const L_ANIM_MS: u32 = 140;

impl Launcher {
    pub fn new() -> Launcher {
        Launcher {
            open: false,
            anim: None,
            rect: Rect::EMPTY,
            query: String::new(),
            matches: Vec::new(),
            sel: 0,
            top: 0,
            wheel: 0,
            hover: None,
            cache: Surface::new(0, 0),
            dirty: true,
            s: Scale::ONE,
            footer: ("vibeOS", "Lagoon desktop"),
            app_icons: AppIcons::new(),
        }
    }

    fn px(&self, v: i32) -> i32 {
        self.s.px(v)
    }

    pub fn size(&self) -> Size {
        let px = |v: i32| self.px(v);
        Size::new(px(L_W), px(L_GRID_Y) + L_ROWS * px(L_TILE.h) + px(12 + L_FOOT))
    }

    pub fn place(&mut self, panel: Rect, s: Scale) {
        if s != self.s {
            self.s = s;
            self.dirty = true;
        }
        let size = self.size();
        self.rect = Rect::new(panel.x, panel.y - self.px(10) - size.h, size.w, size.h);
    }

    pub fn filter(&mut self, apps: &[AppEntry]) {
        self.matches.clear();
        let q = self.query.as_str();
        for (i, a) in apps.iter().enumerate() {
            if q.is_empty() || contains_ci(&a.name, q) {
                self.matches.push(i);
            }
        }
        self.sel = self.sel.min(self.matches.len().saturating_sub(1));
        self.wheel = 0;
        self.show_selected();
        self.dirty = true;
    }

    /// Rows of tiles, shown or not.
    fn rows(&self) -> usize {
        self.matches.len().div_ceil(L_COLS as usize)
    }

    /// The matches whose tiles are shown.
    fn shown(&self) -> core::ops::Range<usize> {
        let first = self.top * L_COLS as usize;
        first..(first + (L_COLS * L_ROWS) as usize).min(self.matches.len())
    }

    /// Scrolls as little as shows the selected tile.
    fn show_selected(&mut self) {
        let (row, rows) = (self.sel / L_COLS as usize, L_ROWS as usize);
        self.top = self.top.clamp((row + 1).saturating_sub(rows), row).min(self.rows().saturating_sub(rows));
    }

    /// Scrolls by `d` pixels of wheel or touchpad movement; a wheel notch (48) is a row. The
    /// selection stays in its column, on a row that is shown. True if the grid moved.
    pub fn scroll(&mut self, d: i32) -> bool {
        let acc = self.wheel.saturating_add(d);
        let rows = acc / 48;
        self.wheel = acc - rows * 48;
        let last = self.rows().saturating_sub(L_ROWS as usize);
        let top = self.top.saturating_add_signed(rows as isize).min(last);
        if top == self.top {
            return false;
        }
        self.top = top;
        let cols = L_COLS as usize;
        let row = (self.sel / cols).clamp(top, top + L_ROWS as usize - 1);
        self.sel = (row * cols + self.sel % cols).min(self.matches.len().saturating_sub(1));
        self.dirty = true;
        true
    }

    /// The scroll bar's thumb, when there are more rows than fit.
    fn thumb(&self) -> Option<Rect> {
        let (rows, fit) = (self.rows() as i32, L_ROWS);
        if rows <= fit {
            return None;
        }
        let (w, m) = (self.px(4), self.px(4));
        let track = fit * self.px(L_TILE.h) - 2 * m;
        let (h, y) = (track * fit / rows, track * self.top as i32 / rows);
        Some(Rect::new(self.px(L_W) - self.px(12), self.px(L_GRID_Y) + m + y, w, h))
    }

    /// The tile of match `k`, which is shown.
    fn tile(&self, k: usize) -> Rect {
        let col = k as i32 % L_COLS;
        let row = k as i32 / L_COLS - self.top as i32;
        let (tw, th) = (self.px(L_TILE.w), self.px(L_TILE.h));
        let x0 = (self.px(L_W) - L_COLS * tw) / 2;
        Rect::new(x0 + col * tw, self.px(L_GRID_Y) + row * th, tw, th)
    }

    fn power_btn(&self) -> Rect {
        let h = self.rect.h;
        let (b, foot) = (self.px(36), self.px(L_FOOT));
        Rect::new(self.px(L_W - L_PAD - 36 + 6), h - foot + (foot - b) / 2, b, b)
    }

    pub fn hit(&self, p: Point) -> Option<LauncherHit> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        if self.power_btn().contains(l) {
            return Some(LauncherHit::Power);
        }
        let i = self.px(4);
        for k in self.shown() {
            if self.tile(k).inset(i, i).contains(l) {
                return Some(LauncherHit::App(k));
            }
        }
        Some(LauncherHit::Inside)
    }

    /// Moves the selection by `dx` columns / `dy` rows (clamped); the grid follows it.
    pub fn nav(&mut self, dx: i32, dy: i32) {
        let n = self.matches.len() as i32;
        if n == 0 {
            return;
        }
        let s = (self.sel as i32 + dx + dy * L_COLS).clamp(0, n - 1);
        if s as usize != self.sel {
            self.sel = s as usize;
            self.show_selected();
            self.dirty = true;
        }
    }
}

/// Case-insensitive (ASCII + Latin-1 lower-casing via `char::to_lowercase`) substring test,
/// without allocating.
fn contains_ci(hay: &str, needle: &str) -> bool {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let hs: Vec<char> = hay.chars().map(lower).collect();
    let ns: Vec<char> = needle.chars().map(lower).collect();
    if ns.is_empty() {
        return true;
    }
    hs.windows(ns.len()).any(|w| w == ns.as_slice())
}

pub(crate) fn render_launcher(l: &mut Launcher, apps: &[AppEntry], look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    l.dirty = false;
    let size = l.rect.size();
    if l.cache.size() != size {
        l.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let shown = l.shown();
    let tiles: Vec<Rect> = shown.clone().map(|k| l.tile(k)).collect();
    let thumb = l.thumb();
    let power = l.power_btn();
    let (hover, sel, matches) = (l.hover, l.sel, l.matches.clone());
    let mut c = l.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let lw = look.line;
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, pxf(18.0), look.popup_bg);
    c.stroke_rounded_rect(full, pxf(18.0), lw as f32, look.popup_border);
    // Search field.
    let field = Rect::new(px(L_PAD), px(24), size.w - 2 * px(L_PAD), px(44));
    let field_bg = if look.dark { Color::hex(0x141A1B) } else { Color::hex(0xEEF2F2) };
    c.fill_rounded_rect(field, pxf(12.0), field_bg);
    c.stroke_rounded_rect(field, pxf(12.0), px(2) as f32, colors.accent);
    icons.draw_centered(&mut c, Icon::Search, Rect::new(field.x + px(12), field.y, px(20), field.h), px(18), colors.text_dim);
    let tx = field.x + px(44);
    let s = style(look, 15.0, colors.text);
    let by = baseline(&s, field.y, field.h);
    let w = if l.query.is_empty() {
        draw_text(&mut c, g, &style(look, 15.0, colors.text_dim), Point::new(tx + px(4), by), "Search apps");
        0.0
    } else {
        draw_text_elided(&mut c, g, &s, Point::new(tx, by), &l.query, (field.right() - px(20) - tx) as f32)
    };
    // Caret (static: no blinking, so an open launcher costs nothing while idle).
    let m12 = px(12);
    c.fill_rect(Rect::new(tx + w as i32 + lw, field.y + m12, px(2), field.h - 2 * m12), colors.accent);
    // Section caption.
    let cap = style(look, 12.0, colors.text_dim);
    let caption = if l.query.is_empty() { "Applications" } else { "Results" };
    draw_text(&mut c, g, &cap, Point::new(px(L_PAD + 2), px(98)), caption);
    // Grid.
    if matches.is_empty() {
        let r = Rect::new(0, px(L_GRID_Y), size.w, L_ROWS * px(L_TILE.h));
        let mut msg: Buf<96> = Buf::new();
        let _ = write!(msg, "No app matches \u{201C}{}\u{201D}", l.query);
        text_centered(&mut c, g, &style(look, 14.0, colors.text_dim), r, msg.as_str());
    }
    for (k, t) in shown.zip(&tiles) {
        let app = matches[k];
        let Some(a) = apps.get(app) else { continue };
        let i4 = px(4);
        let cell = t.inset(i4, i4);
        if k == sel {
            c.fill_rounded_rect(cell, pxf(14.0), colors.accent_soft.fade(if look.dark { 200 } else { 255 }));
            c.stroke_rounded_rect(cell, pxf(14.0), pxf(1.5), colors.accent.fade(150));
        } else if hover == Some(LauncherHit::App(k)) {
            c.fill_rounded_rect(cell, pxf(14.0), look.btn_hover);
        }
        let bs = px(52);
        let badge = Rect::new(cell.x + (cell.w - bs) / 2, cell.y + px(10), bs, bs);
        if look.is_bay() {
            let ic = l.app_icons.get(Tile::App(a.icon), bs, icons);
            c.blit(&ic.view(), ic.bounds(), badge.origin(), BlitMode::Over);
        } else {
            let (bg, fg) = tint(app, look.dark);
            c.fill_rounded_rect(badge, pxf(15.0), bg);
            icons.draw_centered(&mut c, a.icon, badge, px(26), fg);
        }
        let name = Rect::new(cell.x + i4, badge.bottom() + px(6), cell.w - 2 * i4, px(20));
        text_centered(&mut c, g, &style(look, 13.0, colors.text), name, &a.name);
    }
    if let Some(t) = thumb {
        c.fill_rounded_rect(t, t.w as f32 * 0.5, colors.text_dim.fade(140));
    }
    // Footer.
    let foot = px(L_FOOT);
    let fy = size.h - foot;
    let foot_bg = if look.dark { Color::rgba(0, 0, 0, 40) } else { Color::rgba(20, 60, 60, 10) };
    c.set_clip(Rect::new(0, fy, size.w, foot));
    c.fill_rounded_rect(full, pxf(18.0), foot_bg);
    c.reset_clip();
    c.fill_rect(Rect::new(lw, fy, size.w - 2 * lw, lw), look.popup_border);
    let av = px(32);
    let avatar = Rect::new(px(L_PAD - 4), fy + (foot - av) / 2, av, av);
    let ar = av as f32 * 0.5;
    c.fill_circle(avatar.x as f32 + ar, avatar.y as f32 + ar, ar, colors.accent);
    icons.draw_centered(&mut c, Icon::User, avatar, px(18), colors.on_accent);
    let n1 = style(look, 14.0, colors.text);
    draw_text(&mut c, g, &n1, Point::new(avatar.right() + px(10), fy + px(26)), l.footer.0);
    draw_text(&mut c, g, &style(look, 11.5, colors.text_dim), Point::new(avatar.right() + px(10), fy + px(43)), l.footer.1);
    if hover == Some(LauncherHit::Power) {
        c.fill_rounded_rect(power, pxf(10.0), look.btn_hover);
    }
    icons.draw_centered(&mut c, Icon::Power, power, px(18), colors.text_dim);
}

// ---------------------------------------------------------------------------------------------
// Quick settings / power menu

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuItem {
    Dark,
    Layout,
    Motion,
    Restart,
    PowerOff,
    Settings,
}

const MENU: [Option<MenuItem>; 7] = [
    Some(MenuItem::Dark),
    Some(MenuItem::Layout),
    Some(MenuItem::Motion),
    Some(MenuItem::Settings),
    None,
    Some(MenuItem::Restart),
    Some(MenuItem::PowerOff),
];
const M_W: i32 = 248;
const M_ROW: i32 = 38;
const M_SEP: i32 = 11;
const M_PAD: i32 = 6;

pub(crate) struct Menu {
    pub open: bool,
    pub rect: Rect,
    pub hover: Option<usize>,
    pub sel: Option<usize>,
    pub cache: Surface<'static>,
    pub dirty: bool,
    /// The UI scale its geometry is computed for.
    pub s: Scale,
}

/// Values shown in the menu.
pub(crate) struct MenuState {
    pub dark: bool,
    pub layout: Layout,
    pub reduce_motion: bool,
}

impl Menu {
    pub fn new() -> Menu {
        Menu { open: false, rect: Rect::EMPTY, hover: None, sel: None, cache: Surface::new(0, 0), dirty: true, s: Scale::ONE }
    }

    fn rows(s: Scale) -> impl Iterator<Item = (usize, Option<MenuItem>, Rect)> {
        let pad = s.px(M_PAD);
        let mut y = pad;
        MENU.iter().enumerate().map(move |(i, m)| {
            let h = s.px(if m.is_some() { M_ROW } else { M_SEP });
            let r = Rect::new(pad, y, s.px(M_W) - 2 * pad, h);
            y += h;
            (i, *m, r)
        })
    }

    pub fn size(&self) -> Size {
        let h: i32 = Menu::rows(self.s).map(|(_, _, r)| r.h).sum();
        Size::new(self.s.px(M_W), h + 2 * self.s.px(M_PAD))
    }

    /// Opens above `anchor` (screen rect), right-aligned with it.
    pub fn place(&mut self, anchor: Rect, screen: Size, scale: Scale) {
        self.s = scale;
        let s = self.size();
        let m = scale.px(4);
        let x = if anchor.x < screen.w / 2 { anchor.x } else { anchor.right() - s.w };
        let x = x.clamp(m, (screen.w - s.w - m).max(m));
        let y = if anchor.y < screen.h / 2 { anchor.bottom() + scale.px(6) } else { anchor.y - scale.px(10) - s.h };
        self.rect = Rect::new(x, y, s.w, s.h);
    }

    pub fn hit(&self, p: Point) -> Option<Option<usize>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        Some(Menu::rows(self.s).find(|(_, m, r)| m.is_some() && r.contains(l)).map(|(i, _, _)| i))
    }

    pub fn item(i: usize) -> Option<MenuItem> {
        MENU.get(i).copied().flatten()
    }

    /// Moves the keyboard selection to the next/previous item.
    pub fn nav(&mut self, d: i32) {
        let n = MENU.len() as i32;
        let mut i = self.sel.map_or(if d > 0 { -1 } else { n }, |s| s as i32);
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if MENU[i as usize].is_some() {
                break;
            }
        }
        self.sel = Some(i as usize);
        self.dirty = true;
    }
}

pub(crate) fn render_menu(m: &mut Menu, st: &MenuState, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    m.dirty = false;
    let size = m.rect.size();
    if m.cache.size() != size {
        m.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let (hover, sel) = (m.hover, m.sel);
    let scale = m.s;
    let mut c = m.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let lw = look.line;
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, pxf(14.0), look.popup_bg);
    c.stroke_rounded_rect(full, pxf(14.0), lw as f32, look.popup_border);
    for (i, item, r) in Menu::rows(scale) {
        let Some(item) = item else {
            c.fill_rect(Rect::new(r.x + px(8), r.y + (r.h - lw + 1) / 2, r.w - px(16), lw), look.border);
            continue;
        };
        if hover == Some(i) || sel == Some(i) {
            c.fill_rounded_rect(r, pxf(9.0), look.btn_hover);
        }
        let danger = item == MenuItem::PowerOff;
        let (icon, label) = match item {
            MenuItem::Dark => (if st.dark { Icon::Moon } else { Icon::Sun }, "Dark appearance"),
            MenuItem::Layout => (Icon::More, "Keyboard layout"),
            MenuItem::Motion => (Icon::Eye, "Reduce motion"),
            MenuItem::Settings => (Icon::Settings, "All settings\u{2026}"),
            MenuItem::Restart => (Icon::Refresh, "Restart"),
            MenuItem::PowerOff => (Icon::Power, "Shut down"),
        };
        let fg = if danger { colors.danger } else { colors.text };
        let ir = Rect::new(r.x + px(10), r.y, px(18), r.h);
        if item == MenuItem::Layout {
            // No keyboard icon in the set: a small keycap grid drawn in the icon style.
            let kh = px(13);
            let k = Rect::new(ir.x, ir.y + (ir.h - kh) / 2, px(18), kh);
            c.stroke_rounded_rect(k, pxf(2.5), pxf(1.5), colors.text_dim);
            for (dx, dy) in [(4, 3), (8, 3), (12, 3), (4, 6), (8, 6), (12, 6)] {
                c.fill_rect(Rect::new(k.x + px(dx), k.y + px(dy), px(2), px(2)), colors.text_dim);
            }
            c.fill_rect(Rect::new(k.x + px(5), k.y + px(9), px(8), lw), colors.text_dim);
        } else {
            icons.draw_centered(&mut c, icon, ir, px(18), if danger { colors.danger } else { colors.text_dim });
        }
        let s = style(look, 14.0, fg);
        draw_text(&mut c, g, &s, Point::new(r.x + px(40), baseline(&s, r.y, r.h)), label);
        let toggle = match item {
            MenuItem::Dark => Some(st.dark),
            MenuItem::Motion => Some(st.reduce_motion),
            _ => None,
        };
        if let Some(on) = toggle {
            // A miniature switch, matching vibe-ui's.
            let (tw, th) = (px(32), px(18));
            let t = Rect::new(r.right() - px(10) - tw, r.y + (r.h - th) / 2, tw, th);
            let half = th / 2;
            c.fill_rounded_rect(t, th as f32 * 0.5, if on { colors.accent } else { colors.border_strong });
            let kx = if on { t.right() - half } else { t.x + half };
            c.fill_circle(kx as f32, t.y as f32 + th as f32 * 0.5, pxf(7.0), Color::WHITE);
        }
        if item == MenuItem::Layout {
            let s = style(look, 13.0, colors.accent);
            let txt = st.layout.short_name();
            let w = measure(&s, txt) as i32;
            draw_text(&mut c, g, &s, Point::new(r.right() - px(12) - w, baseline(&s, r.y, r.h)), txt);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Window switcher

pub(crate) struct Switcher {
    pub open: bool,
    pub order: Vec<u32>,
    pub sel: usize,
    pub rect: Rect,
    pub tiles: Vec<Rect>,
    pub cache: Surface<'static>,
    pub dirty: bool,
    /// Thumbnails must be (re)rendered from the windows' pixels.
    pub thumbs_dirty: bool,
    /// Tiles (local) to re-render when not `dirty`: selection / hover moves and live
    /// thumbnails repaint their own tiles only.
    pub part: Rect,
    pub hover: Option<usize>,
    /// The UI scale its geometry is computed for.
    pub s: Scale,
}

const S_TILE: Size = Size::new(208, 176);
const S_THUMB: Size = Size::new(184, 120);
const S_PAD: i32 = 18;

impl Switcher {
    pub fn new() -> Switcher {
        Switcher {
            open: false,
            order: Vec::new(),
            sel: 0,
            rect: Rect::EMPTY,
            tiles: Vec::new(),
            cache: Surface::new(0, 0),
            dirty: true,
            thumbs_dirty: true,
            part: Rect::EMPTY,
            hover: None,
            s: Scale::ONE,
        }
    }

    /// Tile `k` (local), if it shows a window.
    pub fn tile(&self, k: usize) -> Option<Rect> {
        if k < self.order.len() { self.tiles.get(k).copied() } else { None }
    }

    pub fn place(&mut self, screen: Size, s: Scale) {
        self.s = s;
        let n = self.order.len().max(1) as i32;
        let (tw, th, pad) = (s.px(S_TILE.w), s.px(S_TILE.h), s.px(S_PAD));
        let per_row = ((screen.w - 2 * pad - s.px(80)) / tw).clamp(1, 6);
        let cols = n.min(per_row);
        let rows = (n + per_row - 1) / per_row;
        let size = Size::new(cols * tw + 2 * pad, rows * th + 2 * pad);
        self.rect = crate::look::center_in(size, Rect::new(0, 0, screen.w, screen.h - s.px(crate::look::PANEL_RESERVE)));
        self.tiles = (0..n).map(|i| Rect::new(pad + (i % per_row) * tw, pad + (i / per_row) * th, tw, th)).collect();
        self.dirty = true;
        self.thumbs_dirty = true;
    }

    pub fn hit(&self, p: Point) -> Option<Option<usize>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        Some(self.tiles.iter().take(self.order.len()).position(|t| t.contains(l)))
    }
}

/// Re-renders the switcher cache: all of it when dirty (or resized), else only the tiles in
/// `s.part` (drawn clipped, so they come out exactly as in a full render).
pub(crate) fn render_switcher(s: &mut Switcher, wins: &[Window], look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    let size = s.rect.size();
    let mut area = if s.dirty || s.thumbs_dirty { Rect::new(0, 0, size.w, size.h) } else { s.part };
    if s.cache.size() != size {
        s.cache = Surface::new(size.w, size.h);
        area = Rect::new(0, 0, size.w, size.h);
    }
    s.dirty = false;
    s.thumbs_dirty = false;
    s.part = Rect::EMPTY;
    if area.is_empty() {
        return;
    }
    let colors = look.ui.colors;
    let (sel, hover) = (s.sel, s.hover);
    let tiles = s.tiles.clone();
    let order = s.order.clone();
    let mut c = s.cache.canvas();
    // Nothing below resets the clip: every operation stays inside `area`.
    c.set_clip(area);
    c.clear(Color::TRANSPARENT);
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let lw = look.line;
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, pxf(20.0), look.popup_bg);
    c.stroke_rounded_rect(full, pxf(20.0), lw as f32, look.popup_border);
    for (k, (id, t)) in order.iter().zip(&tiles).enumerate() {
        if !t.intersects(&area) {
            continue;
        }
        let Some(w) = wins.iter().find(|w| w.id == *id) else { continue };
        let i6 = px(6);
        let cell = t.inset(i6, i6);
        if k == sel {
            c.fill_rounded_rect(cell, pxf(14.0), colors.accent_soft);
            c.stroke_rounded_rect(cell, pxf(14.0), px(2) as f32, colors.accent);
        } else if hover == Some(k) {
            c.fill_rounded_rect(cell, pxf(14.0), look.btn_hover);
        }
        // Thumbnail: the window content scaled to fit, on a neutral card.
        let (thw, thh) = (px(S_THUMB.w), px(S_THUMB.h));
        let area = Rect::new(t.x + (t.w - thw) / 2, t.y + px(14), thw, thh);
        let src = w.pixels.size();
        if src.w > 0 && src.h > 0 {
            let k = (area.w as f32 / src.w as f32).min(area.h as f32 / src.h as f32).min(1.0);
            let (tw, th) = (((src.w as f32 * k) as i32).max(1), ((src.h as f32 * k) as i32).max(1));
            let dst = Rect::new(area.x + (area.w - tw) / 2, area.y + (area.h - th) / 2, tw, th);
            c.fill_rect(dst.outset(lw), look.border);
            c.blit_scaled(&w.pixels.view(), w.pixels.bounds(), dst, Filter::Bilinear);
            if w.minimized {
                c.fill_rect(dst, look.popup_bg.fade(110));
            }
        } else {
            c.fill_rounded_rect(area, pxf(8.0), look.content_bg);
        }
        let label = Rect::new(t.x + px(14), area.bottom() + px(8), t.w - px(28), px(22));
        icons.draw_centered(&mut c, w.icon, Rect::new(label.x, label.y, px(16), label.h), px(16), if k == sel { colors.accent } else { colors.text_dim });
        let st = style(look, 13.0, colors.text);
        let tx = px(22);
        draw_text_elided(&mut c, g, &st, Point::new(label.x + tx, baseline(&st, label.y, label.h)), &w.title, (label.w - tx) as f32);
    }
}

/// Blits a cached overlay surface with an opacity and vertical offset.
pub(crate) fn blit_overlay(c: &mut Canvas<'_>, s: &Surface<'_>, at: Point, opacity: u8) {
    let mode = if opacity == 255 { BlitMode::Over } else { BlitMode::Opacity(opacity) };
    c.blit(&s.view(), s.bounds(), at, mode);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_faces() {
        // 2026-11-30 14:32 UTC: 20_787 days since the epoch.
        let min = 20_787 * 1440 + 14 * 60 + 32;
        let (a, b) = ClockFace::Wall(min).lines();
        assert_eq!(a.as_str(), "14:32");
        assert_eq!(b.as_str(), "Mon 30 Nov");
        let (a, _) = ClockFace::Wall12(min).lines();
        assert_eq!(a.as_str(), "2:32 PM");
        let midnight = 20_787 * 1440 + 5;
        assert_eq!(ClockFace::Wall12(midnight).lines().0.as_str(), "12:05 AM");
        assert_eq!(ClockFace::Wall12(midnight + 12 * 60).lines().0.as_str(), "12:05 PM");
        let (a, b) = ClockFace::Uptime(125).lines();
        assert_eq!((a.as_str(), b.as_str()), ("2:05", "uptime"));
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn buf_truncates_on_char_boundary() {
        let mut b: Buf<4> = Buf::new();
        let _ = write!(b, "aéé");
        assert_eq!(b.as_str(), "aé");
    }

    #[test]
    fn search_is_case_insensitive() {
        assert!(contains_ci("Terminal", "term"));
        assert!(contains_ci("Éditeur", "édit"));
        assert!(!contains_ci("Files", "x"));
    }
}
