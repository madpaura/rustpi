//! Buffer sizes and the picture geometry (B.4). Every buffer here is one physically contiguous
//! block below 4 GiB.

use crate::canvas::{self, Entry};

/// The firmware's workspace (`SIZE_WORKSPACE`).
pub const WORKSPACE_SIZE: u32 = 0x1E_E000;
/// The firmware adds this to the workspace address it is given (B.9: found by experiment), so
/// the host subtracts it: the workspace must lie above it.
pub const WORKSPACE_OFFSET: u32 = 0x0100_0000;
pub const SEI_SIZE: u32 = 8 * 1024;
/// The stream ring as Linux sizes it (B.9: smaller is plausible but untested).
pub const VIFIFO_SIZE: u32 = 16 << 20;
/// Motion-vector bytes per macroblock per reference.
pub const MV_PER_MB: u32 = 96;
/// Pictures beyond the stream's reference count the firmware needs, and the most it takes.
pub const EXTRA_PICTURES: u32 = 5;
pub const MAX_PICTURES: u32 = 24;
/// Most macroblocks a side the firmware accepts (3840x2160 at most: Linux's table).
pub const MAX_MB_W: u32 = 240;
pub const MAX_MB_H: u32 = 135;
/// Allocation granule and alignment of every buffer.
pub const PAGE: u32 = 4096;

pub const fn align(v: u32, a: u32) -> u32 {
    v.div_ceil(a) * a
}

/// What the firmware reported in SRC_CHANGE (B.3 "The firmware protocol").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub mb_w: u32,
    pub mb_h: u32,
    /// Reference frames the stream uses (the reported field + 1).
    pub max_refs: u32,
    pub crop_right: u32,
    pub crop_bottom: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeometryError {
    /// Width zero, macroblock total not a multiple of it, or a side beyond the limits.
    Size { mb_w: u32, mb_total: u32 },
    /// A crop of a whole macroblock or more.
    Crop { right: u32, bottom: u32 },
}

impl Geometry {
    /// From AV_SCRATCH_1 (`mb_w` 7:0, macroblock total 23:8, max_refs - 1 30:24) and
    /// AV_SCRATCH_6 (crop bottom 7:0, crop right 23:16).
    pub fn from_scratch(s1: u32, s6: u32) -> Result<Geometry, GeometryError> {
        let mb_w = s1 & 0xFF;
        let mb_total = (s1 >> 8) & 0xFFFF;
        let size = GeometryError::Size { mb_w, mb_total };
        if mb_w == 0 || mb_total == 0 || !mb_total.is_multiple_of(mb_w) {
            return Err(size);
        }
        let mb_h = mb_total / mb_w;
        if mb_w > MAX_MB_W || mb_h > MAX_MB_H {
            return Err(size);
        }
        let (bottom, right) = (s6 & 0xFF, (s6 >> 16) & 0xFF);
        if right >= 16 || bottom >= 16 {
            return Err(GeometryError::Crop { right, bottom });
        }
        Ok(Geometry {
            mb_w,
            mb_h,
            max_refs: ((s1 >> 24) & 0x7F) + 1,
            crop_right: right,
            crop_bottom: bottom,
        })
    }

    pub const fn width(&self) -> u32 {
        self.mb_w * 16 - self.crop_right
    }

    pub const fn height(&self) -> u32 {
        self.mb_h * 16 - self.crop_bottom
    }

    /// Canvas stride of both planes: the coded width rounded up to 32.
    pub const fn pitch(&self) -> u32 {
        align(self.mb_w * 16, 32)
    }

    pub const fn luma_lines(&self) -> u32 {
        align(self.mb_h * 16, 32)
    }

    pub const fn chroma_lines(&self) -> u32 {
        self.luma_lines() / 2
    }

    pub const fn luma_size(&self) -> u32 {
        self.pitch() * self.luma_lines()
    }

    pub const fn chroma_size(&self) -> u32 {
        self.pitch() * self.chroma_lines()
    }

    /// One picture's block: luma, then chroma right after it, in whole pages.
    pub const fn picture_size(&self) -> u32 {
        align(self.luma_size() + self.chroma_size(), PAGE)
    }

    /// Output pictures the firmware is given: max_refs + 5, at most 24.
    pub fn pictures(&self) -> u32 {
        (self.max_refs + EXTRA_PICTURES).min(MAX_PICTURES)
    }

    /// The reference motion-vector buffer.
    pub const fn mv_size(&self) -> u32 {
        align(self.mb_w, 4) * align(self.mb_h, 4) * MV_PER_MB * self.max_refs
    }

    /// Same picture size and reference count (a repeated SRC_CHANGE: resume, B.3).
    pub fn same_as(&self, o: &Geometry) -> bool {
        self == o
    }

    /// AV_SCRATCH_0's answer to SRC_CHANGE: `max_refs << 24 | count << 16 | (max_refs - 1) << 8`.
    pub const fn config_word(&self, count: u32) -> u32 {
        self.max_refs << 24 | count << 16 | (self.max_refs - 1) << 8
    }

    /// The canvas entries of the picture whose block starts at `pa` (luma, chroma).
    pub const fn canvases(&self, pa: u32) -> (Entry, Entry) {
        (
            Entry {
                addr: pa,
                stride: self.pitch(),
                height: self.luma_lines(),
                endian: canvas::ENDIAN_SWAP64,
            },
            Entry {
                addr: pa + self.luma_size(),
                stride: self.pitch(),
                height: self.chroma_lines(),
                endian: canvas::ENDIAN_SWAP64,
            },
        )
    }

    /// Bytes a session at this geometry takes besides the fixed buffers ([`fixed_bytes`]).
    pub fn picture_bytes(&self) -> u64 {
        self.pictures() as u64 * self.picture_size() as u64 + align(self.mv_size(), PAGE) as u64
    }
}

/// The buffers every session takes: the stream ring, workspace, SEI, extended firmware.
pub const fn fixed_bytes(fifo: u32) -> u64 {
    fifo as u64
        + align(WORKSPACE_SIZE, PAGE) as u64
        + SEI_SIZE as u64
        + align(crate::firmware::EXT_SIZE as u32, PAGE) as u64
}
