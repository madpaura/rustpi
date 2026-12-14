//! Compositing: refreshes cached elements, then paints the damaged rectangles bottom to top
//! (wallpaper, windows with shadows, snap preview, panel, overlays, software cursor),
//! skipping everything hidden under an opaque window.

use alloc::string::String;
use alloc::vec::Vec;
use vibe_gfx::{blend_over, mul_alpha, BlitMode, Canvas, Color, Filter, Point, Rect, Region, ShadowCache, Size, Surface};

use crate::calendar::{render_calendar, Calendar};
use crate::cursor::CursorImage;
use crate::engine::Engine;
use crate::look::{
    ease_out, progress, subtract, Look, DOCK_RADIUS, PANEL_RADIUS, SHADOW_BLUR_FOCUS, SHADOW_BLUR_IDLE, SHADOW_OFF_FOCUS, SHADOW_OFF_IDLE,
};
use crate::shell::{
    blit_overlay, render_launcher, render_menu, render_panel, render_switcher, Launcher, Menu, MenuState, Panel, PanelState,
    Switcher, L_ANIM_MS,
};
use crate::window::{content_of, Window};

/// How far overlay shadows reach beyond their rectangle (logical units).
pub(crate) const OVERLAY_REACH: i32 = 48;

struct Ctx<'a> {
    look: &'a Look,
    shadows: &'a mut ShadowCache,
    corner: &'a [u8],
    corner_r: i32,
    now: u64,
    focus: Option<u32>,
    /// Animating windows are on the display's planes, not drawn here.
    anim_planes: bool,
    /// A window drawn without its shadow ([`Engine::paint_without_shadow`]).
    no_shadow: Option<u32>,
}

struct Scene<'a> {
    wins: &'a [Window],
    wallpaper: &'a Surface<'static>,
    panel: &'a Panel,
    frost_top: &'a Surface<'static>,
    dock_glass: &'a Surface<'static>,
    popup: &'a crate::popup::Popup,
    panel_hidden: bool,
    launcher: &'a Launcher,
    menu: &'a Menu,
    calendar: &'a Calendar,
    switcher: &'a Switcher,
    snap: Option<Rect>,
    cursor: Option<(&'a CursorImage, Point)>,
    /// The screen being drawn, in desktop coordinates (the target canvas's bounds).
    screen: Rect,
}

/// Paints a window's frame and content (no shadow) with its frame's top-left at `at`.
fn draw_body(c: &mut Canvas<'_>, w: &Window, at: Point, look: &Look, (corner, corner_r): (&[u8], i32), clip: Rect, hole: bool) {
    let d = w.decor(look);
    let f = Rect::new(at.x, at.y, w.frame.w, w.frame.h);
    c.set_clip(clip);
    if d.title > 0 {
        let t = &w.title_cache;
        c.blit(&t.view(), t.bounds(), at, BlitMode::Over);
    }
    let content = content_of(f, d);
    let rc = if d.radius > 0 { corner_r.min(content.w / 2).min(content.h / 2).max(0) } else { 0 };
    let px = &w.pixels;
    let shown = Rect::new(content.x, content.y, px.width(), px.height()).intersect(&content);
    let parts = [
        Rect::new(content.x, content.y, content.w, content.h - rc),
        Rect::new(content.x + rc, content.bottom() - rc, content.w - 2 * rc, rc),
    ];
    // Around a video, where the client has not drawn yet (the window grew), black like the
    // picture's bars rather than the theme's background.
    let bg = if w.videos.iter().any(|v| !v.area.is_empty()) { Color::BLACK } else { look.content_bg };
    for part in parts {
        let pc = part.intersect(&clip);
        if pc.is_empty() {
            continue;
        }
        c.set_clip(pc);
        if !shown.is_empty() {
            c.blit(&px.view(), px.bounds(), content.origin(), BlitMode::Copy);
        }
        let mut out = [Rect::EMPTY; 4];
        let n = subtract(pc, shown, &mut out);
        for r in &out[..n] {
            c.fill_rect(*r, bg);
        }
    }
    c.set_clip(clip);
    // Where the display's video planes show through: the client's pixels with their alpha
    // where it drew for these areas (its controls over the pictures), transparent elsewhere
    // (and all of it while the client has not drawn at the window's size: a mode change, a
    // resize).
    if hole && !w.videos.is_empty() {
        let interim = w.video_interim(look);
        for v in &w.videos {
            let r = w.video_area(v, look).translate(content.x, content.y).intersect(&content).intersect(&clip);
            if r.is_empty() {
                continue;
            }
            // `r` less every kept area, a piece at a time.
            let mut pieces: Vec<Rect> = alloc::vec![r];
            if !interim {
                for k in &w.video_alpha {
                    let k = k.translate(content.x, content.y).intersect(&shown);
                    let mut next = Vec::new();
                    for p in pieces {
                        let mut out = [Rect::EMPTY; 4];
                        let n = subtract(p, k, &mut out);
                        next.extend_from_slice(&out[..n]);
                    }
                    pieces = next;
                }
            }
            for p in pieces {
                c.fill_rect_copy(p, Color::TRANSPARENT);
            }
        }
    }
    if rc > 0 {
        let y0 = content.bottom() - rc;
        for (right, x0) in [(false, content.x), (true, content.right() - rc)] {
            let sq = Rect::new(x0, y0, rc, rc).intersect(&clip);
            for y in sq.y..sq.bottom() {
                for x in sq.x..sq.right() {
                    let (lx, ly) = (x - x0, y - y0);
                    let lx = if right { rc - 1 - lx } else { lx };
                    let cov = corner.get((ly * corner_r + lx) as usize).copied().unwrap_or(0) as u32;
                    if cov == 0 {
                        continue;
                    }
                    let src = if shown.contains(Point::new(x, y)) {
                        px.pixel(x - content.x, y - content.y).unwrap_or(bg.0)
                    } else {
                        bg.0
                    };
                    if let Some(dst) = c.pixel(x, y) {
                        c.set_pixel(x, y, Color(blend_over(dst, mul_alpha(src, cov))));
                    }
                }
            }
        }
    }
    if d.border > 0 {
        c.set_clip(clip.intersect(&Rect::new(f.x, f.y + d.title, f.w, f.h - d.title)));
        c.stroke_rounded_rect(f, d.radius as f32, d.border as f32, look.border);
        c.set_clip(clip);
    }
}

fn draw_window(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, w: &Window, clip: Rect) {
    if ctx.anim_planes && w.anim.is_some() {
        return; // on the display's planes, over the framebuffer
    }
    if let Some((dst, op)) = Engine::anim_geom(w, ctx.now) {
        if op == 0 {
            return;
        }
        let d = w.decor(ctx.look);
        let blur = ctx.look.px(SHADOW_BLUR_IDLE);
        let mask = ctx.shadows.get(d.radius as f32, blur);
        if dst.w >= mask.min_size()
            && dst.h >= mask.min_size()
            && w.mode != crate::Mode::Fullscreen
            && ctx.no_shadow != Some(w.id)
        {
            c.draw_shadow(mask, dst.translate(0, ctx.look.px(SHADOW_OFF_IDLE)), ctx.look.shadow_idle.fade(op));
        }
        let src = if dst.size() == w.frame.size() { w.snap.as_ref() } else { w.scaled.as_ref() };
        if let Some(s) = src {
            let mode = if op == 255 { BlitMode::Over } else { BlitMode::Opacity(op) };
            c.blit(&s.view(), s.bounds(), dst.origin(), mode);
        }
        return;
    }
    let d = w.decor(ctx.look);
    if w.mode != crate::Mode::Fullscreen && ctx.no_shadow != Some(w.id) {
        let focused = ctx.focus == Some(w.id);
        let (blur, off, col) = if focused {
            (SHADOW_BLUR_FOCUS, SHADOW_OFF_FOCUS, ctx.look.shadow_focus)
        } else {
            (SHADOW_BLUR_IDLE, SHADOW_OFF_IDLE, ctx.look.shadow_idle)
        };
        let (blur, off) = (ctx.look.px(blur), ctx.look.px(off));
        let mask = ctx.shadows.get(d.radius as f32, blur);
        let f = w.frame;
        c.draw_shadow_occluded(mask, f.translate(0, off), col, f.inset(d.radius, d.radius));
    }
    draw_body(c, w, w.frame.origin(), ctx.look, (ctx.corner, ctx.corner_r), clip, w.geo.is_none());
}

/// The wallpaper under `r`, on the screen being drawn (`s.screen`): the primary screen's picture,
/// placed at that screen's top-left. Where a larger screen goes past it, the picture's last
/// row and column are repeated (each screen getting its own picture is still to do).
fn wallpaper(c: &mut Canvas<'_>, s: &Scene<'_>, r: Rect) {
    let o = s.screen.origin();
    let w = s.wallpaper.size();
    let local = r.translate(-o.x, -o.y);
    let inside = local.intersect(&Rect::new(0, 0, w.w, w.h));
    if !inside.is_empty() {
        c.blit(&s.wallpaper.view(), inside, inside.origin().offset(o.x, o.y), BlitMode::Copy);
    }
    if inside == local || w.w == 0 || w.h == 0 {
        return;
    }
    // Past the picture: stretch its edge pixels.
    let view = s.wallpaper.view();
    for y in local.y..local.bottom() {
        let sy = y.clamp(0, w.h - 1);
        for x in local.x..local.right() {
            if inside.contains(Point::new(x, y)) {
                continue;
            }
            let sx = x.clamp(0, w.w - 1);
            let px = view.pixel(sx, sy).unwrap_or(0xff00_0000);
            c.fill_rect(Rect::new(x + o.x, y + o.y, 1, 1), vibe_gfx::Color(px));
        }
    }
}

/// Paints `r` starting from window index `start` (`None`: from the wallpaper up).
fn paint(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, s: &Scene<'_>, r: Rect, start: Option<usize>) {
    c.set_clip(r);
    if start.is_none() {
        wallpaper(c, s, r);
    }
    for w in &s.wins[start.unwrap_or(0)..] {
        if !w.drawn() {
            continue;
        }
        let vis = if w.anim.is_some() { w.anim_rect.union(&w.visual_bounds()) } else { w.visual_bounds() };
        if vis.intersects(&r) {
            draw_window(c, ctx, w, r);
            c.set_clip(r);
        }
    }
    let look = ctx.look;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let reach = px(OVERLAY_REACH);
    let accent = look.ui.colors.accent;
    if let Some(sr) = s.snap
        && sr.intersects(&r) {
            c.fill_rounded_rect(sr, pxf(14.0), accent.fade(40));
            c.stroke_rounded_rect(sr, pxf(14.0), px(2) as f32, accent.fade(160));
        }
    if !s.panel_hidden && s.panel.bay {
        let pr = s.panel.rect;
        if pr.outset(reach).intersects(&r) {
            // The dock: a soft shadow, its glass, a tint, a hairline, the tiles.
            let rad = px(DOCK_RADIUS) as f32;
            c.draw_shadow(ctx.shadows.get_for(rad, px(20), pr.size()), pr.translate(0, px(6)), look.panel_shadow);
            c.blit(&s.dock_glass.view(), s.dock_glass.bounds(), pr.origin(), BlitMode::Over);
            c.fill_rounded_rect(pr, rad, look.panel_bg);
            c.stroke_rounded_rect(pr, rad, look.line as f32, look.panel_border);
            blit_overlay(c, &s.panel.cache, pr.origin(), 255);
        }
        let t = s.panel.top;
        if t.intersects(&r) {
            // The top bar: its glass, a tint, a hairline below, the items.
            c.blit(&s.frost_top.view(), s.frost_top.bounds(), t.origin(), BlitMode::Copy);
            c.fill_rect(t, look.bar_bg);
            c.fill_rect(Rect::new(t.x, t.bottom() - look.line, t.w, look.line), look.border);
            blit_overlay(c, &s.panel.top_cache, t.origin(), 255);
        }
    } else if !s.panel_hidden && s.panel.rect.outset(reach).intersects(&r) {
        let pr = s.panel.rect;
        let pr_rad = px(PANEL_RADIUS) as f32;
        c.draw_shadow(ctx.shadows.get_for(pr_rad, px(16), pr.size()), pr.translate(0, px(4)), look.panel_shadow);
        c.fill_rounded_rect(pr, pr_rad, look.panel_bg);
        c.stroke_rounded_rect(pr, pr_rad, look.line as f32, look.panel_border);
        blit_overlay(c, &s.panel.cache, pr.origin(), 255);
    }
    if s.launcher.open && s.launcher.rect.outset(reach).intersects(&r) {
        let (op, dy) = match s.launcher.anim {
            Some((start, opening)) => {
                let p = ease_out(progress(start, L_ANIM_MS, ctx.now));
                let t = if opening { p } else { 1.0 - p };
                ((t * 255.0) as u8, ((1.0 - t) * pxf(10.0)) as i32)
            }
            None => (255, 0),
        };
        let at = s.launcher.rect.origin().offset(0, dy);
        let rr = Rect::new(at.x, at.y, s.launcher.rect.w, s.launcher.rect.h);
        c.draw_shadow(ctx.shadows.get(pxf(18.0), px(28)), rr.translate(0, px(8)), look.popup_shadow.fade(op));
        blit_overlay(c, &s.launcher.cache, at, op);
    }
    if let Some((_, lr, ls)) = &s.panel.label
        && !s.panel_hidden
        && lr.intersects(&r)
    {
        blit_overlay(c, ls, lr.origin(), 255);
    }
    if s.popup.open && s.popup.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(10.0), px(24)), s.popup.rect.translate(0, px(6)), look.popup_shadow);
        blit_overlay(c, &s.popup.cache, s.popup.rect.origin(), 255);
    }
    if s.menu.open && s.menu.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(14.0), px(24)), s.menu.rect.translate(0, px(6)), look.popup_shadow);
        blit_overlay(c, &s.menu.cache, s.menu.rect.origin(), 255);
    }
    if s.calendar.open && s.calendar.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(14.0), px(24)), s.calendar.rect.translate(0, px(6)), look.popup_shadow);
        blit_overlay(c, &s.calendar.cache, s.calendar.rect.origin(), 255);
    }
    if s.switcher.open && s.switcher.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(20.0), px(30)), s.switcher.rect.translate(0, px(10)), look.popup_shadow);
        blit_overlay(c, &s.switcher.cache, s.switcher.rect.origin(), 255);
    }
    if let Some((img, p)) = s.cursor {
        let at = Point::new(p.x - img.hotspot.x, p.y - img.hotspot.y);
        c.blit(&img.view(), Rect::new(0, 0, img.width, img.height), at, BlitMode::Over);
    }
}

/// Paints `r`, starting as high in the stack as occlusion allows. Partially covering opaque
/// windows split the rectangle (a few levels deep) so the hidden part skips everything below.
fn compose_rect(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, s: &Scene<'_>, r: Rect, depth: u32) {
    for (i, w) in s.wins.iter().enumerate().rev() {
        if !w.drawn() || w.anim.is_some() || !w.frame.intersects(&r) {
            continue;
        }
        let opaque = w.opaque(ctx.look);
        if opaque.iter().any(|o| o.contains_rect(&r)) {
            paint(c, ctx, s, r, Some(i));
            return;
        }
        if depth < 3 {
            // Split on the larger opaque part that overlaps.
            let o = opaque.iter().copied().max_by_key(|o| o.intersect(&r).area()).unwrap_or(Rect::EMPTY);
            let inter = o.intersect(&r);
            if !inter.is_empty() {
                paint(c, ctx, s, inter, Some(i));
                let mut rest = [Rect::EMPTY; 4];
                let n = subtract(r, o, &mut rest);
                for piece in &rest[..n] {
                    compose_rect(c, ctx, s, *piece, depth + 1);
                }
                return;
            }
        }
    }
    paint(c, ctx, s, r, None);
}

impl Engine {
    /// Re-renders every dirty cached element (title bars, snapshots, shell surfaces).
    pub(crate) fn prepare(&mut self) {
        let look = self.look;
        let anim_planes = self.anim_planes;
        let now = self.now;
        if look.is_bay() {
            self.prepare_bay();
        }
        for i in 0..self.wins.len() {
            if !self.wins[i].drawn() && !self.wins[i].title_dirty {
                continue;
            }
            let focused = self.focus == Some(self.wins[i].id);
            self.wins[i].refresh_title(&look, focused, &mut self.glyphs, &mut self.icons);
            let w = &mut self.wins[i];
            let Some((dst, _)) = Engine::anim_geom(w, now) else { continue };
            if w.snap_dirty || w.snap.as_ref().is_none_or(|s| s.size() != w.frame.size()) {
                let mut snap = w.snap.take().filter(|s| s.size() == w.frame.size()).unwrap_or_else(|| Surface::new(w.frame.w, w.frame.h));
                {
                    let mut c = snap.canvas();
                    c.clear(Color::TRANSPARENT);
                    let b = c.bounds();
                    draw_body(&mut c, w, Point::ZERO, &look, (&self.corner, self.corner_r), b, false);
                }
                w.snap = Some(snap);
                w.snap_dirty = false;
                w.snap_gen = w.snap_gen.wrapping_add(1);
            }
            // On the display's planes the display scales the snapshot itself.
            if !anim_planes && dst.size() != w.frame.size() && dst.w > 0 && dst.h > 0 {
                let mut sc = w.scaled.take().filter(|s| s.size() == dst.size()).unwrap_or_else(|| Surface::new(dst.w, dst.h));
                if let Some(snap) = &w.snap {
                    let mut c = sc.canvas();
                    c.clear(Color::TRANSPARENT);
                    c.blit_scaled(&snap.view(), snap.bounds(), Rect::new(0, 0, dst.w, dst.h), Filter::Bilinear);
                }
                w.scaled = Some(sc);
            }
        }
        if self.panel.dirty || !self.panel.part.is_empty() || !self.panel.top_part.is_empty() {
            let st = PanelState {
                wins: &self.wins,
                focus: self.focus,
                launcher_open: self.launcher_active(),
                menu_open: self.menu.open,
                calendar_open: self.calendar.open,
                status: self.status,
                clock: self.clock_face,
                layout: self.kbd.layout(),
                volume: self.volume,
                net: &self.net,
                popup: self.popup.open.then_some(self.popup.kind),
            };
            render_panel(&mut self.panel, &st, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.launcher.open && self.launcher.dirty {
            render_launcher(&mut self.launcher, &self.apps, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.menu.open && self.menu.dirty {
            let st = MenuState { dark: look.dark, layout: self.kbd.layout(), reduce_motion: self.reduce_motion };
            render_menu(&mut self.menu, &st, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.popup.open && self.popup.dirty {
            crate::popup::render_popup(&mut self.popup, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.calendar.open && self.calendar.dirty {
            render_calendar(&mut self.calendar, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.switcher.open && (self.switcher.dirty || self.switcher.thumbs_dirty || !self.switcher.part.is_empty()) {
            render_switcher(&mut self.switcher, &self.wins, &look, &mut self.glyphs, &mut self.icons);
        }
    }

    /// Bay: the focused app's name in the top bar, and the glass under the bar and the dock
    /// (remade when the wallpaper, the screen or the dock changed).
    fn prepare_bay(&mut self) {
        // The app menu's title: the focused app's name (the system's with nothing focused).
        let app = self.focused_item().map_or_else(|| String::from(self.launcher.footer.0), |i| i.name);
        if app != self.panel.app {
            let st = crate::shell::style(&self.look, 13.5, Color::TRANSPARENT);
            let before = self.panel.app_rect().union(&self.panel.win_menu_rect());
            self.panel.app_w = vibe_gfx::measure(&st, &app) as i32 + 1;
            self.panel.app = app;
            let b = before.union(&self.panel.app_rect()).union(&self.panel.win_menu_rect());
            self.panel.top_part = if self.panel.top_part.is_empty() { b } else { self.panel.top_part.union(&b) };
            self.damage.add(b.translate(self.panel.top.x, self.panel.top.y));
        }
        // The hovered dock tile's name above it.
        let want = match self.panel.hover {
            Some(crate::shell::PanelHit::Task(k)) if !self.popup.open => self.panel.slots.iter().find(|s| s.key == k).map(|s| (k, s.label.clone())),
            _ => None,
        };
        if want.as_ref().map(|w| w.0) != self.panel.label.as_ref().map(|l| l.0) {
            if let Some((_, r, _)) = self.panel.label.take() {
                self.damage.add(r);
            }
            if let Some((k, name)) = want
                && let Some(t) = self.panel.task_rect(k)
            {
                let surf = crate::shell::render_label(&self.look, &mut self.glyphs, &name);
                let r = Rect::new(t.x + t.w / 2 - surf.width() / 2, t.y - self.look.px(14) - surf.height(), surf.width(), surf.height());
                let r = Rect::new(r.x.clamp(0, (self.screen.w - r.w).max(0)), r.y, r.w, r.h);
                self.damage.add(r);
                self.panel.label = Some((k, r, surf));
            }
        }
        let (w, h) = (self.screen.w, self.screen.h);
        let (top, bottom) = (self.look.top_reserve(), self.look.panel_reserve());
        if self.frost_dirty || self.frost_top.size() != Size::new(w, top) || self.frost_bottom.size() != Size::new(w, bottom) {
            self.frost_top = crate::frost::strip(&self.wallpaper, 0, top);
            self.frost_bottom = crate::frost::strip(&self.wallpaper, h - bottom, bottom);
            self.frost_dirty = false;
            self.dock_glass_rect = Rect::EMPTY;
        }
        if self.dock_glass_rect != self.panel.rect {
            let rad = self.look.px(DOCK_RADIUS) as f32;
            self.dock_glass = crate::frost::rounded(&self.frost_bottom, h - bottom, self.panel.rect, rad);
            self.dock_glass_rect = self.panel.rect;
        }
    }

    pub(crate) fn compose(&mut self, target: &mut Canvas<'_>, damage: &Region) {
        self.compose_with(target, damage, None);
    }

    /// Paints `region` of the scene as it is into `target` (screen-sized), window `win`
    /// without its shadow, with no other effect (no animation step, no frame callbacks, no
    /// damage taken). For a remote viewer's copy of the screen while `win` is dragged: its
    /// soft shadow cannot be moved like the window, so it would be sent again every frame.
    pub fn paint_without_shadow(&mut self, target: &mut Canvas<'_>, region: &Region, win: u32) {
        self.prepare();
        self.compose_with(target, region, Some(win));
    }

    fn compose_with(&mut self, target: &mut Canvas<'_>, damage: &Region, no_shadow: Option<u32>) {
        if damage.is_empty() {
            return;
        }
        let panel_hidden = self.panel_hidden();
        let cursor = if self.sw_cursor { self.cursor.map(|k| (self.cursors.get(k), self.pointer)) } else { None };
        let scene = Scene {
            wins: &self.wins,
            wallpaper: &self.wallpaper,
            panel: &self.panel,
            frost_top: &self.frost_top,
            dock_glass: &self.dock_glass,
            popup: &self.popup,
            panel_hidden,
            launcher: &self.launcher,
            menu: &self.menu,
            calendar: &self.calendar,
            switcher: &self.switcher,
            snap: self.snap.map(|(_, r)| r),
            cursor,
            screen: target.bounds(),
        };
        let mut ctx = Ctx {
            look: &self.look,
            shadows: &mut self.shadows,
            corner: &self.corner,
            corner_r: self.corner_r,
            now: self.now,
            focus: self.focus,
            anim_planes: self.anim_planes,
            no_shadow,
        };
        for r in damage.iter() {
            compose_rect(target, &mut ctx, &scene, *r, 0);
        }
        target.reset_clip();
    }
}
