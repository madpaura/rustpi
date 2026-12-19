//! The desktop mirror: what the compositor and the remote desktop server (`/bin/rdpd`) say
//! over the private channel the compositor gives the server when it starts it.
//!
//! The compositor shares a copy of the screen (a VMO, read-only for the server: [`ToServer::
//! Screen`]). While the server watches ([`ToDesktop::Watch`]), the compositor writes the
//! presented frames' damage into it and then says what changed: an area that moved unchanged
//! ([`ToServer::Copy`], a dragged window: the client moves the pixels it has), then the areas
//! that changed otherwise ([`ToServer::Damage`]). A new watch gets the whole screen first.
//!
//! The copy changes only between the server's reads: after an update the compositor writes no
//! more until the server says it is done reading ([`ToDesktop::Done`]); the frames presented
//! meanwhile are merged into the next update. So the server never sees two frames mixed, and
//! a server slower than the display gets fewer, whole frames. The server sends input as evdev
//! events, the compositor's own currency; the cursor shape and the clipboard text go both ways
//! as needed.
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
    /// Areas of the copy that changed: (x, y, w, h). Ends an update.
    Damage(Vec<(u16, u16, u16, u16)>),
    /// Starts an update: the area (x, y, w, h) now holds exactly what the copy held at
    /// (x - dx, y - dy) before this update (checked pixel for pixel), and is not in the
    /// update's damage.
    Copy {
        /// The area, where it is now.
        x: u16,
        /// Its top row.
        y: u16,
        /// Width.
        w: u16,
        /// Height.
        h: u16,
        /// How far it moved.
        dx: i16,
        /// How far down.
        dy: i16,
    },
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
    /// The server is done reading the copy: the compositor may write the next update.
    Done,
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
            ToServer::Copy { x, y, w, h, dx, dy } => {
                v.push(6);
                for f in [x, y, w, h] {
                    v.extend_from_slice(&f.to_le_bytes());
                }
                v.extend_from_slice(&dx.to_le_bytes());
                v.extend_from_slice(&dy.to_le_bytes());
            }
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
            6 => ToServer::Copy {
                x: r.u16()?,
                y: r.u16()?,
                w: r.u16()?,
                h: r.u16()?,
                dx: r.u16()? as i16,
                dy: r.u16()? as i16,
            },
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
            ToDesktop::Done => v.push(19),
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
            19 => ToDesktop::Done,
            _ => return Err(Bad),
        };
        if !r.0.is_empty() {
            return Err(Bad);
        }
        Ok(m)
    }
}

/// A rectangle (x, y, w, h).
pub type Area = (i32, i32, i32, i32);

/// A window that was at `then` in the frame `old` and is at `now` (same size) in `new` (both
/// `screen` pixels; `(pixels, row length)`): the largest band of its whole rows whose pixels moved
/// unchanged, as the [`ToServer::Copy`] that says so. At least `min_rows` rows, else `None`
/// (also when it did not move). Rows are compared pixel for pixel, so whatever covered the
/// window or changed in it (an app drawing, a menu over it, rounded corners over a different
/// background) falls outside the band and stays damage.
pub fn moved_band(
    (old, os): (&[u32], usize),
    (new, ns): (&[u32], usize),
    screen: (u32, u32),
    then: Area,
    now: Area,
    min_rows: i32,
) -> Option<ToServer> {
    let (dx, dy) = (now.0 - then.0, now.1 - then.1);
    if (dx, dy) == (0, 0) || (now.2, now.3) != (then.2, then.3) {
        return None;
    }
    if dx.abs() > i16::MAX as i32 || dy.abs() > i16::MAX as i32 {
        return None;
    }
    let (sw, sh) = (screen.0 as i32, screen.1 as i32);
    // Where it is now, and was, both on the screen.
    let x0 = now.0.max(0).max(dx);
    let x1 = (now.0 + now.2).min(sw).min(sw + dx);
    let y0 = now.1.max(0).max(dy);
    let y1 = (now.1 + now.3).min(sh).min(sh + dy);
    if x1 - x0 < 8 || y1 - y0 < min_rows {
        return None;
    }
    let w = (x1 - x0) as usize;
    let rows = screen.1 as usize;
    if os < screen.0 as usize || ns < screen.0 as usize || old.len() < os * rows || new.len() < ns * rows {
        return None;
    }
    let (mut best, mut run_from) = ((0, 0), None);
    for y in y0..=y1 {
        let same = y < y1 && {
            let n = y as usize * ns + x0 as usize;
            let o = (y - dy) as usize * os + (x0 - dx) as usize;
            new[n..n + w] == old[o..o + w]
        };
        match (same, run_from) {
            (true, None) => run_from = Some(y),
            (false, Some(from)) => {
                if y - from > best.1 - best.0 {
                    best = (from, y);
                }
                run_from = None;
            }
            _ => {}
        }
    }
    if best.1 - best.0 < min_rows {
        return None;
    }
    Some(ToServer::Copy {
        x: x0 as u16,
        y: best.0 as u16,
        w: w as u16,
        h: (best.1 - best.0) as u16,
        dx: dx as i16,
        dy: dy as i16,
    })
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
            ToServer::Copy { x: 10, y: 20, w: 300, h: 200, dx: -7, dy: 3 },
        ] {
            assert_eq!(ToServer::decode(&m.encode()), Ok(m));
        }
        for m in [
            ToDesktop::Watch(true),
            ToDesktop::Input(vec![Ev { typ: 1, code: 30, value: 1 }, Ev { typ: 0, code: 0, value: 0 }]),
            ToDesktop::SetClipboard("x".into()),
            ToDesktop::Done,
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

    /// A 200x100 screen: a gradient wallpaper with a 60x40 "window" (rows of text, rounded
    /// corners showing the wallpaper) at `at`.
    fn scene(at: (i32, i32)) -> Vec<u32> {
        let mut px: Vec<u32> = (0..200 * 100).map(|i| 0xff000000 | ((i % 200) * 0x10101 + i / 200)).collect();
        for y in 0..40 {
            for x in 0..60 {
                let corner = !(3..=56).contains(&x) && !(3..=36).contains(&y);
                let (sx, sy) = (at.0 + x, at.1 + y);
                if !corner && (0..200).contains(&sx) && (0..100).contains(&sy) {
                    px[(sy * 200 + sx) as usize] = if (x * 7 + y * 3) % 5 == 0 { 0xff101010 } else { 0xfff0f0f0 };
                }
            }
        }
        px
    }

    #[test]
    fn a_dragged_window_is_a_copy_of_its_middle_rows() {
        let (old, new) = (scene((20, 30)), scene((27, 25)));
        let m = moved_band((&old, 200), (&new, 200), (200, 100), (20, 30, 60, 40), (27, 25, 60, 40), 8);
        // The corner rows (different wallpaper behind them) are left out.
        assert_eq!(m, Some(ToServer::Copy { x: 27, y: 28, w: 60, h: 34, dx: 7, dy: -5 }));
        let Some(ToServer::Copy { x, y, w, h, dx, dy }) = m else { unreachable!() };
        for r in y..y + h {
            for c in x..x + w {
                let n = new[r as usize * 200 + c as usize];
                let o = old[(r as i32 - dy as i32) as usize * 200 + (c as i32 - dx as i32) as usize];
                assert_eq!(n, o);
            }
        }
    }

    #[test]
    fn only_what_moved_unchanged_is_copied() {
        let old = scene((20, 30));
        // Not moved, or another size.
        assert_eq!(moved_band((&old, 200), (&old, 200), (200, 100), (20, 30, 60, 40), (20, 30, 60, 40), 8), None);
        let new = scene((25, 30));
        assert_eq!(moved_band((&old, 200), (&new, 200), (200, 100), (20, 30, 60, 40), (25, 30, 61, 40), 8), None);
        // Something drawn over the middle splits the band: the larger half is kept.
        let mut covered = new.clone();
        for x in 0..200 {
            covered[45 * 200 + x] = 0xffff0000;
        }
        assert_eq!(
            moved_band((&old, 200), (&covered, 200), (200, 100), (20, 30, 60, 40), (25, 30, 60, 40), 8),
            Some(ToServer::Copy { x: 25, y: 46, w: 60, h: 21, dx: 5, dy: 0 })
        );
        // Off the screen's edge: only the part on the screen at both places.
        let (a, b) = (scene((-10, 30)), scene((-4, 30)));
        assert_eq!(
            moved_band((&a, 200), (&b, 200), (200, 100), (-10, 30, 60, 40), (-4, 30, 60, 40), 8),
            Some(ToServer::Copy { x: 6, y: 33, w: 50, h: 34, dx: 6, dy: 0 })
        );
        // Changed content: nothing.
        let mut c = new.clone();
        for y in 30..70 {
            c[y * 200 + 50] ^= 1;
        }
        assert_eq!(moved_band((&old, 200), (&c, 200), (200, 100), (20, 30, 60, 40), (25, 30, 60, 40), 8), None);
    }
}
