//! Boxes inside a buffer: a bounds-checked big-endian cursor and an iterator over child boxes.

use crate::Error;

/// A box type (`b"moov"`...).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCc(pub [u8; 4]);

impl core::fmt::Debug for FourCc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for &b in &self.0 {
            let c = if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            };
            write!(f, "{c}")?;
        }
        Ok(())
    }
}

/// Reads fields in order; every read is bounds-checked.
#[derive(Clone)]
pub(crate) struct Cursor<'a> {
    b: &'a [u8],
    pos: usize,
    what: &'static str,
}

impl<'a> Cursor<'a> {
    pub fn new(b: &'a [u8], what: &'static str) -> Self {
        Cursor { b, pos: 0, what }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::Malformed(self.what))?;
        let s = self
            .b
            .get(self.pos..end)
            .ok_or(Error::Malformed(self.what))?;
        self.pos = end;
        Ok(s)
    }

    pub fn skip(&mut self, n: usize) -> Result<(), Error> {
        self.take(n).map(|_| ())
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Result<u64, Error> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// The version byte and the 24 flag bits of a full box.
    pub fn full(&mut self) -> Result<(u8, u32), Error> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0x00ff_ffff))
    }

    pub fn remaining(&self) -> usize {
        self.b.len() - self.pos
    }

    pub fn rest(&mut self) -> &'a [u8] {
        let r = &self.b[self.pos..];
        self.pos = self.b.len();
        r
    }
}

/// The child boxes of a container body: `(type, body)`. Stops with an error item at the
/// first malformed header; a trailing run of fewer than 8 bytes (padding) is ignored.
pub(crate) struct Children<'a> {
    b: &'a [u8],
    pos: usize,
    failed: bool,
}

pub(crate) fn children(b: &[u8]) -> Children<'_> {
    Children {
        b,
        pos: 0,
        failed: false,
    }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<(FourCc, &'a [u8]), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.b.len() - self.pos < 8 {
            return None;
        }
        let h = &self.b[self.pos..];
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let kind = FourCc([h[4], h[5], h[6], h[7]]);
        let (size, header) = match size32 {
            0 => (h.len(), 8),
            1 => {
                let Some(l) = h.get(8..16) else {
                    self.failed = true;
                    return Some(Err(Error::Malformed("box size")));
                };
                let l = u64::from_be_bytes(l.try_into().unwrap_or([0; 8]));
                (usize::try_from(l).unwrap_or(usize::MAX), 16)
            }
            s => (s, 8),
        };
        if size < header || size > h.len() {
            self.failed = true;
            return Some(Err(Error::Malformed("box size")));
        }
        self.pos += size;
        Some(Ok((kind, &h[header..size])))
    }
}

/// The body of the first child of type `kind`, if any.
pub(crate) fn find<'a>(b: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>, Error> {
    for c in children(b) {
        let (k, body) = c?;
        if &k.0 == kind {
            return Ok(Some(body));
        }
    }
    Ok(None)
}
