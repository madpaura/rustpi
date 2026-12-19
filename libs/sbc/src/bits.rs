//! Bits in and out of a frame (most significant first), and the bit allocation (A2DP 12.6.3).

use crate::{Allocation, Config, Mode, tables};

pub(crate) struct Writer<'a> {
    b: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    pub fn new(b: &'a mut [u8]) -> Self {
        Self { b, at: 0 }
    }

    /// The low `n` bits of `v` (n <= 16). Bits past the end of the buffer are dropped.
    pub fn put(&mut self, v: u32, n: u8) {
        for i in (0..n).rev() {
            let (byte, bit) = (self.at / 8, 7 - self.at % 8);
            if let Some(x) = self.b.get_mut(byte) {
                *x |= ((v >> i & 1) as u8) << bit;
            }
            self.at += 1;
        }
    }

    pub fn bits(&self) -> usize {
        self.at
    }
}

pub(crate) struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    /// The next `n` bits (n <= 16); zeros past the end.
    pub fn get(&mut self, n: u8) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            let (byte, bit) = (self.at / 8, 7 - self.at % 8);
            v = v << 1 | (self.b.get(byte).map_or(0, |x| x >> bit & 1) as u32);
            self.at += 1;
        }
        v
    }

    pub fn bits(&self) -> usize {
        self.at
    }
}

/// The bits each sub-band's samples take, per channel, from the scale factors (the same on
/// both sides: the decoder derives it from what the frame carries).
pub fn allocate(cfg: &Config, sf: &[[u8; 8]; 2]) -> [[u8; 8]; 2] {
    let mm = cfg.subbands as usize;
    let mut need = [[0i32; 8]; 2];
    for ch in 0..cfg.channels() {
        for sb in 0..mm {
            let s = sf[ch][sb] as i32;
            need[ch][sb] = match cfg.allocation {
                Allocation::Snr => s,
                Allocation::Loudness if s == 0 => -5,
                Allocation::Loudness => {
                    let off = if mm == 4 {
                        tables::OFFSET4[cfg.rate as usize & 3][sb]
                    } else {
                        tables::OFFSET8[cfg.rate as usize & 3][sb]
                    } as i32;
                    let loudness = s - off;
                    if loudness > 0 { loudness / 2 } else { loudness }
                }
            };
        }
    }
    let mut bits = [[0u8; 8]; 2];
    match cfg.mode {
        Mode::Mono | Mode::DualChannel => {
            for ch in 0..cfg.channels() {
                share(cfg.bitpool as i32, &need[ch..ch + 1], mm, &mut bits[ch..ch + 1]);
            }
        }
        Mode::Stereo | Mode::JointStereo => share(cfg.bitpool as i32, &need, mm, &mut bits),
    }
    bits
}

/// Shares `bitpool` bits over the sub-bands of the channels in `need` (one, or two jointly):
/// slices of bit need from the top down, then what is left one bit at a time.
fn share(bitpool: i32, need: &[[i32; 8]], mm: usize, bits: &mut [[u8; 8]]) {
    let max = need
        .iter()
        .flat_map(|c| c[..mm].iter())
        .copied()
        .max()
        .unwrap_or(0);
    let (mut count, mut slice_count) = (0i32, 0i32);
    let mut slice = max + 1;
    loop {
        slice -= 1;
        count += slice_count;
        slice_count = 0;
        for c in need {
            for &n in &c[..mm] {
                if n > slice + 1 && n < slice + 16 {
                    slice_count += 1;
                } else if n == slice + 1 {
                    slice_count += 2;
                }
            }
        }
        if count + slice_count >= bitpool {
            break;
        }
    }
    if count + slice_count == bitpool {
        count += slice_count;
        slice -= 1;
    }
    for (c, b) in need.iter().zip(bits.iter_mut()) {
        for sb in 0..mm {
            b[sb] = if c[sb] < slice + 2 {
                0
            } else {
                (c[sb] - slice).min(16) as u8
            };
        }
    }
    // What is left: first one more bit for bands already given some (and two for bands just
    // below the slice), then single bits, band by band (channels alternating).
    let nch = need.len();
    let mut i = 0;
    while count < bitpool && i < mm * nch {
        let (ch, sb) = (i % nch, i / nch);
        let b = &mut bits[ch][sb];
        if (2..16).contains(b) {
            *b += 1;
            count += 1;
        } else if need[ch][sb] == slice + 1 && bitpool > count + 1 {
            *b = 2;
            count += 2;
        }
        i += 1;
    }
    let mut i = 0;
    while count < bitpool && i < mm * nch {
        let (ch, sb) = (i % nch, i / nch);
        if bits[ch][sb] < 16 {
            bits[ch][sb] += 1;
            count += 1;
        }
        i += 1;
    }
}
