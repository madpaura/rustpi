//! Window state, frame geometry, hit testing and the cached title bar.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{draw_text_elided, measure, Canvas, Color, GlyphCache, Path, Point, PointF, Radii, Rect, Size, Surface, TextStyle};
use vibe_proto::{CursorShape, Edges, WindowKind, WindowStates};
use vibe_ui::{Icon, IconCache};

use crate::look::Look;
use crate::ClientId;

/// Geometry state of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Free-floating, rounded, resizable from its edges.
    Normal,
    /// Fills the work area.
    Maximized,
    /// Fills the left half of the work area.
    TiledLeft,
    /// Fills the right half of the work area.
    TiledRight,
    /// Fills the screen, no decorations, above the panel.
    Fullscreen,
}

/// A title-bar button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Ctl {
    Minimize,
    Maximize,
    Close,
}

/// What part of a window a point is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Zone {
    Content(Point),
    Title,
    Button(Ctl),
    Edge(u8),
}

/// Kind of a window animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimKind {
    Open,
    Close,
    Minimize,
    Unminimize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Anim {
    pub kind: AnimKind,
    pub start: u64,
    pub dur: u32,
    /// Minimize/unminimize: the taskbar button the window shrinks into.
    pub target: Rect,
}

/// A frame tween (maximize, restore, tiling).
#[derive(Clone, Copy, Debug)]
pub(crate) struct GeoAnim {
    pub from: Rect,
    pub to: Rect,
    pub start: u64,
    pub dur: u32,
}

/// The client buffer attached to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Buffer {
    pub handle: u32,
    pub w: i32,
    pub h: i32,
    pub stride: usize,
}

/// Frame metrics in a given mode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Decor {
    pub title: i32,
    pub border: i32,
    pub radius: i32,
}

pub(crate) struct Window {
    pub id: u32,
    pub client: ClientId,
    pub cid: u32,
    pub kind: WindowKind,
    pub parent: Option<u32>,
    pub resizable: bool,
    pub skip_taskbar: bool,
    pub title: String,
    pub icon: Icon,
    pub frame: Rect,
    pub restore: Rect,
    pub mode: Mode,
    pub minimized: bool,
    /// Has shown content (first commit done).
    pub mapped: bool,
    pub min: Size,
    pub max: Size,
    pub buffer: Option<Buffer>,
    /// The next commit copies the whole buffer (a new buffer was attached).
    pub full_copy: bool,
    /// Compositor-private copy of the client's pixels (opaque).
    pub pixels: Surface<'static>,
    pub cursor: CursorShape,
    pub sent_size: Size,
    pub sent_states: u8,
    pub configure_wait: bool,
    pub configure_at: u64,
    pub configure_pending: bool,
    pub resizing: bool,
    pub frame_cb: bool,
    pub anim: Option<Anim>,
    pub geo: Option<GeoAnim>,
    /// Area the running animation painted last frame (damaged again next frame).
    pub anim_rect: Rect,
    pub hover: Option<Ctl>,
    pub pressed: Option<Ctl>,
    pub title_cache: Surface<'static>,
    pub title_dirty: bool,
    /// Snapshot of the decorated window for scale/fade animations.
    pub snap: Option<Surface<'static>>,
    pub snap_dirty: bool,
    /// The snapshot scaled to the current animation size.
    pub scaled: Option<Surface<'static>>,
    /// Counts the snapshots made ([`Window::snap`]): the host re-sends a new one to the display
    /// when animating on its planes.
    pub snap_gen: u32,
    /// Destroyed by its client: only its close animation remains.
    pub dying: bool,
    /// Taskbar order (creation sequence).
    pub seq: u32,
    /// How far its shadow reaches beyond the frame ([`Look::reach`]).
    pub reach: i32,
    /// Videos shown in the window on the display's video planes
    /// ([`vibe_proto::Request::VideoShow`]), one per slot, in slot order.
    pub videos: Vec<WinVideo>,
    /// Where the stored pixels keep the client's alpha (content coordinates): its video areas
    /// when it last committed. There they are drawn as they are, over the video planes (the
    /// app's controls); everywhere else they are made opaque.
    pub video_alpha: Vec<Rect>,
}

impl Window {
    /// Where video `v` shows (content coordinates): the client's area, during a mode change
    /// [`WinVideo::refit`], and while the window has a size the client has not drawn at yet
    /// [`Window::video_resized`].
    pub(crate) fn video_area(&self, v: &WinVideo, look: &Look) -> Rect {
        v.refit.or_else(|| self.video_resized(v, look)).unwrap_or(v.area)
    }

    /// The window's video areas are interim (a mode change or a size the client has not drawn
    /// at): the client's pixels there are for another layout, so none of them are kept.
    pub(crate) fn video_interim(&self, look: &Look) -> bool {
        self.videos.iter().any(|v| v.refit.is_some() || self.video_resized(v, look).is_some())
    }

    /// While the content's size differs from the client's last pixels (a resize drag: the
    /// client is a configure and a redraw behind the frame), video `v`'s area scaled to the
    /// new size, the picture's shape kept. The picture then follows the frame every frame
    /// instead of jumping each time the client catches up.
    pub(crate) fn video_resized(&self, v: &WinVideo, look: &Look) -> Option<Rect> {
        let (old, new) = (self.pixels.size(), self.content_size(look));
        if old == new || old.w <= 0 || old.h <= 0 || v.area.is_empty() {
            return None;
        }
        Some(scale_area(v.area, v.crop, old, new))
    }
}

/// `area` (in content of size `old`) scaled to content of size `new`, the picture (`crop`'s
/// shape) letterboxed in the result.
pub(crate) fn scale_area(area: Rect, crop: Rect, old: Size, new: Size) -> Rect {
    let sx = |x: i32| (x as i64 * new.w as i64 / old.w.max(1) as i64) as i32;
    let sy = |y: i32| (y as i64 * new.h as i64 / old.h.max(1) as i64) as i32;
    let r = Rect::from_ltrb(sx(area.x), sy(area.y), sx(area.right()), sy(area.bottom()));
    letterbox(crop, r.size()).translate(r.x, r.y)
}

/// The largest rectangle of `crop`'s shape centred in `size` (even sizes, as I420 wants).
pub(crate) fn letterbox(crop: Rect, size: Size) -> Rect {
    if crop.w <= 0 || crop.h <= 0 || size.w <= 0 || size.h <= 0 {
        return Rect::new(0, 0, size.w.max(0), size.h.max(0));
    }
    let (sw, sh) = (size.w as i64, size.h as i64);
    let (mut w, mut h) = (sw, sw * crop.h as i64 / crop.w as i64);
    if h > sh {
        h = sh;
        w = sh * crop.w as i64 / crop.h as i64;
    }
    let (w, h) = ((w as i32) & !1, (h as i32) & !1);
    Rect::new((size.w - w) / 2, (size.h - h) / 2, w, h)
}

/// One of a window's videos: its slot, buffer number, where in the content (content
/// coordinates, inside it) and which part of the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WinVideo {
    pub slot: u8,
    pub index: u8,
    pub area: Rect,
    pub crop: Rect,
    /// After a mode change (fullscreen, maximize, back), until the client draws at the new
    /// size: where the picture goes meanwhile (content coordinates). The client's own area is
    /// for its old size: the picture would sit small in a corner, or stretch over its controls.
    pub refit: Option<Rect>,
    /// The content size and area before the last mode change: the place the picture takes
    /// again when the window comes back to that size.
    pub before: Option<(Size, Rect)>,
}

/// Inner resize band (inside the frame) and outer band (in the shadow), in pixels.
const EDGE_IN: i32 = 4;
const EDGE_OUT: i32 = 7;
/// Corner hot zone length along each edge.
const CORNER: i32 = 18;
/// Title bar button size.
pub(crate) const BTN_W: i32 = 34;
pub(crate) const BTN_H: i32 = 28;
const BTN_GAP: i32 = 2;
const BTN_MARGIN: i32 = 6;
/// Bay style: round controls of this diameter, this far apart (centre to centre), the first
/// centre this far from the frame's left edge; each answers clicks in a square of the pitch,
/// so the row has no gaps (hovering anywhere over it shows every glyph).
const BAY_DOT: f32 = 12.0;
const BAY_PITCH: i32 = 20;
const BAY_FIRST: i32 = 20;

impl Window {
    pub fn decor(&self, look: &Look) -> Decor {
        decor_for(self.mode, look)
    }

    pub fn content_rect(&self, look: &Look) -> Rect {
        content_of(self.frame, self.decor(look))
    }

    pub fn content_size(&self, look: &Look) -> Size {
        self.content_rect(look).size()
    }

    /// Everything the window may paint (frame + shadow), conservatively.
    pub fn visual_bounds(&self) -> Rect {
        if self.mode == Mode::Fullscreen {
            return self.frame;
        }
        self.frame.outset(self.reach)
    }

    /// Visible on screen (or animating)?
    pub fn drawn(&self) -> bool {
        self.mapped && (!self.minimized || self.anim.is_some())
    }

    /// Takes part in input and focus?
    pub fn interactive(&self) -> bool {
        self.mapped && !self.minimized && !self.dying
    }

    pub fn in_taskbar(&self) -> bool {
        self.mapped && !self.dying && !self.skip_taskbar && self.kind != WindowKind::Utility
    }

    pub fn states(&self, focused: bool) -> WindowStates {
        let mut s = 0;
        if focused {
            s |= WindowStates::FOCUSED;
        }
        match self.mode {
            Mode::Maximized => s |= WindowStates::MAXIMIZED,
            Mode::Fullscreen => s |= WindowStates::FULLSCREEN,
            Mode::TiledLeft | Mode::TiledRight => s |= WindowStates::TILED,
            Mode::Normal => {}
        }
        if self.minimized {
            s |= WindowStates::MINIMIZED;
        }
        if self.resizing {
            s |= WindowStates::RESIZING;
        }
        WindowStates(s)
    }

    /// Clamps a content size to this window's limits.
    pub fn clamp_content(&self, s: Size) -> Size {
        let maxw = if self.max.w > 0 { self.max.w } else { i32::MAX };
        let maxh = if self.max.h > 0 { self.max.h } else { i32::MAX };
        Size::new(s.w.min(maxw).max(self.min.w).max(1), s.h.min(maxh).max(self.min.h).max(1))
    }

    /// The title bar buttons, in title-bar coordinates.
    pub fn buttons(&self, look: &Look) -> ([(Ctl, Rect); 3], usize) {
        let d = self.decor(look);
        let mut out = [(Ctl::Close, Rect::EMPTY); 3];
        if d.title == 0 {
            return (out, 0);
        }
        let mut list = [Ctl::Close; 3];
        let mut n = 1;
        if self.resizable && self.kind == WindowKind::Normal {
            list[n] = Ctl::Maximize;
            n += 1;
        }
        if self.kind == WindowKind::Normal {
            list[n] = Ctl::Minimize;
            n += 1;
        }
        if look.is_bay() {
            // Close, minimize, zoom from the left.
            let p = look.px(BAY_PITCH);
            let y = (d.title - p) / 2;
            let x0 = look.px(BAY_FIRST) - p / 2;
            let order = [Ctl::Close, Ctl::Minimize, Ctl::Maximize];
            for (k, c) in order.iter().filter(|c| list[..n].contains(c)).enumerate() {
                out[k] = (*c, Rect::new(x0 + k as i32 * p, y, p, p));
            }
            return (out, n);
        }
        let (bw, bh) = (look.px(BTN_W), look.px(BTN_H));
        let y = (d.title - bh) / 2;
        let mut x = self.frame.w - look.px(BTN_MARGIN) - bw;
        for (i, c) in list[..n].iter().enumerate() {
            out[i] = (*c, Rect::new(x, y, bw, bh));
            x -= bw + look.px(BTN_GAP);
        }
        (out, n)
    }

    /// What part of the window `p` (screen coordinates) is over, if any.
    pub fn hit(&self, p: Point, look: &Look) -> Option<Zone> {
        let f = self.frame;
        let d = self.decor(look);
        let can_resize = self.resizable && self.mode == Mode::Normal;
        let (edge_in, edge_out, corner) = (look.px(EDGE_IN), look.px(EDGE_OUT), look.px(CORNER));
        if can_resize && f.outset(edge_out).contains(p) && !f.inset(edge_in, edge_in).contains(p) {
            let mut e = 0;
            let (l, r) = (p.x < f.x + edge_in, p.x >= f.right() - edge_in);
            let (t, b) = (p.y < f.y + edge_in, p.y >= f.bottom() - edge_in);
            if l {
                e |= Edges::LEFT;
            }
            if r {
                e |= Edges::RIGHT;
            }
            if t {
                e |= Edges::TOP;
            }
            if b {
                e |= Edges::BOTTOM;
            }
            if l || r {
                if p.y < f.y + corner {
                    e |= Edges::TOP;
                } else if p.y >= f.bottom() - corner {
                    e |= Edges::BOTTOM;
                }
            }
            if t || b {
                if p.x < f.x + corner {
                    e |= Edges::LEFT;
                } else if p.x >= f.right() - corner {
                    e |= Edges::RIGHT;
                }
            }
            // The rounded corners are not part of the window: only resize there.
            return Some(Zone::Edge(e));
        }
        if !f.contains(p) {
            return None;
        }
        if p.y < f.y + d.title {
            let local = Point::new(p.x - f.x, p.y - f.y);
            let (btns, n) = self.buttons(look);
            for (c, r) in &btns[..n] {
                if r.contains(local) {
                    return Some(Zone::Button(*c));
                }
            }
            return Some(Zone::Title);
        }
        let c = self.content_rect(look);
        let x = (p.x - c.x).clamp(0, (c.w - 1).max(0));
        let y = (p.y - c.y).clamp(0, (c.h - 1).max(0));
        Some(Zone::Content(Point::new(x, y)))
    }

    /// Opaque parts of the window (screen coordinates), for occlusion culling: up to two
    /// rectangles avoiding the rounded corners.
    pub fn opaque(&self, look: &Look) -> [Rect; 2] {
        let d = self.decor(look);
        let r = d.radius;
        let f = self.frame;
        if r == 0 {
            return [f, Rect::EMPTY];
        }
        // The hairline border (left, right, bottom) is translucent: not part of the core.
        let b = d.border;
        [Rect::new(f.x + b, f.y + r, f.w - 2 * b, f.h - 2 * r), Rect::new(f.x + r, f.y, f.w - 2 * r, f.h - b)]
    }

    /// Re-renders the title bar cache if needed (which also invalidates the animation
    /// snapshot, drawn from it).
    pub fn refresh_title(&mut self, look: &Look, focused: bool, glyphs: &mut GlyphCache, icons: &mut IconCache) {
        let d = self.decor(look);
        let size = Size::new(self.frame.w.max(0), d.title);
        if !self.title_dirty && self.title_cache.size() == size {
            return;
        }
        self.title_dirty = false;
        self.snap_dirty = true;
        if self.title_cache.size() != size {
            self.title_cache = Surface::new(size.w, size.h);
        }
        let (btns, n) = self.buttons(look);
        let title = &self.title;
        let maximized = self.mode != Mode::Normal;
        let (hover, pressed, icon) = (self.hover, self.pressed, self.icon);
        let mut c = self.title_cache.canvas();
        c.clear(Color::TRANSPARENT);
        if size.h == 0 {
            return;
        }
        let r = d.radius as f32;
        let bg = if focused { look.title_bg } else { look.title_bg_idle };
        let full = Rect::new(0, 0, size.w, size.h);
        c.fill_rounded_rect(full, Radii::top(r), bg);
        let px = |v: i32| look.px(v);
        let l = look.line;
        if d.border > 0 {
            // The frame hairline: a rounded outline taller than the bar, clipped to it.
            c.stroke_rounded_rect(Rect::new(0, 0, size.w, size.h + 2 * d.radius + 2 * l), Radii::all(r), l as f32, look.border);
        }
        c.fill_rect(Rect::new(d.border, size.h - l, size.w - 2 * d.border, l), look.title_sep);
        if look.is_bay() {
            bay_title(&mut c, look, focused, &btns[..n], (hover, pressed), maximized, title, glyphs);
            return;
        }
        let colors = &look.ui.colors;
        // App badge: the app icon on a soft accent tile.
        let bs = px(24);
        let badge = Rect::new(px(12), (size.h - bs) / 2, bs, bs);
        let (badge_bg, badge_fg) = if focused {
            (colors.accent_soft, colors.accent)
        } else {
            (Color::rgba(128, 140, 140, 30), look.title_fg_idle)
        };
        c.fill_rounded_rect(badge, look.pxf(7.0), badge_bg);
        icons.draw_centered(&mut c, icon, badge, px(16), badge_fg);
        // Title.
        let fg = if focused { look.title_fg } else { look.title_fg_idle };
        let style = TextStyle::new(look.ui.fonts.ui, look.pxf(14.0), fg);
        let lm = style.line_metrics();
        let baseline = ((size.h as f32 + lm.ascent - lm.descent) / 2.0) as i32;
        let left = badge.right() + px(10);
        let right = if n > 0 { btns[n - 1].1.x - px(8) } else { size.w - px(12) };
        draw_text_elided(&mut c, glyphs, &style, Point::new(left, baseline), title, (right - left).max(0) as f32);
        // Buttons.
        for (ctl, rect) in &btns[..n] {
            let hot = hover == Some(*ctl);
            let down = pressed == Some(*ctl);
            let mut ic = if focused { colors.text_dim } else { look.title_fg_idle };
            if hot || down {
                let fill = match (ctl, down) {
                    (Ctl::Close, false) => colors.danger,
                    (Ctl::Close, true) => colors.danger_hover,
                    (_, false) => look.btn_hover,
                    (_, true) => look.btn_press,
                };
                c.fill_rounded_rect(*rect, look.pxf(7.0), fill);
                ic = if *ctl == Ctl::Close { colors.on_danger } else { colors.text };
            }
            match ctl {
                Ctl::Maximize if maximized => {
                    // "Restore": two stacked squares.
                    let cx = rect.x + rect.w / 2;
                    let cy = rect.y + rect.h / 2;
                    let (a, b, n9) = (px(3), px(6), px(9));
                    let (rr, sw) = (look.pxf(2.0), look.pxf(1.4));
                    c.stroke_rounded_rect(Rect::new(cx - a, cy - b, n9, n9), rr, sw, ic);
                    c.fill_rounded_rect(Rect::new(cx - b, cy - a, n9, n9), rr, bg);
                    c.stroke_rounded_rect(Rect::new(cx - b, cy - a, n9, n9), rr, sw, ic);
                }
                Ctl::Maximize => icons.draw_centered(&mut c, Icon::Maximize, *rect, px(16), ic),
                Ctl::Minimize => icons.draw_centered(&mut c, Icon::Minimize, *rect, px(16), ic),
                Ctl::Close => icons.draw_centered(&mut c, Icon::Close, *rect, px(16), ic),
            }
        }
    }
}

/// The Bay title bar's controls and centred title (the bar and its hairlines are drawn).
#[allow(clippy::too_many_arguments)]
fn bay_title(
    c: &mut Canvas<'_>,
    look: &Look,
    focused: bool,
    btns: &[(Ctl, Rect)],
    (hover, pressed): (Option<Ctl>, Option<Ctl>),
    maximized: bool,
    title: &str,
    glyphs: &mut GlyphCache,
) {
    let (w, h) = (c.size().w, c.size().h);
    // Over the row, every control shows its glyph, and an unfocused window's grey controls
    // take their colours.
    let lit = hover.is_some() || pressed.is_some();
    let r = look.pxf(BAY_DOT / 2.0);
    let line = look.pxf(1.0).max(1.0);
    for (ctl, rect) in btns {
        let (cx, cy) = (rect.x as f32 + rect.w as f32 / 2.0, rect.y as f32 + rect.h as f32 / 2.0);
        let (fill, ring, down, mark) = match ctl {
            Ctl::Close => (0xFF5F57, 0xE0443E, 0xBF4942, Color::rgba(77, 0, 0, 210)),
            Ctl::Minimize => (0xFEBC2E, 0xDEA123, 0xBF8E22, Color::rgba(120, 66, 0, 210)),
            Ctl::Maximize => (0x28C840, 0x1AAB29, 0x1D9730, Color::rgba(0, 86, 0, 210)),
        };
        let (fill, ring) = if focused || lit {
            (Color::hex(if pressed == Some(*ctl) { down } else { fill }), Color::hex(ring))
        } else if look.dark {
            (Color::hex(0x4B4B4F), Color::rgba(0, 0, 0, 70))
        } else {
            (Color::hex(0xD9D9DC), Color::rgba(0, 0, 0, 34))
        };
        c.fill_circle(cx, cy, r, fill);
        c.stroke_circle(cx, cy, r - line / 2.0, line * 0.8, ring);
        if !lit {
            continue;
        }
        let a = r * 0.45;
        let sw = look.pxf(1.1).max(1.0);
        match ctl {
            Ctl::Close => {
                c.draw_line(PointF::new(cx - a, cy - a), PointF::new(cx + a, cy + a), sw, mark);
                c.draw_line(PointF::new(cx - a, cy + a), PointF::new(cx + a, cy - a), sw, mark);
            }
            Ctl::Minimize => c.draw_line(PointF::new(cx - a * 1.2, cy), PointF::new(cx + a * 1.2, cy), sw, mark),
            Ctl::Maximize => {
                // Two corner triangles: outward to zoom, inward to restore.
                let (t, e) = (r * 0.62, r * 0.16);
                let mut p = Path::new();
                if maximized {
                    p.move_to(cx - e, cy - e).line_to(cx - e, cy - t).line_to(cx - t, cy - e).close();
                    p.move_to(cx + e, cy + e).line_to(cx + e, cy + t).line_to(cx + t, cy + e).close();
                } else {
                    let k = t * 1.1;
                    p.move_to(cx - t, cy - t).line_to(cx - t + k, cy - t).line_to(cx - t, cy - t + k).close();
                    p.move_to(cx + t, cy + t).line_to(cx + t - k, cy + t).line_to(cx + t, cy + t - k).close();
                }
                c.fill_path(&p, mark);
            }
        }
    }
    // The title, centred on the whole bar; elided between the controls and their mirror.
    let fg = if focused { look.title_fg } else { look.title_fg_idle };
    let style = TextStyle::new(look.ui.fonts.ui, look.pxf(13.5), fg);
    let lm = style.line_metrics();
    let baseline = ((h as f32 + lm.ascent - lm.descent) / 2.0) as i32;
    let left = btns.iter().map(|(_, r)| r.right()).max().unwrap_or(0) + look.px(10);
    let avail = (w - 2 * left).max(0) as f32;
    let tw = measure(&style, title);
    let x = if tw <= avail { ((w as f32 - tw) / 2.0) as i32 } else { left };
    draw_text_elided(c, glyphs, &style, Point::new(x, baseline), title, avail);
}

pub(crate) fn decor_for(mode: Mode, look: &Look) -> Decor {
    match mode {
        Mode::Fullscreen => Decor { title: 0, border: 0, radius: 0 },
        Mode::Maximized | Mode::TiledLeft | Mode::TiledRight => Decor { title: look.title_h, border: 0, radius: 0 },
        Mode::Normal => Decor { title: look.title_h, border: look.line, radius: look.radius },
    }
}

pub(crate) fn content_of(frame: Rect, d: Decor) -> Rect {
    Rect::new(frame.x + d.border, frame.y + d.title, frame.w - 2 * d.border, frame.h - d.title - d.border)
}

pub(crate) fn frame_for(content: Size, d: Decor) -> Size {
    Size::new(content.w + 2 * d.border, content.h + d.title + d.border)
}
