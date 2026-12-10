//! The OSD1 words (A.5): what U-Boot left in them, decoded.

/// VIU_OSD1_CTRL_STAT: OSD enable (bit 21) and block 0 enable (bit 0); the global alpha is
/// bits 20:12 (9 bits, 0x100 opaque; U-Boot writes 0xFF).
pub const CTRL_STAT_ENABLE: u32 = 1 << 21;
pub const CTRL_STAT_BLK0: u32 = 1 << 0;

pub const fn global_alpha(ctrl_stat: u32) -> u32 {
    (ctrl_stat >> 12) & 0x1FF
}

/// VIU_OSD1_CTRL_STAT2 bit 14: the pixel's alpha byte is replaced by bits 13:6 (an "x" format).
pub const CTRL_STAT2_ALPHA_REPLACE: u32 = 1 << 14;

/// VIU_OSD1_BLK0_CFG_W0, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct W0 {
    /// Bits 23:16.
    pub canvas: u8,
    /// Bit 15.
    pub little_endian: bool,
    /// Bits 11:8: 3 = 4:2:2, 4 = 16 bpp, 5 = 32 bpp, 7 = 24 bpp.
    pub block_mode: u32,
    /// Bits 5:2: for 32 bpp 0 RGBA, 1 ARGB, 2 ABGR, 3 BGRA.
    pub color_matrix: u32,
    /// Bit 1 (interlace enable) or bit 0 (odd field).
    pub interlace: bool,
    /// Bit 30: Mali AFBC source.
    pub afbc: bool,
}

pub const BLOCK_MODE_32BPP: u32 = 5;
pub const MATRIX_ARGB: u32 = 1;

pub const fn w0(v: u32) -> W0 {
    W0 {
        canvas: (v >> 16) as u8,
        little_endian: v & (1 << 15) != 0,
        block_mode: (v >> 8) & 0xF,
        color_matrix: (v >> 2) & 0xF,
        interlace: v & 3 != 0,
        afbc: v & (1 << 30) != 0,
    }
}

/// `w0` with its canvas index replaced (the two-canvas flip, A.8 method 2).
pub const fn w0_with_canvas(w0: u32, canvas: u8) -> u32 {
    (w0 & !(0xFF << 16)) | (canvas as u32) << 16
}

/// A window word (W1..W4): `(end_inclusive << 16) | start`, 13-bit fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

pub const fn span(v: u32) -> Span {
    Span {
        start: v & 0x1FFF,
        end: (v >> 16) & 0x1FFF,
    }
}

/// The window word covering `0..len`.
pub const fn full_span(len: u32) -> u32 {
    (len - 1) << 16
}

/// The canvas indices the two-canvas flip programs for the two scanout buffers: 0x40 and
/// 0x41 (the OSD range the fact sheet suggests, A.4), or 0x42 and 0x43 when the OSD already
/// scans one of those.
pub const fn flip_indices(current: u8) -> [u8; 2] {
    if current == 0x40 || current == 0x41 {
        [0x42, 0x43]
    } else {
        [0x40, 0x41]
    }
}
