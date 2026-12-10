//! Feeding the stream through the ES parser (B.3 "Feeding the stream"): packet framing, the free
//! space check, stream offsets across ring wraps, and matching the offsets the firmware reports
//! back to the timestamps of the packets they came from.

use alloc::collections::VecDeque;

use crate::regs::{PARSER_SEARCH_START, PARSER_WRITE};

/// Packets shorter than this are padded with zeros to it (without, the decoder raises no
/// interrupt: B.9).
pub const MIN_PACKET: u32 = 4096;
/// The tail after every packet: 00 00 01 FF then zeros. The parser interrupts when it finds it.
pub const TAIL: u32 = 512;
pub const TAIL_START: [u8; 4] = [0, 0, 1, 0xFF];
/// Room the parser's internal FIFO takes, counted as used (B.9).
pub const INTERNAL_FIFO: u32 = 6 * 1024;
/// The packet length field of PARSER_CONTROL (bits 31:8).
pub const MAX_PACKET: u32 = (1 << 24) - 8;

/// The fetched length of a payload of `len` bytes: padded to [`MIN_PACKET`] and to 8 bytes.
pub const fn padded(len: u32) -> u32 {
    let l = if len < MIN_PACKET { MIN_PACKET } else { len };
    l.div_ceil(8) * 8
}

/// PARSER_CONTROL for a packet of `len` (padded) bytes: write, start, search.
pub const fn control(len: u32) -> u32 {
    PARSER_WRITE | PARSER_SEARCH_START | len << 8
}

/// PARSER_FETCH_CMD: 64-bit byte swap (7 << 27) and the length with the tail.
pub const fn fetch_cmd(len: u32) -> u32 {
    7 << 27 | (len + TAIL)
}

/// Free bytes in the ring: its size less the VLD's level, the parser's hole and its internal FIFO.
pub const fn free_space(fifo: u32, level: u32, hole: u32) -> u32 {
    let used = level as u64 + hole as u64 + INTERNAL_FIFO as u64;
    if used > fifo as u64 {
        0
    } else {
        fifo - used as u32
    }
}

/// Stream offsets: PARSER_VIDEO_WP relative to the ring, plus the wraps seen.
#[derive(Clone, Copy, Debug)]
pub struct Offsets {
    base: u32,
    size: u32,
    last: u32,
    wraps: u64,
}

impl Offsets {
    pub const fn new(base: u32, size: u32) -> Offsets {
        Offsets {
            base,
            size,
            last: 0,
            wraps: 0,
        }
    }

    /// The stream offset where the next packet starts, from PARSER_VIDEO_WP.
    pub fn at(&mut self, wp: u32) -> u64 {
        let off = wp.wrapping_sub(self.base).min(self.size);
        if off < self.last {
            self.wraps += 1;
        }
        self.last = off;
        self.wraps * self.size as u64 + off as u64
    }
}

/// Timestamps of the packets in flight, by stream offset.
pub struct Stamps {
    list: VecDeque<(u64, u64)>,
}

/// Packets whose timestamps are kept (older ones are forgotten).
pub const STAMPS: usize = 64;

impl Default for Stamps {
    fn default() -> Stamps {
        Stamps::new()
    }
}

impl Stamps {
    pub const fn new() -> Stamps {
        Stamps {
            list: VecDeque::new(),
        }
    }

    pub fn push(&mut self, offset: u64, ts: u64) {
        if self.list.len() == STAMPS {
            self.list.pop_front();
        }
        self.list.push_back((offset, ts));
    }

    /// The timestamp of the packet the reported offset (the low 32 bits of a stream offset) lies
    /// in: the nearest packet starting at or before it. Nothing is forgotten here (pictures
    /// come out of order with B pictures); the list keeps the last [`STAMPS`] packets. `None`
    /// when no packet matches.
    pub fn find(&self, reported: u32) -> Option<u64> {
        // Compared in the 32-bit space the firmware reports, as distances behind `reported`.
        self.list
            .iter()
            .filter_map(|&(off, ts)| {
                let behind = reported.wrapping_sub(off as u32) as i32;
                (behind >= 0).then_some((behind, ts))
            })
            .min_by_key(|&(behind, _)| behind)
            .map(|(_, ts)| ts)
    }
    pub fn clear(&mut self) {
        self.list.clear();
    }
}
