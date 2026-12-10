//! The video plane VD1 (A.11): one NV12 picture, cropped and scaled by the VPP into a rectangle
//! under the desktop's OSD1, which then blends over it with its pixels' alpha.
//!
//! Everything here is arithmetic: the canvas entries of the two planes, the scaler's ratios,
//! phases and windows (Linux `meson_overlay_setup_scaler_params`, with the crop on the right
//! axes), the register words in Linux's order, the registers saved before the plane is first
//! used and the writes that put them back. The driver applies a [`Writes`] list in the
//! vertical-sync interrupt, so a change is never seen half-made.
//!
//! * [`plan`]: a [`Picture`] (addresses, pitches, crop, destination, colours) checked against
//!   the screen, with its scaler and canvas words.
//! * [`update`]: what to write to go from one plan (or none) to the next: only the two canvas
//!   entries when the [`Layout`] is the same (a new picture every frame), else the whole set,
//!   with `VD1_BLEND_SRC_CTRL` last (the plane appears only once everything else is in place).
//! * [`Saved`] / [`restore`]: the registers as found and the writes that restore them,
//!   `VD1_BLEND_SRC_CTRL` first (the plane disappears before anything else changes).
//! * [`bench`]: the driver's self-test (`vpu=video`): the test pictures and the stages.
//!
//! Colours: VD1's YUV enters the postblend unconverted, where the OSD's RGB arrives converted
//! to BT.709 limited range (A.11). A BT.709 limited picture needs nothing; a BT.601 one goes
//! through VD1's own matrix ([`BT601_TO_709`], registers from the vendor's map only).
//!
//! Canvas indices: [`LUMA_CANVAS`] and [`CHROMA_CANVAS`], in the display's range `0x00..=0x7F`;
//! `0x80..=0xFF` belong to the video decoder and are never written here.

use crate::canvas::{self, CanvasError, Entry};
use crate::flip::Rect;
use crate::regs::*;

/// The canvas of the luma plane.
pub const LUMA_CANVAS: u8 = 0x50;
/// The canvas of the interleaved chroma plane.
pub const CHROMA_CANVAS: u8 = 0x51;
/// The first canvas index of the video decoder's range (never written by the display).
pub const DECODER_CANVAS_FIRST: u8 = 0x80;

/// Byte swap of YUV canvases: 64-bit, which makes the memory layout standard NV12 (A.4).
pub const YUV_ENDIAN: u32 = 7;

/// VD1_IF0_GEN_REG for NV12: urgent chroma (28) and luma (27), hold lines 9 (24:19), chroma
/// repeats its last line (6), separate planes (1), enable (0).
pub const GEN_REG_NV12: u32 = 0x1848_0043;
/// VD1_IF0_GEN_REG2: colour map 1 (NV12: Cb first).
pub const GEN_REG2_NV12: u32 = 1;
/// VIU_VD1_FMT_CTRL for 4:2:0: horizontal ratio 1 (/2), horizontal format enable, initial
/// phase 12, phase step 8 (/4), vertical format enable.
pub const FMT_CTRL_420: u32 = 0x0031_0C11;
/// VPP_SC_MISC with the VD scaler on: bank lengths 4/4, scaler out (15), top (16),
/// horizontal (17), vertical (18). U-Boot leaves 0x8404 (the same banks, scaler off).
pub const SC_MISC_ON: u32 = 0x0007_8404;
pub const HSC_PHASE_CTRL: u32 = 0x0024_0000;
/// VPP_VSC_PHASE_CTRL without the repeat code.
pub const VSC_PHASE_CTRL_BASE: u32 = 0x2400;
/// Linux writes VPP_SCALE_COEF_IDX = 0x42 last (meaning not documented).
pub const SCALE_COEF_IDX_LAST: u32 = 0x42;
/// VD1_BLEND_SRC_CTRL: preblend and postblend source VD1, both premultiplied flags.
pub const BLEND_SRC_VD1: u32 = 0x0001_0111;
/// The vertical repeat/skip codes by number of whole input lines skipped (Linux `skip_tab`).
pub const REPEAT_CODES: [u32; 6] = [0x24, 0x04, 0x68, 0x48, 0x28, 0x08];

/// VIU_OSD1_CTRL_STAT bits 20:12: the global alpha (9 bits, 0x100 opaque; U-Boot leaves 0xFF,
/// which lets 1/256 of the video through the desktop once the plane is under it).
pub const OSD_GLOBAL_ALPHA: u32 = 0x1FF << 12;
pub const OSD_GLOBAL_ALPHA_OPAQUE: u32 = 0x100 << 12;
/// VIU_OSD1_CTRL_STAT2 bit 14: the pixels' alpha replaced (cleared while video shows).
pub const OSD_ALPHA_REPLACE: u32 = 1 << 14;
/// OSD1_BLEND_SRC_CTRL bit 16: the postblend takes OSD1 as premultiplied (vendor).
pub const OSD_POSTBLEND_PREMULT: u32 = 1 << 16;
/// VIU_OSD1_CTRL_STAT bit 21: OSD1 on (the bench test's last stage clears it).
pub const OSD_ENABLE: u32 = 1 << 21;
/// VPP_VD1_MATRIX_EN_CTRL bit 0.
pub const MATRIX_ENABLE: u32 = 1;

/// Largest picture and screen side the register fields hold comfortably (12-bit screen fields).
pub const MAX_SIDE: u32 = 4096;
/// Linux's scale limits: at most 5 times larger or smaller in each direction.
pub const MAX_SCALE: u32 = 5;

/// The colour matrix of the picture (limited range either way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colour {
    Bt601,
    Bt709,
}

/// One NV12 picture: the luma plane (`width x height` bytes, rows `luma_pitch` apart) and the
/// interleaved chroma plane (`width x height / 2` bytes: Cb, Cr pairs), by physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub luma: u64,
    pub luma_pitch: u32,
    pub chroma: u64,
    pub chroma_pitch: u32,
    pub width: u32,
    pub height: u32,
    /// The part shown (even position and size) and where on the screen it goes, scaled.
    pub crop: Rect,
    pub dst: Rect,
    pub colour: Colour,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoError {
    /// Picture size zero, odd, above [`MAX_SIDE`], or a pitch below the width.
    Size,
    /// The crop is empty, odd, or not inside the picture.
    Crop,
    /// The destination is empty or not inside the screen (or the screen is too large).
    Destination,
    /// More than [`MAX_SCALE`] times larger or smaller.
    Scale,
    /// A plane's address or pitch does not fit a canvas entry (below 4 GiB, 8-byte aligned,
    /// pitch a multiple of 8 up to 32 760).
    Canvas(CanvasError),
}

/// The scaler's numbers (A.11 "The scaler"), in source pixels/lines and screen pixels/lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scaler {
    /// Input per output step, 18 fractional bits (1.0 = 0x4_0000).
    pub ratio_x: u32,
    pub ratio_y: u32,
    /// Initial vertical phase (8 bits) and repeat/skip code.
    pub phase: u32,
    pub repeat: u32,
    /// First and last source pixel and line read (crop included).
    pub hd_start: u32,
    pub hd_end: u32,
    pub vd_start: u32,
    pub vd_end: u32,
    /// First and last screen pixel and line written.
    pub hsc_start: u32,
    pub hsc_end: u32,
    pub vsc_start: u32,
    pub vsc_end: u32,
    /// Source lines (the crop's height).
    pub h_in: u32,
}

/// Linux `meson_overlay_get_vertical_phase` for progressive output: `(phase, repeat code)`.
pub fn vertical_phase(ratio_y: u32) -> (u32, u32) {
    let offset_out = if ratio_y > 1 << 18 { ratio_y >> 10 } else { 0 };
    let mut skip = offset_out / 1024;
    let mut phase = (offset_out - skip * 1024) >> 2;
    if phase > 0x100 {
        skip += 1;
    }
    phase &= 0xFF;
    (phase, REPEAT_CODES[skip.min(5) as usize])
}

/// One axis: `(first source, last source, first screen, last screen)` for `n_in` source
/// samples scaled by `ratio` into `pos..pos + len` of a screen `screen` long (Linux's
/// centring: the scaled picture is centred on the destination, its first sample at
/// `pos + len / 2 - n_in / 2 / ratio`).
fn axis(pos: u32, len: u32, n_in: u32, ratio: u32, screen: u32) -> (u32, u32, u32, u32) {
    let (pos, len, n_in, ratio, screen) = (
        pos as i64,
        len as i64,
        n_in as i64,
        ratio as i64,
        screen as i64,
    );
    let start = pos + len / 2 - (n_in << 17) / ratio;
    let end = (n_in << 18) / ratio + start - 1;
    let d_start = if start < pos {
        ((pos - start) * ratio) >> 18
    } else {
        0
    };
    let visible = (pos + len - 1).min(screen - 1) - pos + 1;
    let d_end = (d_start + ((visible * ratio) >> 18)).min(n_in - 1);
    let sc_start = start.max(pos).max(0);
    let sc_end = end.min(screen - 1).min(pos + len - 1);
    (
        d_start as u32,
        d_end.max(d_start) as u32,
        sc_start as u32,
        sc_end.max(sc_start) as u32,
    )
}

/// The scaler for `crop` (source pixels) shown in `dst` on a `screen_w x screen_h` screen.
pub fn scaler(crop: Rect, dst: Rect, screen_w: u32, screen_h: u32) -> Result<Scaler, VideoError> {
    if screen_w == 0 || screen_h == 0 || screen_w > MAX_SIDE || screen_h > MAX_SIDE {
        return Err(VideoError::Destination);
    }
    if dst.is_empty() || dst.right() > screen_w || dst.bottom() > screen_h {
        return Err(VideoError::Destination);
    }
    if crop.is_empty() {
        return Err(VideoError::Crop);
    }
    let fits = |n_in: u32, out: u32| out * MAX_SCALE >= n_in && out <= n_in * MAX_SCALE;
    if !fits(crop.w, dst.w) || !fits(crop.h, dst.h) {
        return Err(VideoError::Scale);
    }
    let ratio_x = ((crop.w as u64) << 18).div_ceil(dst.w as u64) as u32;
    let ratio_y = (((crop.h as u64) << 18) / dst.h as u64) as u32;
    let (phase, repeat) = vertical_phase(ratio_y);
    let (vd_start, vd_end, vsc_start, vsc_end) = axis(dst.y, dst.h, crop.h, ratio_y, screen_h);
    let (hd_start, hd_end, hsc_start, hsc_end) = axis(dst.x, dst.w, crop.w, ratio_x, screen_w);
    Ok(Scaler {
        ratio_x,
        ratio_y,
        phase,
        repeat,
        hd_start: hd_start + crop.x,
        hd_end: hd_end + crop.x,
        vd_start: vd_start + crop.y,
        vd_end: vd_end + crop.y,
        hsc_start,
        hsc_end,
        vsc_start,
        vsc_end,
        h_in: crop.h,
    })
}

/// Everything about a plan but the planes' addresses: two plans with the same layout differ
/// only in their canvas entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub luma_pitch: u32,
    pub chroma_pitch: u32,
    pub crop: Rect,
    pub dst: Rect,
    pub screen: (u32, u32),
    pub colour: Colour,
    /// OSD1 marked premultiplied for the postblend ([`OSD_POSTBLEND_PREMULT`]).
    pub premult: bool,
}

/// A checked picture: its layout, scaler and the canvas words `(DATAL, DATAH)` of its planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub layout: Layout,
    pub scaler: Scaler,
    pub luma: (u32, u32),
    pub chroma: (u32, u32),
}

/// Checks `p` against a `screen` and works out its registers.
pub fn plan(p: &Picture, screen: (u32, u32), premult: bool) -> Result<Plan, VideoError> {
    let (w, h) = (p.width, p.height);
    let even = |v: u32| v.is_multiple_of(2);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || !even(w) || !even(h) {
        return Err(VideoError::Size);
    }
    if p.luma_pitch < w || p.chroma_pitch < w {
        return Err(VideoError::Size);
    }
    let c = p.crop;
    if c.is_empty()
        || !(even(c.x) && even(c.y) && even(c.w) && even(c.h))
        || c.right() > w
        || c.bottom() > h
    {
        return Err(VideoError::Crop);
    }
    let scaler = scaler(c, p.dst, screen.0, screen.1)?;
    let entry = |addr, stride, height| {
        canvas::encode(&Entry {
            addr,
            stride,
            height,
            wrap: 0,
            block: 0,
            endian: YUV_ENDIAN,
        })
        .map_err(VideoError::Canvas)
    };
    let luma = entry(p.luma, p.luma_pitch, h)?;
    let chroma = entry(p.chroma, p.chroma_pitch, h / 2)?;
    Ok(Plan {
        layout: Layout {
            width: w,
            height: h,
            luma_pitch: p.luma_pitch,
            chroma_pitch: p.chroma_pitch,
            crop: c,
            dst: p.dst,
            screen,
            colour: p.colour,
            premult,
        },
        scaler,
        luma,
        chroma,
    })
}

/// One register access of a list the driver applies (under its state lock, in the interrupt).
///
/// There are no read-modify-writes: registers shared with the desktop's OSD1 are written whole,
/// from the values [`Saved`] read in thread context. On the bench `VIU_OSD1_CTRL_STAT` bit 21
/// (OSD1's enable) reads 0 during the vertical blanking (so in the vertical-sync interrupt) and 1
/// during the active picture, whatever was written: a read-modify-write in the interrupt switched
/// OSD1 off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// Write the value.
    Set(Reg, u32),
    /// Program canvas `index` (DATAL, DATAH, ADDR, then DATAH read back: one transaction).
    Canvas { index: u8, datal: u32, datah: u32 },
}

/// Longest list (the whole set with a BT.601 matrix, or a full restore).
pub const MAX_WRITES: usize = 72;

/// A fixed-capacity list of [`Write`]s (no allocation: built and applied in the interrupt).
#[derive(Clone, Copy, Debug)]
pub struct Writes {
    list: [Write; MAX_WRITES],
    n: usize,
}

impl Default for Writes {
    fn default() -> Self {
        Self::new()
    }
}

impl Writes {
    pub const fn new() -> Writes {
        Writes {
            list: [Write::Set(VD1_BLEND_SRC_CTRL, 0); MAX_WRITES],
            n: 0,
        }
    }

    /// Appends `w`. The lists built here are at most [`MAX_WRITES`] long (tested); a push past
    /// that is dropped rather than panicking in an interrupt.
    pub fn push(&mut self, w: Write) {
        if self.n < MAX_WRITES {
            self.list[self.n] = w;
            self.n += 1;
        }
    }

    pub fn as_slice(&self) -> &[Write] {
        &self.list[..self.n]
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
}

/// The two canvas writes of `p` (chroma first, as Linux).
pub const fn canvases(p: &Plan) -> [Write; 2] {
    [
        Write::Canvas {
            index: CHROMA_CANVAS,
            datal: p.chroma.0,
            datah: p.chroma.1,
        },
        Write::Canvas {
            index: LUMA_CANVAS,
            datal: p.luma.0,
            datah: p.luma.1,
        },
    ]
}

/// VD1's matrix from BT.601 to BT.709, both limited range, in the layout of the OSD's wrap
/// matrix (`trunc((a * 2048 + 1) / 2)`, 13-bit two's complement in 1/1024 units): pre-offsets
/// -64, -512, -512 and offsets 64, 512, 512 (10-bit), rows Y, Cb, Cr of
/// `[1, -0.115550, -0.207938; 0, 1.018640, 0.114618; 0, 0.075050, 1.025327]`.
pub const BT601_TO_709: [(Reg, u32); 9] = [
    (VPP_VD1_MATRIX_PRE_OFFSET0_1, 0x0FC0_0E00),
    (VPP_VD1_MATRIX_PRE_OFFSET2, 0x0E00),
    (VPP_VD1_MATRIX_COEF00_01, 0x0400_1F8B),
    (VPP_VD1_MATRIX_COEF02_10, 0x1F2C_0000),
    (VPP_VD1_MATRIX_COEF11_12, 0x0413_0075),
    (VPP_VD1_MATRIX_COEF20_21, 0x0000_004D),
    (VPP_VD1_MATRIX_COEF22, 0x041A),
    (VPP_VD1_MATRIX_OFFSET0_1, 0x0040_0200),
    (VPP_VD1_MATRIX_OFFSET2, 0x0200),
];

/// The registers the plane writes, saved before its first use, in the order they are restored
/// after [`VD1_BLEND_SRC_CTRL`] (which goes first).
pub const SAVED: [Reg; 52] = [
    VD1_BLEND_SRC_CTRL,
    VIU_OSD1_CTRL_STAT,
    VIU_OSD1_CTRL_STAT2,
    OSD1_BLEND_SRC_CTRL,
    VD1_IF0_GEN_REG,
    VD1_IF0_GEN_REG2,
    VIU_VD1_FMT_CTRL,
    VIU_VD1_FMT_W,
    VD1_IF0_CANVAS0,
    VD1_IF0_CANVAS1,
    VD1_IF0_LUMA_X0,
    VD1_IF0_LUMA_X1,
    VD1_IF0_LUMA_Y0,
    VD1_IF0_LUMA_Y1,
    VD1_IF0_CHROMA_X0,
    VD1_IF0_CHROMA_X1,
    VD1_IF0_CHROMA_Y0,
    VD1_IF0_CHROMA_Y1,
    VD1_IF0_RPT_LOOP,
    VD1_IF0_LUMA0_RPT_PAT,
    VD1_IF0_CHROMA0_RPT_PAT,
    VD1_IF0_LUMA1_RPT_PAT,
    VD1_IF0_CHROMA1_RPT_PAT,
    VD1_IF0_LUMA_PSEL,
    VD1_IF0_CHROMA_PSEL,
    VD1_IF0_RANGE_MAP_Y,
    VD1_IF0_RANGE_MAP_CB,
    VD1_IF0_RANGE_MAP_CR,
    AFBC_ENABLE,
    VD1_AFBCD0_MISC_CTRL,
    VPP_SC_MISC,
    VPP_PIC_IN_HEIGHT,
    VPP_POSTBLEND_VD1_H_START_END,
    VPP_POSTBLEND_VD1_V_START_END,
    VPP_BLEND_VD2_H_START_END,
    VPP_BLEND_VD2_V_START_END,
    VPP_HSC_REGION12_STARTP,
    VPP_HSC_REGION34_STARTP,
    VPP_HSC_REGION4_ENDP,
    VPP_HSC_START_PHASE_STEP,
    VPP_HSC_REGION1_PHASE_SLOPE,
    VPP_HSC_REGION3_PHASE_SLOPE,
    VPP_LINE_IN_LENGTH,
    VPP_PREBLEND_H_SIZE,
    VPP_VSC_REGION12_STARTP,
    VPP_VSC_REGION34_STARTP,
    VPP_VSC_REGION4_ENDP,
    VPP_VSC_START_PHASE_STEP,
    VPP_VSC_INI_PHASE,
    VPP_VSC_PHASE_CTRL,
    VPP_HSC_PHASE_CTRL,
    VPP_SCALE_COEF_IDX,
];

/// VD1's matrix registers, saved with the others but restored only when a BT.601 picture
/// changed them (the enable bit alone for `EN_CTRL`).
pub const SAVED_MATRIX: [Reg; 10] = [
    VPP_VD1_MATRIX_PRE_OFFSET0_1,
    VPP_VD1_MATRIX_PRE_OFFSET2,
    VPP_VD1_MATRIX_COEF00_01,
    VPP_VD1_MATRIX_COEF02_10,
    VPP_VD1_MATRIX_COEF11_12,
    VPP_VD1_MATRIX_COEF20_21,
    VPP_VD1_MATRIX_COEF22,
    VPP_VD1_MATRIX_OFFSET0_1,
    VPP_VD1_MATRIX_OFFSET2,
    VPP_VD1_MATRIX_EN_CTRL,
];
/// The desktop's registers the plane changes, and the bits it changes (the rest is written as
/// found; some of it is status that reads differently from read to read).
pub const RMW: [(Reg, u32); 3] = [
    (VIU_OSD1_CTRL_STAT, OSD_GLOBAL_ALPHA),
    (VIU_OSD1_CTRL_STAT2, OSD_ALPHA_REPLACE),
    (OSD1_BLEND_SRC_CTRL, OSD_POSTBLEND_PREMULT),
];

fn is_matrix(r: Reg) -> bool {
    (VPP_VD1_MATRIX_COEF00_01.off..=VPP_VD1_MATRIX_EN_CTRL.off).contains(&r.off)
        && r.block == Block::Vpu
}

/// The registers as found before the plane was first used: the values of [`SAVED`] and
/// [`SAVED_MATRIX`], in order (a quarter of a kilobyte: it is copied around freely).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub values: [u32; SAVED.len()],
    pub matrix: [u32; SAVED_MATRIX.len()],
}

impl Saved {
    /// Reads every saved register once with `read` ([`SAVED`], then [`SAVED_MATRIX`]).
    pub fn read(mut read: impl FnMut(Reg) -> u32) -> Saved {
        let mut values = [0; SAVED.len()];
        for (slot, r) in values.iter_mut().zip(SAVED.iter()) {
            *slot = read(*r);
        }
        let mut matrix = [0; SAVED_MATRIX.len()];
        for (slot, r) in matrix.iter_mut().zip(SAVED_MATRIX.iter()) {
            *slot = read(*r);
        }
        Saved { values, matrix }
    }

    /// The value found in `r` (0 for a register not saved).
    pub fn get(&self, r: Reg) -> u32 {
        self.all().find(|(x, _)| *x == r).map_or(0, |(_, v)| v)
    }

    /// Every saved register with the value found.
    pub fn all(&self) -> impl Iterator<Item = (Reg, u32)> + '_ {
        SAVED
            .iter()
            .copied()
            .zip(self.values.iter().copied())
            .chain(
                SAVED_MATRIX
                    .iter()
                    .copied()
                    .zip(self.matrix.iter().copied()),
            )
    }
}

/// Where the register lists go: one call per access, in order (no list is built: the driver
/// makes each access as it comes, in the interrupt, on a small stack).
pub type Emit<'a> = &'a mut dyn FnMut(Write);

/// Writes for the matrix: BT.601 programs and enables it; BT.709 puts back what was found,
/// when a BT.601 picture had changed it (`prev`), else leaves it alone.
fn matrix_writes(f: Emit<'_>, colour: Colour, prev: Option<Colour>, saved: &Saved) {
    match (colour, prev) {
        (Colour::Bt601, Some(Colour::Bt601)) => {}
        (Colour::Bt601, _) => {
            for (r, v) in BT601_TO_709 {
                f(Write::Set(r, v));
            }
            f(Write::Set(
                VPP_VD1_MATRIX_EN_CTRL,
                saved.get(VPP_VD1_MATRIX_EN_CTRL) | MATRIX_ENABLE,
            ));
        }
        (Colour::Bt709, Some(Colour::Bt601)) => matrix_restore(f, saved),
        (Colour::Bt709, _) => {}
    }
}

fn matrix_restore(f: Emit<'_>, saved: &Saved) {
    for (r, v) in SAVED_MATRIX.iter().copied().zip(saved.matrix) {
        f(Write::Set(r, v));
    }
}

/// `VIU_OSD1_CTRL_STAT` while video shows: as found, global alpha 0x100 (opaque).
pub fn osd_ctrl_stat(saved: &Saved) -> u32 {
    saved.get(VIU_OSD1_CTRL_STAT) & !OSD_GLOBAL_ALPHA | OSD_GLOBAL_ALPHA_OPAQUE
}

/// `VIU_OSD1_CTRL_STAT2` while video shows: as found, the pixels' alpha used.
pub fn osd_ctrl_stat2(saved: &Saved) -> u32 {
    saved.get(VIU_OSD1_CTRL_STAT2) & !OSD_ALPHA_REPLACE
}

/// `OSD1_BLEND_SRC_CTRL` while video shows: as found, the premultiplied flag as asked.
pub fn osd_blend_src(saved: &Saved, premult: bool) -> u32 {
    saved.get(OSD1_BLEND_SRC_CTRL) & !OSD_POSTBLEND_PREMULT
        | if premult { OSD_POSTBLEND_PREMULT } else { 0 }
}

/// The whole register set for `p` in Linux's order, to `f`; `prev`: the layout shown now
/// (`None`: the plane is off, so OSD1 is switched to its pixels' alpha too).
/// `VD1_BLEND_SRC_CTRL` is last.
pub fn emit_setup(p: &Plan, prev: Option<&Layout>, saved: &Saved, f: Emit<'_>) {
    let s = &p.scaler;
    for c in canvases(p) {
        f(c);
    }
    let canvas0 = (CHROMA_CANVAS as u32) << 16 | (CHROMA_CANVAS as u32) << 8 | LUMA_CANVAS as u32;
    let x = s.hd_end << 16 | s.hd_start;
    let y = s.vd_end << 16 | s.vd_start;
    let cx = (s.hd_end >> 1) << 16 | s.hd_start >> 1;
    let cy = (s.vd_end >> 1) << 16 | s.vd_start >> 1;
    let in_w = s.hd_end - s.hd_start + 1;
    let hsc = s.hsc_end - s.hsc_start;
    let vsc = s.vsc_end - s.vsc_start;
    let mut set = |r: Reg, v: u32| f(Write::Set(r, v));
    set(AFBC_ENABLE, 0);
    set(VD1_IF0_GEN_REG, GEN_REG_NV12);
    set(VD1_IF0_GEN_REG2, GEN_REG2_NV12);
    set(VIU_VD1_FMT_CTRL, FMT_CTRL_420);
    set(
        VIU_VD1_FMT_W,
        in_w << 16 | ((s.hd_end >> 1) - (s.hd_start >> 1) + 1),
    );
    set(VD1_IF0_CANVAS0, canvas0);
    set(VD1_IF0_CANVAS1, canvas0);
    set(VD1_IF0_LUMA_X0, x);
    set(VD1_IF0_LUMA_X1, x);
    set(VD1_IF0_LUMA_Y0, y);
    set(VD1_IF0_LUMA_Y1, y);
    set(VD1_IF0_CHROMA_X0, cx);
    set(VD1_IF0_CHROMA_X1, cx);
    set(VD1_IF0_CHROMA_Y0, cy);
    set(VD1_IF0_CHROMA_Y1, cy);
    for r in [
        VD1_IF0_RPT_LOOP,
        VD1_IF0_LUMA0_RPT_PAT,
        VD1_IF0_CHROMA0_RPT_PAT,
        VD1_IF0_LUMA1_RPT_PAT,
        VD1_IF0_CHROMA1_RPT_PAT,
        VD1_IF0_LUMA_PSEL,
        VD1_IF0_CHROMA_PSEL,
        VD1_IF0_RANGE_MAP_Y,
        VD1_IF0_RANGE_MAP_CB,
        VD1_IF0_RANGE_MAP_CR,
    ] {
        set(r, 0);
    }
    set(VPP_SC_MISC, SC_MISC_ON);
    set(VPP_PIC_IN_HEIGHT, s.h_in);
    set(VPP_POSTBLEND_VD1_H_START_END, s.hsc_start << 16 | s.hsc_end);
    set(VPP_POSTBLEND_VD1_V_START_END, s.vsc_start << 16 | s.vsc_end);
    set(VPP_BLEND_VD2_H_START_END, s.hd_start << 16 | s.hd_end);
    set(
        VPP_BLEND_VD2_V_START_END,
        ((s.vd_end + 1) >> 1) << 16 | s.vd_end,
    );
    set(VPP_HSC_REGION12_STARTP, s.hsc_start);
    set(VPP_HSC_REGION34_STARTP, s.hsc_start << 16 | hsc);
    set(VPP_HSC_REGION4_ENDP, hsc);
    set(VPP_HSC_START_PHASE_STEP, s.ratio_x << 6);
    set(VPP_HSC_REGION1_PHASE_SLOPE, 0);
    set(VPP_HSC_REGION3_PHASE_SLOPE, 0);
    set(VPP_LINE_IN_LENGTH, in_w);
    set(VPP_PREBLEND_H_SIZE, in_w);
    set(VPP_VSC_REGION12_STARTP, 0);
    set(VPP_VSC_REGION34_STARTP, vsc << 16 | vsc);
    set(VPP_VSC_REGION4_ENDP, vsc);
    set(VPP_VSC_START_PHASE_STEP, s.ratio_y << 6);
    set(VPP_VSC_INI_PHASE, s.phase << 8);
    set(VPP_VSC_PHASE_CTRL, VSC_PHASE_CTRL_BASE | s.repeat);
    set(VPP_HSC_PHASE_CTRL, HSC_PHASE_CTRL);
    set(VPP_SCALE_COEF_IDX, SCALE_COEF_IDX_LAST);
    set(VD1_AFBCD0_MISC_CTRL, 0);
    matrix_writes(f, p.layout.colour, prev.map(|l| l.colour), saved);
    let premult = p.layout.premult;
    match prev {
        None => {
            f(Write::Set(VIU_OSD1_CTRL_STAT, osd_ctrl_stat(saved)));
            f(Write::Set(VIU_OSD1_CTRL_STAT2, osd_ctrl_stat2(saved)));
            f(Write::Set(
                OSD1_BLEND_SRC_CTRL,
                osd_blend_src(saved, premult),
            ));
        }
        Some(l) if l.premult != premult => f(Write::Set(
            OSD1_BLEND_SRC_CTRL,
            osd_blend_src(saved, premult),
        )),
        Some(_) => {}
    }
    f(Write::Set(VD1_BLEND_SRC_CTRL, BLEND_SRC_VD1));
}

/// What to write to show `next` with `prev` on screen, to `f`: the two canvas entries when the
/// layout is the same (the cost of a new picture per frame), else [`emit_setup`].
pub fn emit_update(prev: Option<&Plan>, next: &Plan, saved: &Saved, f: Emit<'_>) -> Change {
    match prev {
        Some(p) if p.layout == next.layout => {
            for c in canvases(next) {
                f(c);
            }
            Change::Canvases
        }
        _ => {
            emit_setup(next, prev.map(|p| &p.layout), saved, f);
            Change::Setup
        }
    }
}

/// Puts back every register as `saved` found it, to `f`: `VD1_BLEND_SRC_CTRL` first, then
/// OSD1's bits, then the rest; VD1's matrix only if `matrix_touched`.
pub fn emit_restore(saved: &Saved, matrix_touched: bool, f: Emit<'_>) {
    for (r, v) in SAVED.iter().copied().zip(saved.values) {
        f(Write::Set(r, v));
    }
    if matrix_touched {
        matrix_restore(f, saved);
    }
}

/// [`emit_setup`] as a list.
pub fn setup(p: &Plan, prev: Option<&Layout>, saved: &Saved) -> Writes {
    let mut w = Writes::new();
    emit_setup(p, prev, saved, &mut |x| w.push(x));
    w
}

/// [`emit_update`] as a list.
pub fn update(prev: Option<&Plan>, next: &Plan, saved: &Saved) -> Writes {
    let mut w = Writes::new();
    emit_update(prev, next, saved, &mut |x| w.push(x));
    w
}

/// [`emit_restore`] as a list.
pub fn restore(saved: &Saved, matrix_touched: bool) -> Writes {
    let mut w = Writes::new();
    emit_restore(saved, matrix_touched, &mut |x| w.push(x));
    w
}
/// After [`restore`]: the first register whose value `read` gives differs from what was
/// found (only the restored bits of [`RMW`] registers; VD1's matrix only if it was touched):
/// `(register, read, found)`.
pub fn check_restored(
    saved: &Saved,
    matrix_touched: bool,
    mut read: impl FnMut(Reg) -> u32,
) -> Option<(Reg, u32, u32)> {
    saved
        .all()
        .filter(|(r, _)| matrix_touched || !is_matrix(*r))
        .find_map(|(r, v)| {
            let mask = restored_bits(r);
            let now = read(r);
            (now & mask != v & mask).then_some((r, now, v))
        })
}

/// The bits of `r` a check after [`restore`] compares: all of them but in the [`RMW`]
/// registers (whose other bits are partly status) and VD1's matrix enable.
pub fn restored_bits(r: Reg) -> u32 {
    if r == VPP_VD1_MATRIX_EN_CTRL {
        return MATRIX_ENABLE;
    }
    RMW.iter().find(|(x, _)| *x == r).map_or(!0, |m| m.1)
}

/// What a [`Plane`] is asked to show next.
#[derive(Debug)]
pub enum Target<P> {
    /// Picture `P` (whatever keeps its memory alive) with its plan.
    Show(P, Plan),
    /// Nothing: every register back as found.
    Off,
}

/// What the last [`Plane::vsync`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The two canvas entries only (same layout, a new picture).
    Canvases,
    /// The whole set (the plane was off, or the layout changed).
    Setup,
    /// Every register put back (the plane is off).
    Restore,
}

/// Pictures replaced and waiting to be let go of (at most one per vertical sync between two
/// [`Plane::queue`] calls; four is room to spare).
pub const RETIRED_MAX: usize = 4;

/// The plane's state between the driver's two contexts: [`queue`](Plane::queue) (thread)
/// asks for a change, [`vsync`](Plane::vsync) (the vertical-sync interrupt) makes it.
///
/// Pictures are moved, never dropped, here: a picture replaced in the interrupt is *retired*
/// and handed back to the thread by [`release`](Plane::release) once the hardware no longer
/// reads it: at once when the writes were seen to end in the vertical blanking (they then take
/// effect before the next picture is scanned), else after the following vertical sync. A
/// queued picture replaced before it was shown is handed back by `queue` itself. So the memory
/// behind a picture (and whatever its owner does when it is let go of) is never freed in the
/// interrupt.
#[derive(Debug)]
pub struct Plane<P> {
    saved: Option<Saved>,
    active: Option<Plan>,
    shown: Option<P>,
    pending: Option<Target<P>>,
    retired: [Option<(P, bool)>; RETIRED_MAX],
    matrix_touched: bool,
    last: Option<Change>,
}

impl<P> Default for Plane<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> Plane<P> {
    pub const fn new() -> Plane<P> {
        Plane {
            saved: None,
            active: None,
            shown: None,
            pending: None,
            retired: [None, None, None, None],
            matrix_touched: false,
            last: None,
        }
    }

    /// The registers as found (read at the first [`queue`](Self::queue) of a picture).
    pub fn saved(&self) -> Option<&Saved> {
        self.saved.as_ref()
    }

    /// The plan on screen (`None`: the plane is off).
    pub fn active(&self) -> Option<&Plan> {
        self.active.as_ref()
    }

    /// A change waits for the next vertical sync.
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The interrupt is needed: a change waits, or a replaced picture waits for the sync that
    /// lets it go.
    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.retired.iter().flatten().any(|(_, free)| !free)
    }

    /// What the last vertical sync wrote.
    pub fn last_change(&self) -> Option<Change> {
        self.last
    }

    /// VD1's matrix was changed (a BT.601 picture) since the plane was last restored.
    pub fn matrix_touched(&self) -> bool {
        self.matrix_touched
    }

    /// Asks for `t` at the next vertical sync. `read_saved` reads the registers as found, once,
    /// before the first picture. Returns a picture that will never be shown (the one queued
    /// before and not yet shown) for the caller to drop. Turning off a plane that is off and
    /// has nothing queued queues nothing.
    pub fn queue(&mut self, t: Target<P>, read_saved: impl FnOnce() -> Saved) -> Option<P> {
        if matches!(t, Target::Show(..)) && self.saved.is_none() {
            self.saved = Some(read_saved());
        }
        let off_already = matches!(t, Target::Off) && self.active.is_none();
        let old = if off_already {
            self.pending.take()
        } else {
            self.pending.replace(t)
        };
        match old {
            Some(Target::Show(p, _)) => Some(p),
            _ => None,
        }
    }

    /// The vertical sync: releases what the previous one retired, then takes the queued change
    /// and gives its accesses to `f` (to be made at once, in order; then
    /// [`written`](Self::written)). `None`: nothing queued (or no room to retire a picture:
    /// tried again at the next sync).
    pub fn vsync(&mut self, f: Emit<'_>) -> Option<Change> {
        for (_, free) in self.retired.iter_mut().flatten() {
            *free = true;
        }
        let saved = self.saved.as_ref()?;
        if self.pending.is_none()
            || self.shown.is_some() && self.retired.iter().all(Option::is_some)
        {
            return None;
        }
        let (change, next, shown) = match self.pending.take()? {
            Target::Show(p, plan) => {
                let change = emit_update(self.active.as_ref(), &plan, saved, f);
                if plan.layout.colour == Colour::Bt601 {
                    self.matrix_touched = true;
                }
                (change, Some(plan), Some(p))
            }
            Target::Off => {
                emit_restore(saved, self.matrix_touched, f);
                (Change::Restore, None, None)
            }
        };
        if next.is_none() {
            self.matrix_touched = false;
        }
        self.active = next;
        if let Some(old) = core::mem::replace(&mut self.shown, shown)
            && let Some(slot) = self.retired.iter_mut().find(|s| s.is_none())
        {
            *slot = Some((old, false));
        }
        self.last = Some(change);
        Some(change)
    }

    /// [`vsync`](Self::vsync) collecting the accesses into a list (tests, the thread side).
    pub fn vsync_writes(&mut self) -> Option<Writes> {
        let mut w = Writes::new();
        self.vsync(&mut |x| w.push(x)).map(|_| w)
    }
    /// The writes of the last [`vsync`](Self::vsync) were made; `in_blank`: the scan was still
    /// in the vertical blanking afterwards, so the picture they replaced is no longer read.
    pub fn written(&mut self, in_blank: bool) {
        if in_blank {
            self.release_all();
        }
    }

    /// Lets go of every retired picture (no interrupt: the caller waited a frame its own way).
    pub fn release_all(&mut self) {
        for (_, free) in self.retired.iter_mut().flatten() {
            *free = true;
        }
    }

    /// Hands the pictures no longer read to `f` (thread context: dropping them may free memory).
    pub fn release(&mut self, mut f: impl FnMut(P)) {
        for slot in &mut self.retired {
            if slot.as_ref().is_some_and(|(_, free)| *free)
                && let Some((p, _)) = slot.take()
            {
                f(p);
            }
        }
    }
}

/// The driver's self-test (`vpu=video`): pictures made by the driver, and the stages it shows.
pub mod bench {
    use super::{Colour, Rect};

    /// The test pictures' size: smaller than the screen both ways (scaled up full screen, down
    /// in the window stages), a multiple of 16.
    pub const W: u32 = 960;
    pub const H: u32 = 540;

    /// Luma of 100 % white and black (limited range).
    pub const Y_WHITE: u8 = 235;
    pub const Y_BLACK: u8 = 16;
    pub const C_NEUTRAL: u8 = 128;

    /// The bars' order, left to right (100 % colour bars).
    pub const BAR_NAMES: [&str; 8] = [
        "white", "yellow", "cyan", "green", "magenta", "red", "blue", "black",
    ];
    /// `(Y, Cb, Cr)` of each bar, BT.709 limited range (rounded from the definitions; host
    /// tests recompute them).
    pub const BARS_709: [(u8, u8, u8); 8] = [
        (235, 128, 128),
        (219, 16, 138),
        (188, 154, 16),
        (173, 42, 26),
        (78, 214, 230),
        (63, 102, 240),
        (32, 240, 118),
        (16, 128, 128),
    ];
    /// The same colours in BT.601 limited range.
    pub const BARS_601: [(u8, u8, u8); 8] = [
        (235, 128, 128),
        (210, 16, 146),
        (170, 166, 16),
        (145, 54, 34),
        (106, 202, 222),
        (81, 90, 240),
        (41, 240, 110),
        (16, 128, 128),
    ];

    /// Which picture: its matrix and the direction of the luma ramp.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Variant {
        pub colour: Colour,
        /// Ramp from white on the left to black on the right (else black to white).
        pub ramp_down: bool,
    }

    /// The three pictures the test makes.
    pub const PICTURES: [Variant; 3] = [
        Variant {
            colour: Colour::Bt709,
            ramp_down: false,
        },
        Variant {
            colour: Colour::Bt709,
            ramp_down: true,
        },
        Variant {
            colour: Colour::Bt601,
            ramp_down: false,
        },
    ];

    /// Rows `0..BARS_END` are the eight bars, `BARS_END..RAMP_END` the luma ramp, the rest black
    /// (under the test's translucent band). All even (chroma rows are pairs).
    pub const BARS_END: u32 = H * 2 / 3;
    pub const RAMP_END: u32 = H * 5 / 6;

    /// Luma at `(x, y)`: a one-pixel white frame on the picture's edge with a one-pixel black
    /// line inside it (a crop or scale error shows as a missing, doubled or smeared edge), then
    /// the bars, the ramp (16 at one end, 235 at the other) and black.
    pub fn luma(v: Variant, x: u32, y: u32) -> u8 {
        if x == 0 || y == 0 || x == W - 1 || y == H - 1 {
            return Y_WHITE;
        }
        if x == 1 || y == 1 || x == W - 2 || y == H - 2 {
            return Y_BLACK;
        }
        if y < BARS_END {
            bars(v.colour)[(x * 8 / W) as usize].0
        } else if y < RAMP_END {
            let t = if v.ramp_down { W - 1 - x } else { x };
            (16 + 219 * t / (W - 1)) as u8
        } else {
            Y_BLACK
        }
    }

    /// `(Cb, Cr)` of the chroma sample at `(cx, cy)` (covering luma `2cx..2cx+2`,
    /// `2cy..2cy+2`): neutral on the two-pixel edge, the ramp and the black rows; the bar's
    /// colour elsewhere.
    pub fn chroma(v: Variant, cx: u32, cy: u32) -> (u8, u8) {
        let (x, y) = (cx * 2, cy * 2);
        if cx == 0 || cy == 0 || cx == W / 2 - 1 || cy == H / 2 - 1 || y >= BARS_END {
            return (C_NEUTRAL, C_NEUTRAL);
        }
        let b = bars(v.colour)[(x * 8 / W) as usize];
        (b.1, b.2)
    }

    pub fn bars(c: Colour) -> &'static [(u8, u8, u8); 8] {
        match c {
            Colour::Bt601 => &BARS_601,
            Colour::Bt709 => &BARS_709,
        }
    }

    /// Writes picture `v` into a luma plane (`H` rows of `luma_pitch` bytes) and an interleaved
    /// chroma plane (`H / 2` rows of `chroma_pitch` bytes). Short slices are filled as far as
    /// they go.
    pub fn fill(
        v: Variant,
        luma_plane: &mut [u8],
        luma_pitch: usize,
        chroma_plane: &mut [u8],
        chroma_pitch: usize,
    ) {
        for (y, row) in luma_plane
            .chunks_mut(luma_pitch)
            .take(H as usize)
            .enumerate()
        {
            for (x, p) in row.iter_mut().take(W as usize).enumerate() {
                *p = luma(v, x as u32, y as u32);
            }
        }
        for (cy, row) in chroma_plane
            .chunks_mut(chroma_pitch)
            .take(H as usize / 2)
            .enumerate()
        {
            for (cx, pair) in row.chunks_mut(2).take(W as usize / 2).enumerate() {
                let (cb, cr) = chroma(v, cx as u32, cy as u32);
                pair[0] = cb;
                if let Some(p) = pair.get_mut(1) {
                    *p = cr;
                }
            }
        }
    }

    /// What OSD1 shows during a stage (drawn by the driver into its shadow framebuffer).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Osd {
        /// The boot picture, opaque, with the destination rectangle transparent and the band.
        Hole,
        /// Transparent everywhere but the band.
        Clear,
        /// OSD1 switched off (`VIU_OSD1_CTRL_STAT` bit 21 cleared): the plane alone, whatever
        /// the alpha does.
        Off,
    }

    /// 50 % white, premultiplied (`0x80808080`): over black video it must give the grey of
    /// [`BAND_REFERENCE`] when the blend takes premultiplied pixels, a darker grey (a quarter
    /// of white) when it takes them as straight alpha.
    pub const BAND_TRANSLUCENT: u32 = 0x8080_8080;
    /// Opaque mid-grey, the reference beside it.
    pub const BAND_REFERENCE: u32 = 0xFF80_8080;

    /// One stage of the test.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Stage {
        pub name: &'static str,
        /// Which of [`PICTURES`] (the first of two alternating each frame when `per_frame`).
        pub picture: usize,
        pub per_frame: bool,
        pub crop: Rect,
        pub dst: Rect,
        pub premult: bool,
        pub osd: Osd,
        pub ms: u32,
        /// What a person should see.
        pub see: &'static str,
    }

    /// The window of the windowed stages: the middle quarter of the screen.
    pub const fn window(sw: u32, sh: u32) -> Rect {
        Rect::new(sw / 4 & !1, sh / 4 & !1, sw / 2 & !1, sh / 2 & !1)
    }

    /// The translucent band and its reference (left and right halves) inside `dst`, over the
    /// picture's black rows: `(translucent, reference)`.
    pub fn band(dst: Rect) -> (Rect, Rect) {
        let h = (dst.h / 24).max(2);
        let y = dst.y + dst.h * 11 / 12 - h / 2;
        let margin = dst.w / 16;
        let half = dst.w / 2 - margin;
        (
            Rect::new(dst.x + margin, y, half, h),
            Rect::new(dst.x + dst.w / 2, y, half, h),
        )
    }

    /// The stages for a `sw x sh` screen, in order.
    pub fn stages(sw: u32, sh: u32) -> [Stage; 7] {
        let full = Rect::new(0, 0, W, H);
        let screen = Rect::new(0, 0, sw, sh);
        let win = window(sw, sh);
        [
            Stage {
                name: "window",
                picture: 0,
                per_frame: false,
                crop: full,
                dst: win,
                premult: false,
                osd: Osd::Hole,
                ms: 4000,
                see: "the boot picture with the test picture scaled down into its middle quarter: \
                      eight bars (white, yellow, cyan, green, magenta, red, blue, black), under \
                      them a grey ramp from black on the left to white on the right, then black; \
                      a thin white frame on all four sides of the picture; in the black part a \
                      band whose right half is mid-grey and whose left half is either the same \
                      grey (premultiplied blend) or a darker grey (straight alpha); OSD1 not \
                      marked premultiplied",
            },
            Stage {
                name: "window, OSD premultiplied",
                picture: 0,
                per_frame: false,
                crop: full,
                dst: win,
                premult: true,
                osd: Osd::Hole,
                ms: 3000,
                see: "the same with OSD1 marked premultiplied (OSD1_BLEND_SRC_CTRL bit 16): \
                      measured wrong: the video turns magenta and brighter (OSD1's transparent \
                      pixels, YUV 16/128/128, are added to it); the band's opaque right half \
                      as before",
            },
            Stage {
                name: "full screen",
                picture: 0,
                per_frame: false,
                crop: full,
                dst: screen,
                premult: false,
                osd: Osd::Clear,
                ms: 3000,
                see: "the test picture alone, scaled up to the whole screen: the white frame on \
                      all four screen edges, the band near the bottom",
            },
            Stage {
                name: "crop",
                picture: 0,
                per_frame: false,
                crop: Rect::new(W / 2, H / 2, W / 2, H / 2),
                dst: screen,
                premult: false,
                osd: Osd::Clear,
                ms: 3000,
                see: "the picture's bottom-right quarter on the whole screen: magenta, red, \
                      blue, black bars at the top, the bright half of the ramp, black below; \
                      the white frame on the right and bottom edges only",
            },
            Stage {
                name: "a new picture every frame",
                picture: 0,
                per_frame: true,
                crop: full,
                dst: screen,
                premult: false,
                osd: Osd::Clear,
                ms: 2000,
                see: "as \"full screen\", the ramp flickering grey (two pictures whose ramps run \
                      in opposite directions, one per frame); the bars steady",
            },
            Stage {
                name: "BT.601",
                picture: 2,
                per_frame: false,
                crop: full,
                dst: screen,
                premult: false,
                osd: Osd::Clear,
                ms: 3000,
                see: "a BT.601 picture of the same colours through VD1's matrix: identical to \
                      \"full screen\" when the matrix works (bars slightly off in hue if not)",
            },
            Stage {
                name: "OSD1 off",
                picture: 0,
                per_frame: false,
                crop: full,
                dst: screen,
                premult: false,
                osd: Osd::Off,
                ms: 3000,
                see: "the test picture full screen with OSD1 switched off: the plane alone, \
                      no band (shows the plane even if the alpha blend did not)",
            },
        ]
    }
}
