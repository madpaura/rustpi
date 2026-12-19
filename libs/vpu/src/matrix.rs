//! The OSD's colour matrix (VPP_WRAP_OSD1_MATRIX_*): RGB (BT.709) to YUV (BT.709, limited
//! range), applied to the desktop on its way to the encoder (A.1).
//!
//! Each coefficient is a 13-bit two's-complement number in units of 1/1024; the registers hold
//! two per word (`c << 16 | c'`), the last one alone in COEF22 bits 12:0. Linux computes them from
//! its real-valued table with `trunc((a * 2048 + 1) / 2)`; U-Boot writes the same table but puts
//! the last coefficient in bits 28:16 of COEF22, where nothing reads back: the bench read COEF22
//! = 0 (the red-difference row without its blue term, a slight tint). The full matrix is the
//! four words the bench read plus [`COEF22`] in bits 12:0.

/// Linux's coefficients (rows Y, Cb, Cr; columns R, G, B), for the tests that rebuild the words.
pub const RGB709_TO_YUV709L: [[f64; 3]; 3] = [
    [0.181873, 0.611831, 0.061765],
    [-0.100251, -0.337249, 0.437500],
    [0.437500, -0.397384, -0.040116],
];

/// The five coefficient words of the full matrix (COEF00_01, 02_10, 11_12, 20_21, 22).
pub const FULL: [u32; 5] = [0x00BA_0273, 0x003F_1F9A, 0x1EA8_01C0, 0x01C0_1E6A, COEF22];

/// COEF22: -0.040116 as Linux rounds it (-40/1024), in bits 12:0.
pub const COEF22: u32 = 0x1FD8;

/// What the driver does about the matrix it found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Already the full matrix: nothing to write.
    Full,
    /// U-Boot's matrix without its last coefficient: write COEF22 (only that register).
    WriteCoef22 { found: u32 },
    /// Not the matrix this driver knows (another boot loader, another conversion) or not
    /// enabled: left as found.
    Unknown,
}

/// The plan for the coefficient words `found` and the enable word `en`.
pub fn plan(found: [u32; 5], en: u32) -> Plan {
    if en & 1 == 0 || found[..4] != FULL[..4] {
        Plan::Unknown
    } else if found[4] & 0x1FFF == COEF22 {
        Plan::Full
    } else {
        Plan::WriteCoef22 { found: found[4] }
    }
}

/// Linux's fixed-point form of `a` (13-bit field).
pub fn norm(a: f64) -> u32 {
    (((a * 2048.0) + 1.0) / 2.0) as i32 as u32 & 0x1FFF
}
