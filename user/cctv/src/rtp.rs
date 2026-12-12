//! RTP (RFC 3550) and H.264's payload format (RFC 6184): packets in, whole access units out as
//! Annex B (start codes), ready for a decoder. Lost packets drop the picture they belong to and
//! everything after it up to the next key frame, so the decoder never builds on a hole (the
//! picture freezes rather than smears).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub marker: bool,
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// The header and payload of a packet (CSRCs, extension and padding removed).
pub fn parse(p: &[u8]) -> Option<(Header, &[u8])> {
    if p.len() < 12 || p[0] >> 6 != 2 {
        return None;
    }
    let cc = (p[0] & 15) as usize;
    let mut start = 12 + 4 * cc;
    if p[0] & 0x10 != 0 {
        let ext = p.get(start + 2..start + 4)?;
        start += 4 + 4 * u16::from_be_bytes([ext[0], ext[1]]) as usize;
    }
    let mut end = p.len();
    if p[0] & 0x20 != 0 {
        end = end.checked_sub(*p.last()? as usize)?;
    }
    if start > end {
        return None;
    }
    let h = Header {
        marker: p[1] & 0x80 != 0,
        payload_type: p[1] & 0x7f,
        seq: u16::from_be_bytes([p[2], p[3]]),
        timestamp: u32::from_be_bytes([p[4], p[5], p[6], p[7]]),
        ssrc: u32::from_be_bytes([p[8], p[9], p[10], p[11]]),
    };
    Some((h, &p[start..end]))
}

/// A picture's NAL units with start codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    /// RTP timestamp (90 kHz for video).
    pub timestamp: u32,
    /// Holds an IDR slice (decoding can start here).
    pub key: bool,
}

/// An access unit larger than this is dropped (a broken stream).
const AU_MAX: usize = 4 << 20;
const START: [u8; 4] = [0, 0, 0, 1];

/// Counters, for the app's statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub packets: u64,
    pub lost: u64,
    pub units: u64,
    pub dropped: u64,
}

pub struct H264 {
    payload_type: u8,
    au: Vec<u8>,
    ts: Option<u32>,
    key: bool,
    has_sps: bool,
    /// The current access unit lost a packet.
    broken: bool,
    /// After a loss (and at the start): nothing goes out before a key frame.
    want_key: bool,
    /// A fragmented NAL unit being put together (FU-A).
    fu: Option<Vec<u8>>,
    last_seq: Option<u16>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    ready: VecDeque<AccessUnit>,
    pub stats: Stats,
}

impl H264 {
    /// `payload_type` from the description; `params`: its SPS/PPS (`sprop-parameter-sets`),
    /// put before key frames that come without them.
    pub fn new(payload_type: u8, params: &[Vec<u8>]) -> H264 {
        let mut d = H264 {
            payload_type,
            au: Vec::new(),
            ts: None,
            key: false,
            has_sps: false,
            broken: false,
            want_key: true,
            fu: None,
            last_seq: None,
            sps: None,
            pps: None,
            ready: VecDeque::new(),
            stats: Stats::default(),
        };
        for p in params {
            d.remember(p);
        }
        d
    }

    /// The SPS last seen (in-band or from the description).
    pub fn sps(&self) -> Option<&[u8]> {
        self.sps.as_deref()
    }

    fn remember(&mut self, nal: &[u8]) {
        match nal.first().map(|b| b & 31) {
            Some(7) => self.sps = Some(nal.to_vec()),
            Some(8) => self.pps = Some(nal.to_vec()),
            _ => {}
        }
    }

    /// The next complete access unit.
    pub fn pop(&mut self) -> Option<AccessUnit> {
        self.ready.pop_front()
    }

    fn finish(&mut self) {
        let Some(ts) = self.ts.take() else { return };
        let data = core::mem::take(&mut self.au);
        let (key, has_sps, broken) = (self.key, self.has_sps, self.broken);
        self.key = false;
        self.has_sps = false;
        self.broken = false;
        if broken || data.is_empty() || data.len() > AU_MAX {
            self.stats.dropped += 1;
            self.want_key = true;
            return;
        }
        if self.want_key && !key {
            self.stats.dropped += 1;
            return;
        }
        self.want_key = false;
        let data = if key && !has_sps && let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            let mut d = Vec::with_capacity(data.len() + sps.len() + pps.len() + 8);
            d.extend_from_slice(&START);
            d.extend_from_slice(sps);
            d.extend_from_slice(&START);
            d.extend_from_slice(pps);
            d.extend_from_slice(&data);
            d
        } else {
            data
        };
        self.stats.units += 1;
        self.ready.push_back(AccessUnit { data, timestamp: ts, key });
    }

    fn nal(&mut self, nal: &[u8]) {
        let Some(&b) = nal.first() else { return };
        match b & 31 {
            5 => self.key = true,
            7 => self.has_sps = true,
            _ => {}
        }
        self.remember(nal);
        if self.au.len() + nal.len() + 4 > AU_MAX {
            self.broken = true;
            return;
        }
        self.au.extend_from_slice(&START);
        self.au.extend_from_slice(nal);
    }

    /// Takes one RTP packet (others' payload types are ignored).
    pub fn push(&mut self, packet: &[u8]) {
        let Some((h, payload)) = parse(packet) else { return };
        if h.payload_type != self.payload_type {
            return;
        }
        self.stats.packets += 1;
        let mut lost = false;
        if let Some(last) = self.last_seq {
            let gap = h.seq.wrapping_sub(last);
            if gap == 0 || gap > 0x8000 {
                return; // duplicate or late: already past it
            }
            if gap != 1 {
                self.stats.lost += (gap - 1) as u64;
                lost = true;
                self.broken = true;
                self.fu = None;
            }
        }
        self.last_seq = Some(h.seq);
        if self.ts != Some(h.timestamp) {
            // A new picture: the previous one ends here (its marker was lost or never sent).
            // Packets lost across the boundary may have been either picture's: both are broken.
            if self.ts.is_some() {
                self.finish();
            }
            self.ts = Some(h.timestamp);
            if self.fu.take().is_some() || lost {
                self.broken = true;
            }
        }
        let Some(&first) = payload.first() else { return };
        match first & 31 {
            1..=23 => self.nal(payload),
            24 => {
                // STAP-A: 16-bit sizes, each followed by a NAL unit.
                let mut p = &payload[1..];
                while p.len() >= 2 {
                    let n = u16::from_be_bytes([p[0], p[1]]) as usize;
                    let Some(nal) = p.get(2..2 + n) else {
                        self.broken = true;
                        break;
                    };
                    self.nal(nal);
                    p = &p[2 + n..];
                }
            }
            28 => {
                // FU-A: the NAL header is rebuilt from the indicator's NRI/F and the type.
                let Some(&fh) = payload.get(1) else { return };
                let (start, end) = (fh & 0x80 != 0, fh & 0x40 != 0);
                if start {
                    if self.fu.is_some() {
                        self.broken = true;
                    }
                    let mut v = Vec::with_capacity(payload.len() * 8);
                    v.push((first & 0xe0) | (fh & 31));
                    v.extend_from_slice(&payload[2..]);
                    self.fu = Some(v);
                } else if let Some(v) = &mut self.fu {
                    if v.len() + payload.len() > AU_MAX {
                        self.fu = None;
                        self.broken = true;
                    } else {
                        v.extend_from_slice(&payload[2..]);
                    }
                } else {
                    self.broken = true; // its start was lost
                }
                if end && let Some(v) = self.fu.take() {
                    self.nal(&v);
                }
            }
            _ => {} // STAP-B, MTAP, FU-B: interleaved mode only, not requested
        }
        if h.marker {
            self.finish();
        }
    }
}
