//! # vibe-png — reading PNG pictures
//!
//! A pure library (`no_std` + `alloc`, no syscalls), original code following the PNG
//! specification (ISO/IEC 15948, W3C PNG 3rd edition), on `vibe-flate`'s zlib decoder.
//!
//! * Every standard form: greyscale (1, 2, 4, 8, 16 bits), truecolour (8, 16), indexed
//!   (1, 2, 4, 8), greyscale + alpha (8, 16), truecolour + alpha (8, 16); `tRNS`
//!   transparency; Adam7 interlacing; all five row filters.
//! * Output: **premultiplied `0xAARRGGBB`** (vibeOS's pixel format), 16-bit samples reduced
//!   to their high byte. Colour management is not done: `gAMA`, `cHRM`, `sRGB`, `iCCP` and
//!   every other ancillary chunk are skipped (a picture shows as its samples say).
//! * **Rows are streamed** ([`decode_rows`]): a non-interlaced picture of any size is decoded
//!   with memory for two rows, so a caller that scales as it goes never holds the picture
//!   (an interlaced one is assembled whole first: its rows arrive in seven passes).
//! * **Errors are values** on any input, never panics: a bad signature, a chunk CRC mismatch,
//!   a missing or misplaced critical chunk, an unknown critical chunk, bad header values, a
//!   damaged or short zlib stream, a picture beyond [`Limits`]. An `APNG` shows its default
//!   picture (its extra chunks are ancillary).
//!
//! Costs are bounded by [`Limits::max_pixels`] (checked from the header, before any
//! decompression): a small file that would inflate to gigabytes is refused at once.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod pixels;
#[cfg(test)]
mod tests;

use alloc::vec;
use alloc::vec::Vec;

use vibe_flate::zlib;

pub use pixels::Format;

/// The eight bytes every PNG file starts with.
pub const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
/// The widest and tallest picture accepted (as vibe-gfx's surfaces).
pub const MAX_SIDE: u32 = 16384;

/// Why a picture could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a PNG file (the signature is wrong).
    NotPng,
    /// The file ends before its `IEND` chunk or its picture data.
    Truncated,
    /// Malformed: what is wrong.
    Invalid(&'static str),
    /// A chunk's CRC or the picture data's checksum does not match.
    Checksum(&'static str),
    /// A valid file using something this library does not read.
    Unsupported(&'static str),
    /// The picture is larger than the caller's [`Limits`] (or [`MAX_SIDE`]).
    TooLarge,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::NotPng => f.write_str("not a PNG file"),
            Error::Truncated => f.write_str("the file is cut short"),
            Error::Invalid(w) => write!(f, "damaged PNG: {w}"),
            Error::Checksum(w) => write!(f, "damaged PNG: {w} checksum"),
            Error::Unsupported(w) => write!(f, "unsupported PNG: {w}"),
            Error::TooLarge => f.write_str("picture too large"),
        }
    }
}

impl From<vibe_flate::Error> for Error {
    fn from(e: vibe_flate::Error) -> Error {
        match e {
            vibe_flate::Error::Truncated => Error::Truncated,
            vibe_flate::Error::Checksum(_) => Error::Checksum("picture data"),
            vibe_flate::Error::Unsupported(w) => Error::Unsupported(w),
            vibe_flate::Error::TooLarge => Error::TooLarge,
            vibe_flate::Error::Invalid(w) => Error::Invalid(w),
            vibe_flate::Error::TrailingData => Error::Invalid("data after the picture"),
        }
    }
}

/// What a decoder may spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Most pixels (width × height) accepted; checked against the header.
    pub max_pixels: u64,
}

impl Default for Limits {
    /// 64 Mi pixels (8192 × 8192): a 4K or 8K photo, not a decompression bomb.
    fn default() -> Limits {
        Limits { max_pixels: 64 << 20 }
    }
}

/// The picture's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    /// The sample format (colour type and bit depth).
    pub format: Format,
    /// Adam7 interlaced.
    pub interlaced: bool,
    /// Pixels may be transparent (an alpha channel or a `tRNS` chunk).
    pub transparent: bool,
}

/// The chunks a decode needs, located in the file.
struct Parsed<'a> {
    info: Info,
    palette: &'a [u8],
    trns: &'a [u8],
    idat: Vec<&'a [u8]>,
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Reads the header only (signature and `IHDR`, CRC checked).
pub fn read_info(data: &[u8]) -> Result<Info, Error> {
    let (ty, body, _) = chunks(data)?.next().ok_or(Error::Truncated)??;
    if ty != *b"IHDR" {
        return Err(Error::Invalid("IHDR is not the first chunk"));
    }
    ihdr(body)
}

/// The chunks after the signature: `(type, data, offset after the chunk)`, each CRC-checked.
/// A chunk: type, data, offset after it.
type Chunk<'a> = ([u8; 4], &'a [u8], usize);

fn chunks(data: &[u8]) -> Result<impl Iterator<Item = Result<Chunk<'_>, Error>>, Error> {
    if data.len() < 8 || data[..8] != SIGNATURE {
        return Err(if SIGNATURE.starts_with(data) {
            Error::Truncated
        } else {
            Error::NotPng
        });
    }
    let mut at = 8usize;
    let mut failed = false;
    Ok(core::iter::from_fn(move || {
        if failed || at >= data.len() {
            return None;
        }
        let r = (|| {
            let rest = &data[at..];
            if rest.len() < 12 {
                return Err(Error::Truncated);
            }
            let len = be32(rest) as usize;
            if len > 0x7fff_ffff {
                return Err(Error::Invalid("chunk length"));
            }
            if rest.len() - 12 < len {
                return Err(Error::Truncated);
            }
            let ty = [rest[4], rest[5], rest[6], rest[7]];
            if !ty.iter().all(u8::is_ascii_alphabetic) {
                return Err(Error::Invalid("chunk type"));
            }
            let body = &rest[8..8 + len];
            let crc = be32(&rest[8 + len..]);
            if vibe_flate::crc32::crc32(&rest[4..8 + len]) != crc {
                return Err(Error::Checksum("chunk"));
            }
            at += 12 + len;
            Ok((ty, body, at))
        })();
        failed = r.is_err();
        Some(r)
    }))
}

fn ihdr(b: &[u8]) -> Result<Info, Error> {
    if b.len() != 13 {
        return Err(Error::Invalid("IHDR length"));
    }
    let (width, height) = (be32(b), be32(&b[4..]));
    if width == 0 || height == 0 || width > 0x7fff_ffff || height > 0x7fff_ffff {
        return Err(Error::Invalid("picture size"));
    }
    let format = Format::new(b[9], b[8]).ok_or(Error::Invalid("colour type and bit depth"))?;
    if b[10] != 0 {
        return Err(Error::Unsupported("compression method"));
    }
    if b[11] != 0 {
        return Err(Error::Unsupported("filter method"));
    }
    let interlaced = match b[12] {
        0 => false,
        1 => true,
        _ => return Err(Error::Unsupported("interlace method")),
    };
    Ok(Info {
        width,
        height,
        format,
        interlaced,
        transparent: format.has_alpha(),
    })
}

/// Walks the chunks: header, palette, transparency and the picture data, in the order the
/// specification requires.
fn parse(data: &[u8]) -> Result<Parsed<'_>, Error> {
    let mut info = None::<Info>;
    let mut palette: &[u8] = &[];
    let mut trns: &[u8] = &[];
    let mut idat = Vec::new();
    // 0: before IDAT, 1: inside the IDAT run, 2: after it.
    let mut stage = 0;
    for c in chunks(data)? {
        let (ty, body, _) = c?;
        let first = info.is_none();
        if first && ty != *b"IHDR" {
            return Err(Error::Invalid("IHDR is not the first chunk"));
        }
        if stage == 1 && ty != *b"IDAT" {
            stage = 2;
        }
        match &ty {
            b"IHDR" if first => info = Some(ihdr(body)?),
            b"IHDR" => return Err(Error::Invalid("a second IHDR")),
            b"PLTE" => {
                if stage != 0 || !palette.is_empty() {
                    return Err(Error::Invalid("PLTE out of place"));
                }
                if body.is_empty() || body.len() % 3 != 0 || body.len() > 3 * 256 {
                    return Err(Error::Invalid("PLTE length"));
                }
                palette = body;
            }
            b"tRNS" => {
                if stage != 0 {
                    return Err(Error::Invalid("tRNS after the picture data"));
                }
                trns = body;
            }
            b"IDAT" => {
                if stage == 2 {
                    return Err(Error::Invalid("IDAT chunks not consecutive"));
                }
                stage = 1;
                idat.push(body);
            }
            b"IEND" => {
                let mut info = info.ok_or(Error::Truncated)?;
                if idat.is_empty() {
                    return Err(Error::Invalid("no picture data"));
                }
                let f = info.format;
                if f.indexed() && palette.is_empty() {
                    return Err(Error::Invalid("indexed picture without PLTE"));
                }
                if !trns.is_empty() {
                    if !f.trns_len_ok(trns.len(), palette.len() / 3) {
                        return Err(Error::Invalid("tRNS length"));
                    }
                    info.transparent = true;
                }
                return Ok(Parsed {
                    info,
                    palette,
                    trns,
                    idat,
                });
            }
            // An unknown critical chunk (upper-case first letter) changes the meaning of
            // the picture: refused. Unknown ancillary ones are skipped.
            t if t[0].is_ascii_uppercase() && !matches!(t, b"PLTE") => {
                return Err(Error::Unsupported("critical chunk"));
            }
            _ => {}
        }
    }
    Err(Error::Truncated)
}

/// The picture data, inflated on demand from the `IDAT` chunks in order.
struct Stream<'a> {
    chunks: Vec<&'a [u8]>,
    next: usize,
    input: &'a [u8],
    dec: zlib::Decoder,
}

impl<'a> Stream<'a> {
    fn new(chunks: Vec<&'a [u8]>) -> Stream<'a> {
        Stream {
            chunks,
            next: 0,
            input: &[],
            dec: zlib::Decoder::new(),
        }
    }

    /// Fills `out` exactly.
    fn read(&mut self, out: &mut [u8]) -> Result<(), Error> {
        let mut filled = 0;
        while filled < out.len() {
            let p = self.dec.decode(self.input, &mut out[filled..])?;
            self.input = &self.input[p.consumed..];
            filled += p.produced;
            if filled == out.len() {
                break;
            }
            if p.done {
                return Err(Error::Invalid("picture data ends early"));
            }
            if p.consumed == 0 && p.produced == 0 {
                let Some(&c) = self.chunks.get(self.next) else {
                    return Err(Error::Truncated);
                };
                self.next += 1;
                self.input = c;
            }
        }
        Ok(())
    }

    /// After the last row: the stream must end with its checksum. Extra data after the
    /// picture's bytes is tolerated (encoders pad); a damaged checksum is not.
    fn finish(&mut self) -> Result<(), Error> {
        let mut scratch = [0u8; 256];
        loop {
            let p = self.dec.decode(self.input, &mut scratch)?;
            self.input = &self.input[p.consumed..];
            if p.done {
                return Ok(());
            }
            if p.consumed == 0 && p.produced == 0 {
                let Some(&c) = self.chunks.get(self.next) else {
                    return self.dec.finish().map_err(Error::from);
                };
                self.next += 1;
                self.input = c;
            }
        }
    }
}

/// Undoes a row's filter in place; `prev` is the row above (zeros for the first row).
fn unfilter(kind: u8, row: &mut [u8], prev: &[u8], bpp: usize) -> Result<(), Error> {
    if kind > 4 {
        return Err(Error::Invalid("row filter"));
    }
    if kind == 0 {
        return Ok(());
    }
    if kind == 2 {
        for (r, &p) in row.iter_mut().zip(prev) {
            *r = r.wrapping_add(p);
        }
        return Ok(());
    }
    // Sub, Average and Paeth depend on the pixel to the left: a pixel at a time with the
    // byte count known to the compiler keeps the channels independent and the bounds checks
    // out (a byte at a time with a run-time distance: 35 cycles a byte on a 4K photo).
    match bpp {
        1 => unfilter_px::<1>(kind, row, prev),
        2 => unfilter_px::<2>(kind, row, prev),
        3 => unfilter_px::<3>(kind, row, prev),
        4 => unfilter_px::<4>(kind, row, prev),
        6 => unfilter_px::<6>(kind, row, prev),
        _ => unfilter_px::<8>(kind, row, prev),
    }
    Ok(())
}

/// Sub (1), Average (3) or Paeth (4) on a row of `N`-byte pixels (`row.len()` is a multiple
/// of `N`: formats under 8 bits have `N` = 1).
#[inline(always)]
fn unfilter_px<const N: usize>(kind: u8, row: &mut [u8], prev: &[u8]) {
    let mut a = [0u8; N];
    let mut c = [0u8; N];
    let px = row.as_chunks_mut::<N>().0.iter_mut().zip(prev.as_chunks::<N>().0);
    match kind {
        1 => {
            for (r, _) in px {
                for k in 0..N {
                    a[k] = r[k].wrapping_add(a[k]);
                    r[k] = a[k];
                }
            }
        }
        3 => {
            for (r, p) in px {
                for k in 0..N {
                    a[k] = r[k].wrapping_add(((a[k] as u16 + p[k] as u16) / 2) as u8);
                    r[k] = a[k];
                }
            }
        }
        _ => {
            for (r, p) in px {
                for k in 0..N {
                    a[k] = r[k].wrapping_add(paeth(a[k], p[k], c[k]));
                    r[k] = a[k];
                    c[k] = p[k];
                }
            }
        }
    }
}

/// The Paeth predictor. Written as two selects instead of the specification's three-way
/// branch, which is close to random on photographs. Same result: the first select
/// keeps the nearer of `a` and `b` (`a` on a tie), the second prefers it to `c` on a tie.
#[inline(always)]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (a as i16, b as i16, c as i16);
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    let (near, d) = if pa <= pb { (a, pa) } else { (b, pb) };
    if d <= pc { near } else { c }
}

/// Adam7: `(x0, y0, dx, dy)` of the seven passes.
const ADAM7: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

fn checked(info: &Info, limits: &Limits) -> Result<(), Error> {
    if info.width > MAX_SIDE
        || info.height > MAX_SIDE
        || info.width as u64 * info.height as u64 > limits.max_pixels
    {
        return Err(Error::TooLarge);
    }
    Ok(())
}

/// Decodes the picture, handing each row to `sink` top to bottom as `(y, pixels)`
/// (premultiplied `0xAARRGGBB`, `width` of them). On an error some rows may have been
/// delivered already: the caller drops what it made of them.
pub fn decode_rows<F: FnMut(u32, &[u32])>(data: &[u8], limits: Limits, mut sink: F) -> Result<Info, Error> {
    let p = parse(data)?;
    let info = p.info;
    checked(&info, &limits)?;
    let conv = pixels::Converter::new(info.format, p.palette, p.trns);
    let bpp = info.format.filter_bytes();
    let w = info.width as usize;
    let mut stream = Stream::new(p.idat);
    let mut out = vec![0u32; w];
    if !info.interlaced {
        let stride = info.format.row_bytes(info.width);
        let mut cur = vec![0u8; stride + 1];
        let mut prev = vec![0u8; stride + 1];
        for y in 0..info.height {
            stream.read(&mut cur)?;
            unfilter(cur[0], &mut cur[1..], &prev[1..], bpp)?;
            conv.row(&cur[1..], &mut out);
            sink(y, &out);
            core::mem::swap(&mut cur, &mut prev);
        }
        stream.finish()?;
        return Ok(info);
    }
    // Interlaced: the passes fill a whole picture, delivered once complete.
    let mut img = vec![0u32; w * info.height as usize];
    for &(x0, y0, dx, dy) in &ADAM7 {
        if info.width <= x0 || info.height <= y0 {
            continue;
        }
        let pw = (info.width - x0).div_ceil(dx);
        let ph = (info.height - y0).div_ceil(dy);
        let stride = info.format.row_bytes(pw);
        let mut cur = vec![0u8; stride + 1];
        let mut prev = vec![0u8; stride + 1];
        let mut px = vec![0u32; pw as usize];
        for j in 0..ph {
            stream.read(&mut cur)?;
            unfilter(cur[0], &mut cur[1..], &prev[1..], bpp)?;
            conv.row(&cur[1..], &mut px);
            let y = (y0 + j * dy) as usize;
            for (i, &v) in px.iter().enumerate() {
                img[y * w + (x0 + i as u32 * dx) as usize] = v;
            }
            core::mem::swap(&mut cur, &mut prev);
        }
    }
    stream.finish()?;
    for (y, row) in img.chunks_exact(w).enumerate() {
        sink(y as u32, row);
    }
    Ok(info)
}

/// Decodes the whole picture into `width × height` pixels, row by row.
pub fn decode(data: &[u8], limits: Limits) -> Result<(Info, Vec<u32>), Error> {
    let mut px = Vec::new();
    let info = decode_rows(data, limits, |_, row| px.extend_from_slice(row))?;
    Ok((info, px))
}
