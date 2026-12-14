//! Reading a NAL unit's payload bit by bit, emulation prevention bytes removed on the fly
//! (H.265 7.4.2: `0x000003` -> `0x0000`), positions kept in both the escaped bytes (what a
//! decoder that reads the original bytes is given) and the unescaped bits (what the syntax
//! counts).

use crate::Error;

/// A syntax element as read: its name (H.265's, as ffmpeg's `trace_headers` prints it,
/// without array indices) and value. For tests that compare a parse with ffmpeg's.
pub type Trace<'t> = &'t mut dyn FnMut(&'static str, i64);

pub struct Reader<'a, 't> {
    data: &'a [u8],
    /// Next escaped byte to load.
    pos: usize,
    /// Zero bytes just loaded in a row (for emulation prevention).
    zeros: u32,
    /// Bits loaded and not yet consumed, left aligned, and how many.
    cache: u64,
    have: u32,
    /// Unescaped bits consumed since the start.
    bits: u64,
    trace: Option<Trace<'t>>,
}

impl<'a, 't> Reader<'a, 't> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader {
            data,
            pos: 0,
            zeros: 0,
            cache: 0,
            have: 0,
            bits: 0,
            trace: None,
        }
    }

    pub fn with_trace(data: &'a [u8], trace: Option<Trace<'t>>) -> Self {
        let mut r = Self::new(data);
        r.trace = trace;
        r
    }

    /// Loads the next unescaped byte into the cache; false at the end.
    fn load(&mut self) -> bool {
        loop {
            let Some(&b) = self.data.get(self.pos) else {
                return false;
            };
            self.pos += 1;
            if self.zeros >= 2 && b == 3 {
                // An emulation prevention byte: not part of the payload.
                self.zeros = 0;
                continue;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            self.cache |= (b as u64) << (56 - self.have);
            self.have += 8;
            return true;
        }
    }

    /// Reads `n` bits (at most 32), most significant first.
    pub fn bits(&mut self, n: u32) -> Result<u32, Error> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Ok(0);
        }
        while self.have < n {
            if !self.load() {
                return Err(Error::Truncated);
            }
        }
        let v = (self.cache >> (64 - n)) as u32;
        self.cache <<= n;
        self.have -= n;
        self.bits += n as u64;
        Ok(v)
    }

    pub fn flag(&mut self) -> Result<bool, Error> {
        Ok(self.bits(1)? == 1)
    }

    /// Exp-Golomb unsigned (`ue(v)`), up to 32 bits of value.
    pub fn ue(&mut self) -> Result<u32, Error> {
        let mut zeros = 0;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Error::Invalid("Exp-Golomb code too long"));
            }
        }
        let rest = self.bits(zeros)? as u64;
        u32::try_from((1u64 << zeros) - 1 + rest).map_err(|_| Error::Invalid("Exp-Golomb overflow"))
    }

    /// Exp-Golomb signed (`se(v)`).
    pub fn se(&mut self) -> Result<i32, Error> {
        let k = self.ue()? as i64;
        Ok(if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }

    /// Unescaped bits consumed.
    pub fn position(&self) -> u64 {
        self.bits
    }

    /// Bits left to the next byte boundary.
    pub fn byte_aligned(&self) -> bool {
        self.bits.is_multiple_of(8)
    }

    /// The escaped byte offset of the next unread byte (at a byte boundary): where a decoder
    /// reading the original bytes starts.
    pub fn escaped_offset(&self) -> usize {
        self.pos - (self.have / 8) as usize
    }

    /// True if there is RBSP data before the trailing stop bit (H.265 7.2
    /// `more_rbsp_data()`): a 1 bit somewhere after the next one.
    pub fn more_rbsp_data(&self) -> bool {
        let mut probe = Reader {
            data: self.data,
            pos: self.pos,
            zeros: self.zeros,
            cache: self.cache,
            have: self.have,
            bits: self.bits,
            trace: None,
        };
        let mut n = 0u64;
        let mut last_one = None;
        while let Ok(b) = probe.bits(1) {
            if b == 1 {
                last_one = Some(n);
            }
            n += 1;
        }
        matches!(last_one, Some(i) if i > 0)
    }

    /// Records a syntax element (tests).
    pub fn note(&mut self, name: &'static str, v: i64) {
        if let Some(t) = self.trace.as_mut() {
            t(name, v);
        }
    }

    pub fn u(&mut self, name: &'static str, n: u32) -> Result<u32, Error> {
        let v = self.bits(n)?;
        self.note(name, v as i64);
        Ok(v)
    }

    pub fn f(&mut self, name: &'static str) -> Result<bool, Error> {
        let v = self.flag()?;
        self.note(name, v as i64);
        Ok(v)
    }

    pub fn ue_n(&mut self, name: &'static str) -> Result<u32, Error> {
        let v = self.ue()?;
        self.note(name, v as i64);
        Ok(v)
    }

    pub fn se_n(&mut self, name: &'static str) -> Result<i32, Error> {
        let v = self.se()?;
        self.note(name, v as i64);
        Ok(v)
    }

    /// `ue(v)` checked against a maximum.
    pub fn ue_max(&mut self, name: &'static str, max: u32) -> Result<u32, Error> {
        let v = self.ue_n(name)?;
        if v > max {
            return Err(Error::OutOfRange(name));
        }
        Ok(v)
    }

    /// `se(v)` checked against a range.
    pub fn se_range(&mut self, name: &'static str, lo: i32, hi: i32) -> Result<i32, Error> {
        let v = self.se_n(name)?;
        if v < lo || v > hi {
            return Err(Error::OutOfRange(name));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1, 010, 011, 00100 -> 0, 1, 2, 3; then se 00101 -> -2.
        let mut r = Reader::new(&[0b1010_0110, 0b0100_0010, 0b1000_0000]);
        assert_eq!(r.ue().unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 1);
        assert_eq!(r.ue().unwrap(), 2);
        assert_eq!(r.ue().unwrap(), 3);
        assert_eq!(r.se().unwrap(), -2);
    }

    #[test]
    fn emulation_prevention_skipped_and_offsets_escaped() {
        // 00 00 03 01: the 03 is dropped; the next byte's escaped offset is 4.
        let mut r = Reader::new(&[0x00, 0x00, 0x03, 0x01, 0xff]);
        assert_eq!(r.bits(8).unwrap(), 0);
        assert_eq!(r.bits(8).unwrap(), 0);
        assert_eq!(r.bits(8).unwrap(), 1);
        assert_eq!(r.position(), 24);
        assert_eq!(r.escaped_offset(), 4);
        assert_eq!(r.bits(8).unwrap(), 0xff);
    }

    #[test]
    fn more_rbsp_data_sees_the_stop_bit() {
        // 1 data bit (1), then the stop bit and alignment: 1100_0000.
        let mut r = Reader::new(&[0b1100_0000]);
        assert!(r.more_rbsp_data());
        r.bits(1).unwrap();
        assert!(!r.more_rbsp_data());
    }
}
