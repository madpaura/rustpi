//! The XPT2046 resistive touch controller (ADS7846-compatible): conversion commands, a burst of
//! samples filtered into one reading, the touch's pressure, and the calibration from raw
//! readings to screen pixels.
//!
//! A conversion is three bytes on the bus: the command, then the 12-bit result in the next two
//! (after one busy bit). Every command here leaves power-down mode 00: the converter sleeps
//! between conversions and the pen interrupt stays on, so the interrupt line says whether the
//! screen is pressed whenever no conversion is running.

use alloc::vec::Vec;

use crate::options::Model;

/// Start bit, 12 bits, differential reference, power-down 00; channels as Linux's `ads7846`
/// names them.
pub mod cmd {
    pub const X: u8 = 0xd0;
    pub const Y: u8 = 0x90;
    pub const Z1: u8 = 0xb0;
    pub const Z2: u8 = 0xc0;
}

/// Samples of each axis in a burst (the middle three are kept).
pub const SAMPLES: usize = 5;
/// The most the kept samples of an axis may spread (raw units, of 4096 across the screen):
/// more is a finger landing or leaving, and the burst is dropped.
pub const MAX_SPREAD: u16 = 96;
/// The touch plate's X resistance (ohms), as the overlay gives it.
pub const X_PLATE_OHMS: u32 = 60;
/// Readings with a touch resistance above this are too light to trust (the overlay's
/// `ti,pressure-max`).
pub const PRESSURE_MAX: u32 = 255;

/// The bytes to send for a burst: Z1, Z2, then [`SAMPLES`] pairs of X and Y.
pub fn burst() -> Vec<u8> {
    let mut v = Vec::with_capacity((2 + 2 * SAMPLES) * 3);
    for c in [cmd::Z1, cmd::Z2] {
        v.extend_from_slice(&[c, 0, 0]);
    }
    for _ in 0..SAMPLES {
        v.extend_from_slice(&[cmd::X, 0, 0, cmd::Y, 0, 0]);
    }
    v
}

/// The 12-bit result of conversion `i` in a burst's answer.
fn value(rx: &[u8], i: usize) -> Option<u16> {
    let b = rx.get(i * 3..i * 3 + 3)?;
    Some(((b[1] as u16) << 8 | b[2] as u16) >> 3 & 0xfff)
}

/// One filtered reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raw {
    pub x: u16,
    pub y: u16,
    /// The touch's resistance in ohms (Linux's `ads7846` formula); 0: no contact.
    pub pressure: u32,
}

/// Why a burst gave no reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The answer is shorter than [`burst`].
    Short,
    /// No contact (Z1 is 0).
    NoContact,
    /// Too light a touch ([`PRESSURE_MAX`]).
    Light(u32),
    /// The samples disagree ([`MAX_SPREAD`]).
    Noisy,
}

/// Mean of the middle three of [`SAMPLES`] values, or `None` when they spread too far.
fn middle(mut v: [u16; SAMPLES]) -> Option<u16> {
    v.sort_unstable();
    let mid = &v[1..SAMPLES - 1];
    let spread = mid[mid.len() - 1] - mid[0];
    (spread <= MAX_SPREAD)
        .then(|| (mid.iter().map(|&x| x as u32).sum::<u32>() / mid.len() as u32) as u16)
}

/// Reads a burst's answer (the bytes clocked in while [`burst`] went out).
pub fn reading(rx: &[u8]) -> Result<Raw, Reject> {
    let (z1, z2) = (
        value(rx, 0).ok_or(Reject::Short)?,
        value(rx, 1).ok_or(Reject::Short)?,
    );
    let (mut xs, mut ys) = ([0u16; SAMPLES], [0u16; SAMPLES]);
    for i in 0..SAMPLES {
        xs[i] = value(rx, 2 + 2 * i).ok_or(Reject::Short)?;
        ys[i] = value(rx, 3 + 2 * i).ok_or(Reject::Short)?;
    }
    if z1 == 0 {
        return Err(Reject::NoContact);
    }
    let (x, y) = (
        middle(xs).ok_or(Reject::Noisy)?,
        middle(ys).ok_or(Reject::Noisy)?,
    );
    // Rt = X plate * X / 4096 * (Z2 / Z1 - 1), rounded as Linux does.
    let rt =
        (z2.saturating_sub(z1) as u64 * x as u64 * X_PLATE_OHMS as u64 / z1 as u64 + 2047) >> 12;
    let pressure = rt.min(u32::MAX as u64) as u32;
    if pressure > PRESSURE_MAX {
        return Err(Reject::Light(pressure));
    }
    Ok(Raw { x, y, pressure })
}

/// From raw readings to screen pixels: the readings at the screen's edges, after an optional
/// swap of the two axes. A pair given high-to-low flips that axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calibration {
    /// The controller's X reading follows the screen's Y (and its Y the X).
    pub swap: bool,
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
}

impl Calibration {
    /// The board's usual calibration. For rotation 90, the one shipped with the board's own
    /// Linux scripts (X11: axes swapped, `3936 227 268 3880`); the other rotations follow from
    /// it through the panel's address modes ([`crate::panel::madctl`]): 270 reverses both
    /// edges, 0 and 180 are portrait without the swap.
    pub fn default_for(model: Model, rotate: u16) -> Calibration {
        let Model::Waveshare35a = model;
        let (swap, left, right, top, bottom) = match rotate {
            90 => (true, 3936, 227, 268, 3880),
            270 => (true, 227, 3936, 3880, 268),
            180 => (false, 268, 3880, 227, 3936),
            _ => (false, 3880, 268, 3936, 227),
        };
        Calibration {
            swap,
            left,
            right,
            top,
            bottom,
        }
    }

    /// The pixel a reading points at on a `width x height` screen, clamped to it.
    pub fn map(&self, raw: Raw, width: u32, height: u32) -> (u32, u32) {
        let (a, b) = if self.swap {
            (raw.y, raw.x)
        } else {
            (raw.x, raw.y)
        };
        (
            axis(a, self.left, self.right, width),
            axis(b, self.top, self.bottom, height),
        )
    }
}

/// `v` between the readings `lo` (pixel 0) and `hi` (pixel `size - 1`), rounded and clamped.
fn axis(v: u16, lo: u16, hi: u16, size: u32) -> u32 {
    let span = hi as i64 - lo as i64;
    if span == 0 || size == 0 {
        return 0;
    }
    let max = size as i64 - 1;
    let p = (v as i64 - lo as i64) * max;
    // Rounded division with the sign of `span` (either way round).
    let q = if (p >= 0) == (span > 0) {
        (p + span / 2) / span
    } else {
        (p - span / 2) / span
    };
    q.clamp(0, max) as u32
}
