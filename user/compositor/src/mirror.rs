//! The remote desktop server's view of the desktop ([`vibe_proto::mirror`]): the compositor
//! starts `/bin/rdpd` when `/data/etc/rdpd.conf` says so, with one end of a private channel,
//! and shares a copy of the screen with it (read-only on its side).
//!
//! While the server watches (a client is logged in), every presented frame's damage is copied
//! into the shared copy and then reported; the cursor's shape and clipboard changes follow.
//! Input from the client comes back as evdev events, fed to the engine as a device's would
//! be. When the server is not watching nothing is copied: an idle server costs nothing per
//! frame. Dropping the channel (settings off) ends the server (it sees the peer close).

use alloc::vec::Vec;

use vibe_gfx::{Canvas, Rect, Region};
use vibe_wm::Engine;
use vibe_proto::mirror::{Ev, ToDesktop, ToServer};
use vibe_rt::abi::{rights, vm};
use vibe_rt::channel::Channel;
use vibe_rt::handle::Handle;
use vibe_rt::input::InputEvent;
use vibe_rt::println;
use vibe_rt::vmo::{Pixels, Vmo};

/// What the server asked the compositor to do.
pub enum Asked {
    Input(Vec<InputEvent>),
    Clipboard(alloc::string::String),
    /// It wants the whole screen (it started watching).
    Full,
    /// It is done reading the copy: what waits can go ([`Mirror::update`]).
    Update,
}

pub struct Mirror {
    chan: Channel,
    copy: Pixels,
    width: u32,
    height: u32,
    pub watching: bool,
    /// The clipboard change last forwarded.
    clip_seq: u64,
    /// Damage presented since the last update.
    pending: Region,
    /// The server reads the copy (an update went, its `Done` has not come back).
    reading: bool,
    /// The dragged window in the frame presented last, and in the copy as last sent.
    dragged: Option<(u32, Rect)>,
    dragged_sent: Option<(u32, Rect)>,
    /// The next update reports all of `pending` as it is: the server's client lacks it (it
    /// started watching, the screen changed size) or the copy already holds pixels the server
    /// was never told about (an update that could not be sent). Otherwise only what differs
    /// from the copy is reported.
    exact: bool,
    /// The copy's pixels under the damage before an update writes it, to compare.
    old: Vec<u32>,
    gone: bool,
}

/// Whether the settings file turns the remote desktop on.
pub fn enabled() -> bool {
    vibe_rt::fs::read(vibe_rdp::conf::PATH)
        .ok()
        .and_then(|b| alloc::string::String::from_utf8(b).ok())
        .is_some_and(|t| vibe_rdp::conf::parse(&t).enabled)
}

fn screen_vmo(w: u32, h: u32) -> Option<(Vmo, Pixels)> {
    let size = (w as usize * h as usize * 4).div_ceil(vm::PAGE_SIZE) * vm::PAGE_SIZE;
    let vmo = Vmo::create(size).ok()?;
    let map = vmo.map(0, size, vm::READ | vm::WRITE).ok()?;
    Some((vmo, Pixels::new(map, true)))
}

impl Mirror {
    /// Starts the server for a `w x h` screen; `None` if it cannot be.
    pub fn start(w: u32, h: u32) -> Option<Mirror> {
        let (mine, theirs) = Channel::create().ok()?;
        let (vmo, copy) = screen_vmo(w, h)?;
        let caps: Vec<Handle> = alloc::vec![theirs.into_handle()];
        let pid = crate::launch("/bin/rdpd", &[], caps)?;
        println!("compositor: remote desktop server started (pid {})", pid);
        let m = Mirror {
            chan: mine,
            copy,
            width: w,
            height: h,
            watching: false,
            clip_seq: 0,
            pending: Region::new(),
            reading: false,
            dragged: None,
            dragged_sent: None,
            exact: true,
            old: Vec::new(),
            gone: false,
        };
        m.send_screen(vmo);
        Some(m)
    }

    pub fn channel(&self) -> &Channel {
        &self.chan
    }

    /// The server went (its end closed).
    pub fn is_gone(&self) -> bool {
        self.gone
    }

    /// Whether the server's queue took `m`. A full queue drops it (damage is held and sent
    /// with the next frame; a cursor or clipboard change comes again); a closed one means the
    /// server is gone.
    fn send(&mut self, m: &ToServer, handles: &mut Vec<Handle>) -> bool {
        match self.chan.write(&m.encode(), handles) {
            Ok(()) => true,
            Err(vibe_rt::Error::PEER_CLOSED) => {
                self.gone = true;
                false
            }
            Err(_) => false,
        }
    }

    fn send_screen(&self, vmo: Vmo) {
        let ro = vmo
            .into_handle()
            .duplicate(rights::READ | rights::MAP | rights::DUPLICATE | rights::TRANSFER);
        let Ok(h) = ro else { return };
        let m = ToServer::Screen {
            width: self.width,
            height: self.height,
            stride: self.width,
        };
        let _ = self.chan.write(&m.encode(), &mut alloc::vec![h]);
    }

    /// A sound connector for an app (`Request::RemoteAudio`): one end for the app, the other
    /// given to the server. `None` when the server is gone or cannot take it.
    pub fn audio_connector(&mut self) -> Option<Channel> {
        let (app, server) = Channel::create().ok()?;
        let mut hs = alloc::vec![server.into_handle()];
        match self.chan.write(&ToServer::AudioClient.encode(), &mut hs) {
            Ok(()) => Some(app),
            Err(vibe_rt::Error::PEER_CLOSED) => {
                self.gone = true;
                None
            }
            Err(_) => None,
        }
    }

    /// The screen's mode changed: a new copy of the new size.
    pub fn resized(&mut self, w: u32, h: u32) {
        if (w, h) == (self.width, self.height) {
            return;
        }
        let Some((vmo, copy)) = screen_vmo(w, h) else {
            return;
        };
        self.copy = copy;
        self.width = w;
        self.height = h;
        // A new copy nobody reads yet; it gets the whole screen.
        self.reading = false;
        self.dragged_sent = None;
        self.exact = true;
        self.pending.clear();
        self.pending.add(Rect::new(0, 0, w as i32, h as i32));
        self.send_screen(vmo);
    }

    /// After a present: notes its damage (x, y, w, h) and where the dragged window is
    /// (`Engine::dragged_window`) in the framebuffer `fb`, and sends an update if the server
    /// is not reading the copy, while it watches.
    pub fn presented(
        &mut self,
        fb: &[u32],
        stride: usize,
        rects: &[(u32, u32, u32, u32)],
        eng: &mut Engine,
    ) {
        if !self.watching {
            return;
        }
        for &(x, y, w, h) in rects {
            self.pending.add(Rect::new(x as i32, y as i32, w as i32, h as i32));
        }
        self.dragged = eng.dragged_window();
        self.update(fb, stride, eng);
    }

    /// Writes what changed since the last update from `fb` into the copy and reports it: the
    /// dragged window's rows that moved unchanged as a copy, the rest as damage. Only while
    /// the server is not reading the copy ([`ToDesktop::Done`] ends a read); frames presented
    /// meanwhile wait in `pending`, merged. `eng` must be in the state `fb` shows (the caller
    /// waits for the next frame otherwise): while a window is dragged the copy is painted by
    /// the engine, that window without its shadow, which would cost as much to send as the
    /// window itself every frame; when the drag ends the window is sent with it again.
    pub fn update(&mut self, fb: &[u32], stride: usize, eng: &mut Engine) {
        if let (None, Some((id, _))) = (self.dragged, self.dragged_sent)
            && let Some(b) = eng.window_bounds(id)
        {
            self.pending.add(b);
        }
        if !self.watching || self.reading || self.pending.is_empty() {
            return;
        }
        let (w, h) = (self.width, self.height);
        self.pending.clip_to(&Rect::new(0, 0, w as i32, h as i32));
        let band = match (self.dragged, self.dragged_sent) {
            (Some((id, now)), Some((was, then))) if id == was => {
                let old = self.copy.get();
                band(old, w as usize, fb, stride, (w, h), then, now)
            }
            _ => None,
        };
        let mut rects = Vec::new();
        for r in self.pending.iter() {
            let mut out = [Rect::EMPTY; 4];
            let n = match band {
                Some((b, _, _)) => subtract(*r, b, &mut out),
                None => {
                    out[0] = *r;
                    1
                }
            };
            rects.extend_from_slice(&out[..n]);
        }
        // Comparing costs a copy of the damage; past half the screen it is not worth it.
        let area: usize = rects.iter().map(|r| r.w as usize * r.h as usize).sum();
        let compare = !self.exact && area <= w as usize * h as usize / 2;
        let mut old = core::mem::take(&mut self.old);
        old.clear();
        let Some(dst) = self.copy.get_mut() else { return };
        let ww = w as usize;
        if compare {
            for r in &rects {
                for row in r.y..r.bottom() {
                    let d = row as usize * ww;
                    old.extend_from_slice(&dst[d + r.x as usize..d + r.right() as usize]);
                }
            }
        }
        if let Some((id, _)) = self.dragged
            && let Some(mut c) = Canvas::new(dst, w as i32, h as i32, ww)
        {
            eng.paint_without_shadow(&mut c, &self.pending, id);
        } else {
            for r in self.pending.iter() {
                copy_rect(fb, stride, dst, ww, *r);
            }
        }
        if let Some((b, _, _)) = band {
            copy_rect(fb, stride, dst, ww, b);
        }
        let mut damage = Vec::new();
        let mut at = 0;
        for r in &rects {
            if compare {
                changed(&old[at..], dst, ww, *r, &mut damage);
                at += r.w as usize * r.h as usize;
            } else {
                damage.push((r.x as u16, r.y as u16, r.w as u16, r.h as u16));
            }
        }
        self.old = old;
        if band.is_none() && damage.is_empty() {
            // Nothing the server's client does not already show.
            self.pending.clear();
            self.dragged_sent = self.dragged;
            return;
        }
        let sent = match band {
            Some((b, dx, dy)) => self.send(
                &ToServer::Copy {
                    x: b.x as u16,
                    y: b.y as u16,
                    w: b.w as u16,
                    h: b.h as u16,
                    dx: dx as i16,
                    dy: dy as i16,
                },
                &mut Vec::new(),
            ),
            None => true,
        };
        if sent && self.send(&ToServer::Damage(damage), &mut Vec::new()) {
            self.reading = true;
            self.pending.clear();
            self.dragged_sent = self.dragged;
            self.exact = false;
        } else {
            // Not sent (the queue is full): the copy has the pixels, the server does not
            // know; all of it goes as damage in the next update, nothing as a copy.
            if let Some((b, _, _)) = band {
                self.pending.add(b);
            }
            self.dragged_sent = None;
            self.exact = true;
        }
    }

    /// The pointer's shape (premultiplied, `w x h` row-major) and hotspot.
    pub fn cursor(&mut self, px: &[u32], w: u32, h: u32, hot: (u32, u32)) {
        if !self.watching {
            return;
        }
        let m = ToServer::Cursor {
            w: w as u16,
            h: h as u16,
            hot_x: hot.0 as u16,
            hot_y: hot.1 as u16,
            px: px.to_vec(),
        };
        self.send(&m, &mut Vec::new());
    }

    /// Forwards the desktop's clipboard if it changed since the last time.
    pub fn clipboard(&mut self, text: &str, seq: u64) {
        if seq == self.clip_seq || !self.watching {
            return;
        }
        self.clip_seq = seq;
        self.send(&ToServer::Clipboard(alloc::string::String::from(text)), &mut Vec::new());
    }

    /// The desktop's clipboard was set from the client (change `seq`): not sent back.
    pub fn clipboard_from_client(&mut self, seq: u64) {
        self.clip_seq = seq;
    }

    /// Takes what the server sent.
    pub fn take(&mut self) -> Vec<Asked> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        loop {
            match self.chan.read(&mut buf, &mut hs) {
                Ok(()) => {}
                Err(vibe_rt::Error::PEER_CLOSED) => {
                    self.gone = true;
                    break;
                }
                Err(_) => break,
            }
            match ToDesktop::decode(&buf) {
                Ok(ToDesktop::Watch(on)) => {
                    self.watching = on;
                    self.pending.clear();
                    self.reading = false;
                    self.dragged_sent = None;
                    self.exact = true;
                    if on {
                        out.push(Asked::Full);
                    }
                }
                Ok(ToDesktop::Input(evs)) => out.push(Asked::Input(
                    evs.iter()
                        .map(|e: &Ev| InputEvent {
                            ev_type: e.typ,
                            code: e.code,
                            value: e.value,
                            ..InputEvent::default()
                        })
                        .collect(),
                )),
                Ok(ToDesktop::SetClipboard(t)) => out.push(Asked::Clipboard(t)),
                Ok(ToDesktop::Done) => {
                    self.reading = false;
                    out.push(Asked::Update);
                }
                Err(_) => println!("compositor: remote desktop server sent a bad message"),
            }
            hs.clear();
        }
        out
    }
}

/// The band of `now`'s rows that moved unchanged from `then` (the copy `old`, `ow` pixels a
/// row, holds the earlier frame; `fb`, `stride` a row, the new one): the area where it is now
/// and how far it moved (`vibe_proto::mirror::moved_band`).
fn band(
    old: &[u32],
    ow: usize,
    fb: &[u32],
    stride: usize,
    screen: (u32, u32),
    then: Rect,
    now: Rect,
) -> Option<(Rect, i32, i32)> {
    let m = vibe_proto::mirror::moved_band(
        (old, ow),
        (fb, stride),
        screen,
        (then.x, then.y, then.w, then.h),
        (now.x, now.y, now.w, now.h),
        MIN_BAND_ROWS,
    )?;
    let ToServer::Copy { x, y, w, h, dx, dy } = m else { return None };
    Some((Rect::new(x as i32, y as i32, w as i32, h as i32), dx as i32, dy as i32))
}

/// A band thinner than this is sent as damage (a copy saves little there).
const MIN_BAND_ROWS: i32 = 16;

/// `a` less `b`: up to four rectangles.
fn subtract(a: Rect, b: Rect, out: &mut [Rect; 4]) -> usize {
    let i = a.intersect(&b);
    if i.is_empty() {
        out[0] = a;
        return 1;
    }
    let mut n = 0;
    let mut put = |r: Rect| {
        if !r.is_empty() {
            out[n] = r;
            n += 1;
        }
    };
    put(Rect::new(a.x, a.y, a.w, i.y - a.y));
    put(Rect::new(a.x, i.bottom(), a.w, a.bottom() - i.bottom()));
    put(Rect::new(a.x, i.y, i.x - a.x, i.h));
    put(Rect::new(i.right(), i.y, a.right() - i.right(), i.h));
    n
}

/// Copies `r` of `fb` (`stride` pixels a row) into the copy `dst` (`w` a row).
fn copy_rect(fb: &[u32], stride: usize, dst: &mut [u32], w: usize, r: Rect) {
    for row in r.y..r.bottom() {
        let (s, d) = (row as usize * stride, row as usize * w);
        let (x0, x1) = (r.x as usize, r.right() as usize);
        dst[d + x0..d + x1].copy_from_slice(&fb[s + x0..s + x1]);
    }
}

/// Grid the comparison follows: the server's tiles, so a change costs one tile.
const CELL: i32 = 64;

/// The parts of `r` where the copy `new` (`w` pixels a row) differs from `old` (`r`'s pixels
/// before, row after row), per grid cell and cut to the rows that differ, as damage.
fn changed(old: &[u32], new: &[u32], w: usize, r: Rect, out: &mut Vec<(u16, u16, u16, u16)>) {
    let mut cy = r.y - r.y.rem_euclid(CELL);
    while cy < r.bottom() {
        let mut cx = r.x - r.x.rem_euclid(CELL);
        while cx < r.right() {
            let p = r.intersect(&Rect::new(cx, cy, CELL, CELL));
            let (x0, x1) = (p.x as usize, p.right() as usize);
            let (ox0, ox1) = ((p.x - r.x) as usize, (p.right() - r.x) as usize);
            let differs = |y: i32| {
                let o = (y - r.y) as usize * r.w as usize;
                let n = y as usize * w;
                old[o + ox0..o + ox1] != new[n + x0..n + x1]
            };
            if let Some(top) = (p.y..p.bottom()).find(|&y| differs(y)) {
                let bottom = (top..p.bottom()).rev().find(|&y| differs(y)).unwrap_or(top);
                out.push((p.x as u16, top as u16, p.w as u16, (bottom - top + 1) as u16));
            }
            cx += CELL;
        }
        cy += CELL;
    }
}
