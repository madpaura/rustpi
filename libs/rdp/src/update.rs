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
        let c = crate::planar::encode(aw, t.h, at);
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
