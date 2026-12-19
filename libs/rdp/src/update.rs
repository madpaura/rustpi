//! Fast-path output (MS-RDPBCGR 2.2.9.1.2): bitmap updates of the screen in tiles, pointer
//! shapes and visibility, split into PDUs the client takes.
//!
//! Bitmaps are 32 bits per pixel, uncompressed or RDP 6.0 planar ([`crate::planar`]): rows
//! bottom-up, `B, G, R, A` bytes per pixel (the system's `0xAARRGGBB` little-endian words).
//! Tiles are at most [`TILE`] pixels square so one rectangle stays below 64 KiB.

use alloc::vec::Vec;

use crate::wire::{Put, fastpath_header};

/// Tile side in pixels.
pub const TILE: u32 = 64;
/// Largest fast-path PDU we send (its length field allows 32767; this keeps TLS records and
/// the client's buffers comfortable).
pub const MAX_PDU: usize = 16 * 1024;

/// Fast-path update codes.
const UPDATE_ORDERS: u8 = 0x0;
const UPDATE_BITMAP: u8 = 0x1;
const UPDATE_PTR_NULL: u8 = 0x5;
const UPDATE_PTR_DEFAULT: u8 = 0x6;
const UPDATE_PTR_POSITION: u8 = 0x8;
const UPDATE_PTR_NEW: u8 = 0xb;
const UPDATE_PTR_LARGE: u8 = 0xc;
/// Fragmentation.
const FRAG_SINGLE: u8 = 0;
const FRAG_LAST: u8 = 1;
const FRAG_FIRST: u8 = 2;
const FRAG_NEXT: u8 = 3;

/// A rectangle of the screen (exclusive right and bottom).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The screen being sent: `0xAARRGGBB` pixels, `stride` pixels a row.
pub struct Frame<'a> {
    pub px: &'a [u32],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

/// One update (its code and data) as fast-path PDUs, fragmented to fit [`MAX_PDU`].
fn pdus(code: u8, data: &[u8], out: &mut Vec<Vec<u8>>) {
    let room = MAX_PDU - 3 - 3;
    let pieces: Vec<&[u8]> = if data.is_empty() {
        alloc::vec![&data[..0]]
    } else {
        data.chunks(room).collect()
    };
    let n = pieces.len();
    for (i, piece) in pieces.iter().enumerate() {
        let frag = match (n, i) {
            (1, _) => FRAG_SINGLE,
            (_, 0) => FRAG_FIRST,
            (_, i) if i + 1 == n => FRAG_LAST,
            _ => FRAG_NEXT,
        };
        let mut body = Vec::with_capacity(3 + piece.len());
        body.push(code | frag << 4);
        body.u16(piece.len() as u16);
        body.extend_from_slice(piece);
        let mut pdu = Vec::with_capacity(3 + body.len());
        fastpath_header(0x00, body.len(), &mut pdu);
        pdu.extend_from_slice(&body);
        out.push(pdu);
    }
}

/// The tiles of `damage` (clipped to the frame), each at most [`TILE`] square.
pub fn tiles(damage: &[Rect], width: u32, height: u32) -> Vec<Rect> {
    let mut v = Vec::new();
    for r in damage {
        let (x0, y0) = (r.x.min(width), r.y.min(height));
        let (x1, y1) = ((r.x + r.w).min(width), (r.y + r.h).min(height));
        let mut y = y0;
        while y < y1 {
            let h = (y1 - y).min(TILE);
            let mut x = x0;
            while x < x1 {
                let w = (x1 - x).min(TILE);
                v.push(Rect { x, y, w, h });
                x += w;
            }
            y += h;
        }
    }
    v
}

/// Damage waiting to be sent, kept on the [`TILE`] grid: each cell holds the bounding box of
/// what changed inside it. Damage arriving faster than it can be sent (a dragged window: every
/// frame its old and new places) then merges instead of piling up, and what is sent is each
/// changed area once, as it is now, however many frames touched it.
pub struct Dirty {
    width: u32,
    height: u32,
    cols: u32,
    /// Per cell: `(x0, y0, x1, y1)` inside the cell, or `x0 == x1` when clean.
    cells: Vec<[u16; 4]>,
    count: usize,
}

impl Dirty {
    pub fn new(width: u32, height: u32) -> Dirty {
        let mut d = Dirty {
            width: 0,
            height: 0,
            cols: 0,
            cells: Vec::new(),
            count: 0,
        };
        d.resize(width, height);
        d
    }

    /// A new screen size: nothing is dirty.
    pub fn resize(&mut self, width: u32, height: u32) {
        let (w, h) = (width.min(u16::MAX as u32), height.min(u16::MAX as u32));
        self.width = w;
        self.height = h;
        self.cols = w.div_ceil(TILE);
        self.cells.clear();
        self.cells.resize((self.cols * h.div_ceil(TILE)) as usize, [0; 4]);
        self.count = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Marks `r` (clipped to the screen).
    pub fn add(&mut self, r: Rect) {
        let (x0, y0) = (r.x.min(self.width), r.y.min(self.height));
        let x1 = r.x.saturating_add(r.w).min(self.width);
        let y1 = r.y.saturating_add(r.h).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for cy in y0 / TILE..y1.div_ceil(TILE) {
            let (ty0, ty1) = ((cy * TILE).max(y0), ((cy + 1) * TILE).min(y1));
            for cx in x0 / TILE..x1.div_ceil(TILE) {
                let (tx0, tx1) = ((cx * TILE).max(x0), ((cx + 1) * TILE).min(x1));
                let c = &mut self.cells[(cy * self.cols + cx) as usize];
                if c[0] == c[2] {
                    *c = [tx0 as u16, ty0 as u16, tx1 as u16, ty1 as u16];
                    self.count += 1;
                } else {
                    *c = [
                        c[0].min(tx0 as u16),
                        c[1].min(ty0 as u16),
                        c[2].max(tx1 as u16),
                        c[3].max(ty1 as u16),
                    ];
                }
            }
        }
    }

    /// The client copied `dst` from `dx, dy` pixels up and left of it (a screen-to-screen
    /// copy): what was waiting in the source waits where it landed too. (Waiting areas inside
    /// `dst` stay marked: sending them again costs a little, never shows a wrong pixel.)
    pub fn copied(&mut self, dst: Rect, dx: i32, dy: i32) {
        if self.count == 0 {
            return;
        }
        let (x0, y0) = (dst.x as i32, dst.y as i32);
        let (x1, y1) = (x0 + dst.w as i32, y0 + dst.h as i32);
        let mut moved = Vec::new();
        for c in self.cells.iter().filter(|c| c[0] != c[2]) {
            let a = (c[0] as i32 + dx).max(x0);
            let b = (c[1] as i32 + dy).max(y0);
            let e = (c[2] as i32 + dx).min(x1);
            let f = (c[3] as i32 + dy).min(y1);
            if a < e && b < f {
                moved.push(Rect {
                    x: a as u32,
                    y: b as u32,
                    w: (e - a) as u32,
                    h: (f - b) as u32,
                });
            }
        }
        for r in moved {
            self.add(r);
        }
    }

    /// Marks the whole screen.
    pub fn all(&mut self) {
        let (w, h) = (self.width, self.height);
        self.add(Rect { x: 0, y: 0, w, h });
    }

    /// The dirty areas, top to bottom, at most one per cell (none larger than a tile and none
    /// crossing the grid), and all clean again.
    pub fn take(&mut self) -> Vec<Rect> {
        let mut v = Vec::with_capacity(self.count);
        if self.count > 0 {
            for c in self.cells.iter_mut().filter(|c| c[0] != c[2]) {
                v.push(Rect {
                    x: c[0] as u32,
                    y: c[1] as u32,
                    w: (c[2] - c[0]) as u32,
                    h: (c[3] - c[1]) as u32,
                });
                *c = [0; 4];
            }
        }
        self.count = 0;
        v
    }
}

/// One tile's TS_BITMAP_DATA: compressed with the planar codec when that is smaller, else
/// raw (width rounded up to 4 pixels as clients expect; the destination clips it).
fn bitmap_data(f: &Frame<'_>, t: &Rect, planar: bool, out: &mut Vec<u8>) {
    let aw = t.w.div_ceil(4) * 4;
    out.u16(t.x as u16);
    out.u16(t.y as u16);
    out.u16((t.x + t.w - 1) as u16);
    out.u16((t.y + t.h - 1) as u16);
    out.u16(aw as u16);
    out.u16(t.h as u16);
    out.u16(32);
    let at = |x: u32, y: u32| -> u32 {
        let (x, y) = ((t.x + x).min(f.width - 1), t.y + y);
        f.px[y as usize * f.stride + x as usize]
    };
    if planar {
        let c = crate::planar::encode_rows(aw, t.h, |y| {
            let at = (t.y + y) as usize * f.stride + t.x as usize;
            &f.px[at..at + t.w as usize]
        });
        if c.len() < (aw * t.h * 4) as usize {
            // Compressed, no compression header (we said NO_BITMAP_COMPRESSION_HDR).
            out.u16(0x0001 | 0x0400);
            out.u16(c.len() as u16);
            out.extend_from_slice(&c);
            return;
        }
    }
    out.u16(0);
    out.u16((aw * t.h * 4) as u16);
    for y in (0..t.h).rev() {
        for x in 0..aw {
            out.extend_from_slice(&at(x, y).to_le_bytes());
        }
    }
}

/// Bitmap updates for `damage`: each update holds as many tiles as fit `max_request` (the
/// client's largest reassembled update), then is cut into PDUs.
pub fn bitmaps(
    f: &Frame<'_>,
    damage: &[Rect],
    max_request: usize,
    planar: bool,
    out: &mut Vec<Vec<u8>>,
) {
    let limit = max_request.clamp(16 * 1024, 4 * 1024 * 1024) - 64;
    let mut data = Vec::new();
    let mut count = 0u16;
    let mut tile = Vec::new();
    let flush = |data: &mut Vec<u8>, count: &mut u16, out: &mut Vec<Vec<u8>>| {
        if *count == 0 {
            return;
        }
        let mut u = Vec::with_capacity(4 + data.len());
        u.u16(0x0001); // UPDATETYPE_BITMAP
        u.u16(*count);
        u.extend_from_slice(data);
        pdus(UPDATE_BITMAP, &u, out);
        data.clear();
        *count = 0;
    };
    for t in tiles(damage, f.width, f.height) {
        tile.clear();
        bitmap_data(f, &t, planar, &mut tile);
        if data.len() + tile.len() > limit || count == u16::MAX {
            flush(&mut data, &mut count, out);
        }
        data.extend_from_slice(&tile);
        count += 1;
    }
    flush(&mut data, &mut count, out);
}

/// The largest fast-path PDU (its length field has 15 bits).
const MAX_FASTPATH: usize = 0x7fff;

/// A screen-to-screen copy's order (MS-RDPEGDI 2.2.2.2.1.1.2.7, ScrBlt with SRCCOPY) as an
/// orders update's data: the client copies `dst`'s size from `(sx, sy)` to `dst`. Every field
/// is sent, with the order type, so no earlier order's state is relied on.
fn scrblt_data(dst: Rect, sx: u32, sy: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(20);
    d.u16(1); // numberOrders
    d.push(0x01 | 0x08); // TS_STANDARD | TS_TYPE_CHANGE
    d.push(0x02); // TS_ENC_SCRBLT_ORDER
    d.push(0x7f); // all seven fields
    for v in [dst.x, dst.y, dst.w, dst.h] {
        d.u16(v as u16);
    }
    d.push(0xcc); // SRCCOPY
    d.u16(sx as u16);
    d.u16(sy as u16);
    d
}

/// A screen-to-screen copy alone, as one fast-path orders update.
pub fn scrblt(dst: Rect, sx: u32, sy: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    pdus(UPDATE_ORDERS, &scrblt_data(dst, sx, sy), &mut out);
    out
}

/// A screen-to-screen copy and the bitmaps of `damage` (what the move uncovered) as one
/// fast-path PDU holding two updates. Clients paint a PDU as a whole (FreeRDP: one
/// begin/end paint per PDU), so the window moves and the area it left is repainted at once;
/// apart, the client shows the old window's pixels in that area until the bitmaps arrive,
/// trails while a slow link carries them. `None` when they do not fit one PDU.
pub fn scrblt_and_bitmaps(
    f: &Frame<'_>,
    dst: Rect,
    sx: u32,
    sy: u32,
    damage: &[Rect],
    planar: bool,
) -> Option<Vec<u8>> {
    let o = scrblt_data(dst, sx, sy);
    let mut body = Vec::with_capacity(MAX_FASTPATH);
    body.push(UPDATE_ORDERS);
    body.u16(o.len() as u16);
    body.extend_from_slice(&o);
    let ts = tiles(damage, f.width, f.height);
    if !ts.is_empty() {
        let mut u = Vec::new();
        u.u16(0x0001); // UPDATETYPE_BITMAP
        u.u16(ts.len() as u16);
        let mut tile = Vec::new();
        for t in &ts {
            tile.clear();
            bitmap_data(f, t, planar, &mut tile);
            if 3 + body.len() + 3 + u.len() + tile.len() > MAX_FASTPATH {
                return None;
            }
            u.extend_from_slice(&tile);
        }
        body.push(UPDATE_BITMAP);
        body.u16(u.len() as u16);
        body.extend_from_slice(&u);
    }
    let mut pdu = Vec::with_capacity(3 + body.len());
    fastpath_header(0x00, body.len(), &mut pdu);
    pdu.extend_from_slice(&body);
    Some(pdu)
}

/// A new pointer shape: `w x h` premultiplied `0xAARRGGBB` pixels (row-major), its hotspot,
/// in cache slot `index`. Large pointers (above 96 pixels a side) need the client's large
/// pointer capability and are refused here otherwise.
pub fn pointer(index: u16, hot: (u16, u16), w: u16, h: u16, px: &[u32], large: bool) -> Vec<Vec<u8>> {
    let mut d = Vec::new();
    let big = w > 96 || h > 96;
    if big && !large {
        return Vec::new();
    }
    d.u16(32); // xorBpp
    d.u16(index);
    d.u16(hot.0);
    d.u16(hot.1);
    d.u16(w);
    d.u16(h);
    let and_stride = (w as usize).div_ceil(16) * 2;
    let and_len = and_stride * h as usize;
    let xor_len = w as usize * h as usize * 4;
    if big {
        d.u32(and_len as u32);
        d.u32(xor_len as u32);
    } else {
        d.u16(and_len as u16);
        d.u16(xor_len as u16);
    }
    // XOR mask: bottom-up rows of straight-alpha BGRA (the client blends with it).
    for y in (0..h as usize).rev() {
        for x in 0..w as usize {
            let p = px.get(y * w as usize + x).copied().unwrap_or(0);
            d.extend_from_slice(&unpremultiply(p).to_le_bytes());
        }
    }
    // AND mask: all zero (the alpha says what shows).
    d.extend(core::iter::repeat_n(0u8, and_len));
    d.push(0);
    let mut out = Vec::new();
    pdus(if big { UPDATE_PTR_LARGE } else { UPDATE_PTR_NEW }, &d, &mut out);
    out
}

fn unpremultiply(p: u32) -> u32 {
    let a = p >> 24;
    if a == 0 || a == 255 {
        return if a == 0 { 0 } else { p };
    }
    let c = |s: u32| (((p >> s) & 0xff) * 255 / a).min(255) << s;
    a << 24 | c(16) | c(8) | c(0)
}

/// Hide the pointer, or show the system's default arrow.
pub fn pointer_hidden(hidden: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    pdus(if hidden { UPDATE_PTR_NULL } else { UPDATE_PTR_DEFAULT }, &[], &mut out);
    out
}

/// Move the client's pointer (when the server moved it).
pub fn pointer_position(x: u16, y: u16) -> Vec<Vec<u8>> {
    let mut d = Vec::new();
    d.u16(x);
    d.u16(y);
    let mut out = Vec::new();
    pdus(UPDATE_PTR_POSITION, &d, &mut out);
    out
}
