//! A big-endian bit reader over one frame.

use crate::Error;

pub(crate) struct Bits<'a> {
    b: &'a [u8],
    /// Position in bits.
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Bits { b, pos: 0 }
    }

    /// Bits left.
    pub fn left(&self) -> usize {
        (self.b.len() * 8).saturating_sub(self.pos)
    }

    pub fn bit(&mut self) -> Result<bool, Error> {
        let byte = *self.b.get(self.pos / 8).ok_or(Error::Truncated)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(v != 0)
    }

    /// The next `n` bits (at most 32), most significant first.
    pub fn read(&mut self, n: u32) -> Result<u32, Error> {
        debug_assert!(n <= 32);
        if n as usize > self.left() {
            return Err(Error::Truncated);
        }
        let mut v: u64 = 0;
        let mut need = n;
        while need > 0 {
            let byte = self.b[self.pos / 8] as u64;
            let used = (self.pos % 8) as u32;
            let take = (8 - used).min(need);
            let bits = (byte >> (8 - used - take)) & ((1 << take) - 1);
            v = (v << take) | bits;
            self.pos += take as usize;
            need -= take;
        }
        Ok(v as u32)
    }

    pub fn skip(&mut self, n: usize) -> Result<(), Error> {
        if n > self.left() {
            return Err(Error::Truncated);
        }
        self.pos += n;
        Ok(())
    }

    pub fn align(&mut self) {
        self.pos = self.pos.next_multiple_of(8);
    }
}
