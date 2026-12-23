//! Window management: stacking, focus, placement, modes (maximize, tile, fullscreen),
//! minimize, configure pacing, animations and the damage they cause.

use alloc::vec::Vec;

use vibe_gfx::{Point, Rect, Size};
use vibe_proto::{Event, WindowKind, WindowStates};

use crate::engine::{Engine, Grab};
use crate::look::{ease_out, lerp_rect, progress, scale_rect};
use crate::shell::L_ANIM_MS;
use crate::window::{content_of, decor_for, frame_for, Anim, AnimKind, GeoAnim, Mode, Window};
use crate::ClientId;

/// Animation lengths (ms).
const OPEN_MS: u32 = 170;
const CLOSE_MS: u32 = 150;
const MINIMIZE_MS: u32 = 220;
const GEO_MS: u32 = 170;
/// How much of a window must stay on screen horizontally / below the top.
const KEEP_VISIBLE: i32 = 96;

impl Engine {
    pub(crate) fn idx(&self, id: u32) -> Option<usize> {
        self.wins.iter().position(|w| w.id == id)
    }

    pub(crate) fn idx_of(&self, client: ClientId, cid: u32) -> Option<usize> {
        self.wins.iter().position(|w| w.client == client && w.cid == cid && !w.dying)
    }

    pub(crate) fn send(&mut self, client: ClientId, ev: Event) {
        let Some(c) = self.clients.iter_mut().find(|c| c.id == client) else { return };
        // Coalesce motion: a client that is behind only needs the latest position.
        if let Event::PointerMotion { window, .. } = ev
            && let Some((cid, last)) = self.events.back_mut()
                && *cid == client && matches!(last, Event::PointerMotion { window: w, .. } if *w == window) {
                    *last = ev;
                    return;
                }
        if c.queued as usize >= crate::MAX_QUEUED_EVENTS {
            // The host is not draining this client (or the client is stuck): drop it.
            let id = c.id;
            if !self.actions.iter().any(|a| matches!(a, crate::HostAction::Disconnect { client } if *client == id)) {
                self.actions.push_back(crate::HostAction::Disconnect { client: id });
            }
            return;
        }
        c.queued += 1;
        self.events.push_back((client, ev));
    }

    /// Shows `(index, area, crop)` as window `i`'s video `slot`, or hides that slot (`None`);
    /// the old and new areas are drawn again (the hole moves). A slot keeps its interim place
    /// and the memory of its earlier place across pictures.
    pub(crate) fn set_win_video(&mut self, i: usize, slot: u8, v: Option<(u8, Rect, Rect)>) {
        let look = self.look;
        let content = self.wins[i].content_rect(&look);
        let w = &mut self.wins[i];
        let at = w.videos.iter().position(|x| x.slot == slot);
        let old = at.map(|k| (w.videos[k], w.video_area(&w.videos[k], &look)));
        match (at, v) {
            (Some(k), Some((index, area, crop))) => {
                let x = &mut w.videos[k];
                x.index = index;
                x.area = area;
                x.crop = crop;
            }
            (None, Some((index, area, crop))) => {
                let k = w.videos.iter().position(|x| x.slot > slot).unwrap_or(w.videos.len());
                w.videos.insert(k, crate::window::WinVideo { slot, index, area, crop, refit: None, before: None });
            }
            (Some(k), None) => {
                w.videos.remove(k);
            }
            (None, None) => return,
        }
        let new = w.videos.iter().find(|x| x.slot == slot).map(|x| (*x, w.video_area(x, &look)));
        let moved = old.map(|(o, s)| (o.area, s)) != new.map(|(n, s)| (n.area, s));
        if moved && w.drawn() {
            let rects: Vec<Rect> = [old.map(|o| o.0.area), old.map(|o| o.1), new.map(|n| n.0.area), new.map(|n| n.1)]
                .into_iter()
                .flatten()
                .collect();
            for a in rects {
                self.damage.add(a.translate(content.x, content.y));
            }
        }
    }

    /// Forgets all of window `i`'s videos (their areas are drawn again).
    pub(crate) fn stop_win_videos(&mut self, i: usize) {
        let slots: Vec<u8> = self.wins[i].videos.iter().map(|v| v.slot).collect();
        for s in slots {
            self.set_win_video(i, s, None);
        }
    }

    pub(crate) fn damage_win(&mut self, i: usize) {
        if let Some(w) = self.wins.get(i)
            && w.drawn() {
                self.damage.add(w.visual_bounds());
            }
    }

    pub(crate) fn dirty_panel(&mut self) {
        if self.look.is_bay() {
            self.rebuild_dock();
        }
        self.panel.dirty = true;
        self.damage.add(self.panel.rect);
        self.damage.add(self.panel.top);
    }

    /// Only switcher tile `k` changed: repaint (and damage) that tile.
    pub(crate) fn dirty_switcher_tile(&mut self, k: usize) {
        if let (true, Some(t)) = (self.switcher.open, self.switcher.tile(k)) {
            self.switcher.part = if self.switcher.part.is_empty() { t } else { self.switcher.part.union(&t) };
            self.damage.add(t.translate(self.switcher.rect.x, self.switcher.rect.y));
        }
    }

    /// Window `id`'s switcher tile changed (title, live thumbnail).
    pub(crate) fn dirty_switcher_win(&mut self, id: u32) {
        if let Some(k) = self.switcher.order.iter().position(|&w| w == id) {
            self.dirty_switcher_tile(k);
        }
    }

    /// Only panel item `h` changed: repaint (and damage) its band, not the whole panel.
    pub(crate) fn dirty_panel_item(&mut self, h: crate::shell::PanelHit) {
        if self.panel.is_top(h) {
            if let Some(b) = self.panel.band(h) {
                self.panel.top_part = if self.panel.top_part.is_empty() { b } else { self.panel.top_part.union(&b) };
                self.damage.add(b.translate(self.panel.top.x, self.panel.top.y));
            }
            return;
        }
        if let Some(b) = self.panel.band(h) {
            self.panel.part = if self.panel.part.is_empty() { b } else { self.panel.part.union(&b) };
            self.damage.add(b.translate(self.panel.rect.x, self.panel.rect.y));
        }
    }

    /// Recomputes taskbar buttons (after windows appear, vanish or change order).
    pub(crate) fn relayout_panel(&mut self) {
        if self.look.is_bay() {
            self.dirty_panel();
            return;
        }
        let look = self.look;
        let mut ids: Vec<(u32, u32, i32)> =
            self.wins.iter().filter(|w| w.in_taskbar()).map(|w| (w.seq, w.id, crate::shell::Panel::task_width(&look, &w.title))).collect();
        ids.sort_unstable();
        let items: Vec<(u32, i32)> = ids.into_iter().map(|(_, id, w)| (id, w)).collect();
        let old = self.panel.rect;
        self.panel.layout_tasks(&items);
        if self.panel.rect != old {
            // The dock grew or shrank: both outlines and their shadows.
            let reach = self.overlay_reach();
            self.damage.add(old.outset(reach));
            self.damage.add(self.panel.rect.outset(reach));
        }
        self.dirty_panel();
    }

    /// Frame for a non-normal mode, on the screen the window is on.
    pub(crate) fn mode_frame(&self, id: u32, mode: Mode) -> Rect {
        let out = self.idx(id).map_or(self.outputs[0], |i| self.output_of(self.wins[i].frame));
        let work = self.work_area_on(out);
        match mode {
            Mode::Maximized => work,
            Mode::TiledLeft => Rect::new(work.x, work.y, work.w / 2, work.h),
            Mode::TiledRight => Rect::new(work.x + work.w / 2, work.y, work.w - work.w / 2, work.h),
            Mode::Fullscreen => out,
            Mode::Normal => self.idx(id).map_or(work, |i| self.wins[i].restore),
        }
    }

    /// Keeps a normal frame reachable: title bar below the top of its screen's work area, part
    /// of it on the desktop.
    pub(crate) fn constrain(&self, f: Rect) -> Rect {
        let work = self.work_area_on(self.output_of(f));
        let title = self.look.title_h;
        let keep = self.look.px(KEEP_VISIBLE);
        let d = self.desktop;
        let x = f.x.clamp(d.x + keep - f.w, d.right() - keep);
        let y = f.y.clamp(work.y, (work.bottom() - title).max(work.y));
        Rect::new(x, y, f.w, f.h)
    }

    /// A normal window's frame on a new screen size: wholly inside the work area when it fits
    /// (moved in as little as possible), else shrunk to it (within the window's size limits)
    /// and put at its top left. A smaller screen never leaves a window cut off.
    pub(crate) fn fit_frame(&self, i: usize) -> Rect {
        let w = &self.wins[i];
        let work = self.work_area_on(self.output_of(w.frame));
        let mut f = w.frame;
        if w.resizable && (f.w > work.w || f.h > work.h) {
            let d = decor_for(Mode::Normal, &self.look);
            let c = content_of(Rect::new(0, 0, f.w.min(work.w), f.h.min(work.h)), d);
            let s = frame_for(w.clamp_content(Size::new(c.w, c.h)), d);
            f = Rect::new(f.x, f.y, s.w, s.h);
        }
        let x = if f.w <= work.w { f.x.clamp(work.x, work.x + work.w - f.w) } else { work.x };
        let y = if f.h <= work.h { f.y.clamp(work.y, work.y + work.h - f.h) } else { work.y };
        Rect::new(x, y, f.w, f.h)
    }

    /// The frame a window is heading to (end of its geometry animation).
    fn target_frame(w: &Window) -> Rect {
        w.geo.map_or(w.frame, |g| g.to)
    }

    /// Sends a `Configure` if the window's size or state changed since the last one. While
    /// the client has not committed since the previous configure, new sizes are held back
    /// (sent on its next commit) unless `force` or the client is slower than 300 ms.
    pub(crate) fn configure(&mut self, i: usize, force: bool) {
        let focus = self.focus;
        let now = self.now;
        let look = self.look;
        let w = &mut self.wins[i];
        if w.dying {
            return;
        }
        let f = Engine::target_frame(w);
        let c = crate::window::content_of(f, decor_for(w.mode, &look));
        let size = Size::new(c.w.max(1), c.h.max(1));
        let states = w.states(focus == Some(w.id));
        let mask = !WindowStates::FOCUSED;
        let changed = size != w.sent_size || (states.0 & mask) != (w.sent_states & mask);
        if !changed && !force {
            return;
        }
        if w.configure_wait && !force && now.saturating_sub(w.configure_at) < 300 {
            w.configure_pending = true;
            return;
        }
        w.sent_size = size;
        w.sent_states = states.0;
        w.configure_wait = true;
        w.configure_at = now;
        w.configure_pending = false;
        let (client, window) = (w.client, w.cid);
        self.send(client, Event::Configure { window, width: size.w as u32, height: size.h as u32, states });
    }

    /// Initial frame of a new window with content size `content`.
    pub(crate) fn place(&self, content: Size, kind: WindowKind, parent: Option<u32>, centered: bool) -> Rect {
        let work = self.work_area();
        let d = decor_for(Mode::Normal, &self.look);
        let px = |v: i32| self.look.px(v);
        let fs = frame_for(content, d);
        let fs = Size::new(fs.w.min(work.w - px(16)).max(1), fs.h.min(work.h - px(16)).max(1));
        let parent_frame = parent.and_then(|p| self.idx(p)).map(|i| self.wins[i].frame);
        let normals = self.wins.iter().filter(|w| w.interactive() && w.kind == WindowKind::Normal && w.mode == Mode::Normal).count() as i32;
        let r = match parent_frame {
            Some(pf) if kind == WindowKind::Dialog => crate::look::center_in(fs, pf),
            _ if centered || normals == 0 => {
                let mut r = crate::look::center_in(fs, work);
                r.y = (r.y - work.h / 24).max(work.y + px(8));
                r
            }
            _ => {
                let k = normals % 6;
                let base = crate::look::center_in(fs, work);
                let x0 = (work.x + px(40)).max(base.x - px(120));
                let y0 = (work.y + px(24)).max(base.y - px(80));
                Rect::new(x0 + px(36) * k, y0 + px(32) * k, fs.w, fs.h)
            }
        };
        // Fully inside the work area when it fits.
        let x = r.x.clamp(work.x, (work.right() - r.w).max(work.x));
        let y = r.y.clamp(work.y, (work.bottom() - r.h).max(work.y));
        Rect::new(x, y, r.w, r.h)
    }

    /// Restacks window `i` on top of its layer (utilities stay above normal windows, dialogs
    /// above their parent). Returns the new index.
    pub(crate) fn raise(&mut self, id: u32) {
        let Some(i) = self.idx(id) else { return };
        let w = self.wins.remove(i);
        let pos = if w.kind == WindowKind::Utility || w.mode == Mode::Fullscreen {
            self.wins.len()
        } else {
            self.wins.iter().position(|x| x.kind == WindowKind::Utility && !x.dying).unwrap_or(self.wins.len())
        };
        let moved = pos != i;
        self.wins.insert(pos, w);
        if moved {
            self.damage_win(pos);
        }
        // Dialogs follow their parent.
        let children: Vec<u32> = self.wins.iter().filter(|x| x.parent == Some(id) && !x.dying).map(|x| x.id).collect();
        for c in children {
            self.raise(c);
        }
    }

    /// Gives keyboard focus to `id` (or nobody), with FocusIn/FocusOut.
    pub(crate) fn set_focus(&mut self, id: Option<u32>) {
        if self.focus == id {
            return;
        }
        if let Some(old) = self.focus.and_then(|o| self.idx(o)) {
            let w = &mut self.wins[old];
            w.title_dirty = true;
            w.snap_dirty = true;
            let (c, cid, dying) = (w.client, w.cid, w.dying);
            self.damage_win(old);
            if !dying {
                self.send(c, Event::FocusOut { window: cid });
            }
        }
        self.focus = id;
        self.kbd.cancel_repeat();
        if let Some(i) = id.and_then(|n| self.idx(n)) {
            let w = &mut self.wins[i];
            w.title_dirty = true;
            w.snap_dirty = true;
            let (c, cid) = (w.client, w.cid);
            self.damage_win(i);
            self.send(c, Event::FocusIn { window: cid });
            if let Some(id) = id {
                self.mru.retain(|&x| x != id);
                self.mru.insert(0, id);
            }
        }
        self.dirty_panel();
    }

    /// Focuses and raises a window, restoring it if minimized.
    pub(crate) fn activate(&mut self, id: u32) {
        let Some(i) = self.idx(id) else { return };
        if self.wins[i].dying || !self.wins[i].mapped {
            return;
        }
        if self.wins[i].minimized {
            self.unminimize(id);
        }
        self.raise(id);
        self.set_focus(Some(id));
        self.refresh_pointer();
    }

    /// Focuses the most recently used interactive window other than `except`.
    pub(crate) fn focus_next(&mut self, except: Option<u32>) {
        let next = self.mru.iter().copied().find(|&id| Some(id) != except && self.idx(id).is_some_and(|i| self.wins[i].interactive()));
        let next = next.or_else(|| self.wins.iter().rev().find(|w| Some(w.id) != except && w.interactive()).map(|w| w.id));
        match next {
            Some(n) => {
                self.raise(n);
                self.set_focus(Some(n));
            }
            None => self.set_focus(None),
        }
    }

    fn anim_dur(&self, ms: u32) -> u32 {
        if self.reduce_motion { 0 } else { ms }
    }

    /// Stops a running animation, repainting where it was last drawn.
    fn stop_anim(&mut self, i: usize) {
        if self.wins[i].anim.take().is_some() {
            self.damage.add(self.wins[i].anim_rect);
        }
    }

    fn start_anim(&mut self, i: usize, kind: AnimKind, dur: u32, target: Rect) {
        let now = self.now;
        let dur = self.anim_dur(dur);
        self.stop_anim(i);
        self.damage_win(i);
        let w = &mut self.wins[i];
        if dur == 0 {
            w.anim = None;
            return;
        }
        // On the display's planes the motion is macOS's: a slower genie into the dock, a zoom.
        let dur = if self.anim_planes {
            match kind {
                AnimKind::Open => 240,
                AnimKind::Close => 200,
                AnimKind::Minimize | AnimKind::Unminimize => 480,
            }
        } else {
            dur
        };
        let w = &mut self.wins[i];
        w.anim = Some(Anim { kind, start: now, dur, target });
        w.snap_dirty = true;
        w.anim_rect = w.visual_bounds();
    }

    /// The first commit made the window visible.
    pub(crate) fn map_window(&mut self, i: usize) {
        self.wins[i].mapped = true;
        let id = self.wins[i].id;
        self.start_anim(i, AnimKind::Open, OPEN_MS, Rect::EMPTY);
        self.damage_win(i);
        self.raise(id);
        self.set_focus(Some(id));
        self.relayout_panel();
        // The window may have appeared under a pointer that does not move.
        self.refresh_pointer();
    }

    pub(crate) fn minimize(&mut self, id: u32) {
        let Some(i) = self.idx(id) else { return };
        let w = &self.wins[i];
        if w.minimized || !w.mapped || w.dying || w.kind != WindowKind::Normal {
            return;
        }
        let target = self.minimize_target(id);
        self.damage_win(i);
        self.wins[i].minimized = true;
        self.start_anim(i, AnimKind::Minimize, MINIMIZE_MS, target);
        if self.pointer_win == Some(id) {
            self.pointer_leave();
        }
        if self.focus == Some(id) {
            self.focus_next(Some(id));
        }
        // Raising the next window moved this one in the list.
        if let Some(i) = self.idx(id) {
            self.configure(i, false);
        }
        self.dirty_panel();
        self.refresh_pointer();
    }

    fn minimize_target(&self, id: u32) -> Rect {
        let px = |v: i32| self.look.px(v);
        let key = if self.look.is_bay() { self.idx(id).map_or(id, |i| self.dock_key(&self.wins[i])) } else { id };
        let r = self.panel.task_rect(key).unwrap_or_else(|| {
            let p = self.panel.rect;
            Rect::new(p.x + p.w / 2 - px(40), p.y, px(80), p.h)
        });
        let w = r.w.max(px(64));
        Rect::new(r.x + (r.w - w) / 2, r.y, w, r.h)
    }

    pub(crate) fn unminimize(&mut self, id: u32) {
        let Some(i) = self.idx(id) else { return };
        if !self.wins[i].minimized {
            return;
        }
        let target = self.minimize_target(id);
        self.wins[i].minimized = false;
        self.start_anim(i, AnimKind::Unminimize, MINIMIZE_MS, target);
        self.damage_win(i);
        self.configure(i, false);
        self.dirty_panel();
        self.refresh_pointer();
    }

    /// Switches a window's geometry mode (animated), remembering the normal frame.
    pub(crate) fn set_mode(&mut self, id: u32, mode: Mode) {
        let Some(i) = self.idx(id) else { return };
        let w = &self.wins[i];
        if w.dying || (mode != Mode::Normal && mode != Mode::Fullscreen && !w.resizable) {
            return;
        }
        if w.mode == mode {
            return;
        }
        if w.mode == Mode::Normal {
            let f = Engine::target_frame(w);
            self.wins[i].restore = f;
        }
        let target = if mode == Mode::Normal { self.constrain(self.wins[i].restore) } else { self.mode_frame(id, mode) };
        let from = self.wins[i].frame;
        let dur = if mode == Mode::Fullscreen || self.wins[i].mode == Mode::Fullscreen { 0 } else { self.anim_dur(GEO_MS) };
        self.damage_win(i);
        let now = self.now;
        let look = self.look;
        let w = &mut self.wins[i];
        // Videos keep their places in the new size until the client has drawn at it: the area
        // each had at that size before, else a single video letterboxed in the whole content
        // (a player), several scaled with the window (a camera wall).
        let cs = w.content_size(&look);
        let new = crate::window::content_of(target, decor_for(mode, &look)).size();
        let single = w.videos.len() == 1;
        for k in 0..w.videos.len() {
            let v = w.videos[k];
            let old = (cs, w.video_area(&v, &look));
            let refit = match v.before {
                Some((size, area)) if size == new => area,
                _ if single => crate::window::letterbox(v.crop, new),
                _ => crate::window::scale_area(old.1, v.crop, cs, new),
            };
            w.videos[k].refit = Some(refit);
            w.videos[k].before = Some(old);
        }
        w.mode = mode;
        w.title_dirty = true;
        w.snap_dirty = true;
        if dur == 0 {
            w.frame = target;
            w.geo = None;
        } else {
            w.geo = Some(GeoAnim { from, to: target, start: now, dur });
        }
        self.damage_win(i);
        if mode == Mode::Fullscreen {
            self.raise(id);
        }
        self.configure(i, true);
        self.refresh_pointer();
    }

    pub(crate) fn toggle_maximize(&mut self, id: u32) {
        let Some(i) = self.idx(id) else { return };
        let m = if self.wins[i].mode == Mode::Normal { Mode::Maximized } else { Mode::Normal };
        self.set_mode(id, m);
    }

    /// Asks the client to close the window.
    pub(crate) fn request_close(&mut self, id: u32) {
        if let Some(i) = self.idx(id) {
            let (c, cid) = (self.wins[i].client, self.wins[i].cid);
            self.send(c, Event::CloseRequested { window: cid });
        }
    }

    /// The window is gone (client destroyed it or vanished): plays the close animation from
    /// the compositor's copy, then removes it.
    pub(crate) fn destroy_window(&mut self, i: usize, release: bool) {
        let id = self.wins[i].id;
        if release
            && let Some(b) = self.wins[i].buffer.take() {
                let client = self.wins[i].client;
                self.actions.push_back(crate::HostAction::ReleaseBuffer { client, buffer: b.handle });
            }
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == self.wins[i].client) {
            c.windows = c.windows.saturating_sub(1);
        }
        self.wins[i].dying = true;
        self.wins[i].frame_cb = false;
        if self.pointer_win == Some(id) {
            self.pointer_win = None;
        }
        if matches!(self.grab, Grab::Client { win } | Grab::Move { win, .. } | Grab::Resize { win, .. } | Grab::Ctl { win, .. } if win == id) {
            self.grab = Grab::None;
            self.snap_preview(None);
        }
        self.mru.retain(|&x| x != id);
        // Dialogs lose their parent.
        for w in &mut self.wins {
            if w.parent == Some(id) {
                w.parent = None;
            }
        }
        let visible = self.wins[i].mapped && !self.wins[i].minimized;
        // It fades out unfocused (focus moves on right away).
        self.wins[i].title_dirty = true;
        if visible {
            self.start_anim(i, AnimKind::Close, CLOSE_MS, Rect::EMPTY);
        } else {
            self.stop_anim(i);
        }
        if self.wins[i].anim.is_none() {
            self.damage_win(i);
            self.wins.remove(i);
        }
        if self.focus == Some(id) {
            self.focus = None;
            self.focus_next(Some(id));
        }
        if self.switcher.open && self.switcher.order.contains(&id) {
            self.switcher.order.retain(|&x| x != id);
            if self.switcher.order.is_empty() {
                self.close_switcher(false);
            } else {
                self.switcher.sel = self.switcher.sel.min(self.switcher.order.len() - 1);
                self.damage.add(self.switcher.rect);
                self.switcher.place(self.screen, self.look.s);
                self.damage.add(self.switcher.rect);
            }
        }
        self.relayout_panel();
        self.refresh_pointer();
    }

    /// Where an animating window is drawn now, and with which opacity.
    pub(crate) fn anim_geom(w: &Window, now: u64) -> Option<(Rect, u8)> {
        let a = w.anim?;
        let p = ease_out(progress(a.start, a.dur, now));
        let f = w.frame;
        Some(match a.kind {
            AnimKind::Open => (scale_rect(f, 0.94 + 0.06 * p), (p * 255.0) as u8),
            AnimKind::Close => (scale_rect(f, 1.0 - 0.06 * p), ((1.0 - p) * 255.0) as u8),
            AnimKind::Minimize => (lerp_rect(f, a.target, p), ((1.0 - 0.9 * p) * 255.0) as u8),
            AnimKind::Unminimize => (lerp_rect(a.target, f, p), ((0.1 + 0.9 * p) * 255.0) as u8),
        })
    }

    /// Advances geometry and window animations to `self.now`, damaging what they touch.
    pub(crate) fn step_anims(&mut self) {
        let now = self.now;
        let mut settled = false;
        let mut i = 0;
        while i < self.wins.len() {
            if let Some(g) = self.wins[i].geo {
                let p = progress(g.start, g.dur, now);
                let f = lerp_rect(g.from, g.to, ease_out(p));
                if f != self.wins[i].frame {
                    self.damage_win(i);
                    let w = &mut self.wins[i];
                    if f.w != w.frame.w {
                        w.title_dirty = true;
                    }
                    w.frame = f;
                    w.snap_dirty = true;
                    self.damage_win(i);
                }
                if p >= 1.0 {
                    self.wins[i].geo = None;
                    settled = true;
                }
            }
            let mut remove = false;
            if let Some(a) = self.wins[i].anim {
                let old = self.wins[i].anim_rect;
                self.damage.add(old);
                if self.anim_planes {
                    // The window left the framebuffer once (above); the display moves it.
                    self.wins[i].anim_rect = Rect::EMPTY;
                } else if let Some((r, _)) = Engine::anim_geom(&self.wins[i], now) {
                    let vis = r.outset(self.look.reach);
                    self.damage.add(vis);
                    self.wins[i].anim_rect = vis;
                }
                if progress(a.start, a.dur, now) >= 1.0 {
                    self.wins[i].anim = None;
                    self.wins[i].snap = None;
                    self.wins[i].scaled = None;
                    self.damage_win(i);
                    remove = self.wins[i].dying;
                }
            } else if self.wins[i].dying {
                remove = true;
            }
            if remove {
                self.damage.add(self.wins[i].visual_bounds());
                self.wins.remove(i);
            } else {
                i += 1;
            }
        }
        if let Some((start, opening)) = self.launcher.anim {
            self.damage.add(self.launcher.rect.outset(self.overlay_reach()));
            if progress(start, L_ANIM_MS, now) >= 1.0 {
                self.launcher.anim = None;
                if !opening {
                    self.launcher.open = false;
                }
            }
        }
        // A window that finished moving (maximize, restore, tile) may now be under (or no
        // longer under) the pointer.
        if settled {
            self.refresh_pointer();
        }
    }

    /// Shows or hides the snap preview during a title-bar drag.
    pub(crate) fn snap_preview(&mut self, s: Option<(Mode, Rect)>) {
        if self.snap == s {
            return;
        }
        if let Some((_, r)) = self.snap {
            self.damage.add(r);
        }
        if let Some((_, r)) = s {
            self.damage.add(r);
        }
        self.snap = s;
    }

    // ---- shell overlays ----------------------------------------------------------------

    pub(crate) fn open_launcher(&mut self) {
        if self.launcher.open && self.launcher.anim.is_none_or(|(_, o)| o) {
            return;
        }
        self.close_menu();
        self.close_calendar();
        self.launcher.open = true;
        self.launcher.query.clear();
        self.launcher.sel = 0;
        self.launcher.hover = None;
        self.place_launcher();
        self.launcher.filter(&self.apps);
        let dur = self.anim_dur(L_ANIM_MS);
        self.launcher.anim = if dur > 0 { Some((self.now, true)) } else { None };
        self.damage.add(self.launcher.rect.outset(self.overlay_reach()));
        self.dirty_panel();
        self.refresh_pointer();
    }

    pub(crate) fn close_launcher(&mut self) {
        if !self.launcher.open || self.launcher.anim.is_some_and(|(_, o)| !o) {
            return;
        }
        if self.anim_dur(L_ANIM_MS) > 0 {
            self.launcher.anim = Some((self.now, false));
        } else {
            self.launcher.open = false;
        }
        self.damage.add(self.launcher.rect.outset(self.overlay_reach()));
        self.dirty_panel();
        self.refresh_pointer();
    }

    /// True while the launcher accepts input (open and not fading out).
    pub(crate) fn launcher_active(&self) -> bool {
        self.launcher.open && self.launcher.anim.is_none_or(|(_, o)| o)
    }

    pub(crate) fn open_menu(&mut self, anchor: Rect) {
        self.close_calendar();
        self.menu.open = true;
        self.menu.hover = None;
        self.menu.sel = None;
        self.menu.place(anchor, self.screen, self.look.s);
        self.menu.dirty = true;
        self.damage.add(self.menu.rect.outset(self.overlay_reach()));
        self.dirty_panel();
        self.refresh_pointer();
    }

    /// Opens the calendar on today's month, above the panel clock.
    pub(crate) fn open_calendar(&mut self) {
        self.close_menu();
        self.close_launcher();
        let anchor = self.panel.item_screen(crate::shell::PanelHit::Clock).unwrap_or(self.panel.rect);
        self.calendar.open = true;
        self.calendar.hover = None;
        self.calendar.scroll = 0;
        self.calendar.home();
        self.calendar.place(anchor, self.screen, self.look.s);
        self.calendar.dirty = true;
        self.damage.add(self.calendar.rect.outset(self.overlay_reach()));
        self.dirty_panel_item(crate::shell::PanelHit::Clock);
        self.refresh_pointer();
    }

    pub(crate) fn close_calendar(&mut self) {
        if self.calendar.open {
            self.calendar.open = false;
            self.damage.add(self.calendar.rect.outset(self.overlay_reach()));
            self.dirty_panel_item(crate::shell::PanelHit::Clock);
        }
    }

    /// The calendar's look changed (a page, a hover): repaint it.
    pub(crate) fn dirty_calendar(&mut self) {
        self.calendar.dirty = true;
        if self.calendar.open {
            self.damage.add(self.calendar.rect);
        }
    }

    pub(crate) fn close_menu(&mut self) {
        if self.menu.open {
            self.menu.open = false;
            self.damage.add(self.menu.rect.outset(self.overlay_reach()));
            self.dirty_panel();
        }
    }

    pub(crate) fn open_switcher(&mut self) {
        let order: Vec<u32> = self
            .mru
            .iter()
            .copied()
            .filter(|&id| self.idx(id).is_some_and(|i| self.wins[i].in_taskbar()))
            .chain(self.wins.iter().rev().filter(|w| w.in_taskbar() && !self.mru.contains(&w.id)).map(|w| w.id))
            .collect();
        if order.is_empty() {
            return;
        }
        self.close_launcher();
        self.close_menu();
        self.close_calendar();
        let focused_first = self.focus.is_some() && order.first() == self.focus.as_ref();
        self.switcher.sel = if order.len() > 1 && focused_first { 1 } else { 0 };
        self.switcher.order = order;
        self.switcher.open = true;
        self.switcher.hover = None;
        self.switcher.place(self.screen, self.look.s);
        self.damage.add(self.switcher.rect.outset(self.overlay_reach()));
    }

    pub(crate) fn close_switcher(&mut self, commit: bool) {
        if !self.switcher.open {
            return;
        }
        self.switcher.open = false;
        self.damage.add(self.switcher.rect.outset(self.overlay_reach()));
        if commit
            && let Some(&id) = self.switcher.order.get(self.switcher.sel) {
                self.activate(id);
            }
        self.refresh_pointer();
    }

    pub(crate) fn switcher_step(&mut self, d: i32) {
        let n = self.switcher.order.len() as i32;
        if n == 0 {
            return;
        }
        let old = self.switcher.sel;
        self.switcher.sel = (self.switcher.sel as i32 + d).rem_euclid(n) as usize;
        self.dirty_switcher_tile(old);
        self.dirty_switcher_tile(self.switcher.sel);
    }

    /// The top-most drawn window is fullscreen: the panel hides.
    pub(crate) fn panel_hidden(&self) -> bool {
        self.wins.iter().rev().find(|w| w.drawn() && !w.dying).is_some_and(|w| w.mode == Mode::Fullscreen && !w.minimized)
    }

    /// How far overlay shadows reach beyond their rectangle, in pixels.
    pub(crate) fn overlay_reach(&self) -> i32 {
        self.look.px(crate::render::OVERLAY_REACH)
    }

    pub(crate) fn content_origin(&self, i: usize) -> Point {
        self.wins[i].content_rect(&self.look).origin()
    }
}
