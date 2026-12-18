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
}

pub struct Mirror {
    chan: Channel,
    copy: Pixels,
    width: u32,
    height: u32,
    pub watching: bool,
    /// The clipboard change last forwarded.
    clip_seq: u64,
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

    fn send(&mut self, m: &ToServer, handles: &mut Vec<Handle>) {
        // A full queue drops this message (damage comes again with the next frames; a new
        // watch gets the whole screen); a closed one means the server is gone.
        if let Err(vibe_rt::Error::PEER_CLOSED) = self.chan.write(&m.encode(), handles) {
            self.gone = true;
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
        self.send_screen(vmo);
    }

    /// After a present: copies the damage (x, y, w, h) from the framebuffer and reports it,
    /// while the server watches.
    pub fn presented(&mut self, fb: &[u32], stride: usize, rects: &[(u32, u32, u32, u32)]) {
        if !self.watching || rects.is_empty() {
            return;
        }
        let (w, h) = (self.width, self.height);
        let Some(dst) = self.copy.get_mut() else { return };
        let mut out = Vec::with_capacity(rects.len());
        for &(x, y, rw, rh) in rects {
            let (x1, y1) = ((x + rw).min(w), (y + rh).min(h));
            if x >= x1 || y >= y1 {
                continue;
            }
            for row in y..y1 {
                let s = row as usize * stride;
                let d = row as usize * w as usize;
                dst[d + x as usize..d + x1 as usize]
                    .copy_from_slice(&fb[s + x as usize..s + x1 as usize]);
            }
            out.push((x as u16, y as u16, (x1 - x) as u16, (y1 - y) as u16));
        }
        if !out.is_empty() {
            self.send(&ToServer::Damage(out), &mut Vec::new());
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
                Err(_) => println!("compositor: remote desktop server sent a bad message"),
            }
            hs.clear();
        }
        out
    }
}
