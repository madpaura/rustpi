//! The canvas table (A.4): 256 entries in the DMC mapping an 8-bit index to address, stride,
//! height, wrap, block mode and byte swap. Programmed indirectly: DATAL, DATAH, then ADDR with
//! the write-enable bit and the index, then DATAH read back (the read makes sure the writes
//! landed). The three writes are one transaction: callers serialise them (one lock for every
//! user of the table).

use crate::regs::{DMC_CAV_LUT_ADDR, DMC_CAV_LUT_DATAH, DMC_CAV_LUT_DATAL, Reg};

/// DMC_CAV_LUT_ADDR: write enable (bit 9); the index is bits 7:0.
pub const ADDR_WRITE: u32 = 1 << 9;

/// One canvas entry, in bytes and lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Physical address of the first byte (below 4 GiB, 8-byte aligned).
    pub addr: u64,
    /// Bytes per line (a multiple of 8, at most 32 760).
    pub stride: u32,
    /// Lines (at most 8191).
    pub height: u32,
    /// 0 none, 1 X, 2 Y.
    pub wrap: u32,
    /// 0 linear, 1 32x32, 2 64x64.
    pub block: u32,
    /// Byte swap: 0 none, 1 16-bit, 3 32-bit, 7 64-bit, 0xF 128-bit.
    pub endian: u32,
}

impl Entry {
    /// A linear entry without wrap or byte swap: what the OSD scans.
    pub const fn linear(addr: u64, stride: u32, height: u32) -> Entry {
        Entry {
            addr,
            stride,
            height,
            wrap: 0,
            block: 0,
            endian: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasError {
    /// At or above 4 GiB, or not 8-byte aligned.
    Address,
    /// Not a multiple of 8, zero, or above 32 760 bytes.
    Stride,
    /// Zero or above 8191 lines.
    Height,
    /// Wrap, block mode or byte swap out of their fields.
    Field,
}

/// `(DATAL, DATAH)` for `e`.
pub fn encode(e: &Entry) -> Result<(u32, u32), CanvasError> {
    if e.addr >= 1 << 32 || !e.addr.is_multiple_of(8) {
        return Err(CanvasError::Address);
    }
    if e.stride == 0 || !e.stride.is_multiple_of(8) || e.stride >> 3 > 0xFFF {
        return Err(CanvasError::Stride);
    }
    if e.height == 0 || e.height > 0x1FFF {
        return Err(CanvasError::Height);
    }
    if e.wrap > 3 || e.block > 3 || e.endian > 0xF {
        return Err(CanvasError::Field);
    }
    let units = e.stride >> 3;
    let datal = ((e.addr >> 3) as u32 & 0x1FFF_FFFF) | (units & 7) << 29;
    let datah =
        (units >> 3) & 0x1FF | e.height << 9 | e.wrap << 22 | e.block << 24 | e.endian << 26;
    Ok((datal, datah))
}

/// The entry DATAL/DATAH describe (any values decode).
pub fn decode(datal: u32, datah: u32) -> Entry {
    let units = (datal >> 29) | (datah & 0x1FF) << 3;
    Entry {
        addr: ((datal & 0x1FFF_FFFF) as u64) << 3,
        stride: units << 3,
        height: (datah >> 9) & 0x1FFF,
        wrap: (datah >> 22) & 3,
        block: (datah >> 24) & 3,
        endian: (datah >> 26) & 0xF,
    }
}

/// The three writes programming entry `index` with `(datal, datah)`, in order; the caller then
/// reads [`DMC_CAV_LUT_DATAH`] back.
pub const fn writes(index: u8, datal: u32, datah: u32) -> [(Reg, u32); 3] {
    [
        (DMC_CAV_LUT_DATAL, datal),
        (DMC_CAV_LUT_DATAH, datah),
        (DMC_CAV_LUT_ADDR, ADDR_WRITE | index as u32),
    ]
}

/// The index DMC_CAV_LUT_ADDR names (the entry the data registers were last written for).
pub const fn last_index(addr: u32) -> u8 {
    addr as u8
}
