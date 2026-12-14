//! Annex B byte streams: NAL units between start codes, emulation prevention removed, and the
//! split into access units the driver feeds one packet each (a packet must end at a NAL
//! boundary: the parser's padding and tail follow it).

use alloc::vec::Vec;

/// Positions of the `00 00 01` start-code prefixes in `s` (index of the 01's first zero).
fn prefixes(s: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut i = 0;
    core::iter::from_fn(move || {
        while i + 3 <= s.len() {
            if s[i + 2] > 1 {
                i += 3;
            } else if s[i] == 0 && s[i + 1] == 0 && s[i + 2] == 1 {
                let at = i;
                i += 3;
                return Some(at);
            } else {
                i += 1;
            }
        }
        None
    })
}

/// A NAL unit: where its start code begins (a zero byte before the three-byte prefix
/// included) and its bytes (header and escaped payload, trailing zero bytes removed).
#[derive(Clone, Copy, Debug)]
pub struct Unit<'a> {
    pub start: usize,
    pub bytes: &'a [u8],
}

impl Unit<'_> {
    pub fn kind(&self) -> u8 {
        self.bytes.first().map_or(0, |h| h & 0x1F)
    }

    /// A slice (non-IDR or IDR) whose `first_mb_in_slice` is 0: the first slice of a picture.
    pub fn first_slice(&self) -> bool {
        matches!(self.kind(), 1 | 5) && self.bytes.get(1).is_some_and(|b| b & 0x80 != 0)
    }

    pub fn vcl(&self) -> bool {
        matches!(self.kind(), 1..=5)
    }
}

/// The NAL units of `s` in order.
pub fn units(s: &[u8]) -> Vec<Unit<'_>> {
    let p: Vec<usize> = prefixes(s).collect();
    let mut out = Vec::with_capacity(p.len());
    for (k, &at) in p.iter().enumerate() {
        let begin = at + 3;
        let end = p.get(k + 1).copied().unwrap_or(s.len());
        let mut bytes = &s[begin..end];
        while let [rest @ .., 0] = bytes {
            bytes = rest;
        }
        let start = if at > 0 && s[at - 1] == 0 { at - 1 } else { at };
        out.push(Unit { start, bytes });
    }
    out
}

/// The RBSP of a NAL unit's payload: every `00 00 03` loses its 03.
pub fn unescape(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Access units as byte ranges of `s` (7.4.1.2.3, for what streams here hold): a new one starts
/// at an access unit delimiter, SPS, PPS, SEI or a first slice that follows a picture's slices.
pub fn access_units(s: &[u8]) -> Vec<(usize, usize)> {
    let us = units(s);
    let mut out = Vec::new();
    let mut begin = None;
    let mut seen_vcl = false;
    for u in &us {
        let starts = match u.kind() {
            6..=9 | 14..=18 => seen_vcl,
            1 | 5 => seen_vcl && u.first_slice(),
            _ => false,
        };
        if starts && let Some(b) = begin {
            out.push((b, u.start));
            begin = None;
            seen_vcl = false;
        }
        begin.get_or_insert(u.start);
        if u.vcl() {
            seen_vcl = true;
        }
    }
    if let Some(b) = begin {
        out.push((b, s.len()));
    }
    out
}
