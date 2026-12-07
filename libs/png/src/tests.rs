//! Every format, filter and interlacing through a small encoder written here (the samples are
//! generated, the expected pixels computed from them independently of the decoder), plus damaged
//! files. `tests/pil.rs` (ignored) checks files written by Python's PIL and real wallpapers.

use alloc::vec;
use alloc::vec::Vec;

use super::*;
use crate::pixels::pack;

/// A test picture: `samples[y][x][c]` at the format's depth.
struct Pic {
    format: Format,
    w: u32,
    h: u32,
    samples: Vec<Vec<[u16; 4]>>,
    palette: Vec<[u8; 3]>,
    trns: Vec<u8>,
}

fn hash(x: u32, y: u32, c: u32) -> u32 {
    let mut v = x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b) ^ c.wrapping_mul(0xc2b2_ae35);
    v ^= v >> 15;
    v = v.wrapping_mul(0x2c1b_3c6d);
    v ^ (v >> 12)
}

impl Pic {
    fn new(color_type: u8, depth: u8, w: u32, h: u32) -> Pic {
        let format = Format::new(color_type, depth).unwrap();
        let max = if depth == 16 { 0xffff } else { (1u32 << depth) - 1 };
        let entries = if color_type == 3 { (max + 1).min(200) } else { 0 };
        let samples = (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| {
                        let mut s = [0u16; 4];
                        for (c, v) in s.iter_mut().enumerate() {
                            // Smooth areas (so filters matter) with noise in some rows.
                            let base = if y % 3 == 0 { hash(x, y, c as u32) } else { (x * 7 + y * 3 + c as u32 * 50) * 997 };
                            *v = if color_type == 3 {
                                // Some indices past the palette: shown opaque black.
                                (base % (entries + 2)).min(max) as u16
                            } else {
                                (base & max) as u16
                            };
                        }
                        s
                    })
                    .collect()
            })
            .collect();
        let palette = (0..entries).map(|i| [(i * 37) as u8, (i * 91 + 5) as u8, (255 - i) as u8]).collect();
        Pic {
            format,
            w,
            h,
            samples,
            palette,
            trns: Vec::new(),
        }
    }

    fn channels(&self) -> usize {
        match self.format.color_type {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        }
    }

    /// What the decoder must produce, computed from the samples.
    fn expected(&self) -> Vec<u32> {
        let d = self.format.depth as u32;
        let to8 = |v: u16| -> u32 {
            match d {
                16 => (v >> 8) as u32,
                8 => v as u32,
                _ => v as u32 * 255 / ((1 << d) - 1),
            }
        };
        let mut out = Vec::new();
        for row in &self.samples {
            for s in row {
                out.push(match self.format.color_type {
                    0 => {
                        let key = (self.trns.len() == 2).then(|| u16::from_be_bytes([self.trns[0], self.trns[1]]));
                        let g = to8(s[0]);
                        pack(g, g, g, if key == Some(s[0]) { 0 } else { 255 })
                    }
                    2 => {
                        let key = (self.trns.len() == 6).then(|| {
                            [0, 2, 4].map(|i| u16::from_be_bytes([self.trns[i], self.trns[i + 1]]))
                        });
                        let a = if key == Some([s[0], s[1], s[2]]) { 0 } else { 255 };
                        pack(to8(s[0]), to8(s[1]), to8(s[2]), a)
                    }
                    3 => match self.palette.get(s[0] as usize) {
                        Some(c) => pack(c[0] as u32, c[1] as u32, c[2] as u32, self.trns.get(s[0] as usize).copied().unwrap_or(255) as u32),
                        None => 0xff00_0000,
                    },
                    4 => {
                        let g = to8(s[0]);
                        pack(g, g, g, to8(s[1]))
                    }
                    _ => pack(to8(s[0]), to8(s[1]), to8(s[2]), to8(s[3])),
                });
            }
        }
        out
    }

    /// Packs the samples of the pixels `xs` of row `y`.
    fn raw_row(&self, y: u32, xs: impl Iterator<Item = u32>) -> Vec<u8> {
        let d = self.format.depth as usize;
        let mut bits: Vec<u8> = Vec::new();
        let mut acc = 0u32;
        let mut n = 0usize;
        for x in xs {
            for &v in &self.samples[y as usize][x as usize][..self.channels()] {
                if d == 16 {
                    bits.extend_from_slice(&v.to_be_bytes());
                } else if d == 8 {
                    bits.push(v as u8);
                } else {
                    acc = acc << d | v as u32;
                    n += d;
                    if n == 8 {
                        bits.push(acc as u8);
                        acc = 0;
                        n = 0;
                    }
                }
            }
        }
        if n > 0 {
            bits.push((acc << (8 - n)) as u8);
        }
        bits
    }

    /// The filtered scanlines (filters chosen by `filter(row number)`).
    fn scanlines(&self, interlaced: bool, filter: &dyn Fn(usize) -> u8) -> Vec<u8> {
        let bpp = self.format.filter_bytes();
        let mut out = Vec::new();
        let mut k = 0;
        let mut emit = |rows: Vec<Vec<u8>>, out: &mut Vec<u8>| {
            let mut prev = vec![0u8; rows.first().map_or(0, |r| r.len())];
            for r in rows {
                let f = filter(k);
                k += 1;
                out.push(f);
                for i in 0..r.len() {
                    let a = if i >= bpp { r[i - bpp] } else { 0 };
                    let c = if i >= bpp { prev[i - bpp] } else { 0 };
                    let b = prev[i];
                    let p = match f {
                        0 => 0,
                        1 => a,
                        2 => b,
                        3 => ((a as u16 + b as u16) / 2) as u8,
                        _ => paeth(a, b, c),
                    };
                    out.push(r[i].wrapping_sub(p));
                }
                prev = r;
            }
        };
        if !interlaced {
            let rows = (0..self.h).map(|y| self.raw_row(y, 0..self.w)).collect();
            emit(rows, &mut out);
        } else {
            for &(x0, y0, dx, dy) in &ADAM7 {
                if self.w <= x0 || self.h <= y0 {
                    continue;
                }
                let rows = (y0..self.h)
                    .step_by(dy as usize)
                    .map(|y| self.raw_row(y, (x0..self.w).step_by(dx as usize)))
                    .collect();
                emit(rows, &mut out);
            }
        }
        out
    }

    fn encode(&self, interlaced: bool, filter: &dyn Fn(usize) -> u8, idat_pieces: usize) -> Vec<u8> {
        let mut f = SIGNATURE.to_vec();
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&self.w.to_be_bytes());
        hdr.extend_from_slice(&self.h.to_be_bytes());
        hdr.extend_from_slice(&[self.format.depth, self.format.color_type, 0, 0, interlaced as u8]);
        chunk(&mut f, b"IHDR", &hdr);
        chunk(&mut f, b"gAMA", &45455u32.to_be_bytes());
        if !self.palette.is_empty() {
            let p: Vec<u8> = self.palette.iter().flatten().copied().collect();
            chunk(&mut f, b"PLTE", &p);
        }
        if !self.trns.is_empty() {
            chunk(&mut f, b"tRNS", &self.trns);
        }
        let z = vibe_flate::zlib::compress(&self.scanlines(interlaced, filter), vibe_flate::Level::new(6).unwrap());
        let n = z.len().div_ceil(idat_pieces.max(1)).max(1);
        for piece in z.chunks(n) {
            chunk(&mut f, b"IDAT", piece);
        }
        chunk(&mut f, b"tEXt", b"Comment\0test");
        chunk(&mut f, b"IEND", &[]);
        f
    }
}

fn chunk(f: &mut Vec<u8>, ty: &[u8; 4], body: &[u8]) {
    f.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let start = f.len();
    f.extend_from_slice(ty);
    f.extend_from_slice(body);
    let crc = vibe_flate::crc32::crc32(&f[start..]);
    f.extend_from_slice(&crc.to_be_bytes());
}

const FORMATS: [(u8, u8); 15] = [
    (0, 1),
    (0, 2),
    (0, 4),
    (0, 8),
    (0, 16),
    (2, 8),
    (2, 16),
    (3, 1),
    (3, 2),
    (3, 4),
    (3, 8),
    (4, 8),
    (4, 16),
    (6, 8),
    (6, 16),
];

#[test]
fn every_format_filter_and_interlacing() {
    // Sizes around the Adam7 grid (1 pixel, under 8, not multiples of 8).
    for &(ct, d) in &FORMATS {
        for &(w, h) in &[(1, 1), (3, 2), (8, 8), (13, 7), (37, 21)] {
            let pic = Pic::new(ct, d, w, h);
            for interlaced in [false, true] {
                for filt in 0..6u8 {
                    let f = |k: usize| if filt == 5 { (k % 5) as u8 } else { filt };
                    let file = pic.encode(interlaced, &f, 1 + (w as usize % 3));
                    let (info, px) = decode(&file, Limits::default())
                        .unwrap_or_else(|e| panic!("type {ct} depth {d} {w}x{h} interlaced {interlaced} filter {filt}: {e}"));
                    assert_eq!((info.width, info.height, info.interlaced), (w, h, interlaced));
                    assert_eq!(px, pic.expected(), "type {ct} depth {d} {w}x{h} interlaced {interlaced} filter {filt}");
                    assert_eq!(read_info(&file), Ok(info));
                }
            }
        }
    }
}

#[test]
fn transparency_chunks() {
    let mut g = Pic::new(0, 8, 9, 5);
    let v = g.samples[0][0][0];
    g.trns = v.to_be_bytes().to_vec();
    let (info, px) = decode(&g.encode(false, &|_| 4, 1), Limits::default()).unwrap();
    assert!(info.transparent);
    assert_eq!(px[0] >> 24, 0);
    assert_eq!(px, g.expected());
    let mut g16 = Pic::new(0, 16, 9, 5);
    g16.trns = g16.samples[2][3][0].to_be_bytes().to_vec();
    assert_eq!(decode(&g16.encode(true, &|_| 1, 2), Limits::default()).unwrap().1, g16.expected());
    for d in [8, 16] {
        let mut c = Pic::new(2, d, 11, 6);
        let s = c.samples[1][1];
        c.trns = [s[0], s[1], s[2]].iter().flat_map(|v| v.to_be_bytes()).collect();
        let px = decode(&c.encode(false, &|k| (k % 5) as u8, 1), Limits::default()).unwrap().1;
        assert_eq!(px[c.w as usize + 1], 0, "depth {d}");
        assert_eq!(px, c.expected());
    }
    let mut p = Pic::new(3, 8, 10, 10);
    p.trns = (0..50).map(|i| (i * 5) as u8).collect();
    assert_eq!(decode(&p.encode(false, &|_| 0, 1), Limits::default()).unwrap().1, p.expected());
    // Premultiplied: half-transparent white is 0x80808080.
    assert_eq!(pack(255, 255, 255, 128), 0x8080_8080);
    assert_eq!(pack(10, 20, 30, 0), 0);
}

#[test]
fn rows_stream_in_order() {
    let pic = Pic::new(6, 8, 20, 15);
    let file = pic.encode(false, &|k| (k % 5) as u8, 3);
    let mut ys = Vec::new();
    decode_rows(&file, Limits::default(), |y, row| {
        assert_eq!(row.len(), 20);
        ys.push(y);
    })
    .unwrap();
    assert_eq!(ys, (0..15).collect::<Vec<_>>());
}

#[test]
fn limits_are_checked_before_inflating() {
    let pic = Pic::new(2, 8, 64, 32);
    let file = pic.encode(false, &|_| 0, 1);
    assert_eq!(decode(&file, Limits { max_pixels: 64 * 32 - 1 }).err(), Some(Error::TooLarge));
    assert!(decode(&file, Limits { max_pixels: 64 * 32 }).is_ok());
    // A header claiming 16385 pixels across is refused whatever the limit.
    let mut big = file.clone();
    big[16..20].copy_from_slice(&16385u32.to_be_bytes());
    let crc = vibe_flate::crc32::crc32(&big[12..29]);
    big[29..33].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(decode(&big, Limits { max_pixels: u64::MAX }).err(), Some(Error::TooLarge));
}

#[test]
fn damaged_files_are_errors() {
    let pic = Pic::new(6, 8, 23, 11);
    let file = pic.encode(true, &|k| (k % 5) as u8, 4);
    assert_eq!(decode(b"GIF89a", Limits::default()).err(), Some(Error::NotPng));
    assert_eq!(decode(&[], Limits::default()).err(), Some(Error::Truncated));
    // Every truncation: an error, never a panic, never a picture.
    for n in 0..file.len() {
        assert!(decode(&file[..n], Limits::default()).is_err(), "cut at {n}");
    }
    // Every single flipped byte: an error (CRCs cover everything but the length fields,
    // whose damage misplaces the chunk).
    for i in 8..file.len() {
        let mut bad = file.clone();
        bad[i] ^= 0x41;
        assert!(decode(&bad, Limits::default()).is_err(), "byte {i} flipped");
    }
    // Chunk order: PLTE after IDAT, IDAT not consecutive, no IHDR first, unknown critical.
    let p = Pic::new(3, 8, 4, 4);
    let ok = p.encode(false, &|_| 0, 2);
    assert!(decode(&ok, Limits::default()).is_ok());
    let mut f = SIGNATURE.to_vec();
    chunk(&mut f, b"tEXt", b"x\0y");
    f.extend_from_slice(&ok[8..]);
    assert_eq!(decode(&f, Limits::default()).err(), Some(Error::Invalid("IHDR is not the first chunk")));
    let mut f = ok[..33].to_vec();
    chunk(&mut f, b"QUUX", b"");
    f.extend_from_slice(&ok[33..]);
    assert_eq!(decode(&f, Limits::default()).err(), Some(Error::Unsupported("critical chunk")));
    let mut f = ok[..33].to_vec();
    chunk(&mut f, b"quUX", b"skip me");
    f.extend_from_slice(&ok[33..]);
    assert!(decode(&f, Limits::default()).is_ok(), "unknown ancillary chunks are skipped");
}

#[test]
fn bad_header_values() {
    let pic = Pic::new(2, 8, 4, 4);
    let file = pic.encode(false, &|_| 0, 1);
    let with = |at: usize, v: u8| {
        let mut f = file.clone();
        f[at] = v;
        let crc = vibe_flate::crc32::crc32(&f[12..29]);
        f[29..33].copy_from_slice(&crc.to_be_bytes());
        decode(&f, Limits::default()).err()
    };
    assert_eq!(with(24, 5), Some(Error::Invalid("colour type and bit depth"))); // depth 5
    assert_eq!(with(25, 1), Some(Error::Invalid("colour type and bit depth"))); // type 1
    assert_eq!(with(26, 1), Some(Error::Unsupported("compression method")));
    assert_eq!(with(27, 1), Some(Error::Unsupported("filter method")));
    assert_eq!(with(28, 2), Some(Error::Unsupported("interlace method")));
    let mut zero = file.clone();
    zero[16..20].fill(0);
    let crc = vibe_flate::crc32::crc32(&zero[12..29]);
    zero[29..33].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(decode(&zero, Limits::default()).err(), Some(Error::Invalid("picture size")));
}

#[test]
fn random_mutations_never_panic() {
    let pics = [Pic::new(3, 4, 17, 9), Pic::new(6, 16, 9, 9), Pic::new(0, 1, 30, 4)];
    let mut seed = 0x1234_5678u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for p in &pics {
        for interlaced in [false, true] {
            let file = p.encode(interlaced, &|k| (k % 5) as u8, 2);
            for _ in 0..3000 {
                let mut f = file.clone();
                for _ in 0..1 + rnd() % 4 {
                    let i = rnd() as usize % f.len();
                    f[i] = rnd() as u8;
                }
                // Fix the CRCs so damage reaches the decoder's later stages too.
                let mut at = 8;
                while at + 12 <= f.len() {
                    let len = be32(&f[at..]) as usize;
                    if at + 12 + len > f.len() {
                        break;
                    }
                    let crc = vibe_flate::crc32::crc32(&f[at + 4..at + 8 + len]);
                    f[at + 8 + len..at + 12 + len].copy_from_slice(&crc.to_be_bytes());
                    at += 12 + len;
                }
                let _ = decode(&f, Limits::default());
            }
        }
    }
}

#[test]
fn paeth_matches_the_specification() {
    let spec = |a: u8, b: u8, c: u8| {
        let p = a as i16 + b as i16 - c as i16;
        let (pa, pb, pc) = ((p - a as i16).abs(), (p - b as i16).abs(), (p - c as i16).abs());
        if pa <= pb && pa <= pc {
            a
        } else if pb <= pc {
            b
        } else {
            c
        }
    };
    for a in 0..=255u8 {
        for b in 0..=255u8 {
            for c in (0..=255u8).step_by(3) {
                assert_eq!(paeth(a, b, c), spec(a, b, c), "{a} {b} {c}");
            }
        }
    }
}
