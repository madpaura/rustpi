//! Bit-level writing of H.264 syntax (ITU-T H.264 7.2: `u(n)`, `ue(v)`, `se(v)`) and the NAL
//! unit wrapping of Annex B (start code, header, emulation prevention, 7.4.1).

use alloc::vec::Vec;

/// Writes bits most significant first.
#[derive(Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    cur: u8,
    n: u32,
}

impl BitWriter {
    pub fn new() -> BitWriter {
        BitWriter::default()
    }

    pub fn bit(&mut self, b: bool) {
        self.cur = self.cur << 1 | b as u8;
        self.n += 1;
        if self.n == 8 {
            self.buf.push(self.cur);
            self.cur = 0;
            self.n = 0;
        }
    }

    /// `u(bits)`: the low `bits` bits of `v` (`bits` at most 32).
    pub fn u(&mut self, bits: u32, v: u32) {
        for i in (0..bits).rev() {
            self.bit(v >> i & 1 != 0);
        }
    }

    /// `ue(v)`: Exp-Golomb, 9.1.
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 1..len {
            self.bit(false);
        }
        for i in (0..len).rev() {
            self.bit(x >> i & 1 != 0);
        }
    }

    /// `se(v)`: 9.1.1 (k > 0 maps to 2k - 1, k <= 0 to -2k).
    pub fn se(&mut self, v: i32) {
        let k = if v > 0 {
            2 * v as i64 - 1
        } else {
            -2 * v as i64
        };
        self.ue(k as u32);
    }

    pub fn aligned(&self) -> bool {
        self.n == 0
    }

    /// Zero bits up to the next byte boundary (`pcm_alignment_zero_bit`, `rbsp_alignment_zero_bit`).
    pub fn align_zero(&mut self) {
        while !self.aligned() {
            self.bit(false);
        }
    }

    /// Whole bytes at a byte boundary (PCM samples).
    pub fn bytes(&mut self, data: &[u8]) {
        if self.aligned() {
            self.buf.extend_from_slice(data);
        } else {
            for &b in data {
                self.u(8, b as u32);
            }
        }
    }

    /// `rbsp_trailing_bits()`: the stop bit, then zero bits to the byte boundary.
    pub fn trailing(&mut self) {
        self.bit(true);
        self.align_zero();
    }

    /// The bytes written (the RBSP); a partial last byte is padded with zero bits.
    pub fn finish(mut self) -> Vec<u8> {
        self.align_zero();
        self.buf
    }
}

/// Appends one NAL unit in Annex B form: the four-byte start code, the header byte and the
/// RBSP with emulation prevention bytes (0x03 after two zero bytes when the next byte is 0..=3).
pub fn nal(out: &mut Vec<u8>, header: u8, rbsp: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1, header]);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}
