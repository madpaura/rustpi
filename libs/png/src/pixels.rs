//! Sample formats and the conversion of unfiltered rows to premultiplied `0xAARRGGBB`.

use alloc::vec::Vec;

/// A colour type with its bit depth (only the combinations the specification allows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// 0 greyscale, 2 truecolour, 3 indexed, 4 greyscale + alpha, 6 truecolour + alpha.
    pub color_type: u8,
    /// Bits per sample (per index for indexed pictures).
    pub depth: u8,
}

impl Format {
    /// The format for a header's colour type and bit depth, if the pair is valid.
    pub fn new(color_type: u8, depth: u8) -> Option<Format> {
        let ok = match color_type {
            0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
            3 => matches!(depth, 1 | 2 | 4 | 8),
            2 | 4 | 6 => matches!(depth, 8 | 16),
            _ => false,
        };
        ok.then_some(Format { color_type, depth })
    }

    fn channels(self) -> usize {
        match self.color_type {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        }
    }

    /// An alpha channel.
    pub fn has_alpha(self) -> bool {
        matches!(self.color_type, 4 | 6)
    }

    /// A palette picture.
    pub fn indexed(self) -> bool {
        self.color_type == 3
    }

    fn bits_per_pixel(self) -> usize {
        self.channels() * self.depth as usize
    }

    /// Bytes of a row of `width` pixels (without its filter byte).
    pub(crate) fn row_bytes(self, width: u32) -> usize {
        (width as usize * self.bits_per_pixel()).div_ceil(8)
    }

    /// The byte distance the filters look back (at least one).
    pub(crate) fn filter_bytes(self) -> usize {
        self.bits_per_pixel().div_ceil(8)
    }

    /// Whether a `tRNS` chunk of `len` bytes fits this format (`entries`: palette size).
    pub(crate) fn trns_len_ok(self, len: usize, entries: usize) -> bool {
        match self.color_type {
            0 => len == 2,
            2 => len == 6,
            3 => len <= entries,
            _ => false,
        }
    }
}

/// `c · a / 255`, rounded.
#[inline(always)]
fn mul(c: u32, a: u32) -> u32 {
    let t = c * a + 128;
    (t + (t >> 8)) >> 8
}

/// Premultiplied pixel from straight colour.
#[inline(always)]
pub(crate) fn pack(r: u32, g: u32, b: u32, a: u32) -> u32 {
    if a == 255 {
        0xff00_0000 | r << 16 | g << 8 | b
    } else {
        a << 24 | mul(r, a) << 16 | mul(g, a) << 8 | mul(b, a)
    }
}

/// Turns unfiltered rows into pixels.
pub(crate) struct Converter {
    format: Format,
    /// Indexed pictures (and greyscale up to 8 bits): pixel by sample value.
    table: Vec<u32>,
    /// `tRNS` colour key at the file's depth (greyscale: `[v, v, v]`), if any.
    key: Option<[u16; 3]>,
}

impl Converter {
    pub(crate) fn new(format: Format, palette: &[u8], trns: &[u8]) -> Converter {
        let key = match (format.color_type, trns.len()) {
            (0, 2) => {
                let v = u16::from_be_bytes([trns[0], trns[1]]);
                Some([v; 3])
            }
            (2, 6) => Some([
                u16::from_be_bytes([trns[0], trns[1]]),
                u16::from_be_bytes([trns[2], trns[3]]),
                u16::from_be_bytes([trns[4], trns[5]]),
            ]),
            _ => None,
        };
        let mut table = Vec::new();
        if format.indexed() {
            // Indices past the palette show opaque black (as browsers do).
            table.resize(256, 0xff00_0000);
            for (i, c) in palette.as_chunks::<3>().0.iter().enumerate() {
                let a = trns.get(i).copied().unwrap_or(255) as u32;
                table[i] = pack(c[0] as u32, c[1] as u32, c[2] as u32, a);
            }
        } else if format.color_type == 0 && format.depth <= 8 {
            let max = (1u32 << format.depth) - 1;
            for v in 0..=max {
                let g = v * 255 / max;
                let a = if key.is_some_and(|k| k[0] as u32 == v) {
                    0
                } else {
                    255
                };
                table.push(pack(g, g, g, a));
            }
        }
        Converter { format, table, key }
    }

    /// Converts one row of `out.len()` pixels.
    pub(crate) fn row(&self, raw: &[u8], out: &mut [u32]) {
        let f = self.format;
        match (f.color_type, f.depth) {
            (0 | 3, 1 | 2 | 4) => {
                let d = f.depth as usize;
                let per = 8 / d;
                let mask = (1u8 << d) - 1;
                for (i, o) in out.iter_mut().enumerate() {
                    let b = raw[i / per];
                    let shift = 8 - d * (i % per + 1);
                    *o = self.table[((b >> shift) & mask) as usize];
                }
            }
            (0 | 3, 8) => {
                for (o, &v) in out.iter_mut().zip(raw) {
                    *o = self.table[v as usize];
                }
            }
            (0, _) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<2>().0) {
                    let v = u16::from_be_bytes([s[0], s[1]]);
                    let a = if self.key.is_some_and(|k| k[0] == v) { 0 } else { 255 };
                    let g = s[0] as u32;
                    *o = pack(g, g, g, a);
                }
            }
            (2, 8) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<3>().0) {
                    let a = match self.key {
                        Some(k) if k == [s[0] as u16, s[1] as u16, s[2] as u16] => 0,
                        _ => 255,
                    };
                    *o = pack(s[0] as u32, s[1] as u32, s[2] as u32, a);
                }
            }
            (2, _) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<6>().0) {
                    let v = [
                        u16::from_be_bytes([s[0], s[1]]),
                        u16::from_be_bytes([s[2], s[3]]),
                        u16::from_be_bytes([s[4], s[5]]),
                    ];
                    let a = if self.key == Some(v) { 0 } else { 255 };
                    *o = pack(s[0] as u32, s[2] as u32, s[4] as u32, a);
                }
            }
            (4, 8) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<2>().0) {
                    let g = s[0] as u32;
                    *o = pack(g, g, g, s[1] as u32);
                }
            }
            (4, _) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<4>().0) {
                    let g = s[0] as u32;
                    *o = pack(g, g, g, s[2] as u32);
                }
            }
            (6, 8) => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<4>().0) {
                    *o = pack(s[0] as u32, s[1] as u32, s[2] as u32, s[3] as u32);
                }
            }
            _ => {
                for (o, s) in out.iter_mut().zip(raw.as_chunks::<8>().0) {
                    *o = pack(s[0] as u32, s[2] as u32, s[4] as u32, s[6] as u32);
                }
            }
        }
    }
}
