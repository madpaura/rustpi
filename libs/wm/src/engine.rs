//! [`Engine`]: the compositor engine and its host API (see the crate docs for the contract).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, GlyphCache, Point, Rect, Region, ShadowCache, Size, Surface};
use vibe_proto::{Event, Request};
use vibe_ui::{Fonts, IconCache, Scale};

use crate::calendar::Calendar;
use crate::cursor::{CursorImage, CursorKind, CursorSet};
use crate::keymap::{Keyboard, Layout};
use crate::look::Look;
use crate::shell::{ClockFace, Launcher, Menu, Panel, Switcher};
use crate::window::{Ctl, Window};
use crate::{AppEntry, ClientId, ClientMemory, Config, HostAction, Status};

/// Pointer grab: who receives pointer events while buttons are held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grab {
    None,
    /// A button went down in a window's content: it gets all motion until release.
    Client { win: u32 },
    /// Dragging a window by its title bar.
    Move { win: u32, off: Point, start: Point, moved: bool },
    /// Resizing from `edges`.
    Resize { win: u32, edges: u8, start: Point, frame: Rect },
    /// A title-bar button is held.
    Ctl { win: u32, ctl: Ctl },
    /// A shell item is held (activated on release over the same item).
    Shell(crate::input::ShellTarget),
}

/// Per-client state.
pub(crate) struct Client {
    pub id: ClientId,
    pub greeted: bool,
    pub name: String,
    pub icon: vibe_ui::Icon,
    pub windows: u32,
    pub queued: u32,
    pub errors: u32,
    /// Settings subscription: 0 none, 1 `GetSettings` (gets `Settings` events), 2
    /// `GetFullSettings` (gets `FullSettings` events).
    pub settings_sub: u8,
    /// The launcher command this client's process was started with ([`Engine::client_pid`]).
    pub app: Option<String>,
}

/// A process the host started for a launcher entry ([`Engine::app_launched`]).
pub(crate) struct Launch {
    pub pid: u64,
    pub command: String,
    pub at: u64,
    /// The client it became, once it connected.
    pub client: Option<ClientId>,
}

/// A launch counts as starting (a `single` app is not started again) this long at most.
pub(crate) const LAUNCH_WAIT_MS: u64 = 10_000;

/// Counters for tests and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames rendered.
    pub frames: u64,
    /// Pixels composited (sum of damaged areas).
    pub pixels: u64,
    /// Client commits processed.
    pub commits: u64,
    /// Pixels copied from client buffers.
    pub copied: u64,
}

/// The compositor engine: scene, window management, input routing, client protocol, shell
/// and damage-tracked rendering. Pure: it never blocks, reads no clock and performs no I/O.
pub struct Engine {
    pub(crate) screen: Size,
    pub(crate) frame_interval: u64,
    pub(crate) reduce_motion: bool,
    pub(crate) sw_cursor: bool,
    /// The display has a video plane (set by the host).
    pub(crate) video_plane: bool,
    /// The picture formats it takes (`vibe_proto::video_format_bit`).
    pub(crate) video_formats: u32,
    /// Windows animate on the display's planes: the host can ([`Engine::set_anim_planes`]) and
    /// the user wants it ([`vibe_proto::Settings::gpu_anim`]). See [`Engine::anim_planes`].
    pub(crate) anim_planes: bool,
    pub(crate) anim_capable: bool,
    pub(crate) gpu_anim: bool,
    /// [`Config::mirror`], [`Config::screen_side`] and how many screens the host has
    /// ([`Engine::set_screens_connected`]).
    pub(crate) mirror: bool,
    pub(crate) screen_side: u8,
    pub(crate) screens: u8,
    pub(crate) show_clock: bool,
    pub(crate) tz_minutes: i32,
    pub(crate) clock_24h: bool,
    pub(crate) sound_output: u8,
    pub(crate) volume: u8,

    pub(crate) fonts: Fonts,
    pub(crate) look: Look,
    pub(crate) glyphs: GlyphCache,
    pub(crate) icons: IconCache,
    pub(crate) shadows: ShadowCache,
    pub(crate) wallpaper: Surface<'static>,
    /// Which wallpaper, the picture being loaded, the fade, the slideshow.
    pub(crate) wall: crate::wallpaper::Wall,
    /// Bay: the frosted wallpaper under the top bar and under the dock's strip, the dock's
    /// rounded glass (for the dock rectangle it was cut for), and whether the wallpaper
    /// changed since they were made.
    pub(crate) frost_top: Surface<'static>,
    pub(crate) frost_bottom: Surface<'static>,
    pub(crate) dock_glass: Surface<'static>,
    pub(crate) dock_glass_rect: Rect,
    pub(crate) frost_dirty: bool,
    /// Coverage of a bottom-left content corner (`corner_r²`).
    pub(crate) corner: Vec<u8>,
    pub(crate) corner_r: i32,
    pub(crate) cursors: CursorSet,
    /// Cursor size at 100 % ([`Config::cursor_size`]).
    pub(crate) cursor_base: i32,
    /// The screens, in desktop coordinates: `[0]` the primary one (top-left at the origin,
    /// `screen` pixels: the panel, dock and launcher live there), then the others where the
    /// host placed them ([`Engine::set_outputs`]).
    pub(crate) outputs: Vec<Rect>,
    /// Their bounding box: where windows may go.
    pub(crate) desktop: Rect,
    /// The mode the display booted in.
    pub(crate) boot_screen: Size,
    /// [`Config::fixed_resolution`].
    pub(crate) fixed_resolution: bool,
    /// [`Config::modes`].
    pub(crate) modes: Vec<vibe_proto::Resolution>,

    /// Windows, bottom to top.
    pub(crate) wins: Vec<Window>,
    pub(crate) next_win: u32,
    pub(crate) next_seq: u32,
    pub(crate) focus: Option<u32>,
    /// Most recently focused first.
    pub(crate) mru: Vec<u32>,
    pub(crate) clients: Vec<Client>,
    /// Recent launches, to tie their processes to clients (bounded, newest last).
    pub(crate) launches: Vec<Launch>,
    pub(crate) next_client: u32,

    pub(crate) kbd: Keyboard,
    pub(crate) pointer: Point,
    pub(crate) buttons: u8,
    pub(crate) grab: Grab,
    pub(crate) pointer_win: Option<u32>,
    pub(crate) last_title_click: Option<(u64, Point, u32)>,
    pub(crate) cursor: Option<CursorKind>,
    pub(crate) cursor_changed: bool,
    pub(crate) snap: Option<(crate::window::Mode, Rect)>,
    pub(crate) consumed: [u64; 4],
    pub(crate) logo_alone: bool,

    pub(crate) apps: Vec<AppEntry>,
    pub(crate) status: Status,
    pub(crate) wall_offset: Option<i64>,
    pub(crate) clock_face: ClockFace,
    pub(crate) panel: Panel,
    pub(crate) launcher: Launcher,
    pub(crate) menu: Menu,
    /// Bay: the open popup menu (app, Window, dock, Control Centre).
    pub(crate) popup: crate::popup::Popup,
    /// Bay: the dock's pinned apps, launcher names separated by commas.
    pub(crate) dock_pins: String,
    /// The accent colour (an index into [`vibe_proto::ACCENTS`]).
    pub(crate) accent: u8,
    /// Bay: the network as the top bar shows it.
    pub(crate) net: crate::NetStatus,
    pub(crate) calendar: Calendar,
    pub(crate) switcher: Switcher,
    pub(crate) clipboard: String,
    /// Bumped at every clipboard change (the remote desktop forwards them).
    pub(crate) clipboard_seq: u64,

    pub(crate) now: u64,
    /// Panel visibility at the last frame (it hides under a top fullscreen window).
    pub(crate) panel_was_hidden: bool,
    pub(crate) damage: Region,
    pub(crate) last_frame: Option<u64>,
    pub(crate) events: VecDeque<(ClientId, Event)>,
    pub(crate) actions: VecDeque<HostAction>,
    pub(crate) stats: Stats,
}

/// Snapshot of a window for the host / tests ([`Engine::windows`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// Owning client.
    pub client: ClientId,
    /// The client's id for the window.
    pub id: u32,
    /// Title.
    pub title: String,
    /// Outer frame (decorations included), screen coordinates.
    pub frame: Rect,
    /// Content area, screen coordinates.
    pub content: Rect,
    /// Geometry mode.
    pub mode: crate::Mode,
    /// Minimized?
    pub minimized: bool,
    /// Has keyboard focus?
    pub focused: bool,
    /// Visible (mapped: the client committed at least once)?
    pub mapped: bool,
}

/// The screen size as a protocol resolution.
pub(crate) fn res_of(s: Size) -> vibe_proto::Resolution {
    vibe_proto::Resolution::new(s.w.clamp(0, u16::MAX as i32) as u16, s.h.clamp(0, u16::MAX as i32) as u16)
}

/// Glyph cache budget: 512 KiB at 100 %, growing with the glyph area (scale²).
fn glyph_budget(s: Scale) -> usize {
    let p = s.percent() as usize;
    512 * 1024 * p * p / 10_000
}

/// Cursor image size for a 100 % size `base` at scale `s` (at most 64: the hardware cursor).
fn cursor_px(base: i32, s: Scale) -> i32 {
    s.px(base).min(64)
}

fn corner_mask(r: i32) -> Vec<u8> {
    let mut v = Vec::with_capacity((r * r) as usize);
    let rf = r as f32;
    for y in 0..r {
        for x in 0..r {
            let dx = rf - (x as f32 + 0.5);
            let dy = y as f32 + 0.5;
            let d2 = dx * dx + dy * dy;
            // Signed distance to the circle edge, via a cheap sqrt (Newton from a guess).
            let mut s = if d2 > 0.0 { (d2 + rf * rf) / (2.0 * rf) } else { 0.0 };
            for _ in 0..3 {
                if s > 0.0 {
                    s = 0.5 * (s + d2 / s);
                }
            }
            let cov = (0.5 - (s - rf)).clamp(0.0, 1.0);
            v.push((cov * 255.0 + 0.5) as u8);
        }
    }
    v
}

impl Engine {
    /// Creates the engine for a screen of `cfg.screen` pixels. `fonts` are the desktop fonts
    /// (as for vibe-ui). Renders the wallpaper and rasterizes the cursors (a few ms).
    pub fn new(cfg: Config, fonts: Fonts) -> Engine {
        let screen = Size::new(cfg.screen.w.clamp(64, vibe_gfx::MAX_DIM), cfg.screen.h.clamp(64, vibe_gfx::MAX_DIM));
        let scale = Scale::new(vibe_proto::clamp_scale(res_of(screen), cfg.scale)).unwrap_or(Scale::ONE);
        let look = Look::new(fonts, cfg.dark, cfg.window_style, cfg.accent, scale);
        let corner_r = look.radius - look.line;
        let mut kbd = Keyboard::new(cfg.layout);
        kbd.repeat_delay = cfg.repeat_delay_ms;
        kbd.repeat_interval = cfg.repeat_interval_ms;
        let mut e = Engine {
            screen,
            outputs: alloc::vec![Rect::new(0, 0, screen.w, screen.h)],
            desktop: Rect::new(0, 0, screen.w, screen.h),
            frame_interval: cfg.frame_interval_ms.max(1) as u64,
            reduce_motion: cfg.reduce_motion,
            sw_cursor: cfg.software_cursor,
            video_plane: false,
            video_formats: 0,
            anim_planes: false,
            anim_capable: false,
            gpu_anim: cfg.gpu_anim,
            mirror: cfg.mirror,
            screen_side: cfg.screen_side.min(vibe_proto::SCREEN_BELOW),
            screens: 1,
            show_clock: cfg.clock,
            tz_minutes: cfg.tz_minutes,
            clock_24h: cfg.clock_24h,
            sound_output: cfg.sound_output,
            volume: cfg.volume.min(100),
            fonts,
            look,
            glyphs: GlyphCache::new(glyph_budget(scale)),
            icons: IconCache::new(),
            shadows: ShadowCache::new(6),
            wallpaper: Surface::new(0, 0),
            wall: crate::wallpaper::Wall::new(&cfg.wallpaper, cfg.wallpaper_minutes, cfg.identity),
            frost_top: Surface::new(0, 0),
            frost_bottom: Surface::new(0, 0),
            dock_glass: Surface::new(0, 0),
            dock_glass_rect: Rect::EMPTY,
            frost_dirty: true,
            corner: corner_mask(corner_r),
            corner_r,
            cursors: CursorSet::new(cursor_px(cfg.cursor_size, scale), cfg.accent),
            cursor_base: cfg.cursor_size,
            boot_screen: cfg.boot_screen.unwrap_or(screen),
            fixed_resolution: cfg.fixed_resolution,
            modes: cfg.modes.clone(),
            wins: Vec::new(),
            next_win: 1,
            next_seq: 0,
            focus: None,
            mru: Vec::new(),
            clients: Vec::new(),
            launches: Vec::new(),
            next_client: 1,
            kbd,
            pointer: Point::new(screen.w / 2, screen.h / 2),
            buttons: 0,
            grab: Grab::None,
            pointer_win: None,
            last_title_click: None,
            cursor: Some(CursorKind::Arrow),
            cursor_changed: true,
            snap: None,
            consumed: [0; 4],
            logo_alone: false,
            apps: cfg.apps,
            status: Status::default(),
            wall_offset: None,
            clock_face: ClockFace::Uptime(0),
            panel: Panel::new(screen, scale, look.is_bay()),
            launcher: Launcher {
                footer: match cfg.identity {
                    Some(vibe_brand::Identity::RaspberryPi) => ("RustPi", "Raspberry Pi desktop"),
                    Some(vibe_brand::Identity::BananaPi) => ("RustPi", "Banana Pi desktop"),
                    None => ("vibeOS", "Lagoon desktop"),
                },
                ..Launcher::new()
            },
            menu: Menu::new(),
            popup: crate::popup::Popup::new(),
            dock_pins: cfg.dock_pins.clone(),
            accent: if (cfg.accent as usize) < vibe_proto::ACCENTS.len() { cfg.accent } else { 0 },
            net: crate::NetStatus::default(),
            calendar: Calendar::new(),
            switcher: Switcher::new(),
            clipboard: String::new(),
            clipboard_seq: 0,
            now: 0,
            panel_was_hidden: false,
            damage: Region::new(),
            last_frame: None,
            events: VecDeque::new(),
            actions: VecDeque::new(),
            stats: Stats::default(),
        };
        if e.look.is_bay() {
            e.rebuild_dock();
        }
        e.place_launcher();
        let apps = core::mem::take(&mut e.apps);
        e.launcher.filter(&apps);
        e.apps = apps;
        e.initial_wallpaper();
        e.damage_all();
        e
    }

    // -----------------------------------------------------------------------------------------
    // Configuration

    /// Screen size (the primary screen's, with several).
    pub fn screen_size(&self) -> Size {
        self.screen
    }

    /// How the user wants several screens: mirrored, else where the others sit
    /// ([`vibe_proto::SCREEN_RIGHT`] ...).
    pub fn screen_arrangement(&self) -> (bool, u8) {
        (self.mirror, self.screen_side)
    }

    /// How many screens the host drives (Settings shows the arrangement with more than one).
    pub fn set_screens_connected(&mut self, n: u8) {
        if n.max(1) != self.screens {
            self.screens = n.max(1);
            self.broadcast_settings();
        }
    }

    /// The screens in desktop coordinates: `[0]` the primary one, then the others.
    pub fn outputs(&self) -> &[Rect] {
        &self.outputs
    }

    /// The desktop: the bounding box of every screen.
    pub fn desktop(&self) -> Rect {
        self.desktop
    }

    /// Places more screens beside the primary one (`others`, desktop coordinates, the primary
    /// being `(0, 0)` and [`Engine::screen_size`]); empty: the primary alone. A screen that is
    /// empty or overlaps one already placed is left out. Windows are re-fitted onto the screens
    /// they are on (or the nearest one) and everything is repainted.
    pub fn set_outputs(&mut self, others: &[Rect]) {
        let mut outs = alloc::vec![Rect::new(0, 0, self.screen.w, self.screen.h)];
        for r in others {
            if !r.is_empty() && !outs.iter().any(|o| o.intersects(r)) {
                outs.push(*r);
            }
        }
        if outs == self.outputs {
            return;
        }
        self.outputs = outs;
        self.desktop = self.outputs.iter().fold(Rect::EMPTY, |a, r| a.union(r));
        self.refit_windows();
        self.pointer = self.onto_outputs(self.pointer.x, self.pointer.y);
        self.damage_all();
    }

    /// The screen containing `p`, else the nearest one.
    pub(crate) fn output_at(&self, p: Point) -> Rect {
        let d2 = |o: &Rect| {
            let dx = (o.x - p.x).max(p.x - (o.right() - 1)).max(0) as i64;
            let dy = (o.y - p.y).max(p.y - (o.bottom() - 1)).max(0) as i64;
            dx * dx + dy * dy
        };
        self.outputs
            .iter()
            .copied()
            .min_by_key(d2)
            .unwrap_or(Rect::new(0, 0, self.screen.w, self.screen.h))
    }

    /// The screen a frame is on: the one holding its centre (else the nearest).
    pub(crate) fn output_of(&self, f: Rect) -> Rect {
        self.output_at(Point::new(f.x + f.w / 2, f.y + f.h / 2))
    }

    /// Where windows maximize on screen `out`: the primary's [`Engine::work_area`], another
    /// screen whole (the panel and dock are on the primary).
    pub(crate) fn work_area_on(&self, out: Rect) -> Rect {
        if out == self.outputs[0] { self.work_area() } else { out }
    }

    /// `(x, y)` moved onto the nearest screen (screens of different sizes leave corners of the
    /// desktop that no screen shows: the pointer never goes there).
    pub(crate) fn onto_outputs(&self, x: i32, y: i32) -> Point {
        let o = self.output_at(Point::new(x, y));
        Point::new(x.clamp(o.x, o.right() - 1), y.clamp(o.y, o.bottom() - 1))
    }

    /// The area windows maximize into (the screen minus the panel; Bay: minus the top bar and
    /// the dock).
    pub fn work_area(&self) -> Rect {
        let top = self.look.top_reserve();
        Rect::new(0, top, self.screen.w, self.screen.h - top - self.look.panel_reserve())
    }

    /// Places the launcher above the panel: at its left end (Lagoon) or centred over the dock
    /// (Bay), inside the screen.
    pub(crate) fn place_launcher(&mut self) {
        let s = self.look.s;
        if !self.look.is_bay() {
            self.launcher.place(self.panel.rect, s);
            return;
        }
        let lw = self.launcher.size().w;
        let p = self.panel.rect;
        let m = s.px(8);
        let x = (p.x + (p.w - lw) / 2).clamp(m, (self.screen.w - lw - m).max(m));
        self.launcher.place(Rect::new(x, p.y, p.w, p.h), s);
    }

    /// The UI scale.
    pub fn scale(&self) -> Scale {
        self.look.s
    }

    /// Changes the UI scale (lowered to the largest one allowed on this screen, see
    /// [`vibe_proto::scale_allowed`]): rebuilds the look, cursors and shell, keeps every
    /// normal window's logical size and relative position (re-fitting maximized, tiled and
    /// fullscreen ones), rescales size limits, configures every window and tells clients.
    pub fn set_scale(&mut self, scale: Scale) {
        let scale = Scale::new(vibe_proto::clamp_scale(res_of(self.screen), scale.percent())).unwrap_or(Scale::ONE);
        let old = self.look.s;
        if scale == old {
            return;
        }
        self.look = Look::new(self.fonts, self.look.dark, self.look.style, self.accent, scale);
        self.corner_r = self.look.radius - self.look.line;
        self.corner = corner_mask(self.corner_r);
        self.glyphs = GlyphCache::new(glyph_budget(scale));
        self.icons = IconCache::new();
        self.shadows = ShadowCache::new(6);
        self.cursors = CursorSet::new(cursor_px(self.cursor_base, scale), self.accent);
        self.cursor_changed = true;
        self.panel.place(self.screen, scale, self.look.is_bay());
        self.place_launcher();
        self.launcher.dirty = true;
        self.menu.open = false;
        self.menu.dirty = true;
        self.calendar.open = false;
        self.calendar.dirty = true;
        self.switcher.open = false;
        self.snap = None;
        let (o, n) = (old.percent() as i64, scale.percent() as i64);
        let k = |v: i32| ((v as i64 * n + o / 2) / o) as i32;
        for i in 0..self.wins.len() {
            let look = self.look;
            let w = &mut self.wins[i];
            w.reach = look.reach;
            w.title_dirty = true;
            w.snap_dirty = true;
            w.geo = None;
            w.min = Size::new(k(w.min.w), k(w.min.h));
            w.max = Size::new(if w.max.w > 0 { k(w.max.w) } else { 0 }, if w.max.h > 0 { k(w.max.h) } else { 0 });
            // The normal frame: same logical content size, same relative centre.
            let d = crate::window::decor_for(crate::Mode::Normal, &look);
            let rescale = |f: Rect, old_d: crate::window::Decor| -> Rect {
                let c = crate::window::content_of(f, old_d);
                let size = crate::window::frame_for(Size::new(k(c.w).max(1), k(c.h).max(1)), d);
                // The screen is unchanged: keeping the centre keeps the relative position.
                let (cx, cy) = (f.x + f.w / 2, f.y + f.h / 2);
                Rect::new(cx - size.w / 2, cy - size.h / 2, size.w, size.h)
            };
            let old_look_d = crate::window::Decor { title: old.px(crate::look::TITLE_H), border: old.line(), radius: old.px(crate::look::RADIUS) };
            w.restore = rescale(w.restore, old_look_d);
            if w.mode == crate::Mode::Normal {
                w.frame = rescale(w.frame, old_look_d);
            }
        }
        for i in 0..self.wins.len() {
            let (mode, id) = (self.wins[i].mode, self.wins[i].id);
            let f = if mode == crate::Mode::Normal { self.fit(self.wins[i].frame) } else { self.mode_frame(id, mode) };
            self.wins[i].frame = f;
            let r = self.fit(self.wins[i].restore);
            self.wins[i].restore = r;
            self.configure(i, true);
        }
        self.relayout_panel();
        self.damage_all();
        self.refresh_pointer();
        self.broadcast_settings();
    }

    /// A frame moved fully inside the work area when it fits (else constrained as by a drag),
    /// with its content shrunk to fit if needed.
    pub(crate) fn fit(&self, f: Rect) -> Rect {
        let work = self.work_area();
        let w = f.w.min(work.w).max(1);
        let h = f.h.min(work.h).max(1);
        let x = f.x.clamp(work.x, (work.right() - w).max(work.x));
        let y = f.y.clamp(work.y, (work.bottom() - h).max(work.y));
        Rect::new(x, y, w, h)
    }

    /// The host switched the display after [`HostAction::SetResolution`] (or tried to):
    /// `size` is the mode it is in now. A real change re-lays out the desktop
    /// ([`Engine::resize_screen`]), lowers the scale if it is no longer allowed and emits
    /// [`HostAction::SettingChanged`] for what changed; either way clients get the current
    /// settings (so a failed switch shows the old mode again).
    pub fn resolution_changed(&mut self, size: Size) {
        let before = (self.screen, self.look.s);
        self.resize_screen(size);
        if self.screen != before.0 {
            let r = res_of(self.screen);
            self.actions.push_back(HostAction::SettingChanged { setting: vibe_proto::Setting::Resolution { w: r.width, h: r.height } });
        }
        if self.look.s != before.1 {
            self.actions.push_back(HostAction::SettingChanged { setting: vibe_proto::Setting::Scale(self.look.s.percent()) });
        }
        self.broadcast_settings();
    }

    /// Changes the screen size (mode change): re-renders the wallpaper, re-fits maximized,
    /// tiled and fullscreen windows, keeps the others reachable, repaints everything.
    pub fn resize_screen(&mut self, size: Size) {
        let size = Size::new(size.w.clamp(64, vibe_gfx::MAX_DIM), size.h.clamp(64, vibe_gfx::MAX_DIM));
        if size == self.screen {
            return;
        }
        self.screen = size;
        self.wallpaper_resized();
        let s = Scale::new(vibe_proto::clamp_scale(res_of(size), self.look.s.percent())).unwrap_or(Scale::ONE);
        if s != self.look.s {
            // The new screen is too small for the scale: lower it first (it re-lays out).
            self.set_scale(s);
        }
        self.panel.place(size, self.look.s, self.look.is_bay());
        self.place_launcher();
        self.launcher.dirty = true;
        self.menu.open = false;
        self.popup.open = false;
        self.calendar.open = false;
        self.switcher.open = false;
        // The primary screen changed size: the others stay where the host put them (it places
        // them again with `set_outputs` when the arrangement changes).
        self.outputs[0] = Rect::new(0, 0, size.w, size.h);
        let others: Vec<Rect> = self.outputs[1..].iter().copied().filter(|o| !o.intersects(&self.outputs[0])).collect();
        self.outputs.truncate(1);
        self.outputs.extend(others);
        self.desktop = self.outputs.iter().fold(Rect::EMPTY, |a, r| a.union(r));
        self.refit_windows();
        self.relayout_panel();
        self.pointer = self.onto_outputs(self.pointer.x, self.pointer.y);
        self.damage_all();
        self.broadcast_settings();
    }

    /// After the screens changed: maximized, tiled and fullscreen windows fill their screen's
    /// area again, the others are kept on a screen.
    fn refit_windows(&mut self) {
        for i in 0..self.wins.len() {
            let mode = self.wins[i].mode;
            let id = self.wins[i].id;
            if mode != crate::Mode::Normal {
                let f = self.mode_frame(id, mode);
                self.wins[i].frame = f;
                self.wins[i].geo = None;
                self.wins[i].title_dirty = true;
            } else {
                let f = self.fit_frame(i);
                self.wins[i].frame = f;
            }
            self.configure(i, false);
        }
    }

    /// True if the dark theme is active.
    pub fn dark(&self) -> bool {
        self.look.dark
    }

    /// Switches between the light and dark theme (repaints everything and tells clients).
    pub fn set_dark(&mut self, dark: bool) {
        if dark == self.look.dark {
            return;
        }
        self.look = Look::new(self.fonts, dark, self.look.style, self.accent, self.look.s);
        self.theme_changed();
    }

    /// Repaints everything in the new colours and tells every client (light/dark or accent).
    fn theme_changed(&mut self) {
        self.wallpaper_theme_changed();
        for w in &mut self.wins {
            w.title_dirty = true;
            w.snap_dirty = true;
        }
        self.panel.dirty = true;
        self.launcher.dirty = true;
        self.menu.dirty = true;
        self.calendar.dirty = true;
        self.switcher.dirty = true;
        let (dark, accent) = (self.look.dark, self.accent);
        let ids: Vec<ClientId> = self.clients.iter().filter(|c| c.greeted).map(|c| c.id).collect();
        for c in ids {
            self.send(c, Event::ThemeChanged { dark, accent });
        }
        self.damage_all();
        self.broadcast_settings();
    }

    /// The accent colour ([`vibe_proto::Settings::accent`]).
    pub fn accent(&self) -> u8 {
        self.accent
    }

    /// Switches the accent colour (an index into [`vibe_proto::ACCENTS`]; others are ignored):
    /// the shell and every client recolour.
    pub fn set_accent(&mut self, accent: u8) {
        if accent == self.accent || accent as usize >= vibe_proto::ACCENTS.len() {
            return;
        }
        self.accent = accent;
        self.look = Look::new(self.fonts, self.look.dark, self.look.style, accent, self.look.s);
        // The busy cursor's arc is in the accent colour.
        self.cursors = CursorSet::new(cursor_px(self.cursor_base, self.look.s), accent);
        self.cursor_changed = true;
        self.theme_changed();
    }

    /// The window style ([`vibe_proto::WINDOW_LAGOON`] or [`vibe_proto::WINDOW_BAY`]).
    pub fn window_style(&self) -> u8 {
        self.look.style
    }

    /// Switches the window style: frames and controls, and the shell (Lagoon's bottom panel,
    /// Bay's top bar and dock). Title bar height and borders are the same in every style, but
    /// the work area is not: maximized and tiled windows are re-fitted, the others kept inside.
    pub fn set_window_style(&mut self, style: u8) {
        if style == self.look.style || style > vibe_proto::WINDOW_BAY {
            return;
        }
        self.look = Look::new(self.fonts, self.look.dark, style, self.accent, self.look.s);
        self.corner_r = self.look.radius - self.look.line;
        self.corner = corner_mask(self.corner_r);
        self.frost_dirty = true;
        self.panel.place(self.screen, self.look.s, self.look.is_bay());
        self.panel.label = None;
        self.popup.open = false;
        self.menu.open = false;
        self.calendar.open = false;
        for i in 0..self.wins.len() {
            let mode = self.wins[i].mode;
            let id = self.wins[i].id;
            if mode != crate::Mode::Normal {
                let f = self.mode_frame(id, mode);
                self.wins[i].frame = f;
                self.wins[i].geo = None;
            } else {
                let f = self.fit_frame(i);
                self.wins[i].frame = f;
            }
            self.wins[i].title_dirty = true;
            self.wins[i].snap_dirty = true;
            self.configure(i, false);
        }
        self.relayout_panel();
        self.place_launcher();
        self.launcher.dirty = true;
        self.menu.dirty = true;
        self.calendar.dirty = true;
        self.switcher.dirty = true;
        self.damage_all();
        self.refresh_pointer();
        self.broadcast_settings();
    }

    /// The active keyboard layout.
    pub fn layout(&self) -> Layout {
        self.kbd.layout()
    }

    /// Changes the keyboard layout.
    pub fn set_layout(&mut self, l: Layout) {
        if l != self.kbd.layout() {
            self.kbd.set_layout(l);
            self.dirty_panel();
            self.menu.dirty = true;
            if self.menu.open {
                self.damage.add(self.menu.rect);
            }
            self.broadcast_settings();
        }
    }

    /// Turns animations off (`true`) or on.
    pub fn set_reduce_motion(&mut self, on: bool) {
        if on == self.reduce_motion {
            return;
        }
        self.reduce_motion = on;
        self.menu.dirty = true;
        if self.menu.open {
            self.damage.add(self.menu.rect);
        }
        self.broadcast_settings();
    }

    /// True if animations are off.
    pub fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// The time zone (minutes east of UTC) the host's wall clock is shifted by.
    pub fn timezone(&self) -> i32 {
        self.tz_minutes
    }

    /// Changes the time zone (clamped to ±24 h). The wall clock given to
    /// [`Engine::set_wall_clock`] is assumed to be shifted by the old zone: it is re-shifted
    /// at once (the panel clock updates now), and the host must shift later wall clock
    /// samples by [`Engine::timezone`].
    pub fn set_timezone(&mut self, minutes: i32) {
        let m = minutes.clamp(-24 * 60, 24 * 60);
        if m == self.tz_minutes {
            return;
        }
        if let Some(off) = self.wall_offset.as_mut() {
            *off += (m - self.tz_minutes) as i64 * 60_000;
        }
        self.tz_minutes = m;
        self.update_clock(self.now);
        self.broadcast_settings();
    }

    /// True if the panel clock shows 24-hour time.
    pub fn clock_24h(&self) -> bool {
        self.clock_24h
    }

    /// 24-hour (`true`) or 12-hour panel clock.
    pub fn set_clock_24h(&mut self, on: bool) {
        if on == self.clock_24h {
            return;
        }
        self.clock_24h = on;
        self.update_clock(self.now);
        self.broadcast_settings();
    }

    /// The clipboard's text and its change count.
    pub fn clipboard(&self) -> (&str, u64) {
        (&self.clipboard, self.clipboard_seq)
    }

    /// Sets the clipboard (text copied on a remote desktop client).
    pub fn set_clipboard(&mut self, text: String) {
        let mut t = text;
        if t.len() > vibe_proto::MAX_CLIPBOARD {
            let cut = (0..=vibe_proto::MAX_CLIPBOARD)
                .rev()
                .find(|&k| t.is_char_boundary(k))
                .unwrap_or(0);
            t.truncate(cut);
        }
        self.clipboard = t;
        self.clipboard_seq += 1;
    }

    /// The current desktop settings.
    pub fn settings(&self) -> vibe_proto::Settings {
        vibe_proto::Settings {
            dark: self.look.dark,
            layout: String::from(self.kbd.layout().code()),
            tz_minutes: self.tz_minutes,
            reduce_motion: self.reduce_motion,
            clock_24h: self.clock_24h,
            scale: self.look.s.percent(),
            resolution: res_of(self.screen),
            boot_resolution: res_of(self.boot_screen),
            fixed_resolution: self.fixed_resolution,
            modes: self.modes.clone(),
            sound_output: self.sound_output,
            volume: self.volume,
            wallpaper: self.wall.name.clone(),
            wallpaper_minutes: self.wall.minutes,
            window_style: self.look.style,
            dock_pins: self.dock_pins.clone(),
            accent: self.accent,
            gpu_anim: self.gpu_anim,
            gpu_anim_available: self.anim_capable,
            mirror: self.mirror,
            screen_side: self.screen_side,
            screens: self.screens,
        }
    }

    /// Validates and applies a setting as a change made by the user (or a client): returns
    /// false (nothing changed) for an invalid value. A real change emits
    /// [`HostAction::SettingChanged`] for the host to persist.
    pub fn change_setting(&mut self, s: vibe_proto::Setting) -> bool {
        use vibe_proto::Setting;
        let changed = match &s {
            Setting::Dark(v) => {
                let c = *v != self.look.dark;
                self.set_dark(*v);
                c
            }
            Setting::Layout(name) => {
                let Some(l) = Layout::from_code(name) else { return false };
                let c = l != self.kbd.layout();
                self.set_layout(l);
                c
            }
            Setting::TzMinutes(m) => {
                if !(vibe_proto::TZ_MIN_MINUTES..=vibe_proto::TZ_MAX_MINUTES).contains(m) {
                    return false;
                }
                let c = *m != self.tz_minutes;
                self.set_timezone(*m);
                c
            }
            Setting::ReduceMotion(v) => {
                let c = *v != self.reduce_motion;
                self.set_reduce_motion(*v);
                c
            }
            Setting::Clock24h(v) => {
                let c = *v != self.clock_24h;
                self.set_clock_24h(*v);
                c
            }
            Setting::Scale(v) => {
                let Some(k) = Scale::new(*v).filter(|_| vibe_proto::scale_allowed(res_of(self.screen), *v)) else { return false };
                let c = k != self.look.s;
                self.set_scale(k);
                c
            }
            Setting::SoundOutput(v) => {
                if *v > vibe_proto::SOUND_LAST {
                    return false;
                }
                let c = *v != self.sound_output;
                self.sound_output = *v;
                if c {
                    self.broadcast_settings();
                }
                c
            }
            Setting::Volume(v) => {
                if *v > 100 {
                    return false;
                }
                let c = *v != self.volume;
                self.volume = *v;
                if c {
                    self.broadcast_settings();
                }
                c
            }
            Setting::Wallpaper(name) => {
                if !vibe_proto::wallpaper_ok(name) {
                    return false;
                }
                self.set_wallpaper(name)
            }
            Setting::WallpaperMinutes(m) => {
                if *m > vibe_proto::MAX_WALLPAPER_MINUTES {
                    return false;
                }
                self.set_wallpaper_minutes(*m)
            }
            Setting::DockPins(v) => {
                if !vibe_proto::dock_pins_ok(v) {
                    return false;
                }
                let c = *v != self.dock_pins;
                if c {
                    self.dock_pins = v.clone();
                    self.dirty_panel();
                    self.broadcast_settings();
                }
                c
            }
            Setting::GpuAnim(v) => {
                let c = *v != self.gpu_anim;
                if c {
                    self.gpu_anim = *v;
                    self.apply_anim_planes();
                    self.broadcast_settings();
                }
                c
            }
            // The host arranges the screens again (`Engine::screen_arrangement`) when it sees
            // these among the setting changes.
            Setting::Mirror(v) => {
                let c = *v != self.mirror;
                if c {
                    self.mirror = *v;
                    self.broadcast_settings();
                }
                c
            }
            Setting::ScreenSide(v) => {
                if *v > vibe_proto::SCREEN_BELOW {
                    return false;
                }
                let c = *v != self.screen_side;
                if c {
                    self.screen_side = *v;
                    self.broadcast_settings();
                }
                c
            }
            Setting::Accent(v) => {
                if *v as usize >= vibe_proto::ACCENTS.len() {
                    return false;
                }
                let c = *v != self.accent;
                self.set_accent(*v);
                c
            }
            Setting::WindowStyle(v) => {
                if *v > vibe_proto::WINDOW_BAY {
                    return false;
                }
                let c = *v != self.look.style;
                self.set_window_style(*v);
                c
            }
            Setting::Resolution { w, h } => {
                let r = vibe_proto::Resolution::new(*w, *h);
                if !vibe_proto::display_resolution_allowed(r, res_of(self.screen), res_of(self.boot_screen), &self.modes) {
                    return false;
                }
                if self.fixed_resolution && r != res_of(self.screen) {
                    return false;
                }
                if r != res_of(self.screen) {
                    // Applied by the host; persisted by `resolution_changed` once it worked.
                    self.actions.push_back(HostAction::SetResolution { width: *w as u32, height: *h as u32 });
                }
                return true;
            }
        };
        if changed {
            // Normalized (e.g. "AZERTY" → "fr") so the host persists the canonical value.
            let setting = match s {
                Setting::Layout(_) => Setting::Layout(String::from(self.kbd.layout().code())),
                other => other,
            };
            self.actions.push_back(HostAction::SettingChanged { setting });
        }
        true
    }

    /// Sends the current settings to every subscribed client.
    pub(crate) fn broadcast_settings(&mut self) {
        if !self.clients.iter().any(|c| c.settings_sub > 0) {
            return;
        }
        let settings = self.settings();
        let ids: Vec<ClientId> = self.clients.iter().filter(|c| c.settings_sub > 0).map(|c| c.id).collect();
        for c in ids {
            self.send_settings(c, settings.clone());
        }
    }

    /// Sends `settings` in the event the client subscribed with.
    pub(crate) fn send_settings(&mut self, client: ClientId, settings: vibe_proto::Settings) {
        let full = self.clients.iter().any(|c| c.id == client && c.settings_sub >= 2);
        let ev = if full {
            Event::FullSettings { settings }
        } else {
            // Exactly what a version-1 client decodes: the newer fields at their defaults.
            let d = vibe_proto::Settings::default();
            Event::Settings { settings: vibe_proto::Settings { scale: d.scale, resolution: d.resolution, boot_resolution: d.boot_resolution, ..settings } }
        };
        self.send(client, ev);
    }

    /// Replaces the launcher's app list.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        self.apps = apps;
        self.launcher.filter(&self.apps);
        if self.launcher.open {
            self.damage.add(self.launcher.rect);
        }
        if self.look.is_bay() {
            // Pins name apps: the dock follows the new list.
            self.dirty_panel();
        }
    }

    /// The network changed (Bay shows it in the top bar and the Control Centre).
    pub fn set_network(&mut self, n: crate::NetStatus) {
        if n == self.net {
            return;
        }
        let icons = (n.wifi.is_some(), n.wired.is_some());
        self.net = n;
        if icons != (self.panel.has_wifi, self.panel.has_wired) {
            // A device came or went: the top bar's right side moves.
            (self.panel.has_wifi, self.panel.has_wired) = icons;
            self.dirty_panel();
        } else {
            self.dirty_panel_item(crate::shell::PanelHit::Net);
            self.dirty_panel_item(crate::shell::PanelHit::Wired);
        }
        use crate::popup::Kind;
        if self.popup.open && matches!(self.popup.kind, Kind::Control | Kind::Wifi | Kind::Wired) {
            self.refresh_popup();
        }
    }

    /// Updates the panel's CPU / memory indicators (repaints only if a gauge visibly moves).
    pub fn set_status(&mut self, s: Status) {
        let old = self.status;
        self.status = s;
        let pct = |u: u64, t: u64| u.min(t).saturating_mul(100).checked_div(t).unwrap_or(0);
        if old.cpu != s.cpu || old.power != s.power || pct(old.mem_used, old.mem_total) != pct(s.mem_used, s.mem_total) {
            self.dirty_panel_item(crate::shell::PanelHit::Status);
        }
    }

    /// Sets the wall clock: `unix_ms` is the Unix time (ms, already shifted to the local time
    /// zone) at monotonic time `now`. `None` (the default, e.g. no RTC yet) makes the clock
    /// show uptime.
    pub fn set_wall_clock(&mut self, now: u64, unix_ms: Option<i64>) {
        self.wall_offset = unix_ms.map(|u| u - now as i64);
        self.update_clock(now);
    }

    // -----------------------------------------------------------------------------------------
    // Time, frames

    /// When the engine next needs [`Engine::tick`] or a frame (absolute monotonic ms), or
    /// `None` when idle (nothing animates, no key repeats and the clock is off): the host may
    /// sleep until the next input or client message.
    ///
    /// This is the earlier of [`Engine::frame_deadline`] and [`Engine::tick_deadline`]. A host
    /// that holds a due frame back (to start it just before a vertical sync, or while a present
    /// is in flight) arms its timer for `tick_deadline` and its own instant instead: while a
    /// frame is due, this one is "now" and a timer armed for it would fire at once, again and
    /// again.
    pub fn next_deadline(&self) -> Option<u64> {
        match (self.frame_deadline(), self.tick_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// When a frame is due (absolute ms; `now` or earlier while one is due), or `None` when no
    /// frame is wanted. [`Engine::frame_due`] is true from then on.
    pub fn frame_deadline(&self) -> Option<u64> {
        self.wants_frame()
            .then(|| self.last_frame.map_or(self.now, |t| (t + self.frame_interval).max(self.now)))
    }

    /// When the engine next needs [`Engine::tick`] (absolute ms: key repeat, the wallpaper's
    /// slideshow and fade, the clock's next minute), frames left out; `None` when nothing waits.
    pub fn tick_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = None;
        let mut min = |t: u64| d = Some(d.map_or(t, |x: u64| x.min(t)));
        if let Some(t) = self.kbd.next_repeat() {
            min(t);
        }
        if let Some(t) = self.wall.next_change() {
            min(t);
        }
        if self.show_clock {
            let wall = self.now as i64 + self.wall_offset.unwrap_or(0);
            let next = 60_000 - wall.rem_euclid(60_000);
            min(self.now + next as u64);
        }
        d
    }

    /// Advances timers to `now` (key repeat, clock). Cheap; call it whenever a deadline passes
    /// (calling it more often is harmless).
    pub fn tick(&mut self, now: u64) {
        self.now = self.now.max(now);
        while let Some(ev) = self.kbd.repeat(self.now) {
            self.key_event(ev);
            if self.kbd.next_repeat().is_none_or(|t| t > self.now) {
                break;
            }
        }
        self.update_clock(self.now);
        self.tick_wallpaper();
    }

    fn update_clock(&mut self, now: u64) {
        let face = match self.wall_offset {
            Some(off) if !self.clock_24h => ClockFace::Wall12((now as i64 + off).div_euclid(60_000)),
            Some(off) => ClockFace::Wall((now as i64 + off).div_euclid(60_000)),
            None => ClockFace::Uptime((now / 60_000) as i64),
        };
        if face != self.clock_face {
            self.clock_face = face;
            if self.show_clock {
                self.dirty_panel_item(crate::shell::PanelHit::Clock);
            }
        }
        let today = self.wall_offset.map(|off| (now as i64 + off).div_euclid(86_400_000));
        if self.calendar.set_today(today) && self.calendar.open {
            self.damage.add(self.calendar.rect);
        }
    }

    pub(crate) fn anims_active(&self) -> bool {
        self.launcher.anim.is_some()
            || self.wall.fading()
            || self.wins.iter().any(|w| w.anim.is_some() || w.geo.is_some())
    }

    /// An animation is running (a window, the launcher, a wallpaper fade): the next frames may
    /// cost far more than the last ones (a host pacing by measured cost treats them as heavy).
    pub fn animating(&self) -> bool {
        self.anims_active()
    }

    /// Pixels the next frame composites so far (damage from input and client commits; an
    /// animation adds its own when the frame renders).
    pub fn pending_damage_area(&self) -> u64 {
        self.damage.area()
    }

    /// True if a frame should be rendered (damage, animation or owed frame callbacks).
    pub fn wants_frame(&self) -> bool {
        !self.damage.is_empty() || self.anims_active() || self.wins.iter().any(|w| w.frame_cb)
    }

    /// True if a frame is wanted and the frame interval since the last one has passed.
    pub fn frame_due(&self, now: u64) -> bool {
        self.wants_frame() && self.last_frame.is_none_or(|t| now >= t + self.frame_interval)
    }

    /// Renders a frame into `target` (the framebuffer, `screen_size()` pixels): advances
    /// animations to `now`, composites only the damaged area and returns it (present exactly
    /// these rectangles). Sends [`Event::FrameDone`] to windows that committed since the last
    /// frame. Returns an empty region (touching no pixel) when nothing changed.
    pub fn render(&mut self, now: u64, target: &mut Canvas<'_>) -> Region {
        self.render_outputs(now, core::slice::from_mut(target))
    }

    /// [`Engine::render`] for several screens: `targets` are canvases over each screen's
    /// framebuffer in desktop coordinates (`vibe_gfx::Canvas::new_at` at the screen's place in
    /// [`Engine::outputs`]); each gets the damage that falls on it. Returns the damage in
    /// desktop coordinates (split it per screen for the presents).
    pub fn render_outputs(&mut self, now: u64, targets: &mut [Canvas<'_>]) -> Region {
        self.now = self.now.max(now);
        self.step_anims();
        self.step_wallpaper(self.now);
        let hidden = self.panel_hidden();
        if hidden != self.panel_was_hidden {
            self.panel_was_hidden = hidden;
            self.damage.add(self.panel.rect.outset(self.overlay_reach()));
            self.damage.add(self.panel.top);
        }
        self.prepare();
        let mut damage = core::mem::take(&mut self.damage);
        damage.clip_to(&self.desktop);
        for t in targets.iter_mut() {
            let mut d = damage.clone();
            d.clip_to(&t.bounds());
            self.compose(t, &d);
        }
        self.stats.frames += 1;
        self.stats.pixels += damage.area();
        let now = self.now;
        for i in 0..self.wins.len() {
            if self.wins[i].frame_cb {
                self.wins[i].frame_cb = false;
                let (c, id) = (self.wins[i].client, self.wins[i].cid);
                self.send(c, Event::FrameDone { window: id, time_ms: now });
            }
        }
        let due = self.last_frame.map(|t| t + self.frame_interval);
        self.last_frame = Some(match due {
            Some(d) if now >= d && now < d + self.frame_interval => d,
            _ => now,
        });
        damage
    }

    /// Repaints the whole screen into `target` from the current state, re-rendering every
    /// cached element first, without any side effect on frame pacing or clients. Used to
    /// verify incremental rendering (the result must equal the incrementally maintained
    /// framebuffer) and for screenshots.
    pub fn render_full(&mut self, target: &mut Canvas<'_>) {
        for w in &mut self.wins {
            w.title_dirty = true;
            w.snap_dirty = true;
        }
        self.panel.dirty = true;
        self.launcher.dirty = true;
        self.menu.dirty = true;
        self.calendar.dirty = true;
        if self.switcher.open {
            self.switcher.dirty = true;
            self.switcher.thumbs_dirty = true;
        }
        self.prepare();
        let mut all = Region::new();
        all.add(self.desktop);
        self.compose(target, &all);
    }

    /// The window being dragged by its title bar, if one is: its id and the part of its frame
    /// whose pixels are its own, less the side columns where its rounded corners and
    /// translucent border show what is behind. A hint for a remote viewer, which can move the
    /// pixels it already has instead of receiving them again (the compositor checks that they
    /// really moved unchanged).
    pub fn dragged_window(&self) -> Option<(u32, Rect)> {
        let Grab::Move { win, moved: true, .. } = self.grab else { return None };
        let w = &self.wins[self.idx(win)?];
        let d = w.decor(&self.look);
        Some((win, w.frame.inset(d.radius.max(d.border), 0)))
    }

    /// Where window `id` draws, its shadow included.
    pub fn window_bounds(&self, id: u32) -> Option<Rect> {
        self.idx(id).map(|i| self.wins[i].visual_bounds())
    }

    /// Marks the whole screen for repainting (e.g. the framebuffer was lost).
    pub fn damage_all(&mut self) {
        self.damage.add(self.desktop);
    }

    /// Marks `r` for repainting: the host draws a video there itself (one the display left
    /// without a plane), over the window's freshly drawn (transparent) video area.
    pub fn damage_rect(&mut self, r: Rect) {
        let r = r.intersect(&self.desktop);
        if !r.is_empty() {
            self.damage.add(r);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Outputs

    /// The next message for a client, if any. Drain until `None` after every batch of input
    /// and after `render`.
    pub fn next_event(&mut self) -> Option<(ClientId, Event)> {
        let (c, e) = self.events.pop_front()?;
        if let Some(cl) = self.clients.iter_mut().find(|x| x.id == c) {
            cl.queued = cl.queued.saturating_sub(1);
        }
        Some((c, e))
    }

    /// The next action for the host (launch an app, power off, release a buffer, ...).
    pub fn next_action(&mut self) -> Option<HostAction> {
        self.actions.pop_front()
    }

    /// The cursor image changed since the last call: `Some(Some(kind))` → show
    /// [`Engine::cursor_image`]`(kind)`, `Some(None)` → hide the cursor.
    pub fn take_cursor(&mut self) -> Option<Option<CursorKind>> {
        if !self.cursor_changed {
            return None;
        }
        self.cursor_changed = false;
        Some(self.cursor)
    }

    /// The current cursor image, if visible.
    pub fn cursor(&self) -> Option<CursorKind> {
        self.cursor
    }

    /// The rasterized image of a cursor kind.
    pub fn cursor_image(&self, kind: CursorKind) -> &CursorImage {
        self.cursors.get(kind)
    }

    /// The pointer position (screen pixels): move the hardware cursor so that its hotspot
    /// lands here.
    pub fn pointer(&self) -> Point {
        self.pointer
    }

    /// Counters (frames, composited pixels, commits, copied pixels).
    pub fn stats(&self) -> Stats {
        self.stats
    }

    // -----------------------------------------------------------------------------------------
    // Introspection

    /// Every window, bottom to top (closing windows excluded).
    pub fn windows(&self) -> Vec<WindowInfo> {
        self.wins
            .iter()
            .filter(|w| !w.dying)
            .map(|w| WindowInfo {
                client: w.client,
                id: w.cid,
                title: w.title.clone(),
                frame: w.frame,
                content: w.content_rect(&self.look),
                mode: w.mode,
                minimized: w.minimized,
                focused: self.focus == Some(w.id),
                mapped: w.mapped,
            })
            .collect()
    }

    /// Tells the engine whether the display has a video plane of the Raspberry Pi's kind
    /// (I420, and the HEVC block's SAND pictures; answers to
    /// [`vibe_proto::Request::VideoQuery`]; `VideoShow` is refused without one). See
    /// [`Engine::set_video_formats`] for a display that says which formats it takes.
    pub fn set_video_plane(&mut self, on: bool) {
        // What the Raspberry Pi's planes take (SAND: the Pi 4's; the kernel refuses a picture
        // its display cannot show).
        let pi = vibe_proto::video_format_bit(vibe_proto::VIDEO_I420)
            | vibe_proto::video_format_bit(vibe_proto::VIDEO_SAND8)
            | vibe_proto::video_format_bit(vibe_proto::VIDEO_SAND10);
        self.set_video_formats(if on { pi } else { 0 });
    }

    /// Tells the engine which picture formats the display's video plane takes
    /// (`vibe_proto::video_format_bit`; 0: no video plane). `VideoQuery` is answered with
    /// them, a `VideoBuffer` in another format is refused (`BadValue`).
    pub fn set_video_formats(&mut self, formats: u32) {
        self.video_formats = formats;
        self.video_plane = formats != 0;
    }

    /// Animates windows on the display's planes (the host can show ARGB pictures over the
    /// framebuffer, `vibe_abi::display::VIDEO_ABOVE`): an animating window is then left out of
    /// the framebuffer and [`Engine::anim_planes`] says where its snapshot goes each frame, so a
    /// frame of animation repaints nothing. Openings zoom in, closings out, minimizing into the
    /// dock is a genie.
    /// `on`: the host can (the switch in Settings decides whether it does).
    pub fn set_anim_planes(&mut self, on: bool) {
        self.anim_capable = on;
        self.apply_anim_planes();
        self.broadcast_settings();
    }

    fn apply_anim_planes(&mut self) {
        let on = self.anim_capable && self.gpu_anim;
        if on != self.anim_planes {
            self.anim_planes = on;
            // A window animating now is drawn the other way from the next frame.
            for w in &mut self.wins {
                if w.anim.is_some() {
                    w.anim_rect = w.visual_bounds();
                    w.snap_dirty = true;
                }
            }
            self.damage_all();
        }
    }

    /// Where animating windows' snapshots go now, bottom to top (empty unless
    /// [`Engine::set_anim_planes`]): window id (as [`Engine::anim_snapshot`] takes it), the
    /// snapshot's generation, and its parts on screen.
    pub fn anim_planes(&self) -> Vec<crate::AnimPlane> {
        let mut out = Vec::new();
        if !self.anim_planes {
            return out;
        }
        let screen = Rect::new(0, 0, self.screen.w, self.screen.h);
        let mut parts = Vec::new();
        for w in &self.wins {
            let (Some(a), Some(_)) = (w.anim, w.snap.as_ref()) else { continue };
            let p = crate::look::progress(a.start, a.dur, self.now);
            let e = crate::look::ease_out(p);
            parts.clear();
            match a.kind {
                crate::window::AnimKind::Open => parts.extend(crate::genie::zoom(w.frame, 0.85 + 0.15 * e, (e * 255.0) as u8, screen)),
                crate::window::AnimKind::Close => parts.extend(crate::genie::zoom(w.frame, 1.0 - 0.1 * e, ((1.0 - e) * 255.0) as u8, screen)),
                crate::window::AnimKind::Minimize => crate::genie::genie(w.frame, a.target, p, screen, &mut parts),
                crate::window::AnimKind::Unminimize => crate::genie::genie(w.frame, a.target, 1.0 - p, screen, &mut parts),
            }
            for part in &parts {
                out.push(crate::AnimPlane { window: w.id, snap: w.snap_gen, src: part.src, dst: part.dst, alpha: part.alpha });
            }
        }
        out
    }

    /// The snapshot of animating window `id` ([`Engine::anim_planes`]): premultiplied pixels
    /// of its frame, transparent around the rounded corners, and its generation.
    pub fn anim_snapshot(&self, id: u32) -> Option<(&vibe_gfx::Surface<'static>, u32)> {
        let w = self.wins.iter().find(|w| w.id == id)?;
        Some((w.snap.as_ref()?, w.snap_gen))
    }

    /// The videos to show on the display's video planes now, bottom to top (at most `max`,
    /// the topmost): windows showing video that are on screen, whole and still (not
    /// animating), each clipped to its content and the screen, with the matching part of the
    /// picture (even coordinates, as I420 wants).
    pub fn video_out(&self, max: usize) -> Vec<crate::VideoOut> {
        let mut v: Vec<crate::VideoOut> = Vec::new();
        for w in self.wins.iter().rev() {
            // Within a window, slots from the last: the list is reversed below.
            for o in self.win_videos(w).into_iter().rev() {
                if v.len() == max {
                    break;
                }
                v.push(o);
            }
        }
        v.reverse();
        v
    }

    fn win_videos(&self, w: &crate::window::Window) -> Vec<crate::VideoOut> {
        let screen = Rect::new(0, 0, self.screen.w, self.screen.h);
        if w.videos.is_empty() || !w.drawn() || w.minimized || w.dying || w.anim.is_some() || w.geo.is_some() {
            return Vec::new();
        }
        let content = w.content_rect(&self.look);
        let mut out = Vec::new();
        for v in &w.videos {
            let area = w.video_area(v, &self.look).translate(content.x, content.y);
            let vis = area.intersect(&content).intersect(&screen);
            if vis.w < 4 || vis.h < 4 {
                continue;
            }
            let (c, a) = (v.crop, area);
            let sx = |x: i32| c.x as i64 + (x - a.x) as i64 * c.w as i64 / a.w.max(1) as i64;
            let sy = |y: i32| c.y as i64 + (y - a.y) as i64 * c.h as i64 / a.h.max(1) as i64;
            let even = |v: i64| (v as i32) & !1;
            let (x0, y0) = (even(sx(vis.x)), even(sy(vis.y)));
            let (x1, y1) = (even(sx(vis.right()) + 1), even(sy(vis.bottom()) + 1));
            let crop = Rect::new(x0, y0, (x1 - x0).max(2), (y1 - y0).max(2));
            out.push(crate::VideoOut { client: w.client, window: w.cid, slot: v.slot, index: v.index, dst: vis, crop });
        }
        out
    }

    /// The focused window as `(client, window id)`.
    pub fn focused(&self) -> Option<(ClientId, u32)> {
        let id = self.focus?;
        self.wins.iter().find(|w| w.id == id).map(|w| (w.client, w.cid))
    }

    /// Is the launcher open?
    pub fn launcher_open(&self) -> bool {
        self.launcher.open
    }

    /// Is the Alt-Tab switcher shown?
    pub fn switcher_open(&self) -> bool {
        self.switcher.open
    }

    /// Is the quick-settings / power menu open?
    pub fn menu_open(&self) -> bool {
        self.menu.open
    }

    /// Is the calendar (the panel clock's popup) open?
    pub fn calendar_open(&self) -> bool {
        self.calendar.open
    }

    /// The month the open calendar shows, (year, month 1..=12); `None` when it is closed or
    /// has no date to show (no wall clock).
    pub fn calendar_month(&self) -> Option<(i64, u32)> {
        (self.calendar.open && self.calendar.today.is_some()).then_some(self.calendar.view)
    }

    /// Is the panel on screen (it hides under a fullscreen window)? The host only needs to
    /// sample [`Engine::set_status`] data while it is.
    pub fn panel_visible(&self) -> bool {
        !self.panel_hidden()
    }

    /// Screen rect of the launcher button (the panel's left end; Bay: the dock's first tile).
    pub fn launcher_button(&self) -> Rect {
        self.panel.item_screen(crate::shell::PanelHit::Launcher).unwrap_or(Rect::EMPTY)
    }

    /// Screen rect of the quick settings button (the panel's right end; Bay: the top bar's
    /// left end).
    pub fn quick_settings_button(&self) -> Rect {
        self.panel.item_screen(crate::shell::PanelHit::Power).unwrap_or(Rect::EMPTY)
    }

    /// Screen rect of a Bay top-bar button (empty in Lagoon, or for an unknown name):
    /// `"apps"` (the app menu), `"window"`, `"control"` (the Control Centre), `"sound"`, `"quick"`.
    pub fn top_bar_button(&self, name: &str) -> Rect {
        use crate::shell::PanelHit;
        let h = match name {
            "apps" => PanelHit::AppMenu,
            "window" => PanelHit::WinMenu,
            "control" => PanelHit::Control,
            "sound" => PanelHit::Volume,
            "quick" => PanelHit::Power,
            "wifi" => PanelHit::Net,
            "wired" => PanelHit::Wired,
            _ => return Rect::EMPTY,
        };
        if !self.panel.is_top(h) {
            return Rect::EMPTY;
        }
        self.panel.item_screen(h).unwrap_or(Rect::EMPTY)
    }

    /// Bay: the dock's tiles after the launcher: name, screen rect, has windows.
    pub fn dock_tiles(&self) -> Vec<(String, Rect, bool)> {
        let p = &self.panel;
        p.slots
            .iter()
            .zip(&p.tasks)
            .map(|(s, (_, r))| (s.label.clone(), r.translate(p.rect.x, p.rect.y), s.running))
            .collect()
    }

    /// Bay: the open popup menu's rows (label, screen rect; separators left out), if one is
    /// open.
    pub fn popup_rows(&self) -> Option<Vec<(String, Rect)>> {
        use crate::popup::Row;
        if !self.popup.open {
            return None;
        }
        let o = self.popup.rect;
        Some(
            self.popup
                .rows
                .iter()
                .zip(self.popup.row_rects())
                .filter_map(|(row, r)| {
                    let label = match row {
                        Row::Item { label, .. } => label.clone(),
                        Row::Heading(t) => t.clone(),
                        Row::Slider { .. } => String::from("slider"),
                        Row::Sep => return None,
                    };
                    Some((label, r.translate(o.x, o.y)))
                })
                .collect(),
        )
    }

    /// Screen rect of a window's taskbar button, if it has one.
    pub fn taskbar_button(&self, client: ClientId, id: u32) -> Option<Rect> {
        let i = self.idx_of(client, id)?;
        if self.look.is_bay() {
            return self.panel.task_rect(self.dock_key(&self.wins[i]));
        }
        self.panel.task_rect(self.wins[i].id)
    }

    /// Number of connected clients.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    // -----------------------------------------------------------------------------------------
    // Clients (thin wrappers; logic in clients.rs)

    /// A client connected: returns its id. `None` if [`crate::MAX_CLIENTS`] are connected
    /// (refuse the connection).
    pub fn client_connected(&mut self) -> Option<ClientId> {
        if self.clients.len() >= crate::MAX_CLIENTS {
            return None;
        }
        let id = ClientId(self.next_client);
        self.next_client = self.next_client.wrapping_add(1).max(1);
        self.clients.push(Client { id, greeted: false, name: String::new(), icon: vibe_ui::Icon::Grid, windows: 0, queued: 0, errors: 0, settings_sub: 0, app: None });
        Some(id)
    }

    /// The host started `command` (a [`HostAction::Launch`]) as process `pid`: when that
    /// process connects ([`Engine::client_pid`]) its windows belong to that launcher entry,
    /// so a `single` entry brings them forward instead of starting another copy.
    pub fn app_launched(&mut self, now: u64, pid: u64, command: &str) {
        self.now = self.now.max(now);
        let now = self.now;
        self.launches.retain(|l| now.saturating_sub(l.at) < LAUNCH_WAIT_MS);
        if self.launches.len() >= 16 {
            self.launches.remove(0);
        }
        self.launches.push(Launch { pid, command: String::from(command), at: now, client: None });
    }

    /// Client `client` is process `pid` (the kernel says so when it connects).
    pub fn client_pid(&mut self, client: ClientId, pid: u64) {
        let Some(l) = self.launches.iter_mut().find(|l| l.pid == pid && l.client.is_none()) else { return };
        l.client = Some(client);
        let command = l.command.clone();
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
            c.app = Some(command);
        }
    }

    /// Decodes and handles one message from a client. A message that does not decode is
    /// answered with [`vibe_proto::Event::Error`] and counted; too many errors queue
    /// [`HostAction::Disconnect`]. See [`Engine::client_request`] for buffers.
    pub fn client_message(&mut self, now: u64, client: ClientId, bytes: &[u8], handles: &[u32], mem: &dyn ClientMemory) {
        match Request::decode(bytes, handles) {
            Ok(req) => self.client_request(now, client, req, mem),
            Err(_) => {
                // The handles of a rejected message are not ours: give them back to the host.
                for &h in handles {
                    self.actions.push_back(HostAction::ReleaseBuffer { client, buffer: h });
                }
                self.protocol_error(client, vibe_proto::ErrorCode::Malformed, 0);
            }
        }
    }
}
