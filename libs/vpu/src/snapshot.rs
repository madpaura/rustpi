//! The hand-over: every register that says what U-Boot left scanning out, read in one pass
//! ([`READS`]), and [`adopt`]: the picture as a mode the driver can keep, or a refusal that
//! names the register, its value and why it does not fit.
//!
//! What is required (A.3, A.13, A.14 and the bench's table): the progressive encoder on and the
//! interlaced one off, OSD1 routed to ENCP, OSD1 on with block 0, a 32-bpp little-endian ARGB
//! linear plane with alpha replaced (x8r8g8b8), source and destination windows and every VPP
//! size equal to the simple-framebuffer node's size and to the encoder's active area (no OSD
//! scaling, no offset), OSD1 on the postblend, the canvas the OSD scans being the last one
//! written and describing the node's buffer (address, stride, height; linear, no swap), and the
//! vertical-sync interrupt control holding nothing but its enable bit.

use core::fmt;

use crate::canvas;
use crate::matrix;
use crate::osd;
use crate::regs::*;
use crate::timing::{Timing, TimingError};

/// The registers read at hand-over, in the order the boot log lists them. Only blocks the
/// fact sheet documents as safe to read with the picture running (A.13): no decoder, no GPU.
pub const READS: [Reg; 38] = [
    VPU_VIU_VENC_MUX_CTRL,
    VPU_HDMI_SETTING,
    ENCP_VIDEO_EN,
    ENCI_VIDEO_EN,
    ENCP_VIDEO_MAX_PXCNT,
    ENCP_VIDEO_MAX_LNCNT,
    ENCP_VIDEO_HAVON_BEGIN,
    ENCP_VIDEO_HAVON_END,
    ENCP_VIDEO_VAVON_BLINE,
    ENCP_VIDEO_VAVON_ELINE,
    VENC_INTCTRL,
    VENC_INTFLAG,
    ENCP_INFO_READ,
    VIU_OSD1_CTRL_STAT,
    VIU_OSD1_CTRL_STAT2,
    VIU_OSD1_BLK0_CFG_W0,
    VIU_OSD1_BLK0_CFG_W1,
    VIU_OSD1_BLK0_CFG_W2,
    VIU_OSD1_BLK0_CFG_W3,
    VIU_OSD1_BLK0_CFG_W4,
    VIU_OSD1_FIFO_CTRL_STAT,
    VPP_POSTBLEND_H_SIZE,
    VPP_OUT_H_V_SIZE,
    VPP_OSD1_BLD_H_SCOPE,
    VPP_OSD1_BLD_V_SCOPE,
    OSD1_BLEND_SRC_CTRL,
    VD1_BLEND_SRC_CTRL,
    VIU_OSD_BLEND_CTRL,
    VPP_WRAP_OSD1_MATRIX_COEF00_01,
    VPP_WRAP_OSD1_MATRIX_COEF02_10,
    VPP_WRAP_OSD1_MATRIX_COEF11_12,
    VPP_WRAP_OSD1_MATRIX_COEF20_21,
    VPP_WRAP_OSD1_MATRIX_COEF22,
    VPP_WRAP_OSD1_MATRIX_EN_CTRL,
    HHI_GCLK_MPEG2,
    DMC_CAV_LUT_DATAL,
    DMC_CAV_LUT_DATAH,
    DMC_CAV_LUT_ADDR,
];

/// Number of registers in a snapshot.
pub const COUNT: usize = READS.len();

/// The registers' values, in [`READS`] order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub values: [(Reg, u32); COUNT],
}

impl Snapshot {
    /// Reads every register once with `read`, in order.
    pub fn read(mut read: impl FnMut(Reg) -> u32) -> Snapshot {
        let mut values = [(READS[0], 0); COUNT];
        for (slot, r) in values.iter_mut().zip(READS.iter()) {
            *slot = (*r, read(*r));
        }
        Snapshot { values }
    }

    /// The value read for `r` (0 for a register not in the snapshot).
    pub fn get(&self, r: Reg) -> u32 {
        self.values
            .iter()
            .find(|(x, _)| *x == r)
            .map_or(0, |&(_, v)| v)
    }

    /// The same snapshot with `r` reading `v` (tests, what-ifs).
    pub fn with(mut self, r: Reg, v: u32) -> Snapshot {
        if let Some(e) = self.values.iter_mut().find(|(x, _)| *x == r) {
            e.1 = v;
        }
        self
    }
}

/// The simple-framebuffer node U-Boot added for this picture (already checked by the kernel's
/// generic parser: page-aligned base, a 32-bit format).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbNode {
    pub base: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: Format,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `x8r8g8b8`.
    Xrgb8888,
    /// `a8r8g8b8` (alpha is replaced by the OSD all the same).
    Argb8888,
}

/// The running picture, adopted as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Adopted {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: Format,
    /// U-Boot's framebuffer (shown until the first flip).
    pub fb_base: u64,
    /// The canvas OSD1 scans, and the whole W0 word it sits in.
    pub canvas: u8,
    pub w0: u32,
    pub timing: Timing,
    /// The standard timing's pixel clock and refresh, when the totals are a standard timing.
    pub pixel_khz: Option<u32>,
    pub refresh_mhz: Option<u32>,
    /// VENC_INTCTRL as found (0 on the bench; 2 if somebody left the interrupt on).
    pub intctrl: u32,
    /// HHI_GCLK_MPEG2 bit 25 (the interrupt's clock gate) was on.
    pub gate_on: bool,
    pub matrix: matrix::Plan,
}

/// Why the picture was not adopted: the register (or node property) and value that did not
/// fit, and what it means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reg: &'static str,
    pub value: u32,
    pub why: &'static str,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} = {:#010x}: {}", self.reg, self.value, self.why)
    }
}

fn refuse<T>(r: Reg, value: u32, why: &'static str) -> Result<T, Refusal> {
    Err(Refusal {
        reg: r.name,
        value,
        why,
    })
}

/// Checks `s` against the node and returns the picture to keep, or why not.
pub fn adopt(s: &Snapshot, node: &FbNode) -> Result<Adopted, Refusal> {
    let g = |r| s.get(r);
    // The encoder and the route to it.
    if g(ENCP_VIDEO_EN) & 1 == 0 {
        return refuse(
            ENCP_VIDEO_EN,
            g(ENCP_VIDEO_EN),
            "the progressive encoder is off",
        );
    }
    if g(ENCI_VIDEO_EN) & 1 != 0 {
        return refuse(
            ENCI_VIDEO_EN,
            g(ENCI_VIDEO_EN),
            "the interlaced encoder is on (CVBS output)",
        );
    }
    if g(VPU_VIU_VENC_MUX_CTRL) & 3 != 2 {
        return refuse(
            VPU_VIU_VENC_MUX_CTRL,
            g(VPU_VIU_VENC_MUX_CTRL),
            "OSD path not routed to the progressive encoder",
        );
    }
    let timing = Timing::from_regs(
        g(ENCP_VIDEO_MAX_PXCNT),
        g(ENCP_VIDEO_MAX_LNCNT),
        g(ENCP_VIDEO_HAVON_BEGIN),
        g(ENCP_VIDEO_HAVON_END),
        g(ENCP_VIDEO_VAVON_BLINE),
        g(ENCP_VIDEO_VAVON_ELINE),
    )
    .or_else(|e| match e {
        TimingError::Horizontal => refuse(
            ENCP_VIDEO_HAVON_END,
            g(ENCP_VIDEO_HAVON_END),
            "no sane horizontal timing",
        ),
        TimingError::Vertical => refuse(
            ENCP_VIDEO_VAVON_ELINE,
            g(ENCP_VIDEO_VAVON_ELINE),
            "no sane vertical timing",
        ),
    })?;
    let (w, h) = (node.width, node.height);
    if timing.width() != w {
        return refuse(
            ENCP_VIDEO_HAVON_END,
            g(ENCP_VIDEO_HAVON_END),
            "active width is not the simple-framebuffer's",
        );
    }
    if timing.height() != h {
        return refuse(
            ENCP_VIDEO_VAVON_ELINE,
            g(ENCP_VIDEO_VAVON_ELINE),
            "active height is not the simple-framebuffer's",
        );
    }

    // OSD1 and its pixel format.
    let cs = g(VIU_OSD1_CTRL_STAT);
    if cs & osd::CTRL_STAT_ENABLE == 0 || cs & osd::CTRL_STAT_BLK0 == 0 {
        return refuse(VIU_OSD1_CTRL_STAT, cs, "OSD1 is off");
    }
    let w0v = g(VIU_OSD1_BLK0_CFG_W0);
    let w0 = osd::w0(w0v);
    if w0.afbc {
        return refuse(
            VIU_OSD1_BLK0_CFG_W0,
            w0v,
            "OSD1 reads a compressed (AFBC) buffer",
        );
    }
    if !w0.little_endian
        || w0.block_mode != osd::BLOCK_MODE_32BPP
        || w0.color_matrix != osd::MATRIX_ARGB
    {
        return refuse(
            VIU_OSD1_BLK0_CFG_W0,
            w0v,
            "OSD1 pixel format is not 32-bpp little-endian ARGB",
        );
    }
    if w0.interlace {
        return refuse(VIU_OSD1_BLK0_CFG_W0, w0v, "OSD1 is set up for interlace");
    }
    let cs2 = g(VIU_OSD1_CTRL_STAT2);
    if cs2 & osd::CTRL_STAT2_ALPHA_REPLACE == 0 {
        return refuse(
            VIU_OSD1_CTRL_STAT2,
            cs2,
            "OSD1 uses the pixels' alpha (not x8r8g8b8)",
        );
    }

    // Windows and sizes: one unscaled plane covering the screen.
    let full_w = osd::full_span(w);
    let full_h = osd::full_span(h);
    for (r, want) in [
        (VIU_OSD1_BLK0_CFG_W1, full_w),
        (VIU_OSD1_BLK0_CFG_W2, full_h),
        (VIU_OSD1_BLK0_CFG_W3, full_w),
        (VIU_OSD1_BLK0_CFG_W4, full_h),
    ] {
        if g(r) != want {
            return refuse(
                r,
                g(r),
                "OSD1 window is not the whole simple-framebuffer (offset or scaled)",
            );
        }
    }
    for (r, want) in [
        (VPP_POSTBLEND_H_SIZE, w | h << 16),
        (VPP_OUT_H_V_SIZE, w << 16 | h),
        (VPP_OSD1_BLD_H_SCOPE, w - 1),
        (VPP_OSD1_BLD_V_SCOPE, h - 1),
    ] {
        if g(r) != want {
            return refuse(r, g(r), "VPP size is not the OSD's (scaled OSD)");
        }
    }
    let src = g(OSD1_BLEND_SRC_CTRL);
    if (src >> 8) & 0xF != 3 {
        return refuse(OSD1_BLEND_SRC_CTRL, src, "OSD1 is not on the postblend");
    }

    // The canvas the OSD scans: known only if it is the last one written (the data registers
    // hold that one's values; the table itself cannot be read back).
    let last = canvas::last_index(g(DMC_CAV_LUT_ADDR));
    if last != w0.canvas {
        return refuse(
            DMC_CAV_LUT_ADDR,
            g(DMC_CAV_LUT_ADDR),
            "the last canvas written is not the OSD's: its entry is unknown",
        );
    }
    let (dl, dh) = (g(DMC_CAV_LUT_DATAL), g(DMC_CAV_LUT_DATAH));
    let e = canvas::decode(dl, dh);
    if e.addr != node.base {
        return refuse(
            DMC_CAV_LUT_DATAL,
            dl,
            "the OSD's canvas is not the simple-framebuffer's address",
        );
    }
    if e.stride != node.stride || e.height != node.height {
        return refuse(
            DMC_CAV_LUT_DATAH,
            dh,
            "the OSD's canvas stride or height is not the simple-framebuffer's",
        );
    }
    if e.wrap != 0 || e.block != 0 || e.endian != 0 {
        return refuse(
            DMC_CAV_LUT_DATAH,
            dh,
            "the OSD's canvas is not linear without byte swap",
        );
    }

    let intctrl = g(VENC_INTCTRL);
    if intctrl & !VENC_INTCTRL_VSYNC != 0 {
        return refuse(
            VENC_INTCTRL,
            intctrl,
            "other encoder interrupts are enabled (someone else uses them)",
        );
    }

    let pixel_khz = timing.pixel_khz();
    let coefs = [
        g(VPP_WRAP_OSD1_MATRIX_COEF00_01),
        g(VPP_WRAP_OSD1_MATRIX_COEF02_10),
        g(VPP_WRAP_OSD1_MATRIX_COEF11_12),
        g(VPP_WRAP_OSD1_MATRIX_COEF20_21),
        g(VPP_WRAP_OSD1_MATRIX_COEF22),
    ];
    Ok(Adopted {
        width: w,
        height: h,
        stride: node.stride,
        format: node.format,
        fb_base: node.base,
        canvas: w0.canvas,
        w0: w0v,
        timing,
        pixel_khz,
        refresh_mhz: pixel_khz.map(|k| timing.refresh_mhz(k)),
        intctrl,
        gate_on: g(HHI_GCLK_MPEG2) & (1 << GCLK_VPU_INTR) != 0,
        matrix: matrix::plan(coefs, g(VPP_WRAP_OSD1_MATRIX_EN_CTRL)),
    })
}

/// The bench's hand-over (BPI-M2 Pro, U-Boot 2024.07, HDMI 1280x720: the fact sheet's
/// "Measured" table), as a snapshot.
pub fn bench() -> Snapshot {
    const V: [(Reg, u32); COUNT] = [
        (VPU_VIU_VENC_MUX_CTRL, 0xA),
        (VPU_HDMI_SETTING, 0x8E),
        (ENCP_VIDEO_EN, 1),
        (ENCI_VIDEO_EN, 0),
        (ENCP_VIDEO_MAX_PXCNT, 1649),
        (ENCP_VIDEO_MAX_LNCNT, 749),
        (ENCP_VIDEO_HAVON_BEGIN, 260),
        (ENCP_VIDEO_HAVON_END, 1539),
        (ENCP_VIDEO_VAVON_BLINE, 25),
        (ENCP_VIDEO_VAVON_ELINE, 744),
        (VENC_INTCTRL, 0),
        (VENC_INTFLAG, 0x307),
        (ENCP_INFO_READ, 0x807A_02C6),
        (VIU_OSD1_CTRL_STAT, 0x052F_F001),
        (VIU_OSD1_CTRL_STAT2, 0x00EE_7FC0),
        (VIU_OSD1_BLK0_CFG_W0, 0x004E_8504),
        (VIU_OSD1_BLK0_CFG_W1, 0x04FF_0000),
        (VIU_OSD1_BLK0_CFG_W2, 0x02CF_0000),
        (VIU_OSD1_BLK0_CFG_W3, 0x04FF_0000),
        (VIU_OSD1_BLK0_CFG_W4, 0x02CF_0000),
        (VIU_OSD1_FIFO_CTRL_STAT, 0x0282_0081),
        (VPP_POSTBLEND_H_SIZE, 0x02D0_0500),
        (VPP_OUT_H_V_SIZE, 0x0500_02D0),
        (VPP_OSD1_BLD_H_SCOPE, 0x4FF),
        (VPP_OSD1_BLD_V_SCOPE, 0x2CF),
        (OSD1_BLEND_SRC_CTRL, 0x0010_0300),
        (VD1_BLEND_SRC_CTRL, 0),
        (VIU_OSD_BLEND_CTRL, 0x8F10_0001),
        (VPP_WRAP_OSD1_MATRIX_COEF00_01, 0x00BA_0273),
        (VPP_WRAP_OSD1_MATRIX_COEF02_10, 0x003F_1F9A),
        (VPP_WRAP_OSD1_MATRIX_COEF11_12, 0x1EA8_01C0),
        (VPP_WRAP_OSD1_MATRIX_COEF20_21, 0x01C0_1E6A),
        (VPP_WRAP_OSD1_MATRIX_COEF22, 0),
        (VPP_WRAP_OSD1_MATRIX_EN_CTRL, 1),
        (HHI_GCLK_MPEG2, 0xFFFF_FFFF),
        (DMC_CAV_LUT_DATAL, 0x0FF8_D800),
        (DMC_CAV_LUT_DATAH, 0x0005_A050),
        (DMC_CAV_LUT_ADDR, 0x4E),
    ];
    Snapshot::read(|r| V.iter().find(|(x, _)| *x == r).map_or(0, |&(_, v)| v))
}

/// The bench's simple-framebuffer node (`x8r8g8b8`, 1280x720, stride 5120 at 0x7FC6_C000).
pub const BENCH_NODE: FbNode = FbNode {
    base: 0x7FC6_C000,
    width: 1280,
    height: 720,
    stride: 5120,
    format: Format::Xrgb8888,
};
