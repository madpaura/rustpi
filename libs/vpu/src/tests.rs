//! Host tests. The fixture is the bench's hand-over (`snapshot::bench`, the fact sheet's
//! "Measured on a BPI-M2 Pro" table); addresses and canvas words are the fact sheet's literals.

extern crate std;

use std::vec::Vec;

use crate::bench::{self, BarTest, Fill};
use crate::canvas::{self, CanvasError, Entry};
use crate::flip::{self, Arm, Damage, Flipper, Rect, Release, Shown, Stage, Stats};
use crate::matrix::{self, Plan};
use crate::options;
use crate::osd;
use crate::regs::*;
use crate::snapshot::{self, Adopted, BENCH_NODE, FbNode, Format, Refusal, adopt};
use crate::timing::{self, Timing};

// ---------------------------------------------------------------------------------------------
// Registers and their addresses.

#[test]
fn register_addresses_are_the_fact_sheets() {
    let a = |r| M5.pa(r);
    for (r, want) in [
        (VIU_OSD1_CTRL_STAT, 0xFF90_6840),
        (VIU_OSD1_CTRL_STAT2, 0xFF90_68B4),
        (VIU_OSD1_BLK0_CFG_W0, 0xFF90_686C),
        (VIU_OSD1_BLK0_CFG_W1, 0xFF90_6870),
        (VIU_OSD1_BLK0_CFG_W2, 0xFF90_6874),
        (VIU_OSD1_BLK0_CFG_W3, 0xFF90_6878),
        (VIU_OSD1_BLK0_CFG_W4, 0xFF90_684C),
        (VIU_OSD1_FIFO_CTRL_STAT, 0xFF90_68AC),
        (ENCI_VIDEO_EN, 0xFF90_6D5C),
        (VENC_INTCTRL, 0xFF90_6DB8),
        (VENC_INTFLAG, 0xFF90_6DBC),
        (ENCP_VIDEO_EN, 0xFF90_6E00),
        (ENCP_VIDEO_MAX_PXCNT, 0xFF90_6E5C),
        (ENCP_VIDEO_HAVON_END, 0xFF90_6E8C),
        (ENCP_VIDEO_HAVON_BEGIN, 0xFF90_6E90),
        (ENCP_VIDEO_VAVON_BLINE, 0xFF90_6E98),
        (ENCP_VIDEO_MAX_LNCNT, 0xFF90_6EB8),
        (ENCP_VIDEO_VAVON_ELINE, 0xFF90_6EBC),
        (VPU_VIU_VENC_MUX_CTRL, 0xFF90_9C68),
        (VPU_HDMI_SETTING, 0xFF90_9C6C),
        (ENCP_INFO_READ, 0xFF90_9C74),
        (VPP_POSTBLEND_H_SIZE, 0xFF90_7484),
        (VPP_OUT_H_V_SIZE, 0xFF90_7694),
        (VPP_OSD1_BLD_H_SCOPE, 0xFF90_77D4),
        (VPP_OSD1_BLD_V_SCOPE, 0xFF90_77D8),
        (VD1_BLEND_SRC_CTRL, 0xFF90_77EC),
        (OSD1_BLEND_SRC_CTRL, 0xFF90_77F4),
        (VIU_OSD_BLEND_CTRL, 0xFF90_E6C0),
        (VPP_WRAP_OSD1_MATRIX_COEF00_01, 0xFF90_F580),
        (VPP_WRAP_OSD1_MATRIX_COEF22, 0xFF90_F590),
        (VPP_WRAP_OSD1_MATRIX_EN_CTRL, 0xFF90_F5B4),
        (HHI_GCLK_MPEG2, 0xFF63_C148),
        (DMC_CAV_LUT_DATAL, 0xFF63_8048),
        (DMC_CAV_LUT_DATAH, 0xFF63_804C),
        (DMC_CAV_LUT_ADDR, 0xFF63_8050),
    ] {
        assert_eq!(a(r), want, "{}", r.name);
    }
    // The spans the driver maps cover every register it names.
    for r in snapshot::READS {
        let span = match r.block {
            Block::Vpu => VPU_SPAN,
            Block::Hhi => HHI_SPAN,
            Block::Canvas => CANVAS_SPAN,
        };
        assert!((r.off as u64) + 4 <= span, "{}", r.name);
    }
    const { assert!(VPU_SPAN <= 0x10_0000 && CANVAS_SPAN <= 0x14 && HHI_SPAN <= 0x1000) };
}

// ---------------------------------------------------------------------------------------------
// The canvas table.

#[test]
fn canvas_entry_of_the_bench_framebuffer() {
    let e = Entry::linear(0x7FC6_C000, 5120, 720);
    assert_eq!(canvas::encode(&e), Ok((0x0FF8_D800, 0x0005_A050)));
    assert_eq!(canvas::decode(0x0FF8_D800, 0x0005_A050), e);
    assert_eq!(
        canvas::writes(0x4E, 0x0FF8_D800, 0x0005_A050),
        [
            (DMC_CAV_LUT_DATAL, 0x0FF8_D800),
            (DMC_CAV_LUT_DATAH, 0x0005_A050),
            (DMC_CAV_LUT_ADDR, 0x0000_024E),
        ]
    );
    assert_eq!(canvas::last_index(0x4E), 0x4E);
}

#[test]
fn canvas_fields_round_trip_and_limits() {
    // A stride whose low three 8-byte units land in DATAL bits 31:29.
    for (addr, stride, height, wrap, block, endian) in [
        (0x0000_0008u64, 8u32, 1u32, 0u32, 0u32, 0u32),
        (0x1234_5678, 40, 13, 1, 2, 7),
        (0xFFFF_FFF8, 32_760, 8191, 2, 1, 0xF),
        (0x8000_0000, 7680, 1080, 0, 0, 0),
    ] {
        let e = Entry {
            addr: addr & !7,
            stride,
            height,
            wrap,
            block,
            endian,
        };
        let (l, h) = canvas::encode(&e).unwrap();
        assert_eq!(canvas::decode(l, h), e, "{:x?}", e);
    }
    let (l, _) = canvas::encode(&Entry::linear(0, 40, 1)).unwrap();
    assert_eq!(l >> 29, 5);
    let bad = |addr, stride, height| canvas::encode(&Entry::linear(addr, stride, height));
    assert_eq!(bad(1 << 32, 5120, 720), Err(CanvasError::Address));
    assert_eq!(bad(0x7FC6_C004, 5120, 720), Err(CanvasError::Address));
    assert_eq!(bad(0x7FC6_C000, 5124, 720), Err(CanvasError::Stride));
    assert_eq!(bad(0x7FC6_C000, 32_768, 720), Err(CanvasError::Stride));
    assert_eq!(bad(0x7FC6_C000, 0, 720), Err(CanvasError::Stride));
    assert_eq!(bad(0x7FC6_C000, 5120, 0), Err(CanvasError::Height));
    assert_eq!(bad(0x7FC6_C000, 5120, 8192), Err(CanvasError::Height));
    let mut e = Entry::linear(0, 8, 1);
    e.endian = 16;
    assert_eq!(canvas::encode(&e), Err(CanvasError::Field));
}

// ---------------------------------------------------------------------------------------------
// OSD words, timing, scan position.

#[test]
fn osd_words_decode() {
    let w0 = osd::w0(0x004E_8504);
    assert_eq!(
        w0,
        osd::W0 {
            canvas: 0x4E,
            little_endian: true,
            block_mode: osd::BLOCK_MODE_32BPP,
            color_matrix: osd::MATRIX_ARGB,
            interlace: false,
            afbc: false,
        }
    );
    assert_eq!(osd::w0_with_canvas(0x004E_8504, 0x41), 0x0041_8504);
    assert_eq!(
        osd::span(0x04FF_0000),
        osd::Span {
            start: 0,
            end: 1279
        }
    );
    assert_eq!(osd::full_span(720), 0x02CF_0000);
    assert_eq!(osd::global_alpha(0x052F_F001), 0xFF);
    assert_eq!(osd::flip_indices(0x4E), [0x40, 0x41]);
    assert_eq!(osd::flip_indices(0x41), [0x42, 0x43]);
}

#[test]
fn bench_timing_and_scan_positions() {
    let t = Timing::from_regs(1649, 749, 260, 1539, 25, 744).unwrap();
    assert_eq!(
        (t.htotal, t.vtotal, t.width(), t.height()),
        (1650, 750, 1280, 720)
    );
    assert_eq!(t.pixel_khz(), Some(74_250));
    assert_eq!(t.refresh_mhz(74_250), 60_000);
    assert_eq!(t.vblank(), (Some((745, 749)), Some((0, 24))));
    for (line, blank) in [
        (0, true),
        (24, true),
        (25, false),
        (400, false),
        (744, false),
    ] {
        assert_eq!(t.in_vblank(line), blank, "line {}", line);
    }
    assert!(t.in_vblank(745) && t.in_vblank(749));
    // The three reads of ENCP_INFO_READ on the bench.
    for (v, line, pixel) in [
        (0x807A_02C6, 122, 710),
        (0xC054_05BE, 84, 1470),
        (0xE1A8_017A, 424, 378),
    ] {
        assert_eq!(timing::scan_pos(v), timing::ScanPos { line, pixel });
    }
    assert!(Timing::from_regs(1649, 749, 1540, 1539, 25, 744).is_err());
    assert!(Timing::from_regs(1649, 749, 260, 1539, 25, 750).is_err());
    assert!(Timing::from_regs(1649, 749, 260, 1650, 25, 744).is_err());
    let p1080 = Timing::from_regs(2199, 1124, 148, 2067, 41, 1120).unwrap();
    assert_eq!(
        p1080.pixel_khz().map(|k| p1080.refresh_mhz(k)),
        Some(60_000)
    );
    let vga = Timing::from_regs(799, 524, 144, 783, 35, 514).unwrap();
    assert_eq!(vga.refresh_mhz(vga.pixel_khz().unwrap()), 59_940);
    let odd = Timing::from_regs(1699, 749, 260, 1539, 25, 744).unwrap();
    assert_eq!(odd.pixel_khz(), None);
    assert_eq!(timing::frame_ns(Some(60_000)), 16_666_666);
    assert_eq!(timing::frame_ns(None), 16_666_667);
}

#[test]
fn period_follows_interrupts_with_gaps() {
    // Nominal 60 Hz, really 16 700 us (the bench's 59.880 Hz), interrupts with gaps of 1..90
    // frames between them (the interrupt is off while no flip is in flight) and some jitter.
    let mut p = timing::Period::new(timing::frame_ns(Some(60_000)));
    assert_eq!(p.mhz(), 60_000);
    let mut t = 5_000_000_000u64;
    p.vsync(t);
    for k in 0..400u64 {
        let gap = 1 + (k * 37) % 90;
        t += gap * 16_700_000;
        p.vsync(t + (k % 3) * 20_000);
    }
    assert!(p.ns().abs_diff(16_700_000) < 2_000, "{}", p.ns());
    assert!(p.mhz().abs_diff(59_880) <= 8, "{}", p.mhz());
    // Too far apart to count frames: ignored; never beyond 2 % of the nominal period.
    let before = p.ns();
    p.vsync(t + 10_000_000_000);
    assert_eq!(p.ns(), before);
    // An interrupt at another time (a stale flag when the interrupt is enabled) is ignored.
    let t = t + 10_000_000_000;
    p.vsync(t);
    let before = p.ns();
    p.vsync(t + 7_000_000);
    p.vsync(t + 16_700_000);
    assert_eq!(p.ns(), before);
    // Never beyond 2 % of the nominal period.
    let mut q = timing::Period::new(16_666_666);
    let mut t = 0;
    for _ in 0..500 {
        t += 16_666_666 * 1004 / 1000;
        q.vsync(t);
    }
    let mut d = 0;
    while q.ns() < 16_666_666 + 333_333 && d < 2000 {
        d += 1;
        t += q.ns() * 1004 / 1000;
        q.vsync(t);
    }
    assert_eq!(q.ns(), 16_666_666 + 333_333);
}

// ---------------------------------------------------------------------------------------------
// The colour matrix.

#[test]
fn linux_coefficients_give_the_bench_words_and_the_missing_one() {
    let c = matrix::RGB709_TO_YUV709L;
    let n = |r: usize, k: usize| matrix::norm(c[r][k]);
    let words = [
        n(0, 0) << 16 | n(0, 1),
        n(0, 2) << 16 | n(1, 0),
        n(1, 1) << 16 | n(1, 2),
        n(2, 0) << 16 | n(2, 1),
        n(2, 2),
    ];
    let bench = snapshot::bench();
    for (i, r) in MATRIX_COEFS[..4].iter().enumerate() {
        assert_eq!(words[i], bench.get(*r), "{}", r.name);
    }
    assert_eq!(words, matrix::FULL);
    assert_eq!(matrix::COEF22, 0x1FD8);
    // -40/1024 is the 13-bit two's complement 0x1FD8.
    assert_eq!((0x2000 - 40) as u32, matrix::COEF22);
}

#[test]
fn matrix_plans() {
    let bench = [0x00BA_0273, 0x003F_1F9A, 0x1EA8_01C0, 0x01C0_1E6A, 0];
    assert_eq!(matrix::plan(bench, 1), Plan::WriteCoef22 { found: 0 });
    assert_eq!(matrix::plan(matrix::FULL, 1), Plan::Full);
    assert_eq!(matrix::plan(bench, 0), Plan::Unknown);
    let mut other = bench;
    other[0] = 0x0100_0000;
    assert_eq!(matrix::plan(other, 1), Plan::Unknown);
    // U-Boot's own placement of the coefficient (bits 28:16) is still a missing one.
    assert_eq!(
        matrix::plan([bench[0], bench[1], bench[2], bench[3], 0x1FD8_0000], 1),
        Plan::WriteCoef22 { found: 0x1FD8_0000 }
    );
}

// ---------------------------------------------------------------------------------------------
// Adopting the hand-over.

fn adopted() -> Adopted {
    adopt(&snapshot::bench(), &BENCH_NODE).unwrap()
}

#[test]
fn bench_snapshot_is_adopted_exactly() {
    let a = adopted();
    assert_eq!(
        (a.width, a.height, a.stride, a.format, a.fb_base, a.canvas),
        (1280, 720, 5120, Format::Xrgb8888, 0x7FC6_C000, 0x4E)
    );
    assert_eq!(a.w0, 0x004E_8504);
    assert_eq!(
        (a.timing.htotal, a.timing.vtotal, a.pixel_khz, a.refresh_mhz),
        (1650, 750, Some(74_250), Some(60_000))
    );
    assert_eq!((a.intctrl, a.gate_on), (0, true));
    assert_eq!(a.matrix, Plan::WriteCoef22 { found: 0 });
    // Every register of the list is in the snapshot, read once, in order.
    let mut order = Vec::new();
    let s = snapshot::Snapshot::read(|r| {
        order.push(r);
        0
    });
    assert_eq!(order.as_slice(), &snapshot::READS[..]);
    assert_eq!(s.values.len(), snapshot::COUNT);
}

fn refused(s: snapshot::Snapshot, node: &FbNode) -> Refusal {
    adopt(&s, node).unwrap_err()
}

#[test]
fn wrong_snapshots_are_refused_naming_the_register() {
    let b = snapshot::bench;
    let n = &BENCH_NODE;
    let cases: [(snapshot::Snapshot, &str, u32); 18] = [
        (b().with(ENCP_VIDEO_EN, 0), "ENCP_VIDEO_EN", 0),
        (b().with(ENCI_VIDEO_EN, 1), "ENCI_VIDEO_EN", 1),
        // U-Boot's CVBS fallback routes the OSD to ENCI.
        (
            b().with(VPU_VIU_VENC_MUX_CTRL, 0x5),
            "VPU_VIU_VENC_MUX_CTRL",
            0x5,
        ),
        (b().with(VIU_OSD1_CTRL_STAT, 0), "VIU_OSD1_CTRL_STAT", 0),
        (
            b().with(VIU_OSD1_CTRL_STAT, 0x052F_F000),
            "VIU_OSD1_CTRL_STAT",
            0x052F_F000,
        ),
        // Another pixel format: RGB565 (block mode 4, matrix 4).
        (
            b().with(VIU_OSD1_BLK0_CFG_W0, 0x004E_8410),
            "VIU_OSD1_BLK0_CFG_W0",
            0x004E_8410,
        ),
        // ABGR instead of ARGB.
        (
            b().with(VIU_OSD1_BLK0_CFG_W0, 0x004E_8508),
            "VIU_OSD1_BLK0_CFG_W0",
            0x004E_8508,
        ),
        (
            b().with(VIU_OSD1_BLK0_CFG_W0, 0x404E_8504),
            "VIU_OSD1_BLK0_CFG_W0",
            0x404E_8504,
        ),
        (
            b().with(VIU_OSD1_BLK0_CFG_W0, 0x004E_8506),
            "VIU_OSD1_BLK0_CFG_W0",
            0x004E_8506,
        ),
        (
            b().with(VIU_OSD1_CTRL_STAT2, 0x00EE_3FC0),
            "VIU_OSD1_CTRL_STAT2",
            0x00EE_3FC0,
        ),
        // Scaled OSD: a 640x360 source window blown up to the screen.
        (
            b().with(VIU_OSD1_BLK0_CFG_W1, 0x027F_0000),
            "VIU_OSD1_BLK0_CFG_W1",
            0x027F_0000,
        ),
        (
            b().with(VIU_OSD1_BLK0_CFG_W4, 0x02CF_0010),
            "VIU_OSD1_BLK0_CFG_W4",
            0x02CF_0010,
        ),
        (
            b().with(VPP_OUT_H_V_SIZE, 0x0780_0438),
            "VPP_OUT_H_V_SIZE",
            0x0780_0438,
        ),
        (
            b().with(OSD1_BLEND_SRC_CTRL, 0x0010_0100),
            "OSD1_BLEND_SRC_CTRL",
            0x0010_0100,
        ),
        // Another canvas was written after U-Boot's.
        (b().with(DMC_CAV_LUT_ADDR, 0x4F), "DMC_CAV_LUT_ADDR", 0x4F),
        // The canvas with a 64-bit byte swap.
        (
            b().with(DMC_CAV_LUT_DATAH, 0x0005_A050 | 7 << 26),
            "DMC_CAV_LUT_DATAH",
            0x0005_A050 | 7 << 26,
        ),
        (b().with(VENC_INTCTRL, 0x202), "VENC_INTCTRL", 0x202),
        (
            b().with(ENCP_VIDEO_VAVON_ELINE, 800),
            "ENCP_VIDEO_VAVON_ELINE",
            800,
        ),
    ];
    for (i, (s, reg, value)) in cases.into_iter().enumerate() {
        let r = refused(s, n);
        assert_eq!((r.reg, r.value), (reg, value), "case {}: {}", i, r);
        assert!(!r.why.is_empty());
    }
}

#[test]
fn a_canvas_or_size_that_does_not_match_the_node_is_refused() {
    let s = snapshot::bench();
    let mut node = BENCH_NODE;
    node.base = 0x7FC0_0000;
    let r = refused(s, &node);
    assert_eq!((r.reg, r.value), ("DMC_CAV_LUT_DATAL", 0x0FF8_D800));
    let mut node = BENCH_NODE;
    node.stride = 5632;
    assert_eq!(refused(s, &node).reg, "DMC_CAV_LUT_DATAH");
    let mut node = BENCH_NODE;
    node.width = 1920;
    assert_eq!(refused(s, &node).reg, "ENCP_VIDEO_HAVON_END");
    let mut node = BENCH_NODE;
    node.height = 1080;
    assert_eq!(refused(s, &node).reg, "ENCP_VIDEO_VAVON_ELINE");
    // The text names register and value.
    let r = refused(s.with(VIU_OSD1_CTRL_STAT, 0), &BENCH_NODE);
    let text = std::format!("{}", r);
    assert!(
        text.starts_with("VIU_OSD1_CTRL_STAT = 0x00000000: "),
        "{}",
        text
    );
}

#[test]
fn what_is_not_a_refusal() {
    // The interrupt left enabled, its gate off, a matrix of another kind, a8r8g8b8.
    let s = snapshot::bench()
        .with(VENC_INTCTRL, VENC_INTCTRL_VSYNC)
        .with(HHI_GCLK_MPEG2, 0xFDFF_FFFF)
        .with(VPP_WRAP_OSD1_MATRIX_EN_CTRL, 0);
    let mut node = BENCH_NODE;
    node.format = Format::Argb8888;
    let a = adopt(&s, &node).unwrap();
    assert_eq!((a.intctrl, a.gate_on, a.matrix), (2, false, Plan::Unknown));
    assert_eq!(a.format, Format::Argb8888);
}

// ---------------------------------------------------------------------------------------------
// The flip state machine.

const FRAME: u64 = 16_666_667;

fn flipper(release: Release) -> Flipper {
    Flipper::new(1280, 720, release, FRAME)
}

#[test]
fn first_flips_copy_everything_then_only_damage() {
    let mut f = flipper(Release::Following);
    assert_eq!(f.shown(), Shown::Firmware);
    let (b, d) = f.begin().unwrap();
    assert_eq!((b, d.as_slice()), (0, &[Rect::new(0, 0, 1280, 720)][..]));
    let r1 = Rect::new(10, 10, 20, 20);
    assert_eq!(f.arm(b, 1, &[r1], 0), Arm::AtVsync);
    assert!(f.begin().is_none(), "a flip is in flight");
    let mut wrote = None;
    let v = f.vsync(FRAME, true, |buf| {
        wrote = Some(buf);
        true
    });
    assert_eq!(
        (wrote, v.wrote, v.completed, v.irq_on),
        (Some(0), Some(0), None, true)
    );
    assert_eq!(f.shown(), Shown::Buf(0));
    assert!(f.begin().is_none(), "old buffer may still be scanned");
    let v = f.vsync(2 * FRAME, true, |_| panic!("no second write"));
    assert_eq!((v.completed, v.irq_on), (Some(1), false));
    // Buffer 1 has never been written: everything; buffer 0 then lacks only r2.
    let (b, d) = f.begin().unwrap();
    assert_eq!((b, d.as_slice()), (1, &[Rect::new(0, 0, 1280, 720)][..]));
    let r2 = Rect::new(100, 0, 5, 5);
    f.arm(b, 2, &[r2], 3 * FRAME);
    f.vsync(4 * FRAME, true, |_| true);
    f.vsync(5 * FRAME, true, |_| true);
    assert_eq!(f.shown(), Shown::Buf(1));
    let (b, d) = f.begin().unwrap();
    assert_eq!((b, d.as_slice()), (0, &[r2][..]));
}

#[test]
fn early_release_completes_at_the_writing_sync_only_in_the_blanking() {
    let mut f = flipper(Release::InBlank);
    let (b, _) = f.begin().unwrap();
    f.arm(b, 1, &[], 0);
    let v = f.vsync(FRAME, true, |_| true);
    assert_eq!((v.wrote, v.completed, v.irq_on), (Some(0), Some(1), false));
    let (b, _) = f.begin().unwrap();
    f.arm(b, 2, &[], FRAME);
    // The write ended in the picture: the old buffer may still be read.
    let v = f.vsync(2 * FRAME, true, |_| false);
    assert_eq!((v.completed, v.irq_on), (None, true));
    let v = f.vsync(3 * FRAME, true, |_| true);
    assert_eq!(v.completed, Some(2));
}

#[test]
fn an_interrupt_outside_the_blanking_defers_the_write_but_not_forever() {
    let mut f = flipper(Release::Following);
    let (b, _) = f.begin().unwrap();
    f.arm(b, 1, &[], 0);
    for i in 0..flip::MAX_SKIPS as u64 {
        let v = f.vsync((i + 1) * FRAME, false, |_| panic!("tearing write"));
        assert!(v.skipped && v.irq_on && v.wrote.is_none());
    }
    let v = f.vsync(3 * FRAME, false, |_| true);
    assert_eq!((v.wrote, v.skipped, v.held), (Some(0), false, true));
    assert_eq!(f.vsync(4 * FRAME, true, |_| true).completed, Some(1));
}

#[test]
fn spurious_interrupt_when_idle_turns_it_off() {
    let mut f = flipper(Release::Following);
    let v = f.vsync(5, true, |_| panic!("nothing to write"));
    assert_eq!(v, flip::Vsync::default());
}

#[test]
fn a_lost_interrupt_completes_the_flip_and_degrades() {
    let mut f = flipper(Release::Following);
    let (b, _) = f.begin().unwrap();
    f.arm(b, 1, &[], 1_000);
    assert!(!f.overdue(1_000 + flip::LOST_NS - 1));
    assert!(f.overdue(1_000 + flip::LOST_NS));
    let l = f.lost();
    assert_eq!((l.write, l.completed), (Some(0), Some(1)));
    assert!(f.degraded() && f.is_idle());
    assert_eq!(f.shown(), Shown::Buf(0));
    // From now on presents are shown at once, still alternating buffers.
    let (b, _) = f.begin().unwrap();
    assert_eq!(b, 1);
    assert_eq!(f.arm(b, 2, &[], 0), Arm::Now);
    assert_eq!((f.shown(), f.is_idle()), (Shown::Buf(1), true));

    // Lost after the write: only the completion is missing.
    let mut f = flipper(Release::Following);
    let (b, _) = f.begin().unwrap();
    f.arm(b, 7, &[], 0);
    f.vsync(FRAME, true, |_| true);
    assert!(matches!(f.stage(), Stage::Latching { seq: 7, .. }));
    let l = f.lost();
    assert_eq!((l.write, l.completed), (None, Some(7)));
    assert_eq!(f.lost(), flip::Lost::default());
}

#[test]
fn restart_after_the_bench_test() {
    let mut f = flipper(Release::Following);
    f.restart(Shown::Buf(1));
    let (b, d) = f.begin().unwrap();
    assert_eq!((b, d.as_slice()), (0, &[Rect::new(0, 0, 1280, 720)][..]));
}

#[test]
fn damage_overflow_merges_into_the_bounding_box() {
    let mut d = Damage::new();
    for i in 0..flip::MAX_DAMAGE as u32 {
        d.add(Rect::new(i * 10, 0, 5, 5));
    }
    d.add(Rect::new(0, 0, 0, 9));
    assert_eq!(d.as_slice().len(), flip::MAX_DAMAGE);
    d.add(Rect::new(500, 500, 10, 10));
    assert_eq!(d.as_slice(), &[Rect::new(0, 0, 510, 510)]);
}

/// A model display: the shadow and both buffers as per-cell versions on a 16x8 grid of 8x8
/// pixel cells. Presents come faster than the refresh, with random damage; whenever a flip
/// completes, the buffer on screen must equal the shadow as it was when that present was made.
#[test]
fn bursts_of_presents_never_show_stale_or_lost_damage() {
    const CW: u32 = 16;
    const CH: u32 = 8;
    const CELL: u32 = 8;
    for release in [Release::Following, Release::InBlank] {
        let mut f = Flipper::new(CW * CELL, CH * CELL, release, FRAME);
        let mut shadow = [0u32; (CW * CH) as usize];
        let mut bufs = [[u32::MAX; (CW * CH) as usize]; 2];
        let mut seed = 0x1234_5678u32;
        let mut rnd = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 8) % n
        };
        let mut pending: Option<(u64, [u32; (CW * CH) as usize])> = None;
        let (mut seq, mut done, mut now, mut next_vsync) = (0u64, 0u64, 0u64, FRAME);
        let copy = |bufs: &mut [[u32; 128]; 2], shadow: &[u32; 128], b: usize, r: &Rect| {
            for cy in r.y / CELL..r.bottom().div_ceil(CELL) {
                for cx in r.x / CELL..r.right().div_ceil(CELL) {
                    let i = (cy * CW + cx) as usize;
                    bufs[b][i] = shadow[i];
                }
            }
        };
        for step in 0..4000u32 {
            now += 5_000_000; // a present attempt every 5 ms, a sync every 16.7 ms
            while next_vsync <= now {
                let v = f.vsync(next_vsync, true, |_| step % 3 != 0);
                if let Some(s) = v.completed {
                    let (ps, want) = pending.take().expect("a pending present");
                    assert_eq!(ps, s);
                    let Shown::Buf(b) = f.shown() else {
                        panic!("nothing shown")
                    };
                    assert_eq!(bufs[b], want, "step {} seq {}", step, s);
                    done = s;
                }
                next_vsync += FRAME;
            }
            // The client draws only after its previous present completed.
            if seq != done {
                continue;
            }
            let mut rects = Vec::new();
            for _ in 0..1 + rnd(3) {
                let (x, y) = (rnd(CW), rnd(CH));
                let r = Rect::new(
                    x * CELL,
                    y * CELL,
                    (1 + rnd(CW - x)) * CELL,
                    (1 + rnd(CH - y)) * CELL,
                );
                for cy in r.y / CELL..r.bottom() / CELL {
                    for cx in r.x / CELL..r.right() / CELL {
                        shadow[(cy * CW + cx) as usize] = step + 1;
                    }
                }
                rects.push(r);
            }
            let (b, missed) = f.begin().expect("idle after completion");
            for r in missed.as_slice().iter().chain(rects.iter()) {
                copy(&mut bufs, &shadow, b, r);
            }
            seq += 1;
            assert_eq!(f.arm(b, seq, &rects, now), Arm::AtVsync);
            pending = Some((seq, shadow));
        }
        assert!(done > 500, "{:?}: only {} flips", release, done);
    }
}

// ---------------------------------------------------------------------------------------------
// Statistics, the bench test's pictures, options.

#[test]
fn stats_measure_the_refresh_over_chained_interrupts() {
    let mut s = Stats::default();
    // Enabled at t = 0: the first interrupt starts a chain, the second closes one interval.
    s.vsync(10 * FRAME, 746, true, Some(746), true);
    s.vsync(11 * FRAME, 747, true, None, false);
    s.flip(11 * FRAME);
    // Off for a while: no interval across the gap.
    s.break_chain();
    s.vsync(20 * FRAME, 400, false, Some(401), true);
    s.vsync(21 * FRAME, 745, true, None, false);
    s.flip(21 * FRAME);
    assert_eq!((s.vsyncs, s.intervals, s.late, s.flips), (4, 2, 1, 2));
    assert_eq!((s.entry.min, s.entry.max), (400, 747));
    assert_eq!((s.after.min, s.after.max, s.after.n), (401, 746, 2));
    assert_eq!(s.vsync_mhz(), Some(59_999));
    assert_eq!(s.flip_mhz(), Some(5_999));
    assert!(!s.report_due());
    for i in 0..flip::REPORT_AFTER {
        s.flip(30 * FRAME + i);
    }
    assert!(s.report_due());
    s.reported = true;
    assert!(!s.report_due());
}

#[test]
fn bench_pictures() {
    let t = BarTest::new(1280);
    assert_eq!(t.positions(), 157);
    assert_eq!(
        (t.bar_x(0), t.bar_x(1), t.bar_x(156), t.bar_x(157)),
        (0, 8, 1248, 0)
    );
    assert_eq!(BarTest::buffer(0), 0);
    assert_eq!(BarTest::buffer(7), 1);
    assert_eq!(
        t.fills(0),
        [
            Fill {
                x: 0,
                w: 1280,
                color: bench::COLORS[0]
            },
            Fill {
                x: 0,
                w: 32,
                color: bench::BAR_COLOR
            }
        ]
    );
    assert_eq!(t.fills(1)[0].color, bench::COLORS[1]);
    assert_eq!(
        t.fills(5),
        [
            Fill {
                x: 24,
                w: 32,
                color: bench::COLORS[1]
            },
            Fill {
                x: 40,
                w: 32,
                color: bench::BAR_COLOR
            }
        ]
    );
    // A screen narrower than the bar.
    let n = BarTest::new(16);
    assert_eq!((n.positions(), n.bar_width(), n.bar_x(3)), (1, 16, 0));
}

#[test]
fn boot_option_words() {
    let (o, u) = options::parse("test,w0, early ,keepmatrix");
    assert_eq!(
        o,
        options::Options {
            off: false,
            test: true,
            w0: true,
            keep_matrix: true,
            late: false,
            video: false,
            blend_test: false,
            blend: crate::video::Blend::DEFAULT,
        }
    );
    assert_eq!(u, None);
    let (o, u) = options::parse("video,premult");
    assert!(o.video && o.blend == crate::video::Blend::Postblend && !o.test);
    assert_eq!(u, None);
    // Every blend mode has its word; the last one given wins.
    for b in crate::video::Blend::ALL {
        assert_eq!(options::parse(b.word()).0.blend, b);
        assert_eq!(crate::video::Blend::from_u8(b.to_u8()), b);
    }
    let (o, u) = options::parse("blend,divide,core");
    assert!(o.blend_test && o.blend == crate::video::Blend::Core);
    assert_eq!(u, None);
    // `early` is the default now; `late` asks for the conservative completion.
    assert!(!options::parse("").0.late && options::parse("w0,late").0.late);
    let (o, u) = options::parse("off,bogus,also");
    assert!(o.off && !o.test);
    assert_eq!(u, Some("bogus"));
    assert_eq!(options::parse(""), (options::Options::default(), None));
}
