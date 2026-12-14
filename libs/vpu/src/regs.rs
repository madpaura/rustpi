//! The registers the display driver touches, by block and byte offset.
//!
//! VPU registers are numbered in 32-bit words: register N is at byte offset 4 x N of the VPU
//! block (Linux `_REG(N)`; section 0 of the fact sheet). HHI offsets are bytes. The canvas block
//! is the DMC's three canvas registers (`canvas: video-lut@48`, A.4), offsets from its start.
//! The block addresses come from the device tree; [`M5`] holds the ones the BPI-M5 / M2 Pro
//! trees give (the fact sheet's), for tests and documentation.

/// A register block, named as the device tree names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// `vpu` node, first `reg` ("vpu"): VIU, VPP, VENC, OSD blend.
    Vpu,
    /// `vpu` node, second `reg` ("hhi"): clock gates.
    Hhi,
    /// The canvas table's three registers (DMC_CAV_LUT_DATAL, DATAH, ADDR).
    Canvas,
}

/// One register: its block, byte offset there, and the name the logs use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg {
    pub block: Block,
    pub off: u32,
    pub name: &'static str,
}

const fn vpu(n: u32, name: &'static str) -> Reg {
    Reg {
        block: Block::Vpu,
        off: n * 4,
        name,
    }
}

// OSD1 (A.5).
pub const VIU_OSD1_CTRL_STAT: Reg = vpu(0x1A10, "VIU_OSD1_CTRL_STAT");
pub const VIU_OSD1_BLK0_CFG_W4: Reg = vpu(0x1A13, "VIU_OSD1_BLK0_CFG_W4");
pub const VIU_OSD1_BLK0_CFG_W0: Reg = vpu(0x1A1B, "VIU_OSD1_BLK0_CFG_W0");
pub const VIU_OSD1_BLK0_CFG_W1: Reg = vpu(0x1A1C, "VIU_OSD1_BLK0_CFG_W1");
pub const VIU_OSD1_BLK0_CFG_W2: Reg = vpu(0x1A1D, "VIU_OSD1_BLK0_CFG_W2");
pub const VIU_OSD1_BLK0_CFG_W3: Reg = vpu(0x1A1E, "VIU_OSD1_BLK0_CFG_W3");
pub const VIU_OSD1_FIFO_CTRL_STAT: Reg = vpu(0x1A2B, "VIU_OSD1_FIFO_CTRL_STAT");
pub const VIU_OSD1_CTRL_STAT2: Reg = vpu(0x1A2D, "VIU_OSD1_CTRL_STAT2");
/// Bit 28: OSD1's pixels are premultiplied, for the OSD blend core (vendor `osd_setting_order`,
/// which sets it for a premultiplied layer unless the blend core is bypassed).
pub const VIU_OSD1_MALI_UNPACK_CTRL: Reg = vpu(0x1A2F, "VIU_OSD1_MALI_UNPACK_CTRL");

// Encoders and the vertical-sync interrupt (A.3 step 4, A.7, A.13).
pub const ENCI_VIDEO_EN: Reg = vpu(0x1B57, "ENCI_VIDEO_EN");
pub const VENC_INTCTRL: Reg = vpu(0x1B6E, "VENC_INTCTRL");
pub const VENC_INTFLAG: Reg = vpu(0x1B6F, "VENC_INTFLAG");
pub const ENCP_VIDEO_EN: Reg = vpu(0x1B80, "ENCP_VIDEO_EN");
pub const ENCP_VIDEO_MAX_PXCNT: Reg = vpu(0x1B97, "ENCP_VIDEO_MAX_PXCNT");
pub const ENCP_VIDEO_HAVON_END: Reg = vpu(0x1BA3, "ENCP_VIDEO_HAVON_END");
pub const ENCP_VIDEO_HAVON_BEGIN: Reg = vpu(0x1BA4, "ENCP_VIDEO_HAVON_BEGIN");
pub const ENCP_VIDEO_VAVON_BLINE: Reg = vpu(0x1BA6, "ENCP_VIDEO_VAVON_BLINE");
pub const ENCP_VIDEO_MAX_LNCNT: Reg = vpu(0x1BAE, "ENCP_VIDEO_MAX_LNCNT");
pub const ENCP_VIDEO_VAVON_ELINE: Reg = vpu(0x1BAF, "ENCP_VIDEO_VAVON_ELINE");
pub const VPU_VIU_VENC_MUX_CTRL: Reg = vpu(0x271A, "VPU_VIU_VENC_MUX_CTRL");
pub const VPU_HDMI_SETTING: Reg = vpu(0x271B, "VPU_HDMI_SETTING");
/// The encoder's live scan position (measured on the bench): bits 28:16 line, 12:0 pixel.
pub const ENCP_INFO_READ: Reg = vpu(0x271D, "ENCP_INFO_READ");

// VPP and the G12A blend path (A.6).
pub const VPP_POSTBLEND_H_SIZE: Reg = vpu(0x1D21, "VPP_POSTBLEND_H_SIZE");
pub const VPP_OUT_H_V_SIZE: Reg = vpu(0x1DA5, "VPP_OUT_H_V_SIZE");
pub const VPP_OSD1_BLD_H_SCOPE: Reg = vpu(0x1DF5, "VPP_OSD1_BLD_H_SCOPE");
pub const VPP_OSD1_BLD_V_SCOPE: Reg = vpu(0x1DF6, "VPP_OSD1_BLD_V_SCOPE");
pub const VD1_BLEND_SRC_CTRL: Reg = vpu(0x1DFB, "VD1_BLEND_SRC_CTRL");
pub const OSD1_BLEND_SRC_CTRL: Reg = vpu(0x1DFD, "OSD1_BLEND_SRC_CTRL");
pub const VIU_OSD_BLEND_CTRL: Reg = vpu(0x39B0, "VIU_OSD_BLEND_CTRL");
pub const VIU_OSD_BLEND_DUMMY_DATA0: Reg = vpu(0x39B9, "VIU_OSD_BLEND_DUMMY_DATA0");
pub const VIU_OSD_BLEND_DUMMY_ALPHA: Reg = vpu(0x39BA, "VIU_OSD_BLEND_DUMMY_ALPHA");
pub const VIU_OSD_BLEND_BLEND0_SIZE: Reg = vpu(0x39BB, "VIU_OSD_BLEND_BLEND0_SIZE");
pub const VIU_OSD_BLEND_BLEND1_SIZE: Reg = vpu(0x39BC, "VIU_OSD_BLEND_BLEND1_SIZE");
/// The OSD blend core's scan position (read only; measured not to move while OSD1 bypasses
/// the core, U-Boot's routing).
pub const VIU_OSD_BLEND_RO_CURRENT_XY: Reg = vpu(0x39BF, "VIU_OSD_BLEND_RO_CURRENT_XY");
/// Vendor (`set_blend_reg`): bit 0 OSD1 "alpha divide" (the blend output's premultiplied colour
/// divided by its alpha before the VPP), bit 12 the same for OSD2, bits 5:4 and 17:16 = 3.
pub const VIU_OSD_BLEND_CTRL1: Reg = vpu(0x39C0, "VIU_OSD_BLEND_CTRL1");

// The OSD's RGB to YUV matrix (A.3 step 3, A.13, A.15, measured).
pub const VPP_WRAP_OSD1_MATRIX_COEF00_01: Reg = vpu(0x3D60, "VPP_WRAP_OSD1_MATRIX_COEF00_01");
pub const VPP_WRAP_OSD1_MATRIX_COEF02_10: Reg = vpu(0x3D61, "VPP_WRAP_OSD1_MATRIX_COEF02_10");
pub const VPP_WRAP_OSD1_MATRIX_COEF11_12: Reg = vpu(0x3D62, "VPP_WRAP_OSD1_MATRIX_COEF11_12");
pub const VPP_WRAP_OSD1_MATRIX_COEF20_21: Reg = vpu(0x3D63, "VPP_WRAP_OSD1_MATRIX_COEF20_21");
pub const VPP_WRAP_OSD1_MATRIX_COEF22: Reg = vpu(0x3D64, "VPP_WRAP_OSD1_MATRIX_COEF22");
pub const VPP_WRAP_OSD1_MATRIX_EN_CTRL: Reg = vpu(0x3D6D, "VPP_WRAP_OSD1_MATRIX_EN_CTRL");

// The video plane VD1 (A.11). Its interface registers moved on G12A/SM1: the GXBB numbers of
// Linux's `meson_registers.h` plus 0x17B0 (`MESON_G12A_VIU_OFFSET` = 0x5EC0 bytes).
pub const VD1_AFBCD0_MISC_CTRL: Reg = vpu(0x1A0A, "VD1_AFBCD0_MISC_CTRL");
pub const AFBC_ENABLE: Reg = vpu(0x1AE0, "AFBC_ENABLE");
pub const VD1_IF0_GEN_REG: Reg = vpu(0x3200, "VD1_IF0_GEN_REG");
pub const VD1_IF0_CANVAS0: Reg = vpu(0x3201, "VD1_IF0_CANVAS0");
pub const VD1_IF0_CANVAS1: Reg = vpu(0x3202, "VD1_IF0_CANVAS1");
pub const VD1_IF0_LUMA_X0: Reg = vpu(0x3203, "VD1_IF0_LUMA_X0");
pub const VD1_IF0_LUMA_Y0: Reg = vpu(0x3204, "VD1_IF0_LUMA_Y0");
pub const VD1_IF0_CHROMA_X0: Reg = vpu(0x3205, "VD1_IF0_CHROMA_X0");
pub const VD1_IF0_CHROMA_Y0: Reg = vpu(0x3206, "VD1_IF0_CHROMA_Y0");
pub const VD1_IF0_LUMA_X1: Reg = vpu(0x3207, "VD1_IF0_LUMA_X1");
pub const VD1_IF0_LUMA_Y1: Reg = vpu(0x3208, "VD1_IF0_LUMA_Y1");
pub const VD1_IF0_CHROMA_X1: Reg = vpu(0x3209, "VD1_IF0_CHROMA_X1");
pub const VD1_IF0_CHROMA_Y1: Reg = vpu(0x320A, "VD1_IF0_CHROMA_Y1");
pub const VD1_IF0_RPT_LOOP: Reg = vpu(0x320B, "VD1_IF0_RPT_LOOP");
pub const VD1_IF0_LUMA0_RPT_PAT: Reg = vpu(0x320C, "VD1_IF0_LUMA0_RPT_PAT");
pub const VD1_IF0_CHROMA0_RPT_PAT: Reg = vpu(0x320D, "VD1_IF0_CHROMA0_RPT_PAT");
pub const VD1_IF0_LUMA1_RPT_PAT: Reg = vpu(0x320E, "VD1_IF0_LUMA1_RPT_PAT");
pub const VD1_IF0_CHROMA1_RPT_PAT: Reg = vpu(0x320F, "VD1_IF0_CHROMA1_RPT_PAT");
pub const VD1_IF0_LUMA_PSEL: Reg = vpu(0x3210, "VD1_IF0_LUMA_PSEL");
pub const VD1_IF0_CHROMA_PSEL: Reg = vpu(0x3211, "VD1_IF0_CHROMA_PSEL");
pub const VIU_VD1_FMT_CTRL: Reg = vpu(0x3218, "VIU_VD1_FMT_CTRL");
pub const VIU_VD1_FMT_W: Reg = vpu(0x3219, "VIU_VD1_FMT_W");
pub const VD1_IF0_RANGE_MAP_Y: Reg = vpu(0x321A, "VD1_IF0_RANGE_MAP_Y");
pub const VD1_IF0_RANGE_MAP_CB: Reg = vpu(0x321B, "VD1_IF0_RANGE_MAP_CB");
pub const VD1_IF0_RANGE_MAP_CR: Reg = vpu(0x321C, "VD1_IF0_RANGE_MAP_CR");
pub const VD1_IF0_GEN_REG2: Reg = vpu(0x321D, "VD1_IF0_GEN_REG2");

// The VPP's video scaler and the VD1 postblend window (A.11).
pub const VPP_LINE_IN_LENGTH: Reg = vpu(0x1D01, "VPP_LINE_IN_LENGTH");
pub const VPP_PIC_IN_HEIGHT: Reg = vpu(0x1D02, "VPP_PIC_IN_HEIGHT");
pub const VPP_SCALE_COEF_IDX: Reg = vpu(0x1D03, "VPP_SCALE_COEF_IDX");
pub const VPP_VSC_REGION12_STARTP: Reg = vpu(0x1D05, "VPP_VSC_REGION12_STARTP");
pub const VPP_VSC_REGION34_STARTP: Reg = vpu(0x1D06, "VPP_VSC_REGION34_STARTP");
pub const VPP_VSC_REGION4_ENDP: Reg = vpu(0x1D07, "VPP_VSC_REGION4_ENDP");
pub const VPP_VSC_START_PHASE_STEP: Reg = vpu(0x1D08, "VPP_VSC_START_PHASE_STEP");
pub const VPP_VSC_PHASE_CTRL: Reg = vpu(0x1D0D, "VPP_VSC_PHASE_CTRL");
pub const VPP_VSC_INI_PHASE: Reg = vpu(0x1D0E, "VPP_VSC_INI_PHASE");
pub const VPP_HSC_REGION12_STARTP: Reg = vpu(0x1D10, "VPP_HSC_REGION12_STARTP");
pub const VPP_HSC_REGION34_STARTP: Reg = vpu(0x1D11, "VPP_HSC_REGION34_STARTP");
pub const VPP_HSC_REGION4_ENDP: Reg = vpu(0x1D12, "VPP_HSC_REGION4_ENDP");
pub const VPP_HSC_START_PHASE_STEP: Reg = vpu(0x1D13, "VPP_HSC_START_PHASE_STEP");
pub const VPP_HSC_REGION1_PHASE_SLOPE: Reg = vpu(0x1D15, "VPP_HSC_REGION1_PHASE_SLOPE");
pub const VPP_HSC_REGION3_PHASE_SLOPE: Reg = vpu(0x1D16, "VPP_HSC_REGION3_PHASE_SLOPE");
pub const VPP_HSC_PHASE_CTRL: Reg = vpu(0x1D18, "VPP_HSC_PHASE_CTRL");
pub const VPP_SC_MISC: Reg = vpu(0x1D19, "VPP_SC_MISC");
pub const VPP_POSTBLEND_VD1_H_START_END: Reg = vpu(0x1D1C, "VPP_POSTBLEND_VD1_H_START_END");
pub const VPP_POSTBLEND_VD1_V_START_END: Reg = vpu(0x1D1D, "VPP_POSTBLEND_VD1_V_START_END");
pub const VPP_BLEND_VD2_H_START_END: Reg = vpu(0x1D1E, "VPP_BLEND_VD2_H_START_END");
pub const VPP_BLEND_VD2_V_START_END: Reg = vpu(0x1D1F, "VPP_BLEND_VD2_V_START_END");
pub const VPP_PREBLEND_H_SIZE: Reg = vpu(0x1D20, "VPP_PREBLEND_H_SIZE");

// VD1's own colour matrix on G12A/SM1 (YUV in, YUV out), laid out as the OSD's wrap matrix
// below: pre-offsets, 3x3 coefficients, offsets, enable. Vendor register map only (no mainline
// user; the fact sheet's "Not verified"): touched only for BT.601 pictures.
pub const VPP_VD1_MATRIX_COEF00_01: Reg = vpu(0x3290, "VPP_VD1_MATRIX_COEF00_01");
pub const VPP_VD1_MATRIX_COEF02_10: Reg = vpu(0x3291, "VPP_VD1_MATRIX_COEF02_10");
pub const VPP_VD1_MATRIX_COEF11_12: Reg = vpu(0x3292, "VPP_VD1_MATRIX_COEF11_12");
pub const VPP_VD1_MATRIX_COEF20_21: Reg = vpu(0x3293, "VPP_VD1_MATRIX_COEF20_21");
pub const VPP_VD1_MATRIX_COEF22: Reg = vpu(0x3294, "VPP_VD1_MATRIX_COEF22");
pub const VPP_VD1_MATRIX_OFFSET0_1: Reg = vpu(0x3299, "VPP_VD1_MATRIX_OFFSET0_1");
pub const VPP_VD1_MATRIX_OFFSET2: Reg = vpu(0x329A, "VPP_VD1_MATRIX_OFFSET2");
pub const VPP_VD1_MATRIX_PRE_OFFSET0_1: Reg = vpu(0x329B, "VPP_VD1_MATRIX_PRE_OFFSET0_1");
pub const VPP_VD1_MATRIX_PRE_OFFSET2: Reg = vpu(0x329C, "VPP_VD1_MATRIX_PRE_OFFSET2");
pub const VPP_VD1_MATRIX_EN_CTRL: Reg = vpu(0x329D, "VPP_VD1_MATRIX_EN_CTRL");

/// The five coefficient registers, in order.
pub const MATRIX_COEFS: [Reg; 5] = [
    VPP_WRAP_OSD1_MATRIX_COEF00_01,
    VPP_WRAP_OSD1_MATRIX_COEF02_10,
    VPP_WRAP_OSD1_MATRIX_COEF11_12,
    VPP_WRAP_OSD1_MATRIX_COEF20_21,
    VPP_WRAP_OSD1_MATRIX_COEF22,
];

/// HHI_GCLK_MPEG2: bit [`GCLK_VPU_INTR`] gates the vertical-sync interrupt (`vpu_intr`, A.7).
pub const HHI_GCLK_MPEG2: Reg = Reg {
    block: Block::Hhi,
    off: 0x148,
    name: "HHI_GCLK_MPEG2",
};
pub const GCLK_VPU_INTR: u32 = 25;

// The canvas table's registers (A.4), from the start of the canvas block.
pub const DMC_CAV_LUT_DATAL: Reg = Reg {
    block: Block::Canvas,
    off: 0,
    name: "DMC_CAV_LUT_DATAL",
};
pub const DMC_CAV_LUT_DATAH: Reg = Reg {
    block: Block::Canvas,
    off: 4,
    name: "DMC_CAV_LUT_DATAH",
};
pub const DMC_CAV_LUT_ADDR: Reg = Reg {
    block: Block::Canvas,
    off: 8,
    name: "DMC_CAV_LUT_ADDR",
};

/// Bytes of each block the driver needs mapped (the highest offset used, plus one register).
pub const VPU_SPAN: u64 = VPP_WRAP_OSD1_MATRIX_EN_CTRL.off as u64 + 4;
pub const HHI_SPAN: u64 = HHI_GCLK_MPEG2.off as u64 + 4;
pub const CANVAS_SPAN: u64 = DMC_CAV_LUT_ADDR.off as u64 + 4;

/// VENC_INTCTRL value enabling the vertical-sync interrupt: the ENCI line-reset bit, which
/// Linux uses for every output but MIPI-DSI (A.7).
pub const VENC_INTCTRL_VSYNC: u32 = 1 << 1;

/// Physical addresses of the three blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bases {
    pub vpu: u64,
    pub hhi: u64,
    pub canvas: u64,
}

impl Bases {
    /// The physical address of `r`.
    pub const fn pa(&self, r: Reg) -> u64 {
        let base = match r.block {
            Block::Vpu => self.vpu,
            Block::Hhi => self.hhi,
            Block::Canvas => self.canvas,
        };
        base + r.off as u64
    }
}

/// The blocks on the BPI-M5 / M2 Pro (section 0): VPU 0xFF90_0000, HHI 0xFF63_C000, canvas
/// 0xFF63_8048.
pub const M5: Bases = Bases {
    vpu: 0xFF90_0000,
    hhi: 0xFF63_C000,
    canvas: 0xFF63_8048,
};
