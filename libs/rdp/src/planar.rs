//! RDP 6.0 bitmap compression, "planar" (MS-RDPEGDI 2.2.2.5.1 and 3.1.9): a 32-bit bitmap
//! as four planes (alpha, red, green, blue), each with its rows after the first replaced by
//! their difference from the row above, then run-length encoded row by row. No colour loss,
//! no chroma subsampling: what comes out is exactly what went in.
//!
//! Format header: RLE (0x10), plus "no alpha" (0x20) when every pixel is opaque, the screen's
//! usual case: the alpha plane is then left out and the client takes 0xff.

use alloc::vec::Vec;

const FORMAT_RLE: u8 = 0x10;
const FORMAT_NA: u8 = 0x20;

/// A row's differences from the row above (MS-RDPEGDI 3.1.9.1.3): `cur - above` as a signed
/// byte, stored as `2d` or `-2d - 1`.
fn delta_row(cur: &[u8], above: &[u8], out: &mut [u8]) {
    // In bytes throughout (the sign spread by an arithmetic shift), so it vectorizes.
    for ((o, &a), &b) in out.iter_mut().zip(cur).zip(above) {
        let d = a.wrapping_sub(b);
        *o = (d << 1) ^ ((d as i8 >> 7) as u8);
    }
}

/// One row run-length encoded (MS-RDPEGDI 2.2.2.5.1.1): segments of a control byte (raw
/// count in the high nibble, run length in the low), the raw bytes, then the run repeats the
/// last byte written (0 at the start of the row). Run lengths 1 and 2 mean 16+ and 32+ (the
/// high nibble is then added to the run, with no raw bytes).
fn rle_row(v: &[u8], out: &mut Vec<u8>) {
    let w = v.len();
    let mut pos = 0;
    let mut last = 0u8;
    while pos < w {
        // A run of the last value?
        let mut run = run_len(&v[pos..], last);
        if run >= 3 {
            while run >= 16 {
                let n = run.min(47);
                if n >= 32 {
                    out.push(((n - 32) as u8) << 4 | 2);
                } else {
                    out.push(((n - 16) as u8) << 4 | 1);
                }
                pos += n;
                run -= n;
            }
            if run >= 3 {
                out.push(run as u8);
                pos += run;
                run = 0;
            }
            if run == 0 {
                continue;
            }
        }
        // Raw bytes up to 15, ending where a run of three of the same byte starts: that byte
        // is the segment's last raw byte, and the rest of the run follows in this segment.
        let start = pos;
        let end = (start + 15).min(w);
        while pos < end {
            pos += 1;
            if pos + 1 < w && v[pos - 1] == v[pos] && v[pos] == v[pos + 1] {
                break;
            }
        }
        let raw = &v[start..pos];
        last = v[pos - 1];
        let follow = run_len(&v[pos..(pos + 15).min(w)], last);
        let n = if follow >= 3 { follow } else { 0 };
        out.push((raw.len() as u8) << 4 | n as u8);
        out.extend_from_slice(raw);
        pos += n;
    }
}

/// How many bytes at the start of `v` are `b`, eight at a time (rows are mostly runs).
fn run_len(v: &[u8], b: u8) -> usize {
    let pat = u64::from_le_bytes([b; 8]);
    let mut n = 0;
    for c in v.as_chunks::<8>().0 {
        let x = u64::from_le_bytes(*c) ^ pat;
        if x != 0 {
            return n + x.trailing_zeros() as usize / 8;
        }
        n += 8;
    }
    n + v[n..].iter().take_while(|&&x| x == b).count()
}

/// Compresses a `w x h` bitmap whose pixel `(x, y)` (top-down) is `px(x, y)`, `0xAARRGGBB`
/// (tests; the screen goes through [`encode_rows`]).
pub fn encode(w: u32, h: u32, px: impl Fn(u32, u32) -> u32) -> Vec<u8> {
    let rows: Vec<Vec<u32>> = (0..h).map(|y| (0..w).map(|x| px(x, y)).collect()).collect();
    encode_rows(w, h, |y| &rows[y as usize])
}

/// Compresses a `w x h` bitmap whose top-down row `y` is `row(y)`, `0xAARRGGBB`: at least one
/// pixel and at most `w`; a shorter row is padded with its last pixel (the width of a bitmap
/// update is rounded up, the client clips the padding). The planes hold the rows bottom-up,
/// as every bitmap update's data (clients decode them with a vertical flip: FreeRDP's
/// `planar_decompress(..., vFlip = TRUE)`). Row by row, one plane at a time: no per-pixel
/// call and no whole planes in memory (this is rdpd's hot path).
pub fn encode_rows<'a>(w: u32, h: u32, row: impl Fn(u32) -> &'a [u32]) -> Vec<u8> {
    let wu = w as usize;
    let opaque = (0..h).all(|y| row(y).iter().all(|&p| p >> 24 == 0xff));
    let mut out = Vec::with_capacity(wu * h as usize / 2 + 1);
    out.push(if opaque { FORMAT_RLE | FORMAT_NA } else { FORMAT_RLE });
    let mut above = alloc::vec![0u8; wu];
    let mut cur = alloc::vec![0u8; wu];
    let mut d = alloc::vec![0u8; wu];
    let shifts: &[u32] = if opaque { &[16, 8, 0] } else { &[24, 16, 8, 0] };
    for &s in shifts {
        for r in 0..h {
            let src = row(h - 1 - r);
            let n = src.len().min(wu);
            for (c, &p) in cur[..n].iter_mut().zip(src) {
                *c = (p >> s) as u8;
            }
            let pad = if n > 0 { cur[n - 1] } else { 0 };
            cur[n..].fill(pad);
            if r == 0 {
                rle_row(&cur, &mut out);
            } else {
                delta_row(&cur, &above, &mut d);
                rle_row(&d, &mut out);
            }
            core::mem::swap(&mut above, &mut cur);
        }
    }
    out
}

/// Decodes what [`encode`] makes (tests, and a check of the encoder's rules): top-down pixels.
pub fn decode(data: &[u8], w: u32, h: u32) -> Option<Vec<u32>> {
    let (wu, hu) = (w as usize, h as usize);
    let header = *data.first()?;
    if header & !FORMAT_NA != FORMAT_RLE {
        return None;
    }
    let no_alpha = header & FORMAT_NA != 0;
    let mut at = 1;
    let mut planes = [
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
    ];
    if no_alpha {
        planes[0].fill(0xff);
    }
    for plane in planes.iter_mut().skip(no_alpha as usize) {
        for y in 0..hu {
            let row = &mut plane[y * wu..(y + 1) * wu];
            let mut x = 0;
            let mut last = 0u8;
            while x < wu {
                let c = *data.get(at)?;
                at += 1;
                let (mut raw, mut run) = ((c >> 4) as usize, (c & 0xf) as usize);
                if run == 1 {
                    run = raw + 16;
                    raw = 0;
                } else if run == 2 {
                    run = raw + 32;
                    raw = 0;
                }
                if x + raw + run > wu {
                    return None;
                }
                for _ in 0..raw {
                    last = *data.get(at)?;
                    at += 1;
                    row[x] = last;
                    x += 1;
                }
                for _ in 0..run {
                    row[x] = last;
                    x += 1;
                }
            }
        }
        // Undo the row differences.
        for y in 1..hu {
            for x in 0..wu {
                let e = plane[y * wu + x];
                let d: i16 = if e & 1 == 0 {
                    (e >> 1) as i16
                } else {
                    -((e >> 1) as i16) - 1
                };
                plane[y * wu + x] = plane[(y - 1) * wu + x].wrapping_add(d as u8);
            }
        }
    }
    let mut px = Vec::with_capacity(wu * hu);
    for i in (0..hu).rev().flat_map(|r| r * wu..(r + 1) * wu) {
        px.push(
            (planes[0][i] as u32) << 24
                | (planes[1][i] as u32) << 16
                | (planes[2][i] as u32) << 8
                | planes[3][i] as u32,
        );
    }
    Some(px)
}
