//! Host tests of the video plane: the fact sheet's addresses and worked example (A.11), the
//! colour constants recomputed from their definitions, and whole sequences against a simulated
//! register file starting from the bench's hand-over values.

extern crate std;

use std::vec::Vec;

use crate::canvas;
use crate::flip::Rect;
use crate::matrix;
use crate::regs::*;
use crate::snapshot;
use crate::video::bench::{self, Osd, Variant};
use crate::video::*;

// ---------------------------------------------------------------------------------------------
// Registers.

#[test]
fn vd1_register_addresses_are_the_fact_sheets() {
    for (r, want) in [
        (VD1_IF0_GEN_REG, 0xFF90_C800),
        (VD1_IF0_CANVAS0, 0xFF90_C804),
        (VD1_IF0_CANVAS1, 0xFF90_C808),
        (VD1_IF0_LUMA_X0, 0xFF90_C80C),
        (VD1_IF0_LUMA_Y0, 0xFF90_C810),
        (VD1_IF0_CHROMA_X0, 0xFF90_C814),
        (VD1_IF0_CHROMA_Y0, 0xFF90_C818),
        (VD1_IF0_LUMA_X1, 0xFF90_C81C),
        (VD1_IF0_LUMA_Y1, 0xFF90_C820),
        (VD1_IF0_CHROMA_X1, 0xFF90_C824),
        (VD1_IF0_CHROMA_Y1, 0xFF90_C828),
        (VD1_IF0_RPT_LOOP, 0xFF90_C82C),
        (VD1_IF0_CHROMA1_RPT_PAT, 0xFF90_C83C),
        (VD1_IF0_LUMA_PSEL, 0xFF90_C840),
        (VD1_IF0_CHROMA_PSEL, 0xFF90_C844),
        (VIU_VD1_FMT_CTRL, 0xFF90_C860),
        (VIU_VD1_FMT_W, 0xFF90_C864),
        (VD1_IF0_RANGE_MAP_Y, 0xFF90_C868),
        (VD1_IF0_GEN_REG2, 0xFF90_C874),
        (AFBC_ENABLE, 0xFF90_6B80),
        (VD1_AFBCD0_MISC_CTRL, 0xFF90_6828),
        (VPP_LINE_IN_LENGTH, 0xFF90_7404),
        (VPP_PIC_IN_HEIGHT, 0xFF90_7408),
        (VPP_SCALE_COEF_IDX, 0xFF90_740C),
        (VPP_VSC_REGION12_STARTP, 0xFF90_7414),
        (VPP_VSC_REGION34_STARTP, 0xFF90_7418),
        (VPP_VSC_REGION4_ENDP, 0xFF90_741C),
        (VPP_VSC_START_PHASE_STEP, 0xFF90_7420),
        (VPP_VSC_PHASE_CTRL, 0xFF90_7434),
        (VPP_VSC_INI_PHASE, 0xFF90_7438),
        (VPP_HSC_REGION12_STARTP, 0xFF90_7440),
        (VPP_HSC_REGION34_STARTP, 0xFF90_7444),
        (VPP_HSC_REGION4_ENDP, 0xFF90_7448),
        (VPP_HSC_START_PHASE_STEP, 0xFF90_744C),
        (VPP_HSC_REGION1_PHASE_SLOPE, 0xFF90_7454),
        (VPP_HSC_REGION3_PHASE_SLOPE, 0xFF90_7458),
        (VPP_HSC_PHASE_CTRL, 0xFF90_7460),
        (VPP_SC_MISC, 0xFF90_7464),
        (VPP_POSTBLEND_VD1_H_START_END, 0xFF90_7470),
        (VPP_POSTBLEND_VD1_V_START_END, 0xFF90_7474),
        (VPP_BLEND_VD2_H_START_END, 0xFF90_7478),
        (VPP_BLEND_VD2_V_START_END, 0xFF90_747C),
        (VPP_PREBLEND_H_SIZE, 0xFF90_7480),
        (VD1_BLEND_SRC_CTRL, 0xFF90_77EC),
        (VPP_VD1_MATRIX_COEF00_01, 0xFF90_CA40),
        (VPP_VD1_MATRIX_EN_CTRL, 0xFF90_CA74),
    ] {
        assert_eq!(M5.pa(r), want, "{}", r.name);
        assert!(
            (r.off as u64) < VPU_SPAN,
            "{} outside the mapped span",
            r.name
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The scaler.

const SCREEN: (u32, u32) = (1280, 720);

fn nv12(w: u32, h: u32, crop: Rect, dst: Rect) -> Picture {
    Picture {
        luma: 0x1000_0000,
        luma_pitch: w.next_multiple_of(8),
        chroma: 0x1000_0000 + (w.next_multiple_of(8) * h) as u64,
        chroma_pitch: w.next_multiple_of(8),
        width: w,
        height: h,
        crop,
        dst,
        colour: Colour::Bt709,
    }
}

/// Register values of a [`Writes`] list (the last write of each register).
fn values(w: &Writes) -> Vec<(Reg, u32)> {
    let mut out: Vec<(Reg, u32)> = Vec::new();
    for x in w.as_slice() {
        if let Write::Set(r, v) = *x {
            out.retain(|(o, _)| *o != r);
            out.push((r, v));
        }
    }
    out
}

fn value(w: &Writes, r: Reg) -> u32 {
    values(w)
        .iter()
        .find(|(x, _)| *x == r)
        .unwrap_or_else(|| panic!("{} not written", r.name))
        .1
}

fn bench_saved() -> Saved {
    let s = snapshot::bench();
    Saved::read(|r| match r {
        r if r == VD1_IF0_GEN_REG => 0x0024_0000,
        r if r == VPP_SC_MISC => 0x8404,
        _ => s.get(r),
    })
}

#[test]
fn the_fact_sheets_worked_example() {
    // 1920x1080 NV12 shown full screen at 1280x720 (A.11, computed with Linux's formulas).
    let p = nv12(
        1920,
        1080,
        Rect::new(0, 0, 1920, 1080),
        Rect::new(0, 0, 1280, 720),
    );
    let pl = plan(&p, SCREEN, Blend::DEFAULT).unwrap();
    let s = pl.scaler;
    assert_eq!((s.ratio_x, s.ratio_y), (0x6_0000, 0x6_0000));
    // The steps end on the last pixel and line (Linux: 0x0180_0000 and phase 0x60).
    assert_eq!((s.phase, s.repeat), (0, 0x24));
    assert_eq!(
        (s.step_x, s.step_y),
        (edge_step(1920, 1280), edge_step(1080, 720))
    );
    let w = setup(&pl, None, &bench_saved());
    for (r, want) in [
        (VD1_IF0_LUMA_X0, 0x077F_0000),
        (VD1_IF0_LUMA_X1, 0x077F_0000),
        (VD1_IF0_LUMA_Y0, 0x0437_0000),
        (VD1_IF0_CHROMA_X0, 0x03BF_0000),
        (VD1_IF0_CHROMA_Y0, 0x021B_0000),
        (VIU_VD1_FMT_W, 0x0780_03C0),
        (VPP_PIC_IN_HEIGHT, 0x438),
        (VPP_POSTBLEND_VD1_H_START_END, 0x0000_04FF),
        (VPP_POSTBLEND_VD1_V_START_END, 0x0000_02CF),
        (VPP_HSC_REGION34_STARTP, 0x0000_04FF),
        (VPP_HSC_REGION4_ENDP, 0x4FF),
        (VPP_HSC_START_PHASE_STEP, 0x0180_199E),
        (VPP_VSC_START_PHASE_STEP, 0x0180_2D93),
        (VPP_VSC_REGION34_STARTP, 0x02CF_02CF),
        (VPP_VSC_INI_PHASE, 0),
        (VPP_VSC_PHASE_CTRL, 0x2424),
        (VPP_LINE_IN_LENGTH, 0x780),
        (VPP_PREBLEND_H_SIZE, 0x780),
        (VD1_IF0_GEN_REG, 0x1848_0043),
        (VD1_IF0_GEN_REG2, 1),
        (VIU_VD1_FMT_CTRL, 0x0031_0C11),
        (VPP_SC_MISC, 0x0007_8404),
        (VPP_HSC_PHASE_CTRL, 0x0024_0000),
        (VPP_SCALE_COEF_IDX, 0x42),
        (VD1_IF0_CANVAS0, 0x0051_5150),
        (VD1_BLEND_SRC_CTRL, 0x0001_0111),
        (AFBC_ENABLE, 0),
        (VD1_AFBCD0_MISC_CTRL, 0),
    ] {
        assert_eq!(value(&w, r), want, "{}", r.name);
    }
    // A 1280x720 picture at 1:1.
    let p = nv12(
        1280,
        720,
        Rect::new(0, 0, 1280, 720),
        Rect::new(0, 0, 1280, 720),
    );
    let s = plan(&p, SCREEN, Blend::DEFAULT).unwrap().scaler;
    assert_eq!(
        (s.ratio_x << 6, s.ratio_y << 6, s.step_x, s.step_y, s.phase),
        (0x0100_0000, 0x0100_0000, 0x0100_0000, 0x0100_0000, 0)
    );
    assert_eq!(
        (s.hd_start, s.hd_end, s.vd_start, s.vd_end),
        (0, 1279, 0, 719)
    );
    assert_eq!(
        (s.hsc_start, s.hsc_end, s.vsc_start, s.vsc_end),
        (0, 1279, 0, 719)
    );
}

#[test]
fn vertical_phase_follows_linux() {
    assert_eq!(vertical_phase(1 << 18), (0, 0x24));
    assert_eq!(vertical_phase(1 << 17), (0, 0x24));
    // 2:1: offset 512 of 1024, phase 0x80.
    assert_eq!(vertical_phase(2 << 18), (0x80, 0x24));
    // 5:1: 1280 = one whole step skipped, 256 / 4 left.
    assert_eq!(vertical_phase(5 << 18), (0x40, 0x04));
}

#[test]
fn windowed_cropped_and_uneven_scales() {
    // The bench's window: 960x540 down to 640x360 at (320, 180).
    let p = nv12(
        960,
        540,
        Rect::new(0, 0, 960, 540),
        Rect::new(320, 180, 640, 360),
    );
    let s = plan(&p, SCREEN, Blend::DEFAULT).unwrap().scaler;
    assert_eq!((s.ratio_x, s.ratio_y), (0x6_0000, 0x6_0000));
    assert_eq!(
        (s.hsc_start, s.hsc_end, s.vsc_start, s.vsc_end),
        (320, 959, 180, 539)
    );
    assert_eq!(
        (s.hd_start, s.hd_end, s.vd_start, s.vd_end),
        (0, 959, 0, 539)
    );
    // The crop of the bottom-right quarter, full screen: the source windows are offset by it.
    let p = nv12(
        960,
        540,
        Rect::new(480, 270, 480, 270),
        Rect::new(0, 0, 1280, 720),
    );
    let s = plan(&p, SCREEN, Blend::DEFAULT).unwrap().scaler;
    assert_eq!((s.ratio_x, s.ratio_y), (0x1_8000, 0x1_8000));
    assert_eq!(
        (s.hd_start, s.hd_end, s.vd_start, s.vd_end),
        (480, 959, 270, 539)
    );
    assert_eq!(
        (s.hsc_start, s.hsc_end, s.vsc_start, s.vsc_end),
        (0, 1279, 0, 719)
    );
    // Ratios that do not divide: never past the picture or the destination.
    for (w, h, dst) in [
        (720, 480, Rect::new(3, 5, 1277, 715)),
        (854, 480, Rect::new(0, 0, 1280, 719)),
        (1920, 1080, Rect::new(100, 101, 999, 557)),
        (640, 360, Rect::new(1279 - 400, 719 - 300, 400, 300)),
    ] {
        let p = nv12(w, h, Rect::new(0, 0, w, h), dst);
        let s = plan(&p, SCREEN, Blend::DEFAULT).unwrap().scaler;
        assert!(s.hd_end < w && s.vd_end < h, "{:?}", s);
        assert!(
            s.hd_end - s.hd_start + 1 >= w - 2 && s.vd_end - s.vd_start + 1 >= h - 2,
            "{:?}",
            s
        );
        assert!(
            s.hsc_start >= dst.x && s.hsc_end < dst.right(),
            "{:?} {:?}",
            s,
            dst
        );
        assert!(
            s.vsc_start >= dst.y && s.vsc_end < dst.bottom(),
            "{:?} {:?}",
            s,
            dst
        );
        assert!(
            dst.right() - 1 - s.hsc_end <= 2 && dst.bottom() - 1 - s.vsc_end <= 2,
            "{:?}",
            s
        );
        assert!(
            s.hsc_start - dst.x <= 1 && s.vsc_start - dst.y <= 1,
            "{:?}",
            s
        );
    }
}

#[test]
fn bad_pictures_are_refused() {
    let full = Rect::new(0, 0, 640, 360);
    let ok = nv12(640, 360, full, Rect::new(0, 0, 1280, 720));
    assert!(plan(&ok, SCREEN, Blend::DEFAULT).is_ok());
    let with = |f: &dyn Fn(&mut Picture)| {
        let mut p = ok;
        f(&mut p);
        plan(&p, SCREEN, Blend::DEFAULT).unwrap_err()
    };
    assert_eq!(with(&|p| p.width = 641), VideoError::Size);
    assert_eq!(with(&|p| p.luma_pitch = 600), VideoError::Size);
    assert_eq!(
        with(&|p| p.crop = Rect::new(1, 0, 638, 360)),
        VideoError::Crop
    );
    assert_eq!(
        with(&|p| p.crop = Rect::new(0, 0, 642, 360)),
        VideoError::Crop
    );
    assert_eq!(with(&|p| p.crop = Rect::new(0, 0, 0, 0)), VideoError::Crop);
    assert_eq!(
        with(&|p| p.dst = Rect::new(1, 0, 1280, 720)),
        VideoError::Destination
    );
    assert_eq!(
        with(&|p| p.dst = Rect::new(0, 0, 0, 10)),
        VideoError::Destination
    );
    assert_eq!(
        with(&|p| p.dst = Rect::new(0, 0, 100, 360)),
        VideoError::Scale
    );
    assert_eq!(
        with(&|p| p.crop = Rect::new(0, 0, 64, 360)),
        VideoError::Scale
    );
    assert_eq!(
        with(&|p| p.luma = 0x1_0000_0000),
        VideoError::Canvas(canvas::CanvasError::Address)
    );
    assert_eq!(
        with(&|p| p.chroma = 0x1000_0004),
        VideoError::Canvas(canvas::CanvasError::Address)
    );
    assert_eq!(
        with(&|p| p.luma_pitch = 644),
        VideoError::Canvas(canvas::CanvasError::Stride)
    );
}

#[test]
fn canvas_entries_are_nv12_with_the_64_bit_swap() {
    let p = nv12(
        960,
        540,
        Rect::new(0, 0, 960, 540),
        Rect::new(0, 0, 1280, 720),
    );
    let pl = plan(&p, SCREEN, Blend::DEFAULT).unwrap();
    let y = canvas::decode(pl.luma.0, pl.luma.1);
    let c = canvas::decode(pl.chroma.0, pl.chroma.1);
    assert_eq!(
        (y.addr, y.stride, y.height, y.endian, y.block, y.wrap),
        (0x1000_0000, 960, 540, 7, 0, 0)
    );
    assert_eq!(
        (c.addr, c.stride, c.height, c.endian),
        (0x1000_0000 + 960 * 540, 960, 270, 7)
    );
    assert_eq!(pl.luma.1 >> 26 & 0xF, 7);
    let w = canvases(&pl);
    assert!(matches!(
        w[0],
        Write::Canvas {
            index: CHROMA_CANVAS,
            ..
        }
    ));
    assert!(matches!(
        w[1],
        Write::Canvas {
            index: LUMA_CANVAS,
            ..
        }
    ));
    const _: () =
        assert!(LUMA_CANVAS < DECODER_CANVAS_FIRST && CHROMA_CANVAS < DECODER_CANVAS_FIRST);
    // Not the OSD's canvases (U-Boot's 0x4E, the flip's 0x40..0x43).
    for i in [LUMA_CANVAS, CHROMA_CANVAS] {
        assert!(!(0x40..=0x4F).contains(&i));
    }
}

// ---------------------------------------------------------------------------------------------
// Register lists.

fn regs_of(w: &Writes) -> Vec<Reg> {
    w.as_slice()
        .iter()
        .filter_map(|x| match *x {
            Write::Set(r, _) => Some(r),
            Write::Canvas { .. } => None,
        })
        .collect()
}

#[test]
fn setup_order_and_coverage() {
    let saved = bench_saved();
    let p = nv12(
        960,
        540,
        Rect::new(0, 0, 960, 540),
        Rect::new(320, 180, 640, 360),
    );
    let a = plan(&p, SCREEN, Blend::DEFAULT).unwrap();
    let w = setup(&a, None, &saved);
    let s = w.as_slice();
    // Canvases first, VD1_BLEND_SRC_CTRL last; the OSD switches to its pixels' alpha.
    assert!(matches!(s[0], Write::Canvas { .. }) && matches!(s[1], Write::Canvas { .. }));
    assert_eq!(
        *s.last().unwrap(),
        Write::Set(VD1_BLEND_SRC_CTRL, BLEND_SRC_VD1)
    );
    // Whole words from the values found (bit 21, OSD1's enable, kept: never read in the
    // interrupt, where it reads 0).
    assert!(s.contains(&Write::Set(VIU_OSD1_CTRL_STAT2, 0x00EE_3FC0)));
    assert!(s.contains(&Write::Set(VIU_OSD1_CTRL_STAT, 0x0530_0001)));
    assert!(s.contains(&Write::Set(OSD1_BLEND_SRC_CTRL, 0x0010_0300)));
    // Every register written is saved first; nothing outside the VPU block.
    for r in regs_of(&w) {
        assert!(
            SAVED.contains(&r) || SAVED_MATRIX.contains(&r),
            "{} not saved",
            r.name
        );
        assert_eq!(r.block, Block::Vpu);
    }
    // BT.709: VD1's matrix untouched; BT.601: programmed and enabled.
    assert!(!regs_of(&w).iter().any(|r| SAVED_MATRIX.contains(r)));
    let b = plan(
        &Picture {
            colour: Colour::Bt601,
            ..p
        },
        SCREEN,
        Blend::DEFAULT,
    )
    .unwrap();
    let w601 = setup(&b, None, &saved);
    for (r, v) in BT601_TO_709 {
        assert!(w601.as_slice().contains(&Write::Set(r, v)), "{}", r.name);
    }
    assert!(w601.len() <= MAX_WRITES && w.len() <= MAX_WRITES);
    // Same layout: the two canvases only. A new destination: the whole set, no OSD switch.
    let a2 = plan(
        &Picture {
            luma: 0x2000_0000,
            chroma: 0x2008_0000,
            ..p
        },
        SCREEN,
        Blend::DEFAULT,
    )
    .unwrap();
    assert_eq!(update(Some(&a), &a2, &saved).as_slice(), canvases(&a2));
    let a3 = plan(
        &Picture {
            dst: Rect::new(0, 0, 1280, 720),
            ..p
        },
        SCREEN,
        Blend::DEFAULT,
    )
    .unwrap();
    let w3 = update(Some(&a), &a3, &saved);
    assert!(w3.len() > 40);
    assert!(!regs_of(&w3).contains(&VIU_OSD1_CTRL_STAT2));
    assert_eq!(
        *w3.as_slice().last().unwrap(),
        Write::Set(VD1_BLEND_SRC_CTRL, BLEND_SRC_VD1)
    );
    // Only the premultiplied flag changed: the set again, with that one OSD bit.
    let a4 = plan(&p, SCREEN, Blend::Postblend).unwrap();
    let w4 = update(Some(&a), &a4, &saved);
    assert!(
        w4.as_slice()
            .contains(&Write::Set(OSD1_BLEND_SRC_CTRL, 0x0011_0300))
    );
    // Restore: VD1_BLEND_SRC_CTRL first, with the value found.
    let r = restore(&saved, false);
    assert_eq!(r.as_slice()[0], Write::Set(VD1_BLEND_SRC_CTRL, 0));
    assert!(r.len() <= MAX_WRITES && restore(&saved, true).len() <= MAX_WRITES);
}

/// A register file: the bench's hand-over values, then whatever is written.
struct Sim {
    mem: Vec<(Reg, u32)>,
    canvases: Vec<(u8, u32, u32)>,
    writes: usize,
}

impl Sim {
    fn new(s: &Saved) -> Sim {
        // Status bits that change on their own in CTRL_STAT2's upper half.
        Sim {
            mem: s.all().collect(),
            canvases: Vec::new(),
            writes: 0,
        }
    }

    fn get(&self, r: Reg) -> u32 {
        self.mem.iter().find(|(x, _)| *x == r).map_or(0, |e| e.1)
    }

    fn set(&mut self, r: Reg, v: u32) {
        self.writes += 1;
        match self.mem.iter_mut().find(|(x, _)| *x == r) {
            Some(e) => e.1 = v,
            None => self.mem.push((r, v)),
        }
    }

    fn apply(&mut self, w: &Writes) {
        for x in w.as_slice() {
            match *x {
                Write::Set(r, v) => {
                    // OSD1 stays on whatever the plane does.
                    if r == VIU_OSD1_CTRL_STAT {
                        assert_ne!(v & OSD_ENABLE, 0, "OSD1 switched off");
                    }
                    self.set(r, v)
                }
                Write::Canvas {
                    index,
                    datal,
                    datah,
                } => {
                    assert!(index < DECODER_CANVAS_FIRST);
                    self.writes += 3;
                    self.canvases.push((index, datal, datah))
                }
            }
        }
    }
}

#[test]
fn a_whole_sequence_ends_with_every_register_as_found() {
    let saved = bench_saved();
    let mut sim = Sim::new(&saved);
    // Status bits move under the driver: CTRL_STAT2's upper half reads differently.
    let mut plane: Plane<u32> = Plane::new();
    let pic = |luma: u64, dst: Rect, colour| Picture {
        luma,
        chroma: luma + 960 * 540,
        colour,
        ..nv12(960, 540, Rect::new(0, 0, 960, 540), dst)
    };
    let win = Rect::new(320, 180, 640, 360);
    let full = Rect::new(0, 0, 1280, 720);
    let mut freed: Vec<u32> = Vec::new();
    fn step(
        plane: &mut Plane<u32>,
        sim: &mut Sim,
        freed: &mut Vec<u32>,
        t: Target<u32>,
        in_blank: bool,
    ) -> (Option<usize>, Option<Change>) {
        let saved = bench_saved();
        if let Some(p) = plane.queue(t, || saved) {
            freed.push(p);
        }
        let w = plane.vsync_writes();
        if let Some(w) = &w {
            sim.apply(w);
            plane.written(in_blank);
        }
        plane.release(|p| freed.push(p));
        (w.map(|w| w.len()), plane.last_change())
    }
    let target = |id, luma, dst, colour, postblend: bool| {
        let b = if postblend {
            Blend::Postblend
        } else {
            Blend::DEFAULT
        };
        Target::Show(id, plan(&pic(luma, dst, colour), SCREEN, b).unwrap())
    };
    // On, in a window: the whole set; the OSD now uses its pixels' alpha.
    let (n, c) = step(
        &mut plane,
        &mut sim,
        &mut freed,
        target(1, 0x1000_0000, win, Colour::Bt709, false),
        true,
    );
    assert_eq!(c, Some(Change::Setup));
    assert!(n.unwrap() > 40);
    assert_eq!(sim.get(VD1_BLEND_SRC_CTRL), BLEND_SRC_VD1);
    assert_eq!(sim.get(VIU_OSD1_CTRL_STAT2), 0x00EE_3FC0);
    assert_eq!(sim.get(VIU_OSD1_CTRL_STAT), 0x0530_0001);
    // A new picture, same layout: eight register accesses (two canvases), picture 1 let go.
    let before = sim.writes;
    let (n, c) = step(
        &mut plane,
        &mut sim,
        &mut freed,
        target(2, 0x2000_0000, win, Colour::Bt709, false),
        true,
    );
    assert_eq!((n, c), (Some(2), Some(Change::Canvases)));
    assert_eq!(sim.writes - before, 6);
    assert_eq!(freed, [1]);
    // Written outside the blanking: picture 2 is let go of one sync later.
    let (_, c) = step(
        &mut plane,
        &mut sim,
        &mut freed,
        target(3, 0x3000_0000, full, Colour::Bt601, true),
        false,
    );
    assert_eq!(c, Some(Change::Setup));
    assert!(plane.busy(), "the replaced picture waits for the next sync");
    assert_eq!(freed, [1]);
    assert_eq!(plane.vsync_writes().map(|w| w.len()), None);
    plane.release(|p| freed.push(p));
    assert_eq!(freed, [1, 2]);
    assert!(!plane.busy());
    assert_eq!(sim.get(VPP_VD1_MATRIX_COEF22), 0x041A);
    assert_eq!(sim.get(VPP_VD1_MATRIX_EN_CTRL) & 1, 1);
    assert_eq!(sim.get(OSD1_BLEND_SRC_CTRL), 0x0011_0300);
    // Two pictures queued before a sync: the first is never shown and comes straight back.
    assert_eq!(
        plane.queue(target(4, 0x4000_0000, full, Colour::Bt709, false), || saved),
        None
    );
    assert_eq!(
        plane.queue(target(5, 0x5000_0000, full, Colour::Bt709, false), || saved),
        Some(4)
    );
    let w = plane.vsync_writes().unwrap();
    sim.apply(&w);
    plane.written(true);
    plane.release(|p| freed.push(p));
    assert_eq!(freed, [1, 2, 3]);
    // BT.709 again: VD1's matrix as found.
    assert_eq!(
        sim.get(VPP_VD1_MATRIX_COEF22),
        saved.get(VPP_VD1_MATRIX_COEF22)
    );
    // Off: every register as found, the last picture let go.
    let (_, c) = step(&mut plane, &mut sim, &mut freed, Target::Off, true);
    assert_eq!(c, Some(Change::Restore));
    assert_eq!(freed, [1, 2, 3, 5]);
    for (r, v) in saved.all() {
        assert_eq!(sim.get(r), v, "{} not restored", r.name);
    }
    assert_eq!(check_restored(&saved, true, |r| sim.get(r)), None);
    assert!(plane.active().is_none() && !plane.busy());
    // Off again: nothing to do.
    assert_eq!(plane.queue(Target::Off, || saved), None);
    assert!(plane.vsync_writes().is_none());
    // Only the restored bits of the OSD's words are compared (the rest is status).
    let moved = |r: Reg| {
        if r == VIU_OSD1_CTRL_STAT2 {
            sim.get(r) ^ 0x00FF_0000
        } else {
            sim.get(r)
        }
    };
    assert_eq!(check_restored(&saved, true, moved), None);
    let wrong = |r: Reg| {
        if r == VPP_SC_MISC {
            0x7_8404
        } else {
            sim.get(r)
        }
    };
    assert_eq!(
        check_restored(&saved, true, wrong),
        Some((VPP_SC_MISC, 0x7_8404, 0x8404))
    );
}

#[test]
fn retired_pictures_never_overflow() {
    let saved = bench_saved();
    let mut plane: Plane<u32> = Plane::new();
    let p = |l: u64| {
        plan(
            &Picture {
                luma: l,
                chroma: l + 0x10_0000,
                ..nv12(
                    960,
                    540,
                    Rect::new(0, 0, 960, 540),
                    Rect::new(0, 0, 1280, 720),
                )
            },
            SCREEN,
            Blend::DEFAULT,
        )
        .unwrap()
    };
    // Written outside the blanking every time and nobody releasing: the plane stops taking
    // pictures rather than lose one.
    let mut shown = 0;
    for i in 0..10u32 {
        let _ = plane.queue(
            Target::Show(i, p(0x1000_0000 + i as u64 * 0x20_0000)),
            || saved,
        );
        if plane.vsync_writes().is_some() {
            plane.written(false);
            shown += 1;
        }
    }
    assert!(shown >= RETIRED_MAX);
    let mut n = 0;
    plane.release(|_| n += 1);
    assert!(n >= RETIRED_MAX - 1);
}

// ---------------------------------------------------------------------------------------------
// Colours.

/// `(Y, Cb, Cr)` of an RGB colour (0..1) in limited range for luma weights `kr`, `kb`.
fn ycbcr(rgb: (f64, f64, f64), kr: f64, kb: f64) -> (u8, u8, u8) {
    let kg = 1.0 - kr - kb;
    let y = kr * rgb.0 + kg * rgb.1 + kb * rgb.2;
    let cb = (rgb.2 - y) / (2.0 * (1.0 - kb));
    let cr = (rgb.0 - y) / (2.0 * (1.0 - kr));
    let r = |v: f64| (v + 0.5).floor() as u8;
    (
        r(16.0 + 219.0 * y),
        r(128.0 + 224.0 * cb),
        r(128.0 + 224.0 * cr),
    )
}

#[test]
fn bar_colours_are_the_definitions() {
    let rgb = [
        (1.0, 1.0, 1.0),
        (1.0, 1.0, 0.0),
        (0.0, 1.0, 1.0),
        (0.0, 1.0, 0.0),
        (1.0, 0.0, 1.0),
        (1.0, 0.0, 0.0),
        (0.0, 0.0, 1.0),
        (0.0, 0.0, 0.0),
    ];
    for (i, c) in rgb.iter().enumerate() {
        assert_eq!(
            bench::BARS_709[i],
            ycbcr(*c, 0.2126, 0.0722),
            "{}",
            bench::BAR_NAMES[i]
        );
        assert_eq!(
            bench::BARS_601[i],
            ycbcr(*c, 0.299, 0.114),
            "{}",
            bench::BAR_NAMES[i]
        );
    }
}

#[test]
fn bt601_to_709_matrix_is_the_definition() {
    // YCbCr 601 -> RGB -> YCbCr 709, normalised (Y 0..1, C -0.5..0.5), then scaled to the
    // limited range (Y by 219, C by 224: the Y row's chroma terms get 219/224).
    let (kr6, kb6) = (0.299, 0.114);
    let (kr7, kb7) = (0.2126, 0.0722);
    let kg6 = 1.0 - kr6 - kb6;
    // RGB = A * (Y, Cb, Cr).
    let a = [
        [1.0, 0.0, 2.0 * (1.0 - kr6)],
        [
            1.0,
            -2.0 * kb6 * (1.0 - kb6) / kg6,
            -2.0 * kr6 * (1.0 - kr6) / kg6,
        ],
        [1.0, 2.0 * (1.0 - kb6), 0.0],
    ];
    let b = [
        [kr7, 1.0 - kr7 - kb7, kb7],
        [
            -kr7 / (2.0 * (1.0 - kb7)),
            -(1.0 - kr7 - kb7) / (2.0 * (1.0 - kb7)),
            0.5,
        ],
        [
            0.5,
            -(1.0 - kr7 - kb7) / (2.0 * (1.0 - kr7)),
            -kb7 / (2.0 * (1.0 - kr7)),
        ],
    ];
    let mut m = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = (0..3).map(|k| b[i][k] * a[k][j]).sum();
        }
    }
    m[0][1] *= 219.0 / 224.0;
    m[0][2] *= 219.0 / 224.0;
    m[1][0] *= 224.0 / 219.0;
    m[2][0] *= 224.0 / 219.0;
    let n = |i: usize, j: usize| matrix::norm(m[i][j]);
    let words = [
        n(0, 0) << 16 | n(0, 1),
        n(0, 2) << 16 | n(1, 0),
        n(1, 1) << 16 | n(1, 2),
        n(2, 0) << 16 | n(2, 1),
        n(2, 2),
    ];
    let got: Vec<u32> = BT601_TO_709[2..7].iter().map(|e| e.1).collect();
    assert_eq!(got, words);
    // Offsets: 10-bit limited black and neutral chroma, 12-bit fields.
    assert_eq!(
        BT601_TO_709[0].1,
        ((-64i32 as u32) & 0xFFF) << 16 | ((-512i32 as u32) & 0xFFF)
    );
    assert_eq!(BT601_TO_709[1].1, (-512i32 as u32) & 0xFFF);
    assert_eq!(BT601_TO_709[7].1, 64 << 16 | 512);
    assert_eq!(BT601_TO_709[8].1, 512);
}

// ---------------------------------------------------------------------------------------------
// The bench test.

#[test]
fn test_pictures() {
    let v = bench::PICTURES[0];
    let (w, h) = (bench::W, bench::H);
    // The frame: white on the edge, black inside it, on all four sides.
    for i in [0, w / 2, w - 1] {
        assert_eq!(bench::luma(v, i, 0), 235);
        assert_eq!(bench::luma(v, i, h - 1), 235);
    }
    for j in [0, h / 3, h - 1] {
        assert_eq!(bench::luma(v, 0, j), 235);
        assert_eq!(bench::luma(v, w - 1, j), 235);
    }
    assert_eq!(bench::luma(v, 1, h / 3), 16);
    assert_eq!(bench::luma(v, w - 2, h / 3), 16);
    // Bars, ramp both ways, black.
    for (i, b) in bench::BARS_709.iter().enumerate() {
        let x = i as u32 * w / 8 + w / 16;
        assert_eq!(bench::luma(v, x, h / 3), b.0);
        assert_eq!(bench::chroma(v, x / 2, h / 6), (b.1, b.2));
    }
    let y = (bench::BARS_END + bench::RAMP_END) / 2;
    assert_eq!(bench::luma(v, 2, y), (16 + 219 * 2 / (w - 1)) as u8);
    assert_eq!(
        bench::luma(v, w - 3, y),
        (16 + 219 * (w - 3) / (w - 1)) as u8
    );
    let down = Variant {
        ramp_down: true,
        ..v
    };
    assert_eq!(
        bench::luma(down, 2, y),
        (16 + 219 * (w - 3) / (w - 1)) as u8
    );
    assert_eq!(bench::luma(v, w / 2, bench::RAMP_END + 4), 16);
    assert_eq!(bench::chroma(v, w / 4, y / 2), (128, 128));
    assert_eq!(bench::chroma(v, 0, 40), (128, 128));
    assert!(bench::BARS_END.is_multiple_of(2) && bench::RAMP_END.is_multiple_of(2));
    // BT.601 picture: the 601 values.
    let b601 = bench::PICTURES[2];
    assert_eq!(bench::luma(b601, w / 16 * 3, h / 3), bench::BARS_601[1].0);
    // Fill: the planes as the functions say, padding untouched.
    let pitch = w as usize + 64;
    let mut l = std::vec![0xAAu8; pitch * h as usize];
    let mut c = std::vec![0xAAu8; pitch * h as usize / 2];
    bench::fill(v, &mut l, pitch, &mut c, pitch);
    assert_eq!(l[0], 235);
    assert_eq!(l[pitch * 100 + 300], bench::luma(v, 300, 100));
    assert_eq!(l[pitch * 100 + w as usize], 0xAA);
    assert_eq!(
        (c[pitch * 50 + 300], c[pitch * 50 + 301]),
        bench::chroma(v, 150, 50)
    );
}

#[test]
fn bench_stages_fit_the_bench_screen() {
    let (sw, sh) = SCREEN;
    let stages = bench::stages(sw, sh);
    let total: u32 = stages.iter().map(|s| s.ms).sum();
    assert!(
        total <= 25_000,
        "the test must leave the watchdog's minute for the boot"
    );
    for s in &stages {
        let p = Picture {
            colour: bench::PICTURES[s.picture].colour,
            ..nv12(bench::W, bench::H, s.crop, s.dst)
        };
        let pl = plan(&p, SCREEN, s.blend).unwrap();
        if s.osd != Osd::Off {
            // The band lies inside the destination, over the picture's black rows.
            let (t, r) = bench::band(s.dst);
            for b in [t, r] {
                assert!(s.dst.contains(&b), "{}: band {:?}", s.name, b);
                for y in [b.y, b.bottom() - 1] {
                    let src = ((y - pl.scaler.vsc_start) as u64 * pl.scaler.step_y as u64) >> 24;
                    let src = src as u32 + pl.scaler.vd_start;
                    assert!(
                        (bench::RAMP_END..bench::H - 2).contains(&src),
                        "{}: row {} -> {}",
                        s.name,
                        y,
                        src
                    );
                }
            }
        }
    }
    assert_eq!(bench::window(sw, sh), Rect::new(320, 180, 640, 360));
    assert!(stages.iter().any(|s| s.per_frame));
    assert!(
        stages
            .iter()
            .any(|s| bench::PICTURES[s.picture].colour == Colour::Bt601)
    );
    assert!(stages[0].blend == Blend::DEFAULT && stages[1].blend == Blend::Postblend);
}

// ---------------------------------------------------------------------------------------------
// The scaler's ends, the ramp, the blend modes and the blend test.

#[test]
fn steps_end_on_the_last_pixel() {
    // The cases seen on the bench (window, full screen, crop) and odd ones.
    for (n_in, n_out) in [
        (960, 640),
        (540, 360),
        (960, 1280),
        (540, 720),
        (480, 1280),
        (270, 720),
        (1920, 1280),
        (1080, 720),
        (720, 1277),
        (1920, 384),
        (100, 100),
    ] {
        let s = edge_step(n_in, n_out) as u64;
        let last = s * (n_out as u64 - 1);
        let want = ((n_in - 1) as u64) << 24;
        // Never past the last sample, short of it by less than one 2^-24 step per output.
        assert!(last <= want, "{} -> {}", n_in, n_out);
        assert!(want - last < n_out as u64, "{} -> {}", n_in, n_out);
    }
    assert_eq!(edge_step(1280, 1280), 1 << 24);
    // Linux's step from phase 0 stops short at 960 -> 640: the last column samples 958.5.
    let linux_last = (0x6_0000u64 << 6) * 639;
    assert_eq!(linux_last, 958 << 24 | 1 << 23);
    // The plans use the windows' counts.
    let p = nv12(
        960,
        540,
        Rect::new(0, 0, 960, 540),
        Rect::new(320, 180, 640, 360),
    );
    let s = plan(&p, SCREEN, Blend::DEFAULT).unwrap().scaler;
    assert_eq!(
        (s.step_x, s.step_y, s.phase),
        (edge_step(960, 640), edge_step(540, 360), 0)
    );
    let w = setup(
        &plan(&p, SCREEN, Blend::DEFAULT).unwrap(),
        None,
        &bench_saved(),
    );
    assert_eq!(value(&w, VPP_HSC_START_PHASE_STEP), edge_step(960, 640));
    assert_eq!(value(&w, VPP_VSC_INI_PHASE), 0);
}

#[test]
fn the_ramp_does_not_depend_on_the_row() {
    // The bands of the ramp looked slanted on screen: the picture itself is not.
    for v in bench::PICTURES {
        for x in 0..bench::W {
            let first = bench::luma(v, x, bench::BARS_END);
            for y in bench::BARS_END..bench::RAMP_END {
                if x > 1 && x < bench::W - 2 {
                    assert_eq!(bench::luma(v, x, y), first, "{:?} {} {}", v, x, y);
                }
            }
        }
        for cx in 0..bench::W / 2 {
            for cy in bench::BARS_END / 2..bench::RAMP_END / 2 {
                assert_eq!(bench::chroma(v, cx, cy), (128, 128));
            }
        }
    }
}

#[test]
fn blend_words_per_mode() {
    let saved = bench_saved();
    let get = |m: Blend, r: Reg| {
        blend_words(&saved, m, SCREEN)
            .iter()
            .find(|(x, _)| *x == r)
            .unwrap()
            .1
    };
    // Straight: everything as found.
    for (r, v) in blend_words(&saved, Blend::Straight, SCREEN) {
        assert_eq!(v, saved.get(r), "{}", r.name);
    }
    assert_eq!(get(Blend::Postblend, OSD1_BLEND_SRC_CTRL), 0x0011_0300);
    assert_eq!(get(Blend::Divide, VIU_OSD_BLEND_CTRL1), 0x0003_0031);
    assert_eq!(get(Blend::Divide, VIU_OSD_BLEND_CTRL), 0x8F10_0001);
    // The vendor's path: no bypass, blend2 premultiplied, sizes h << 16 | w, OSD1 marked.
    assert_eq!(get(Blend::Core, VIU_OSD_BLEND_CTRL), 0x9B10_0001);
    assert_eq!(get(Blend::Core, VIU_OSD1_MALI_UNPACK_CTRL), 1 << 28);
    assert_eq!(get(Blend::Core, VIU_OSD_BLEND_BLEND0_SIZE), 0x02D0_0500);
    assert_eq!(get(Blend::Core, VIU_OSD_BLEND_BLEND1_SIZE), 0x02D0_0500);
    assert_eq!(get(Blend::Core, VIU_OSD_BLEND_CTRL1), 0x0003_0031);
    assert_eq!(get(Blend::Core, OSD1_BLEND_SRC_CTRL), 0x0010_0300);
    assert_eq!(get(Blend::CoreDin, VIU_OSD_BLEND_CTRL), 0x9B11_0001);
    assert_eq!(get(Blend::CoreDin, VIU_OSD1_MALI_UNPACK_CTRL), 0);
    assert_eq!(get(Blend::CorePlain, VIU_OSD_BLEND_CTRL), 0x9B10_0001);
    assert_eq!(get(Blend::CorePlain, VIU_OSD1_MALI_UNPACK_CTRL), 0);
    // Every blend register is saved and restored; the control word goes last when set.
    for r in BLEND_REGS {
        assert!(SAVED.contains(&r), "{}", r.name);
    }
    assert_eq!(BLEND_REGS[7], VIU_OSD_BLEND_CTRL);
    // A change of mode alone writes the blend words, and nothing of OSD1's own.
    let p = nv12(
        960,
        540,
        Rect::new(0, 0, 960, 540),
        Rect::new(0, 0, 1280, 720),
    );
    let a = plan(&p, SCREEN, Blend::Straight).unwrap();
    let b = plan(&p, SCREEN, Blend::Core).unwrap();
    let w = update(Some(&a), &b, &saved);
    for r in BLEND_REGS {
        assert!(regs_of(&w).contains(&r), "{}", r.name);
    }
    assert!(!regs_of(&w).contains(&VIU_OSD1_CTRL_STAT));
    assert!(w.len() <= MAX_WRITES);
    // Back to found: restore puts the bypass back right after the video's source.
    let r = restore(&saved, true);
    assert_eq!(r.as_slice()[1], Write::Set(VIU_OSD_BLEND_CTRL, 0x8F10_0001));
    assert!(r.len() <= MAX_WRITES);
}

#[test]
fn every_mode_ends_with_every_register_as_found() {
    let saved = bench_saved();
    for m in Blend::ALL {
        let mut sim = Sim::new(&saved);
        let mut plane: Plane<u32> = Plane::new();
        let p = nv12(
            960,
            540,
            Rect::new(0, 0, 960, 540),
            Rect::new(0, 0, 1280, 720),
        );
        plane.queue(Target::Show(1, plan(&p, SCREEN, m).unwrap()), || saved);
        sim.apply(&plane.vsync_writes().unwrap());
        for (r, v) in blend_words(&saved, m, SCREEN) {
            assert_eq!(sim.get(r), v, "{:?} {}", m, r.name);
        }
        plane.queue(Target::Off, || saved);
        sim.apply(&plane.vsync_writes().unwrap());
        assert_eq!(
            check_restored(&saved, true, |r| sim.get(r)),
            None,
            "{:?}",
            m
        );
    }
}

#[test]
fn blend_test_patches_and_values() {
    use bench::blend::*;
    let (sw, sh) = SCREEN;
    assert!(fits(sw, sh));
    let all: Vec<Patch> = patches(sw).collect();
    assert_eq!(all.len(), 40);
    let screen = Rect::new(0, 0, sw, sh);
    for (i, p) in all.iter().enumerate() {
        assert!(screen.contains(&p.rect));
        assert!(p.rect.w >= 96 && p.rect.h >= 96);
        // Inside its half of the video, clear of the boundary's blur and of the markers.
        let (x0, x1) = (p.video as u32 * sw / 2, (p.video as u32 + 1) * sw / 2);
        assert!(p.rect.x >= x0 + 16 && p.rect.right() + 16 <= x1, "{:?}", p);
        assert!(p.rect.y >= 16 + MARKER + 16);
        for q in &all[i + 1..] {
            let (a, b) = (p.rect, q.rect);
            let overlap =
                a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom();
            assert!(!overlap, "{:?} {:?}", p, q);
        }
    }
    for n in 1..=8 {
        for m in markers(n) {
            assert!(m.bottom() < TOP && m.right() < sw / 2);
        }
    }
    // The pictures' halves are what the expectations assume.
    let v = bench::PICTURES[bench::HALVES];
    assert_eq!(bench::luma(v, 10, 10), 16);
    assert_eq!(bench::luma(v, bench::W - 10, 10), VIDEO_GREY_Y);
    assert_eq!(bench::chroma(v, 10, 10), (128, 128));
    let rgb = |y: u8| ((y as f64 - 16.0) * 255.0 / 219.0 + 0.5).floor() as u8;
    assert_eq!(rgb(VIDEO_GREY_Y), VIDEO_RGB[1]);
    assert_eq!(rgb(16), VIDEO_RGB[0]);
    // 50 % white over black: 128 when correct, 64 when straight (the fault).
    assert_eq!(correct((255, 255, 255), 128, 0), (128, 128, 128));
    assert_eq!(straight((255, 255, 255), 128, 0), (64, 64, 64));
    assert_eq!(pixel((255, 255, 255), 128, true), 0x8080_8080);
    assert_eq!(pixel((255, 0, 0), 64, true), 0x4040_0000);
    assert_eq!(pixel((255, 0, 0), 64, false), 0x40FF_0000);
    // Alpha 0 and 255 agree; black patches agree; the reference (a straight pixel under a
    // straight blend) is the correct value within a level.
    for (_, c) in COLOURS {
        for &a in &ALPHAS {
            for v in VIDEO_RGB {
                let ok = correct(c, a, v);
                if a == 0 || a == 255 || c == (0, 0, 0) {
                    assert_eq!(ok, straight(c, a, v));
                }
                let reference =
                    |x: u8| ((x as u32 * a as u32 + v as u32 * (255 - a as u32) + 127) / 255) as u8;
                for (got, want) in [(ok.0, reference(c.0)), (ok.2, reference(c.2))] {
                    assert!(got.abs_diff(want) <= 1);
                }
            }
        }
    }
    // The stages: a reference, every mode the hardware might do, then two geometry stages.
    let st = stages(sw, sh);
    assert!(st[0].straight_pixels && st[0].mode == Blend::Straight);
    for m in [Blend::Divide, Blend::Core, Blend::CoreDin, Blend::CorePlain] {
        assert!(st.iter().any(|s| s.mode == m && s.geometry.is_none()));
    }
    let total = st.len() as u32 * STAGE_MS;
    assert!(total <= 40_000, "the watchdog's minute");
    for s in &st {
        if let Some((pic, crop, dst)) = s.geometry {
            let p = Picture {
                colour: bench::PICTURES[pic].colour,
                ..nv12(bench::W, bench::H, crop, dst)
            };
            assert!(plan(&p, SCREEN, s.mode).is_ok());
        }
    }
    assert_eq!(st[6].geometry.unwrap().2, Rect::new(160, 90, 960, 540));
}
