//! L2CAP on an LE ACL link: the ACL header, reassembly of fragments, and the fixed channels a
//! central needs (ATT, LE signaling, SMP).

use crate::le16;

/// Fixed channel ids on an LE link.
pub const CID_ATT: u16 = 0x0004;
pub const CID_LE_SIGNALING: u16 = 0x0005;
pub const CID_SMP: u16 = 0x0006;

/// Packet boundary flags (ACL header bits 12..13).
pub const PB_FIRST_NON_FLUSHABLE: u16 = 0b00;
pub const PB_CONTINUATION: u16 = 0b01;
pub const PB_FIRST_FLUSHABLE: u16 = 0b10;

/// Largest L2CAP payload reassembled: an ATT MTU of 517 and a classic channel's default MTU
/// (672, what we configure) fit.
pub const MAX_SDU: usize = 1024;

/// An ACL packet's header and payload (H4 type byte removed).
#[derive(Debug, PartialEq, Eq)]
pub struct Acl<'a> {
    pub handle: u16,
    pub pb: u16,
    pub data: &'a [u8],
}

impl<'a> Acl<'a> {
    pub fn parse(p: &'a [u8]) -> Option<Self> {
        let hf = le16(p, 0)?;
        let len = le16(p, 2)? as usize;
        let data = p.get(4..)?;
        (data.len() == len).then_some(Acl {
            handle: hf & 0x0fff,
            pb: (hf >> 12) & 3,
            data,
        })
    }
}

/// Reassembles one link's L2CAP frames from ACL fragments. Fixed buffer, no allocation.
pub struct Reassembler {
    buf: [u8; 4 + MAX_SDU],
    len: usize,
    /// Total frame length (header included) once a start fragment was seen.
    want: Option<usize>,
    pub dropped: u32,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Reassembler {
    pub const fn new() -> Self {
        Self {
            buf: [0; 4 + MAX_SDU],
            len: 0,
            want: None,
            dropped: 0,
        }
    }

    /// Adds a fragment; returns `(cid, payload)` when a frame is complete.
    pub fn push(&mut self, a: &Acl<'_>) -> Option<(u16, &[u8])> {
        let start = a.pb == PB_FIRST_FLUSHABLE || a.pb == PB_FIRST_NON_FLUSHABLE;
        if start {
            if self.want.is_some() {
                self.dropped += 1;
            }
            self.len = 0;
            self.want = None;
        } else if self.want.is_none() {
            self.dropped += 1;
            return None;
        }
        if self.len + a.data.len() > self.buf.len() {
            self.dropped += 1;
            self.want = None;
            self.len = 0;
            return None;
        }
        self.buf[self.len..self.len + a.data.len()].copy_from_slice(a.data);
        self.len += a.data.len();
        if self.want.is_none() {
            let l = le16(&self.buf[..self.len], 0)? as usize;
            if 4 + l > self.buf.len() {
                self.dropped += 1;
                self.len = 0;
                return None;
            }
            self.want = Some(4 + l);
        }
        let want = self.want?;
        if self.len < want {
            return None;
        }
        self.want = None;
        if self.len > want {
            self.dropped += 1;
            self.len = 0;
            return None;
        }
        self.len = 0;
        let cid = le16(&self.buf, 2)?;
        Some((cid, &self.buf[4..want]))
    }
}

/// The H4 bytes of one ACL packet carrying a whole L2CAP frame on `cid` (it must fit the
/// controller's LE buffer: ATT at the default MTU and SMP always do). Returns the length.
pub fn h4_frame(handle: u16, cid: u16, payload: &[u8], out: &mut [u8]) -> Option<usize> {
    let l2 = 4 + payload.len();
    let n = 1 + 4 + l2;
    if out.len() < n || l2 > u16::MAX as usize {
        return None;
    }
    out[0] = crate::h4::ACL;
    out[1..3].copy_from_slice(&(handle & 0x0fff | PB_FIRST_NON_FLUSHABLE << 12).to_le_bytes());
    out[3..5].copy_from_slice(&(l2 as u16).to_le_bytes());
    out[5..7].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    out[7..9].copy_from_slice(&cid.to_le_bytes());
    out[9..n].copy_from_slice(payload);
    Some(n)
}

// LE signaling: the one request a peripheral sends a central (connection parameters).
pub const SIG_COMMAND_REJECT: u8 = 0x01;
pub const SIG_CONN_PARAM_UPDATE_REQ: u8 = 0x12;
pub const SIG_CONN_PARAM_UPDATE_RSP: u8 = 0x13;

/// A Connection Parameter Update Request: (identifier, interval min, interval max, latency,
/// supervision timeout).
pub fn conn_param_request(p: &[u8]) -> Option<(u8, [u16; 4])> {
    if *p.first()? != SIG_CONN_PARAM_UPDATE_REQ || le16(p, 2)? != 8 {
        return None;
    }
    Some((p[1], [le16(p, 4)?, le16(p, 6)?, le16(p, 8)?, le16(p, 10)?]))
}

/// Whether connection parameters are acceptable (Core Vol 3 Part A 4.20 / Vol 6 limits).
pub fn conn_params_valid([min, max, latency, timeout]: [u16; 4]) -> bool {
    (6..=3200).contains(&min)
        && (min..=3200).contains(&max)
        && latency <= 499
        && (10..=3200).contains(&timeout)
        // The supervision timeout must exceed the effective interval: (1 + latency) * max * 2.
        && (timeout as u32) * 4 > (1 + latency as u32) * max as u32
}

/// A signaling response: `code`, `id`, `data`. Returns the length written.
pub fn signaling(code: u8, id: u8, data: &[u8], out: &mut [u8]) -> Option<usize> {
    let n = 4 + data.len();
    if out.len() < n {
        return None;
    }
    out[0] = code;
    out[1] = id;
    out[2..4].copy_from_slice(&(data.len() as u16).to_le_bytes());
    out[4..n].copy_from_slice(data);
    Some(n)
}
