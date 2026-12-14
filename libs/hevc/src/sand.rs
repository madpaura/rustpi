//! SAND pictures (what the Raspberry Pi 4's HEVC block writes): 128-byte-wide columns of
//! `col_height` rows, the luma rows first, the interleaved chroma (U, V) from row
//! `align8(height)`. 8-bit: one sample per byte, 128 per column row. 10-bit: three samples per
//! little-endian 32-bit word (bits 0..9, 10..19, 20..29), 96 per column row.

use alloc::vec::Vec;

/// A SAND picture's layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub col_height: u32,
    pub bit_depth: u32,
}

impl Layout {
    fn chroma_row(&self) -> usize {
        self.height.div_ceil(8) as usize * 8
    }

    /// Sample `i` (in sample order along a row of the plane: luma samples, or U V U V...) of
    /// row `row` (in the column's rows).
    fn sample(&self, data: &[u8], row: usize, i: usize) -> u16 {
        let col_bytes = self.col_height as usize * 128;
        if self.bit_depth > 8 {
            let (col, k) = (i / 96, i % 96);
            let at = col * col_bytes + row * 128 + (k / 3) * 4;
            let w = data
                .get(at..at + 4)
                .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            ((w >> (10 * (k % 3))) & 0x3ff) as u16
        } else {
            let at = (i / 128) * col_bytes + row * 128 + i % 128;
            data.get(at).copied().unwrap_or(0) as u16
        }
    }

    /// The picture (cropped by `crop`: left, right, top, bottom, even) as planar 4:2:0: Y, U,
    /// V; one byte per sample at 8 bits, two (little-endian) above.
    pub fn to_planar(&self, data: &[u8], crop: (u32, u32, u32, u32), out: &mut Vec<u8>) {
        let (l, r, t, b) = (
            crop.0 as usize,
            crop.1 as usize,
            crop.2 as usize,
            crop.3 as usize,
        );
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.saturating_sub(l + r), h.saturating_sub(t + b));
        let wide = self.bit_depth > 8;
        out.clear();
        let mut put = |v: u16| {
            if wide {
                out.extend_from_slice(&v.to_le_bytes());
            } else {
                out.push(v as u8);
            }
        };
        for y in t..t + ch {
            for x in l..l + cw {
                put(self.sample(data, y, x));
            }
        }
        let c0 = self.chroma_row();
        for plane in 0..2 {
            for y in t / 2..(t + ch) / 2 {
                for x in l / 2..(l + cw) / 2 {
                    put(self.sample(data, c0 + y, 2 * x + plane));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_bit_columns() {
        // 200x8: two columns of 12 rows (8 luma + 4 chroma).
        let l = Layout {
            width: 200,
            height: 8,
            col_height: 12,
            bit_depth: 8,
        };
        let mut data = alloc::vec![0u8; 2 * 12 * 128];
        // Luma (130, 3): column 1, row 3, byte 2. Chroma pair x=70 of row 1: column 1
        // (byte 140 -> 12), row 8 + 1.
        data[12 * 128 + 3 * 128 + 2] = 77;
        data[12 * 128 + 9 * 128 + 12] = 11;
        data[12 * 128 + 9 * 128 + 13] = 22;
        let mut out = Vec::new();
        l.to_planar(&data, (0, 0, 0, 0), &mut out);
        assert_eq!(out.len(), 200 * 8 * 3 / 2);
        assert_eq!(out[3 * 200 + 130], 77);
        let (u, v) = (200 * 8, 200 * 8 + 100 * 4);
        assert_eq!(out[u + 100 + 70], 11);
        assert_eq!(out[v + 100 + 70], 22);
    }

    #[test]
    fn ten_bit_words() {
        let l = Layout {
            width: 96,
            height: 8,
            col_height: 12,
            bit_depth: 10,
        };
        let mut data = alloc::vec![0u8; 12 * 128];
        // Row 0, word 1: samples 3, 4, 5 = 0x3ff, 0x155, 0x001.
        let w: u32 = 0x3ff | 0x155 << 10 | 1 << 20;
        data[4..8].copy_from_slice(&w.to_le_bytes());
        let mut out = Vec::new();
        l.to_planar(&data, (0, 0, 0, 0), &mut out);
        let s = |i: usize| u16::from_le_bytes([out[2 * i], out[2 * i + 1]]);
        assert_eq!((s(3), s(4), s(5)), (0x3ff, 0x155, 1));
    }
}
