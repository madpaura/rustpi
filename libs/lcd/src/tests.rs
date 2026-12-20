use alloc::vec::Vec;

use crate::Rect;
use crate::damage::{Damage, MAX_RECTS};
use crate::options::{Error, Model, Options};
use crate::panel::{self, Step};
use crate::touch::{self, Calibration, Raw, Reject};

#[test]
fn options_defaults_and_settings() {
    let o = Options::parse("35a").unwrap();
    assert_eq!(o.model, Model::Waveshare35a);
    assert_eq!(
        (o.rotate, o.hz, o.bgr, o.madctl),
        (90, 16_000_000, true, None)
    );
    assert_eq!(o.size(), (480, 320));
    assert_eq!(o.madctl(), 0x28, "the overlay's own address mode");
    let t = o.touch.unwrap();
    assert!(!t.log);
    assert_eq!(t.cal, Calibration::default_for(Model::Waveshare35a, 90));

    for m in ["waveshare35a", "tft35a", "on"] {
        assert_eq!(Options::parse(m).unwrap().model, Model::Waveshare35a);
    }

    let o = Options::parse("35a,rotate=0,mhz=32,rgb,notouch").unwrap();
    assert_eq!(
        (o.rotate, o.hz, o.bgr, o.touch),
        (0, 32_000_000, false, None)
    );
    assert_eq!(o.size(), (320, 480));
    assert_eq!(o.madctl(), 0x40);

    let o = Options::parse("35a,madctl=0xe8,cal=100:4000:200:3900,noswapxy,touchlog").unwrap();
    assert_eq!(o.madctl(), 0xe8);
    let t = o.touch.unwrap();
    assert!(t.log);
    assert_eq!(
        t.cal,
        Calibration {
            swap: false,
            left: 100,
            right: 4000,
            top: 200,
            bottom: 3900
        }
    );
    // `cal` alone keeps the model's swap.
    let t = Options::parse("35a,cal=1:2:3:4").unwrap().touch.unwrap();
    assert!(t.cal.swap);
    assert!(
        Options::parse("35a,rotate=0,swapxy")
            .unwrap()
            .touch
            .unwrap()
            .cal
            .swap
    );
}

#[test]
fn options_errors_name_the_piece() {
    assert_eq!(Options::parse(""), Err(Error::Model("")));
    assert_eq!(Options::parse("ili9341"), Err(Error::Model("ili9341")));
    assert_eq!(
        Options::parse("35a,rotate=45"),
        Err(Error::Value("rotate=45"))
    );
    assert_eq!(Options::parse("35a,mhz=0"), Err(Error::Value("mhz=0")));
    assert_eq!(Options::parse("35a,mhz=65"), Err(Error::Value("mhz=65")));
    assert_eq!(
        Options::parse("35a,madctl=zz"),
        Err(Error::Value("madctl=zz"))
    );
    assert_eq!(
        Options::parse("35a,madctl=0x100"),
        Err(Error::Value("madctl=0x100"))
    );
    assert_eq!(
        Options::parse("35a,cal=1:2:3"),
        Err(Error::Value("cal=1:2:3"))
    );
    assert_eq!(
        Options::parse("35a,cal=1:2:3:4:5"),
        Err(Error::Value("cal=1:2:3:4:5"))
    );
    assert_eq!(
        Options::parse("35a,cal=1:2:3:4096"),
        Err(Error::Value("cal=1:2:3:4096"))
    );
    assert_eq!(
        Options::parse("35a,cal=5:5:3:4"),
        Err(Error::Value("cal=5:5:3:4"))
    );
    assert_eq!(Options::parse("35a,bright"), Err(Error::Unknown("bright")));
    assert_eq!(Options::parse("35a,rgb=1"), Err(Error::Unknown("rgb=1")));
    assert_eq!(Options::parse("35a,rotate"), Err(Error::Unknown("rotate")));
}

#[test]
fn diag_variants_and_bars() {
    use crate::panel::{DIAG, LINUX, bars_row, words_in};
    assert_eq!(DIAG[0], LINUX, "trial 1 is Linux's wiring");
    for i in 0..8 {
        for j in i + 1..8 {
            assert_ne!(DIAG[i], DIAG[j]);
        }
    }
    let mut v = Vec::new();
    words_in(DIAG[2], &[0x11], &mut v);
    assert_eq!(v, [0x11, 0], "trial 3: the other byte order");
    assert!(Options::parse("35a,diag").unwrap().diag && !Options::parse("35a").unwrap().diag);
    // n bars: n runs of colour separated by black.
    for n in 1..=8u32 {
        let row = bars_row(LINUX, n, 480);
        let lit: Vec<bool> = row.chunks(2).map(|p| p != [0, 0]).collect();
        let runs = lit.windows(2).filter(|w| !w[0] && w[1]).count() + usize::from(lit[0]);
        assert_eq!(runs as u32, n, "{n} bars");
    }
    assert_eq!(&bars_row(DIAG[2], 1, 4)[..2], &[0x00, 0xf8]);
}

#[test]
fn madctl_by_rotation() {
    assert_eq!(panel::madctl(0, true), 0x48);
    assert_eq!(panel::madctl(90, true), 0x28);
    assert_eq!(panel::madctl(180, true), 0x88);
    assert_eq!(panel::madctl(270, true), 0xe8);
    assert_eq!(panel::madctl(90, false), 0x20);
    // Landscape rotations exchange rows and columns, portrait ones do not.
    for r in [0, 90, 180, 270] {
        let mv = panel::madctl(r, false) & panel::madctl::MV != 0;
        assert_eq!(mv, panel::size(r).0 > panel::size(r).1, "rotate {r}");
    }
}

#[test]
fn init_sequence_shape() {
    let modes = panel::INIT
        .iter()
        .filter(|s| **s == Step::AddressMode)
        .count();
    assert_eq!(modes, 2);
    assert!(
        panel::INIT.contains(&Step::Cmd(panel::cmd::PIXEL_FORMAT, &[0x55])),
        "16 bits per pixel"
    );
    assert_eq!(
        panel::INIT.last(),
        Some(&Step::Cmd(panel::cmd::DISPLAY_ON, &[]))
    );
    // Sleep out is followed by a wait before anything else is sent.
    for (i, s) in panel::INIT.iter().enumerate() {
        if *s == Step::Cmd(panel::cmd::SLEEP_OUT, &[]) {
            assert!(matches!(panel::INIT[i + 1], Step::Delay(ms) if ms >= 5));
        }
    }
    for s in panel::INIT {
        if let Step::Cmd(c, p) = s
            && matches!(c, 0xe0..=0xe2)
        {
            assert_eq!(p.len(), 15);
        }
    }
}

#[test]
fn words_and_windows() {
    let mut v = Vec::new();
    panel::words(&[0x2a, 0x01, 0xdf], &mut v);
    assert_eq!(v, [0, 0x2a, 0, 0x01, 0, 0xdf]);
    let (c, p) = panel::window(Rect::new(0, 0, 480, 320));
    assert_eq!((c, p), ([0, 0, 0x01, 0xdf], [0, 0, 0x01, 0x3f]));
    let (c, p) = panel::window(Rect::new(300, 7, 1, 2));
    assert_eq!((c, p), ([0x01, 0x2c, 0x01, 0x2c], [0, 7, 0, 8]));
}

#[test]
fn pixels_to_rgb565() {
    assert_eq!(panel::rgb565(0xff00_0000), 0x0000);
    assert_eq!(panel::rgb565(0xffff_ffff), 0xffff);
    assert_eq!(panel::rgb565(0x00ff_0000), 0xf800, "alpha ignored");
    assert_eq!(panel::rgb565(0xff00_ff00), 0x07e0);
    assert_eq!(panel::rgb565(0xff00_00ff), 0x001f);
    assert_eq!(
        panel::rgb565(0xff12_3456),
        (0x12 >> 3) << 11 | (0x34 >> 2) << 5 | 0x56 >> 3
    );
    let mut out = [0u8; 6];
    panel::pack_row(&[0xffff_0000, 0xff00_ff00, 0xff00_00ff], &mut out);
    assert_eq!(out, [0xf8, 0x00, 0x07, 0xe0, 0x00, 0x1f]);
    // The shorter side decides.
    let mut short = [0xaau8; 3];
    panel::pack_row(&[0xffff_ffff, 0xffff_ffff], &mut short);
    assert_eq!(short, [0xff, 0xff, 0xaa]);
}

/// A burst's answer for the given conversion results (as the controller clocks them out).
fn answer(z1: u16, z2: u16, xs: [u16; 5], ys: [u16; 5]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut put = |val: u16| {
        let w = val << 3;
        v.extend_from_slice(&[0, (w >> 8) as u8, w as u8]);
    };
    put(z1);
    put(z2);
    for i in 0..5 {
        put(xs[i]);
        put(ys[i]);
    }
    v
}

#[test]
fn touch_burst_and_reading() {
    let b = touch::burst();
    assert_eq!(b.len(), 36);
    assert_eq!(&b[..6], &[touch::cmd::Z1, 0, 0, touch::cmd::Z2, 0, 0]);
    assert_eq!(&b[6..12], &[touch::cmd::X, 0, 0, touch::cmd::Y, 0, 0]);
    // Every command keeps the pen interrupt on (power-down bits 00).
    for c in [touch::cmd::X, touch::cmd::Y, touch::cmd::Z1, touch::cmd::Z2] {
        assert_eq!(c & 0x83, 0x80);
    }

    // Outliers at either end are dropped; the middle three averaged.
    let r = touch::reading(&answer(
        400,
        1200,
        [2000, 2010, 1990, 3000, 100],
        [1000, 1003, 1006, 1009, 1012],
    ))
    .unwrap();
    assert_eq!((r.x, r.y), (2000, 1006));
    // Rt = 60 * 2000 / 4096 * (1200 / 400 - 1) = 58.6 -> 59.
    assert_eq!(r.pressure, 59);

    assert_eq!(
        touch::reading(&answer(0, 0, [1; 5], [1; 5])),
        Err(Reject::NoContact)
    );
    assert_eq!(
        touch::reading(&answer(400, 1200, [1000, 1100, 1200, 1300, 1400], [5; 5])),
        Err(Reject::Noisy)
    );
    assert!(
        matches!(touch::reading(&answer(20, 4000, [3000; 5], [5; 5])), Err(Reject::Light(p)) if p > 255)
    );
    assert_eq!(
        touch::reading(&answer(1, 1, [1; 5], [1; 5])[..35]),
        Err(Reject::Short)
    );
    // The busy bit and the trailing three bits are not part of the value.
    let mut a = answer(400, 400, [0xfff; 5], [0; 5]);
    for i in 0..12 {
        a[i * 3 + 1] |= 0x80;
        a[i * 3 + 2] |= 0x07;
    }
    let r = touch::reading(&a).unwrap();
    assert_eq!((r.x, r.y), (0xfff, 0));
}

#[test]
fn calibration_maps_edges_and_clamps() {
    let c = Calibration::default_for(Model::Waveshare35a, 90);
    let raw = |x, y| Raw { x, y, pressure: 50 };
    // Axes swapped: the Y reading is the screen's X, high on the left.
    assert_eq!(c.map(raw(268, 3936), 480, 320), (0, 0));
    assert_eq!(c.map(raw(3880, 227), 480, 320), (479, 319));
    assert_eq!(c.map(raw(2074, 2078), 480, 320), (240, 160));
    // Beyond the edges: clamped.
    assert_eq!(c.map(raw(0, 4095), 480, 320), (0, 0));
    assert_eq!(c.map(raw(4095, 0), 480, 320), (479, 319));

    // 270 is 90 turned half way round.
    let c270 = Calibration::default_for(Model::Waveshare35a, 270);
    for (x, y) in [(500, 600), (2000, 3000), (3500, 300)] {
        let (a, b) = c.map(raw(x, y), 480, 320);
        assert_eq!(c270.map(raw(x, y), 480, 320), (479 - a, 319 - b));
    }
    // Portrait: no swap; 180 mirrors 0.
    let (c0, c180) = (
        Calibration::default_for(Model::Waveshare35a, 0),
        Calibration::default_for(Model::Waveshare35a, 180),
    );
    assert!(!c0.swap && !c180.swap);
    for (x, y) in [(500, 600), (2000, 3000), (3500, 300)] {
        let (a, b) = c0.map(raw(x, y), 320, 480);
        assert_eq!(c180.map(raw(x, y), 320, 480), (319 - a, 479 - b));
    }
    // The same touch is the same point of the glass in rotations 0 and 90: portrait
    // (px, py) is landscape (py, 319 - px), as the address modes turn the picture.
    for (x, y) in [(500, 600), (2000, 3000), (3500, 300), (1200, 2500)] {
        let (lx, ly) = c.map(raw(x, y), 480, 320);
        let (px, py) = c0.map(raw(x, y), 320, 480);
        assert!(
            lx.abs_diff(py) <= 1 && ly.abs_diff(319 - px) <= 1,
            "({x}, {y})"
        );
    }
}

#[test]
fn damage_merges_and_bounds() {
    let mut d = Damage::new();
    d.add(Rect::new(0, 0, 0, 10));
    assert!(d.is_empty());
    d.add(Rect::new(0, 0, 10, 10));
    d.add(Rect::new(10, 0, 10, 10));
    assert_eq!(
        d.rects(),
        &[Rect::new(0, 0, 20, 10)],
        "touching rectangles merge"
    );
    d.add(Rect::new(100, 100, 5, 5));
    d.add(Rect::new(200, 0, 5, 5));
    d.add(Rect::new(0, 200, 5, 5));
    assert_eq!(d.rects().len(), MAX_RECTS);
    // A fifth far one: the cheapest pair merges, nothing is lost.
    let extra = Rect::new(300, 300, 5, 5);
    d.add(extra);
    assert_eq!(d.rects().len(), MAX_RECTS);
    let covered = |p: (u32, u32)| {
        d.rects()
            .iter()
            .any(|r| r.x <= p.0 && p.0 < r.right() && r.y <= p.1 && p.1 < r.bottom())
    };
    for p in [
        (0, 0),
        (19, 9),
        (100, 100),
        (200, 0),
        (0, 200),
        (300, 300),
        (304, 304),
    ] {
        assert!(covered(p), "{p:?}");
    }
    // A rectangle bridging two merges them all into one.
    let mut d = Damage::new();
    d.add(Rect::new(0, 0, 10, 10));
    d.add(Rect::new(50, 0, 10, 10));
    d.add(Rect::new(5, 5, 50, 1));
    assert_eq!(d.rects(), &[Rect::new(0, 0, 60, 10)]);
    let t = d.take();
    assert!(d.is_empty() && t.rects().len() == 1);
}

#[test]
fn rect_helpers() {
    let r = Rect::new(470, 310, 20, 20);
    assert_eq!(r.clip(480, 320), Some(Rect::new(470, 310, 10, 10)));
    assert_eq!(Rect::new(480, 0, 5, 5).clip(480, 320), None);
    assert!(Rect::new(0, 0, 10, 10).touches(&Rect::new(10, 10, 1, 1)));
    assert!(!Rect::new(0, 0, 10, 10).touches(&Rect::new(11, 0, 1, 1)));
}
