//! The decoder's canvases (A.4): every output picture is two canvas entries, luma and chroma,
//! which the firmware writes through. The table is shared with the display; the decoder owns
//! indices [`FIRST`]..=[`LAST`] and nothing below.

/// The decoder's range of canvas indices (the display owns 0x00..=0x7F).
pub const FIRST: u8 = 0x80;
pub const LAST: u8 = 0xFF;
/// Byte swap of 64-bit words: what makes the pictures standard NV12 in memory.
pub const ENDIAN_SWAP64: u8 = 7;

/// One entry, as the kernel's canvas owner programs it (linear, no wrap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Physical address (8-byte aligned, below 4 GiB).
    pub addr: u32,
    /// Bytes per line (a multiple of 8, at most 32 760).
    pub stride: u32,
    /// Lines (at most 8191).
    pub height: u32,
    /// Byte swap (A.4: 0 none, 7 64-bit).
    pub endian: u8,
}

impl Entry {
    /// `(DATAL, DATAH)` (A.4): the same words the display's `vibe_vpu::canvas::encode` gives.
    pub const fn words(&self) -> (u32, u32) {
        let units = self.stride >> 3;
        let datal = (self.addr >> 3 & 0x1FFF_FFFF) | (units & 7) << 29;
        let datah =
            (units >> 3) & 0x1FF | (self.height & 0x1FFF) << 9 | (self.endian as u32 & 0xF) << 26;
        (datal, datah)
    }

    /// The entry the words describe (linear, wrap and block bits ignored).
    pub const fn from_words(datal: u32, datah: u32) -> Entry {
        let units = (datal >> 29) | (datah & 0x1FF) << 3;
        Entry {
            addr: (datal & 0x1FFF_FFFF) << 3,
            stride: units << 3,
            height: (datah >> 9) & 0x1FFF,
            endian: ((datah >> 26) & 0xF) as u8,
        }
    }

    pub const fn valid(&self) -> bool {
        self.addr.is_multiple_of(8)
            && self.stride != 0
            && self.stride.is_multiple_of(8)
            && self.stride <= 32_760
            && self.height != 0
            && self.height <= 0x1FFF
    }
}

/// The canvas indices of output picture `k` (luma, chroma).
pub const fn picture(k: u8) -> (u8, u8) {
    (FIRST + 2 * k, FIRST + 2 * k + 1)
}

/// ANC_CANVAS_ADDR + 4k for picture `k`: `uv << 16 | uv << 8 | y`.
pub const fn anc_word(k: u8) -> u32 {
    let (y, uv) = picture(k);
    (uv as u32) << 16 | (uv as u32) << 8 | y as u32
}
