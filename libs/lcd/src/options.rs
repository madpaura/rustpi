//! The `spilcd=` boot option: which panel is on the header and how to drive it.
//!
//! `spilcd=MODEL[,rotate=0|90|180|270][,mhz=N][,rgb][,madctl=0xNN][,notouch][,cal=L:R:T:B]
//! [,swapxy|noswapxy][,touchlog][,diag]`
//!
//! * `MODEL`: `35a` (also `waveshare35a`, `tft35a`, `on`): the 3.5" 480x320 ILI9486 board.
//! * `rotate`: the picture's rotation, as Linux's overlay counts it; 90 (the default) and 270
//!   are landscape (480x320), 0 and 180 portrait (320x480).
//! * `mhz`: the panel's SPI clock (1..=64, default 16, the overlay's; these boards often run at
//!   32 and above, and the picture breaks up where the shift registers give out).
//! * `rgb`: the panel's colour order is red-green-blue (red and blue were swapped).
//! * `madctl`: the panel's address-mode byte itself, overriding `rotate`'s (for a copy wired
//!   differently: mirrored pictures).
//! * `notouch`: leave the touch controller alone.
//! * `cal`: the raw touch readings at the screen's left, right, top and bottom edges (each
//!   0..=4095; a reversed pair flips that axis), after `swapxy`.
//! * `swapxy`/`noswapxy`: the touch controller's X reading follows the screen's Y and its Y
//!   the X, or not. Unset, and without `cal`, the board's usual calibration for the rotation.
//! * `touchlog`: log every touch's raw readings and the pixel they map to (to find `cal`).
//! * `diag`: no desktop on the panel; it cycles through the wiring variants
//!   ([`crate::panel::DIAG`]), each drawing as many bars as its number, for a board that stays
//!   white.

use crate::touch::Calibration;

/// The panels this library knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    /// The 3.5" 480x320 ILI9486 board with an XPT2046 (Linux's `waveshare35a`).
    Waveshare35a,
}

impl Model {
    pub fn name(self) -> &'static str {
        match self {
            Model::Waveshare35a => "3.5\" ILI9486 (waveshare35a)",
        }
    }

    /// The board's wiring.
    pub fn pins(self) -> Pins {
        match self {
            Model::Waveshare35a => Pins {
                dc: 24,
                reset: 25,
                pen: 17,
                panel_cs: 0,
                touch_cs: 1,
            },
        }
    }
}

/// GPIO lines and chip selects (SPI0's CE0/CE1) of a board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pins {
    /// Data/command: low while a command word is sent.
    pub dc: u32,
    /// The panel's reset, active low.
    pub reset: u32,
    /// The touch controller's pen interrupt, low while pressed.
    pub pen: u32,
    pub panel_cs: u8,
    pub touch_cs: u8,
}

/// Touch settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchOptions {
    pub cal: Calibration,
    /// Log raw readings.
    pub log: bool,
}

/// The parsed option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub model: Model,
    /// 0, 90, 180 or 270.
    pub rotate: u16,
    /// The panel's SPI clock in Hz.
    pub hz: u32,
    /// Blue-green-red colour order on the panel (the default).
    pub bgr: bool,
    /// An address-mode byte that replaces the rotation's.
    pub madctl: Option<u8>,
    /// `None`: no touch.
    pub touch: Option<TouchOptions>,
    /// Cycle through [`crate::panel::DIAG`] instead of showing the desktop.
    pub diag: bool,
}

/// The default panel clock: Linux's overlay's.
pub const DEFAULT_MHZ: u32 = 16;
/// The touch controller's clock (the XPT2046 converts at up to 125 kHz sampling: 2 MHz SPI).
pub const TOUCH_HZ: u32 = 2_000_000;

/// What was wrong with the option, naming the piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<'a> {
    /// No model, or one this library does not know.
    Model(&'a str),
    /// A setting that is not one of the documented ones.
    Unknown(&'a str),
    /// A setting with a value out of range or malformed.
    Value(&'a str),
}

impl Options {
    /// Parses the option's value (what follows `spilcd=`).
    pub fn parse(s: &str) -> Result<Options, Error<'_>> {
        let mut parts = s.split(',');
        let model = match parts.next().unwrap_or("") {
            "35a" | "waveshare35a" | "tft35a" | "on" => Model::Waveshare35a,
            m => return Err(Error::Model(m)),
        };
        let mut o = Options {
            model,
            rotate: 90,
            hz: DEFAULT_MHZ * 1_000_000,
            bgr: true,
            madctl: None,
            touch: None,
            diag: false,
        };
        let (mut touch, mut log, mut swap, mut cal) = (true, false, None, None);
        for p in parts {
            let (k, v) = p.split_once('=').map_or((p, None), |(k, v)| (k, Some(v)));
            match (k, v) {
                ("rotate", Some(v)) => match v.parse::<u16>() {
                    Ok(r @ (0 | 90 | 180 | 270)) => o.rotate = r,
                    _ => return Err(Error::Value(p)),
                },
                ("mhz", Some(v)) => match v.parse::<u32>() {
                    Ok(m @ 1..=64) => o.hz = m * 1_000_000,
                    _ => return Err(Error::Value(p)),
                },
                ("madctl", Some(v)) => {
                    let v = v
                        .strip_prefix("0x")
                        .or_else(|| v.strip_prefix("0X"))
                        .unwrap_or(v);
                    o.madctl = Some(u8::from_str_radix(v, 16).map_err(|_| Error::Value(p))?);
                }
                ("cal", Some(v)) => {
                    let mut n = [0u16; 4];
                    let mut it = v.split(':');
                    for slot in &mut n {
                        *slot = it
                            .next()
                            .and_then(|x| x.parse::<u16>().ok())
                            .filter(|&x| x <= 4095)
                            .ok_or(Error::Value(p))?;
                    }
                    if it.next().is_some() || n[0] == n[1] || n[2] == n[3] {
                        return Err(Error::Value(p));
                    }
                    cal = Some(n);
                }
                ("rgb", None) => o.bgr = false,
                ("notouch", None) => touch = false,
                ("swapxy", None) => swap = Some(true),
                ("noswapxy", None) => swap = Some(false),
                ("touchlog", None) => log = true,
                ("diag", None) => o.diag = true,
                _ => return Err(Error::Unknown(p)),
            }
        }
        if touch {
            let mut c = Calibration::default_for(o.model, o.rotate);
            if let Some(s) = swap {
                c.swap = s;
            }
            if let Some([l, r, t, b]) = cal {
                (c.left, c.right, c.top, c.bottom) = (l, r, t, b);
            }
            o.touch = Some(TouchOptions { cal: c, log });
        }
        Ok(o)
    }

    /// The picture's size in pixels for the rotation.
    pub fn size(&self) -> (u32, u32) {
        crate::panel::size(self.rotate)
    }

    /// The panel's address-mode byte.
    pub fn madctl(&self) -> u8 {
        self.madctl
            .unwrap_or_else(|| crate::panel::madctl(self.rotate, self.bgr))
    }
}
