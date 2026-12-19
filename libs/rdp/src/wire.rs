//! Byte-level helpers: a bounds-checked reader (little- and big-endian), a writer, and the
//! framings every RDP PDU travels in: TPKT + X.224 (slow path) and the fast-path header.

use alloc::vec::Vec;

/// Malformed or truncated input. Every parser returns it instead of panicking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bad(pub &'static str);

pub type Res<T> = Result<T, Bad>;

/// A cursor over bytes.
pub struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    pub fn left(&self) -> usize {
        self.b.len() - self.at
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.b[self.at..]
    }

    pub fn pos(&self) -> usize {
        self.at
    }

    pub fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let s = self
            .b
            .get(self.at..self.at.checked_add(n).ok_or(Bad("length"))?)
            .ok_or(Bad("truncated"))?;
        self.at += n;
        Ok(s)
    }

    pub fn skip(&mut self, n: usize) -> Res<()> {
        self.take(n).map(|_| ())
    }

    pub fn u8(&mut self) -> Res<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Res<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Res<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u16_be(&mut self) -> Res<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
}

/// Little-endian appends.
pub trait Put {
    fn u16(&mut self, v: u16);
    fn u32(&mut self, v: u32);
    fn u16_be(&mut self, v: u16);
}

impl Put for Vec<u8> {
    fn u16(&mut self, v: u16) {
        self.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.extend_from_slice(&v.to_le_bytes());
    }

    fn u16_be(&mut self, v: u16) {
        self.extend_from_slice(&v.to_be_bytes());
    }
}

// ---- TPKT and X.224 ---------------------------------------------------------------------------

/// TPKT version byte (RFC 1006): a slow-path PDU starts with it; a fast-path one never does.
pub const TPKT_VERSION: u8 = 3;

/// X.224 TPDU codes.
pub const X224_CONNECTION_REQUEST: u8 = 0xe0;
pub const X224_CONNECTION_CONFIRM: u8 = 0xd0;
pub const X224_DATA: u8 = 0xf0;

/// How many bytes the PDU at the start of `b` takes, if its header is complete: a TPKT
/// (big-endian length) or a fast-path PDU (1- or 2-byte length after the header byte).
pub fn pdu_length(b: &[u8]) -> Option<usize> {
    let first = *b.first()?;
    if first == TPKT_VERSION {
        if b.len() < 4 {
            return None;
        }
        return Some(u16::from_be_bytes([b[2], b[3]]) as usize);
    }
    let l1 = *b.get(1)? as usize;
    if l1 & 0x80 == 0 {
        Some(l1)
    } else {
        Some((l1 & 0x7f) << 8 | *b.get(2)? as usize)
    }
}

/// A TPKT + X.224 Data PDU around `payload`.
pub fn x224_data(payload: &[u8]) -> Vec<u8> {
    let n = 4 + 3 + payload.len();
    let mut v = Vec::with_capacity(n);
    v.extend_from_slice(&[TPKT_VERSION, 0]);
    v.u16_be(n as u16);
    v.extend_from_slice(&[2, X224_DATA, 0x80]);
    v.extend_from_slice(payload);
    v
}

/// The payload of a TPKT + X.224 Data PDU.
pub fn x224_data_payload(pdu: &[u8]) -> Res<&[u8]> {
    let mut r = Reader::new(pdu);
    if r.u8()? != TPKT_VERSION {
        return Err(Bad("not a TPKT"));
    }
    r.skip(1)?;
    let len = r.u16_be()? as usize;
    if len != pdu.len() {
        return Err(Bad("TPKT length"));
    }
    let li = r.u8()?;
    if li != 2 || r.u8()? != X224_DATA || r.u8()? & 0x80 == 0 {
        return Err(Bad("not an X.224 data TPDU"));
    }
    Ok(r.rest())
}

/// A fast-path PDU header for a body of `body` bytes (encryption flags none): header byte
/// `action_and_events`, then the length of the whole PDU.
pub fn fastpath_header(first: u8, body: usize, out: &mut Vec<u8>) {
    let total1 = 2 + body;
    if total1 < 0x80 {
        out.push(first);
        out.push(total1 as u8);
    } else {
        let total = 3 + body;
        out.push(first);
        out.push(0x80 | (total >> 8) as u8);
        out.push(total as u8);
    }
}

/// UTF-16LE bytes to a string (up to the first NUL; invalid units replaced).
pub fn utf16le(b: &[u8]) -> alloc::string::String {
    let units = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0);
    char::decode_utf16(units)
        .map(|c| c.unwrap_or('\u{fffd}'))
        .collect()
}

/// A string as UTF-16LE with a terminating NUL.
pub fn to_utf16le(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(2 * s.len() + 2);
    for u in s.encode_utf16() {
        v.u16(u);
    }
    v.u16(0);
    v
}
