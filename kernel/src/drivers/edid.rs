//! Which video modes a monitor supports, from its EDID (the base block and CEA-861 extension
//! blocks, as the Raspberry Pi firmware reads them over HDMI).
//!
//! The modes offered are a fixed table of standard timings ([`STANDARD`]: CEA-861 and VESA
//! DMT/CVT reduced blanking), 60 Hz except 3840x2160, which also has a 30 Hz timing for links
//! that cannot carry 4K60 (the Pi 4's second HDMI port, or its first without
//! `hdmi_enable_4kp60`). A mode is offered when the monitor names it — a CEA video code, an
//! established timing bit, a standard timing, or a detailed timing of that size and refresh —
//! and its pixel clock fits the link; of two timings for one size the fastest that fits wins. The timings sent to the display are always the table's, never
//! the EDID's: a mode switch only ever programs a known-good, standard timing.

use alloc::vec::Vec;

/// A video mode's complete timing (porches and syncs in pixels / lines).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub width: u16,
    pub height: u16,
    pub clock_khz: u32,
    pub hfp: u16,
    pub hsync: u16,
    pub hbp: u16,
    pub vfp: u16,
    pub vsync: u16,
    pub vbp: u16,
    pub hsync_pos: bool,
    pub vsync_pos: bool,
    /// CEA-861 video identification code (0: none).
    pub vic: u8,
    /// Established timing: byte offset in the base block and bit.
    pub established: Option<(usize, u8)>,
}

impl Timing {
    pub const fn htotal(&self) -> u32 {
        self.width as u32 + self.hfp as u32 + self.hsync as u32 + self.hbp as u32
    }

    pub const fn vtotal(&self) -> u32 {
        self.height as u32 + self.vfp as u32 + self.vsync as u32 + self.vbp as u32
    }

    /// Refresh rate in millihertz.
    pub const fn refresh_mhz(&self) -> u32 {
        (self.clock_khz as u64 * 1_000_000 / (self.htotal() as u64 * self.vtotal() as u64)) as u32
    }
}

#[allow(clippy::too_many_arguments)]
const fn t(
    width: u16,
    height: u16,
    clock_khz: u32,
    h: (u16, u16, u16),
    v: (u16, u16, u16),
    pos: (bool, bool),
    vic: u8,
    established: Option<(usize, u8)>,
) -> Timing {
    Timing {
        width,
        height,
        clock_khz,
        hfp: h.0,
        hsync: h.1,
        hbp: h.2,
        vfp: v.0,
        vsync: v.1,
        vbp: v.2,
        hsync_pos: pos.0,
        vsync_pos: pos.1,
        vic,
        established,
    }
}

/// The modes offered, smallest first (60 Hz, plus 4K at 30 Hz).
pub const STANDARD: [Timing; 10] = [
    // VESA DMT 0x10.
    t(
        1024,
        768,
        65_000,
        (24, 136, 160),
        (3, 6, 29),
        (false, false),
        0,
        Some((0x24, 3)),
    ),
    // CEA-861 VIC 4 (also DMT 0x55).
    t(
        1280,
        720,
        74_250,
        (110, 40, 220),
        (5, 5, 20),
        (true, true),
        4,
        None,
    ),
    // VESA DMT 0x1B, CVT reduced blanking.
    t(
        1280,
        800,
        71_000,
        (48, 32, 80),
        (3, 6, 14),
        (true, false),
        0,
        None,
    ),
    // VESA DMT 0x2E, CVT-RB.
    t(
        1440,
        900,
        88_750,
        (48, 32, 80),
        (3, 6, 17),
        (true, false),
        0,
        None,
    ),
    // VESA DMT 0x39, CVT-RB.
    t(
        1680,
        1050,
        119_000,
        (48, 32, 80),
        (3, 6, 21),
        (true, false),
        0,
        None,
    ),
    // CEA-861 VIC 16 (also DMT 0x52).
    t(
        1920,
        1080,
        148_500,
        (88, 44, 148),
        (4, 5, 36),
        (true, true),
        16,
        None,
    ),
    // VESA DMT 0x44, CVT-RB.
    t(
        1920,
        1200,
        154_000,
        (48, 32, 80),
        (3, 6, 26),
        (true, false),
        0,
        None,
    ),
    // CVT-RB 2560x1440 (59.95 Hz), the timing 1440p monitors list as their native mode.
    t(
        2560,
        1440,
        241_500,
        (48, 32, 80),
        (3, 5, 33),
        (true, false),
        0,
        None,
    ),
    // CEA-861 VIC 95: 3840x2160 at 30 Hz (fits a 340 MHz link).
    t(
        3840,
        2160,
        297_000,
        (176, 88, 296),
        (8, 10, 72),
        (true, true),
        95,
        None,
    ),
    // CEA-861 VIC 97: 3840x2160 at 60 Hz (594 MHz: HDMI 2.0, the Pi 4's first port with
    // `hdmi_enable_4kp60`).
    t(
        3840,
        2160,
        594_000,
        (176, 88, 296),
        (8, 10, 72),
        (true, true),
        97,
        None,
    ),
];

/// What a monitor's EDID says it supports.
#[derive(Debug, Default)]
pub struct Supported {
    established: [u8; 3],
    /// Standard timings: width, height, refresh (Hz).
    standard: Vec<(u16, u16, u16)>,
    /// Detailed timings (progressive): width, height, refresh (mHz).
    detailed: Vec<(u16, u16, u32)>,
    /// CEA-861 video codes.
    vics: Vec<u8>,
}

const HEADER: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];

/// Reads `blocks` (128 bytes each: the base block, then extensions). `None` without a valid
/// base block header.
pub fn parse(blocks: &[[u8; 128]]) -> Option<Supported> {
    let base = blocks.first()?;
    if base[..8] != HEADER {
        return None;
    }
    let mut s = Supported {
        established: [base[0x23], base[0x24], base[0x25]],
        ..Supported::default()
    };
    for p in base[0x26..0x36].as_chunks::<2>().0 {
        if *p == [1, 1] || p[0] == 0 {
            continue;
        }
        let w = (p[0] as u16 + 31) * 8;
        let (num, den) = match p[1] >> 6 {
            0 => (10, 16),
            1 => (3, 4),
            2 => (4, 5),
            _ => (9, 16),
        };
        s.standard
            .push((w, w * num / den, (p[1] & 0x3f) as u16 + 60));
    }
    for d in base[0x36..0x7e].as_chunks::<18>().0 {
        detailed(d, &mut s.detailed);
    }
    for ext in &blocks[1..] {
        // CEA-861: tag 2; data blocks from byte 4 up to the detailed timings at byte `d`.
        if ext[0] != 2 {
            continue;
        }
        let d = (ext[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < d {
            let tag = ext[i] >> 5;
            let len = (ext[i] & 0x1f) as usize;
            let end = (i + 1 + len).min(d);
            if tag == 2 {
                for &v in &ext[i + 1..end] {
                    // Codes 1..64 may carry the "native" flag in bit 7 (CTA-861-F).
                    let vic = if v & 0x80 != 0 && (v & 0x7f) <= 64 {
                        v & 0x7f
                    } else {
                        v
                    };
                    if vic != 0 {
                        s.vics.push(vic);
                    }
                }
            }
            i = end;
        }
        let mut at = d;
        while at + 18 <= 127 {
            let dtd: &[u8; 18] = ext[at..at + 18].try_into().unwrap_or(&[0; 18]);
            detailed(dtd, &mut s.detailed);
            at += 18;
        }
    }
    Some(s)
}

/// A detailed timing descriptor (18 bytes): its size and refresh, if it is a progressive
/// timing (not a display descriptor).
fn detailed(d: &[u8; 18], out: &mut Vec<(u16, u16, u32)>) {
    let clock_10khz = u16::from_le_bytes([d[0], d[1]]) as u64;
    if clock_10khz == 0 || d[17] & 0x80 != 0 {
        return;
    }
    let w = d[2] as u16 | ((d[4] as u16 >> 4) << 8);
    let hblank = d[3] as u64 | ((d[4] as u64 & 0xf) << 8);
    let h = d[5] as u16 | ((d[7] as u16 >> 4) << 8);
    let vblank = d[6] as u64 | ((d[7] as u64 & 0xf) << 8);
    let total = (w as u64 + hblank) * (h as u64 + vblank);
    if total == 0 {
        return;
    }
    out.push((w, h, (clock_10khz * 10_000 * 1000 / total) as u32));
}

impl Supported {
    /// The monitor names `t` (its video code, its established bit, a standard or detailed
    /// timing of its size and refresh rate, within half a hertz).
    pub fn has(&self, t: &Timing) -> bool {
        let want = t.refresh_mhz();
        let near = |mhz: u32| mhz.abs_diff(want) <= 500;
        (t.vic != 0 && self.vics.contains(&t.vic))
            || t.established
                .is_some_and(|(byte, bit)| self.established[byte - 0x23] & (1 << bit) != 0)
            || self
                .standard
                .iter()
                .any(|&(w, h, hz)| (w, h) == (t.width, t.height) && near(hz as u32 * 1000))
            || self
                .detailed
                .iter()
                .any(|&(w, h, mhz)| (w, h) == (t.width, t.height) && near(mhz))
    }
}

/// The [`STANDARD`] modes the monitor supports within `max_clock_khz`: one per size, the
/// fastest (4K at 60 Hz over 30 Hz when both fit).
pub fn modes(s: &Supported, max_clock_khz: u32) -> Vec<Timing> {
    let mut out: Vec<Timing> = Vec::new();
    for t in STANDARD
        .iter()
        .filter(|t| t.clock_khz <= max_clock_khz && s.has(t))
    {
        match out
            .iter_mut()
            .find(|o| (o.width, o.height) == (t.width, t.height))
        {
            Some(o) if o.clock_khz < t.clock_khz => *o = *t,
            Some(_) => {}
            None => out.push(*t),
        }
    }
    out
}

crate::ktest!(
    fn edid_modes_from_a_monitor() {
        // A 1440p monitor: 1080p and 720p as CEA codes, 1440x900 and 1680x1050 as standard
        // timings, 1024x768 as an established timing, its native mode as a detailed timing.
        let mut b0 = [0u8; 128];
        b0[..8].copy_from_slice(&HEADER);
        b0[0x24] = 1 << 3;
        let std = [(1440u16, 0u8), (1680, 0), (1280, 3)]; // 16:10, 16:10, 16:9
        for (i, &(w, aspect)) in std.iter().enumerate() {
            b0[0x26 + 2 * i] = (w / 8 - 31) as u8;
            b0[0x27 + 2 * i] = aspect << 6; // 60 Hz
        }
        for i in std.len()..8 {
            b0[0x26 + 2 * i] = 1;
            b0[0x27 + 2 * i] = 1;
        }
        // 2560x1440@60, CVT-RB: 241.5 MHz, blanking 160 x 41.
        let dtd = [
            0x56, 0x5e, 0x00, 0xa0, 0xa0, 0xa0, 0x29, 0x50, 0x30, 0x20, 0x35, 0x00, 0, 0, 0, 0, 0,
            0x1a,
        ];
        b0[0x36..0x48].copy_from_slice(&dtd);
        b0[0x7e] = 1;
        let mut b1 = [0u8; 128];
        b1[0] = 2;
        b1[1] = 3;
        b1[2] = 8;
        b1[4] = (2 << 5) | 3; // video data block, 3 codes
        b1[5] = 0x80 | 16; // 1080p60, native
        b1[6] = 4; // 720p60
        b1[7] = 97; // 2160p60
        let s = parse(&[b0, b1]).unwrap();
        // 241.5 MHz / (2720 x 1481) = 59.9507 Hz; the value is truncated, like `refresh_mhz`.
        assert_eq!(s.detailed, [(2560, 1440, 59_950)]);
        let names =
            |v: Vec<Timing>| -> Vec<(u16, u16)> { v.iter().map(|t| (t.width, t.height)).collect() };
        // The Pi 3's default link limit: 1920x1200 and 1280x800 are not named.
        assert_eq!(
            names(modes(&s, 162_000)),
            [
                (1024, 768),
                (1280, 720),
                (1440, 900),
                (1680, 1050),
                (1920, 1080)
            ]
        );
        // A tighter link drops the larger ones.
        assert_eq!(
            names(modes(&s, 100_000)),
            [(1024, 768), (1280, 720), (1440, 900)]
        );
        // The Pi 4's links: 340 MHz adds the native 1440p (its detailed timing); 4K is named
        // only at 60 Hz (VIC 97), which needs 600 MHz.
        assert_eq!(names(modes(&s, 340_000)).last(), Some(&(2560, 1440)));
        let fast = modes(&s, 600_000);
        assert_eq!(names(fast.clone()).last(), Some(&(3840, 2160)));
        assert_eq!(fast.last().map(|t| t.clock_khz), Some(594_000));
        // A monitor naming both 4K codes gets one 4K mode: 30 Hz on a 340 MHz link, 60 Hz above.
        let mut both = parse(&[b0, b1]).unwrap();
        both.vics.push(95);
        let k4 = |m: Vec<Timing>| m.into_iter().filter(|t| t.width == 3840).collect::<Vec<_>>();
        assert_eq!(k4(modes(&both, 340_000)).iter().map(|t| t.vic).collect::<Vec<_>>(), [95]);
        assert_eq!(k4(modes(&both, 600_000)).iter().map(|t| t.vic).collect::<Vec<_>>(), [97]);
        // No header: nothing.
        assert!(parse(&[[0u8; 128]]).is_none());
        // The table's refresh rates are 60 Hz, or 30 Hz for 4K.
        for t in &STANDARD {
            let hz = t.refresh_mhz();
            assert!(
                (59_800..=60_200).contains(&hz) || (t.width == 3840 && hz.abs_diff(30_000) <= 100),
                "{:?}",
                t
            );
        }
    }
);
