//! The desktop mirror: what the compositor and the remote desktop server (`/bin/rdpd`) say
//! over the private channel the compositor gives the server when it starts it.
//!
//! The compositor shares a copy of the screen (a VMO, read-only for the server: [`ToServer::
//! Screen`]). While the server watches ([`ToDesktop::Watch`]), the compositor copies every
//! presented frame's damage into it and then says which areas changed ([`ToServer::Damage`]);
//! a new watch gets the whole screen first. The server sends input as evdev events, the
//! compositor's own currency; the cursor shape and the clipboard text go both ways as needed.
//!
//! A copy written while the server reads it may mix two frames in an area: the damage of the
//! later frame names that area again, so what the client shows settles on the latest frame.
//!
//! Sound: an app that wants the remote client's speakers asks the compositor
//! ([`crate::Request::RemoteAudio`]), which makes a channel and gives one end to the app and
//! the other to the server ([`ToServer::AudioClient`]): a connector, on which the app opens
//! streams (`vibe_rt::remoteaudio`).
//!
//! Wire format: a tag byte, then little-endian fields. Each message is one channel message
//! (at most 64 KiB: damage beyond [`MAX_RECTS`] rectangles is sent as their bounding box).

use alloc::string::String;
use alloc::vec::Vec;

/// Rectangles in one damage message.
pub const MAX_RECTS: usize = 256;
/// Input events in one message.
pub const MAX_EVENTS: usize = 512;
/// Largest cursor image (pixels a side) and clipboard text (bytes).
pub const MAX_CURSOR: u16 = 96;
/// Largest clipboard text carried, in bytes (longer text is cut at a character boundary).
pub const MAX_CLIPBOARD: usize = 60 * 1024;

/// An evdev event (`type`, `code`, `value`), as the kernel's input queue carries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ev {
    /// `EV_KEY`, `EV_ABS`, `EV_REL`, `EV_SYN`...
    pub typ: u16,
    /// The key, axis or button.
    pub code: u16,
    /// 1 pressed / 0 released, or the axis position.
    pub value: i32,
}

/// From the compositor to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToServer {
    /// The screen copy (the VMO travels with the message): its size and row length in pixels.
    /// Sent at start and after every mode change.
    Screen {
        /// Pixels across and down.
        width: u32,
        /// Rows.
        height: u32,
        /// Pixels from one row to the next.
        stride: u32,
    },
    /// Areas of the copy that changed: (x, y, w, h).
    Damage(Vec<(u16, u16, u16, u16)>),
    /// The pointer's shape: premultiplied `0xAARRGGBB`, row-major.
    Cursor {
        /// Width and height in pixels.
        w: u16,
        /// Height.
        h: u16,
        /// The hotspot, from the top left.
        hot_x: u16,
        /// The hotspot's row.
        hot_y: u16,
        /// The pixels.
        px: Vec<u32>,
    },
    /// The desktop's clipboard changed.
    Clipboard(String),
    /// An app's sound connector (the channel travels with the message): see
    /// `vibe_rt::remoteaudio`.
    AudioClient,
}

/// From the server to the compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToDesktop {
    /// A client is (or no longer is) looking: copy and report damage only while one is.
    Watch(bool),
    /// Input from the client, in screen coordinates (absolute pointer events).
    Input(Vec<Ev>),
    /// The client copied text.
    SetClipboard(String),
}

/// A message that does not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bad;

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], Bad> {
        if self.0.len() < n {
            return Err(Bad);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u16(&mut self) -> Result<u16, Bad> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, Bad> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn text(&mut self) -> Result<String, Bad> {
        let n = self.u32()? as usize;
        if n > MAX_CLIPBOARD {
            return Err(Bad);
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| Bad)
    }
}

fn put_text(v: &mut Vec<u8>, s: &str) {
    let mut n = s.len().min(MAX_CLIPBOARD);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    v.extend_from_slice(&(n as u32).to_le_bytes());
    v.extend_from_slice(&s.as_bytes()[..n]);
}

impl ToServer {
    /// The message's bytes (a VMO handle goes with `Screen`).
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        match self {
            ToServer::Screen { width, height, stride } => {
                v.push(1);
                for x in [width, height, stride] {
                    v.extend_from_slice(&x.to_le_bytes());
                }
            }
            ToServer::Damage(rects) => {
                v.push(2);
                let rects: Vec<(u16, u16, u16, u16)> = if rects.len() > MAX_RECTS {
                    let (mut x0, mut y0, mut x1, mut y1) = (u16::MAX, u16::MAX, 0u16, 0u16);
                    for &(x, y, w, h) in rects {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x.saturating_add(w));
                        y1 = y1.max(y.saturating_add(h));
                    }
                    alloc::vec![(x0, y0, x1 - x0, y1 - y0)]
                } else {
                    rects.clone()
                };
                v.extend_from_slice(&(rects.len() as u16).to_le_bytes());
                for (x, y, w, h) in rects {
                    for f in [x, y, w, h] {
                        v.extend_from_slice(&f.to_le_bytes());
                    }
                }
            }
            ToServer::Cursor { w, h, hot_x, hot_y, px } => {
                v.push(3);
                for f in [w, h, hot_x, hot_y] {
                    v.extend_from_slice(&f.to_le_bytes());
                }
                for p in px.iter().take(*w as usize * *h as usize) {
                    v.extend_from_slice(&p.to_le_bytes());
                }
            }
            ToServer::Clipboard(t) => {
                v.push(4);
                put_text(&mut v, t);
            }
            ToServer::AudioClient => v.push(5),
        }
        v
    }

    /// A message from its bytes.
    pub fn decode(b: &[u8]) -> Result<ToServer, Bad> {
        let mut r = R(b);
        let tag = r.take(1)?[0];
        let m = match tag {
            1 => ToServer::Screen {
                width: r.u32()?,
                height: r.u32()?,
                stride: r.u32()?,
            },
            2 => {
                let n = r.u16()? as usize;
                if n > MAX_RECTS {
                    return Err(Bad);
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push((r.u16()?, r.u16()?, r.u16()?, r.u16()?));
                }
                ToServer::Damage(v)
            }
            3 => {
                let (w, h, hot_x, hot_y) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
                if w > MAX_CURSOR || h > MAX_CURSOR {
                    return Err(Bad);
                }
                let mut px = Vec::with_capacity(w as usize * h as usize);
                for _ in 0..w as usize * h as usize {
                    px.push(r.u32()?);
                }
                ToServer::Cursor { w, h, hot_x, hot_y, px }
            }
            4 => ToServer::Clipboard(r.text()?),
            5 => ToServer::AudioClient,
            _ => return Err(Bad),
        };
        if !r.0.is_empty() {
            return Err(Bad);
        }
        Ok(m)
    }
}

impl ToDesktop {
    /// The message's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        match self {
            ToDesktop::Watch(on) => {
                v.push(16);
                v.push(*on as u8);
            }
            ToDesktop::Input(evs) => {
                v.push(17);
                let n = evs.len().min(MAX_EVENTS);
                v.extend_from_slice(&(n as u16).to_le_bytes());
                for e in &evs[..n] {
                    v.extend_from_slice(&e.typ.to_le_bytes());
                    v.extend_from_slice(&e.code.to_le_bytes());
                    v.extend_from_slice(&e.value.to_le_bytes());
                }
            }
            ToDesktop::SetClipboard(t) => {
                v.push(18);
                put_text(&mut v, t);
            }
        }
        v
    }

    /// A message from its bytes.
    pub fn decode(b: &[u8]) -> Result<ToDesktop, Bad> {
        let mut r = R(b);
        let tag = r.take(1)?[0];
        let m = match tag {
            16 => ToDesktop::Watch(r.take(1)?[0] != 0),
            17 => {
                let n = r.u16()? as usize;
                if n > MAX_EVENTS {
                    return Err(Bad);
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(Ev {
                        typ: r.u16()?,
                        code: r.u16()?,
                        value: r.u32()? as i32,
                    });
                }
                ToDesktop::Input(v)
            }
            18 => ToDesktop::SetClipboard(r.text()?),
            _ => return Err(Bad),
        };
        if !r.0.is_empty() {
            return Err(Bad);
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn round_trips() {
        for m in [
            ToServer::Screen { width: 1920, height: 1080, stride: 1920 },
            ToServer::Damage(vec![(1, 2, 3, 4), (100, 200, 64, 64)]),
            ToServer::Cursor { w: 2, h: 2, hot_x: 1, hot_y: 0, px: vec![1, 2, 3, 4] },
            ToServer::Clipboard("héllo".into()),
            ToServer::AudioClient,
        ] {
            assert_eq!(ToServer::decode(&m.encode()), Ok(m));
        }
        for m in [
            ToDesktop::Watch(true),
            ToDesktop::Input(vec![Ev { typ: 1, code: 30, value: 1 }, Ev { typ: 0, code: 0, value: 0 }]),
            ToDesktop::SetClipboard("x".into()),
        ] {
            assert_eq!(ToDesktop::decode(&m.encode()), Ok(m));
        }
    }

    #[test]
    fn too_much_damage_becomes_a_bounding_box() {
        let rects: Vec<_> = (0..300u16).map(|i| (i, i, 1, 1)).collect();
        assert_eq!(
            ToServer::decode(&ToServer::Damage(rects).encode()),
            Ok(ToServer::Damage(vec![(0, 0, 300, 300)]))
        );
    }

    #[test]
    fn garbage_is_refused() {
        let mut x = 5u64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let b: Vec<u8> = (0..(x % 40) as usize).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            let _ = ToServer::decode(&b);
            let _ = ToDesktop::decode(&b);
        }
        assert!(ToServer::decode(&[3, 200, 0, 1, 0, 0, 0, 0, 0]).is_err());
    }
}
