//! The progressive encoder's timing (ENCP, A.3 step 4) and its live scan position.
//!
//! U-Boot programs ENCP from the generic formula for every mode: MAX_PXCNT = htotal - 1,
//! HAVON_BEGIN..HAVON_END the active pixels, VAVON_BLINE..VAVON_ELINE the active lines,
//! MAX_LNCNT = vtotal - 1. `ENCP_INFO_READ` (measured on the bench) holds the line being scanned
//! in bits 28:16 and the pixel in bits 12:0; the driver assumes its line count is the one
//! VAVON_BLINE/ELINE are in (both start at the encoder's line 0), which the bench logs check.

/// First and last line of a range (inclusive).
pub type LineSpan = (u32, u32);

/// The running timing, in encoder pixels and lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub htotal: u32,
    pub vtotal: u32,
    /// First and last active pixel of a line.
    pub hactive_begin: u32,
    pub hactive_end: u32,
    /// First and last active line of a frame.
    pub vactive_begin: u32,
    pub vactive_end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingError {
    /// HAVON_BEGIN/END empty or past MAX_PXCNT.
    Horizontal,
    /// VAVON_BLINE/ELINE empty or past MAX_LNCNT.
    Vertical,
}

impl Timing {
    /// From the six registers' values.
    pub fn from_regs(
        max_pxcnt: u32,
        max_lncnt: u32,
        havon_begin: u32,
        havon_end: u32,
        vavon_bline: u32,
        vavon_eline: u32,
    ) -> Result<Timing, TimingError> {
        // The fields are at most 13 bits; anything wider is not a timing.
        let ok = |v: u32| v <= 0x1FFF;
        if !(ok(max_pxcnt) && ok(havon_begin) && ok(havon_end))
            || havon_end < havon_begin
            || havon_end > max_pxcnt
        {
            return Err(TimingError::Horizontal);
        }
        if !(ok(max_lncnt) && ok(vavon_bline) && ok(vavon_eline))
            || vavon_eline < vavon_bline
            || vavon_eline > max_lncnt
        {
            return Err(TimingError::Vertical);
        }
        Ok(Timing {
            htotal: max_pxcnt + 1,
            vtotal: max_lncnt + 1,
            hactive_begin: havon_begin,
            hactive_end: havon_end,
            vactive_begin: vavon_bline,
            vactive_end: vavon_eline,
        })
    }

    pub const fn width(&self) -> u32 {
        self.hactive_end - self.hactive_begin + 1
    }

    pub const fn height(&self) -> u32 {
        self.vactive_end - self.vactive_begin + 1
    }

    /// Whether `line` lies in the vertical blanking: after the last active line, or before the
    /// first (the encoder's frame starts with blanking: lines 0..VAVON_BLINE).
    pub const fn in_vblank(&self, line: u32) -> bool {
        line > self.vactive_end || line < self.vactive_begin
    }

    /// The blanking as two line ranges (inclusive): after the picture to the end of the frame,
    /// and from the frame's start to before the picture (either may be empty: `None`).
    pub const fn vblank(&self) -> (Option<LineSpan>, Option<LineSpan>) {
        let tail = if self.vactive_end + 1 < self.vtotal {
            Some((self.vactive_end + 1, self.vtotal - 1))
        } else {
            None
        };
        let head = if self.vactive_begin > 0 {
            Some((0, self.vactive_begin - 1))
        } else {
            None
        };
        (tail, head)
    }

    /// The pixel clock of a standard timing with these totals and active size (CEA-861 and
    /// VESA DMT figures), in kHz; `None` for any other. The totals alone cannot tell 1080p60
    /// from 1080p30 (same 2200 x 1125): the 60 Hz figure is given, the one U-Boot's EDID choice
    /// normally makes; the bench measures the real rate.
    pub fn pixel_khz(&self) -> Option<u32> {
        const KNOWN: [(u32, u32, u32, u32, u32); 15] = [
            (800, 525, 640, 480, 25_175),
            (858, 525, 720, 480, 27_000),
            (864, 625, 720, 576, 27_000),
            (1056, 628, 800, 600, 40_000),
            (1344, 806, 1024, 768, 65_000),
            (1650, 750, 1280, 720, 74_250),
            (1980, 750, 1280, 720, 74_250),
            (1680, 831, 1280, 800, 83_500),
            (1800, 1000, 1280, 960, 108_000),
            (1688, 1066, 1280, 1024, 108_000),
            (1904, 934, 1440, 900, 106_500),
            (2240, 1089, 1680, 1050, 146_250),
            (2200, 1125, 1920, 1080, 148_500),
            (2640, 1125, 1920, 1080, 148_500),
            (2080, 1235, 1920, 1200, 154_000),
        ];
        KNOWN
            .iter()
            .find(|k| {
                (k.0, k.1, k.2, k.3) == (self.htotal, self.vtotal, self.width(), self.height())
            })
            .map(|k| k.4)
    }

    /// Frames per 1000 s at `pixel_khz` (millihertz).
    pub fn refresh_mhz(&self, pixel_khz: u32) -> u32 {
        let px = self.htotal as u64 * self.vtotal as u64;
        if px == 0 {
            return 0;
        }
        (pixel_khz as u64 * 1_000_000 / px) as u32
    }
}

/// Nanoseconds per frame at `refresh_mhz` (60 Hz when unknown or zero).
pub const fn frame_ns(refresh_mhz: Option<u32>) -> u64 {
    match refresh_mhz {
        Some(r) if r > 0 => 1_000_000_000_000 / r as u64,
        _ => 16_666_667,
    }
}

/// The frame period measured from vertical-sync interrupts, whether or not the interrupt stayed
/// on between them (it is on only while a flip is in flight): starts at the mode's nominal
/// period (U-Boot's pixel clock is not exactly the standard one: 59.880 Hz measured for a
/// nominal 60) and follows every pair of interrupts at most [`Period::MAX_FRAMES`] frames apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Period {
    nominal: u64,
    period: u64,
    last: Option<u64>,
}

impl Period {
    /// Interrupts further apart than this many frames are not compared (the frame count between
    /// them would be ambiguous).
    pub const MAX_FRAMES: u64 = 120;
    /// The measured period stays within this of the nominal one (parts per million).
    pub const RANGE_PPM: u64 = 20_000;
    /// Intervals saying more than this away from the current period are ignored (ppm).
    pub const OUTLIER_PPM: u64 = 5_000;

    pub const fn new(nominal_ns: u64) -> Period {
        Period {
            nominal: nominal_ns,
            period: nominal_ns,
            last: None,
        }
    }

    /// A vertical-sync interrupt at `now` (ns): moves the period an eighth of the way to what
    /// the interval since the last one says. An interval off by more than [`Period::OUTLIER_PPM`]
    /// (an interrupt that was not a vertical sync: a stale flag when it is enabled) is ignored.
    pub fn vsync(&mut self, now: u64) {
        let p = self.period;
        if let Some(l) = self.last
            && now > l
        {
            let dt = now - l;
            let n = (dt + p / 2) / p;
            let sample = dt / n.max(1);
            if (1..=Self::MAX_FRAMES).contains(&n)
                && sample.abs_diff(p) <= p * Self::OUTLIER_PPM / 1_000_000
            {
                let moved = if sample >= p {
                    p + (sample - p) / 8
                } else {
                    p - (p - sample) / 8
                };
                let range = self.nominal * Self::RANGE_PPM / 1_000_000;
                self.period = moved.clamp(self.nominal - range, self.nominal + range);
            }
        }
        self.last = Some(now);
    }

    pub const fn ns(&self) -> u64 {
        self.period
    }

    /// The rate in millihertz.
    pub const fn mhz(&self) -> u32 {
        (1_000_000_000_000 / self.period) as u32
    }
}

/// The scan position `ENCP_INFO_READ` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanPos {
    pub line: u32,
    pub pixel: u32,
}

pub const fn scan_pos(info_read: u32) -> ScanPos {
    ScanPos {
        line: (info_read >> 16) & 0x1FFF,
        pixel: info_read & 0x1FFF,
    }
}
