//! The MBR partition table of a card: which partitions a driver may expose writable, and the
//! first-boot grow of a flashed image's data partition.
//!
//! The rule (the Raspberry Pi card driver's, shared by every card driver): the whole card is
//! read-only; only partitions of type [`VIBE_DATA`] (0xDA, "non-filesystem data") are
//! writable, and only when they lie inside the card, after sector 0, and overlap no other
//! partition. The one write outside them: [`plan_grow`] / [`grown`].

use crate::BLOCK;

/// MBR type vibeOS uses for its data volume on a card.
pub const VIBE_DATA: u8 = 0xDA;
/// Blocks at a data partition's start that must be zero for it to count as blank (both vibe-fs
/// superblock slots, the first 8 KiB: never formatted).
pub const BLANK_BLOCKS: u64 = 16;
/// Smallest gain worth a write to sector 0 (1 MiB).
pub const MIN_GROWTH: u64 = 2048;

/// One partition table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// 0..=3 (partition `index + 1`).
    pub index: usize,
    pub status: u8,
    pub ty: u8,
    pub start: u64,
    pub len: u64,
}

impl Entry {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }

    pub fn used(&self) -> bool {
        self.ty != 0 && self.len != 0
    }
}

/// Whether `s` (at least 512 bytes) ends in the 0x55AA signature.
pub fn has_signature(s: &[u8]) -> bool {
    s.len() >= BLOCK && s[510] == 0x55 && s[511] == 0xAA
}

/// Entry `i` (0..=3) of the table in sector 0 `mbr`.
pub fn entry(mbr: &[u8; BLOCK], i: usize) -> Entry {
    let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
    let w = |o: usize| u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]) as u64;
    Entry {
        index: i,
        status: e[0],
        ty: e[4],
        start: w(8),
        len: w(12),
    }
}

/// The used entries (type and length not zero), in table order.
pub fn used(mbr: &[u8; BLOCK]) -> impl Iterator<Item = Entry> + '_ {
    (0..4).map(|i| entry(mbr, i)).filter(Entry::used)
}

/// A short name for a partition type, for the log.
pub fn type_name(ty: u8) -> &'static str {
    match ty {
        0x0b | 0x0c => "FAT32",
        0x0e | 0x06 => "FAT16",
        0x83 => "Linux",
        0xee => "GPT protective",
        VIBE_DATA => "vibeOS data",
        _ => "other",
    }
}

/// Whether `e` overlaps another used entry of `mbr`.
fn overlaps(mbr: &[u8; BLOCK], e: &Entry) -> bool {
    used(mbr).any(|o| o.index != e.index && o.start < e.end() && e.start < o.end())
}

/// Whether entry `e` of `mbr` may be exposed writable on a card of `blocks` blocks: type 0xDA,
/// after sector 0, inside the card, overlapping no other partition, a sane status byte.
pub fn writable(mbr: &[u8; BLOCK], e: &Entry, blocks: u64) -> bool {
    e.used()
        && e.ty == VIBE_DATA
        && e.status & 0x7F == 0
        && e.start >= 1
        && e.start.checked_add(e.len).is_some_and(|end| end <= blocks)
        && !overlaps(mbr, e)
}

/// A planned grow: entry `index` starting at `start`, from `old_len` to `new_len` blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grow {
    pub index: usize,
    pub start: u64,
    pub old_len: u64,
    pub new_len: u64,
}

/// The grow rule: the partition that starts last is a [`writable`] 0xDA one, the table has its
/// signature, and the card has at least [`MIN_GROWTH`] more blocks after it (capped at the MBR's
/// 32-bit limit, 2 TiB). Never shrinks; never reaches another partition (none starts after it,
/// and none overlaps it). Whether the partition is blank is the caller's to check (it needs a
/// read): [`is_blank`].
pub fn plan_grow(mbr: &[u8; BLOCK], blocks: u64) -> Option<Grow> {
    if !has_signature(mbr) {
        return None;
    }
    let last = used(mbr).max_by_key(|e| e.start)?;
    if !writable(mbr, &last, blocks) {
        return None;
    }
    let new_len = blocks.saturating_sub(last.start).min(u32::MAX as u64);
    if new_len < last.len + MIN_GROWTH {
        return None;
    }
    Some(Grow {
        index: last.index,
        start: last.start,
        old_len: last.len,
        new_len,
    })
}

/// Whether a partition's first blocks are all zeros.
pub fn is_blank(head: &[u8]) -> bool {
    head.iter().all(|&b| b == 0)
}

/// Sector 0 with the grow applied: the entry's 32-bit size field, and its CHS end set to
/// "beyond CHS" (`fe ff ff`, LBA only) when it is not that already (a RustPi image's entry is).
/// Every other byte (the boot code, the disk signature, the other entries) is kept.
pub fn grown(mbr: &[u8; BLOCK], g: &Grow) -> [u8; BLOCK] {
    let mut out = *mbr;
    let off = 446 + 16 * g.index;
    out[off + 12..off + 16].copy_from_slice(&(g.new_len as u32).to_le_bytes());
    out[off + 5..off + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    out
}
