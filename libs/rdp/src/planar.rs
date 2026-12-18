//! RDP 6.0 bitmap compression, "planar" (MS-RDPEGDI 2.2.2.5.1 and 3.1.9): a 32-bit bitmap
//! as four planes (alpha, red, green, blue), each with its rows after the first replaced by
//! their difference from the row above, then run-length encoded row by row. No colour loss,
//! no chroma subsampling: what comes out is exactly what went in.
//!
//! Format header: RLE (0x10); the alpha plane is kept (the screen is opaque: its plane is one
//! run per row). Rows are written top-down.

use alloc::vec::Vec;

const FORMAT_RLE: u8 = 0x10;

/// The differences of a plane's rows (MS-RDPEGDI 3.1.9.1.3): each byte after the first row
/// is `cur - above` as a signed byte, stored as `2d` or `-2d - 1`.
fn delta(plane: &mut [u8], w: usize, h: usize) {
    for y in (1..h).rev() {
        for x in 0..w {
            let d = plane[y * w + x].wrapping_sub(plane[(y - 1) * w + x]) as i8;
            plane[y * w + x] = if d >= 0 {
                (d as u8) << 1
            } else {
                ((((-(d as i16)) as u16) << 1) - 1) as u8
            };
        }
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
        let mut run = v[pos..].iter().take_while(|&&b| b == last).count();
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
        while pos < w && pos - start < 15 {
            pos += 1;
            if pos + 1 < w && v[pos - 1] == v[pos] && v[pos] == v[pos + 1] {
                break;
            }
        }
        let raw = &v[start..pos];
        last = *raw.last().expect("at least one raw byte");
        let follow = v[pos..].iter().take_while(|&&b| b == last).count();
        let n = if follow >= 3 { follow.min(15) } else { 0 };
        out.push((raw.len() as u8) << 4 | n as u8);
        out.extend_from_slice(raw);
        pos += n;
    }
}

/// Compresses a `w x h` bitmap whose pixel `(x, y)` (top-down) is `px(x, y)`, `0xAARRGGBB`.
/// The planes hold the rows bottom-up, as every bitmap update's data (clients decode them
/// with a vertical flip: FreeRDP's `planar_decompress(..., vFlip = TRUE)`).
pub fn encode(w: u32, h: u32, px: impl Fn(u32, u32) -> u32) -> Vec<u8> {
    let (wu, hu) = (w as usize, h as usize);
    let mut planes = [
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
    ];
    for y in 0..h {
        for x in 0..w {
            let p = px(x, h - 1 - y);
            let i = y as usize * wu + x as usize;
            planes[0][i] = (p >> 24) as u8;
            planes[1][i] = (p >> 16) as u8;
            planes[2][i] = (p >> 8) as u8;
            planes[3][i] = p as u8;
        }
    }
    let mut out = Vec::with_capacity(wu * hu);
    out.push(FORMAT_RLE);
    for plane in planes.iter_mut() {
        delta(plane, wu, hu);
        for row in plane.chunks(wu) {
            rle_row(row, &mut out);
        }
    }
    out
}

/// Decodes what [`encode`] makes (tests, and a check of the encoder's rules): top-down pixels.
pub fn decode(data: &[u8], w: u32, h: u32) -> Option<Vec<u32>> {
    let (wu, hu) = (w as usize, h as usize);
    if *data.first()? != FORMAT_RLE {
        return None;
    }
    let mut at = 1;
    let mut planes = [
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
        alloc::vec![0u8; wu * hu],
    ];
    for plane in planes.iter_mut() {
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
