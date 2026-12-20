//! Small SPI displays on the Raspberry Pi's header: everything the kernel's `spi_lcd` driver
//! needs that touches no hardware (pure library, no syscalls, host-tested).
//!
//! The one model so far is the common "3.5inch RPi Display" (Waveshare's 3.5" (A) and its many
//! copies, Linux's `waveshare35a`/`tft35a` overlay): a 320x480 ILI9486 panel behind two 74HC4094
//! shift registers and a 74HC4040 counter that turn SPI0 into the panel's 16-bit parallel bus,
//! plus an XPT2046 resistive touch controller on the same bus. Its facts come from Linux's
//! overlay and `fb_ili9486`/`fb_ili9341` drivers and the parts' datasheets:
//!
//! * SPI0, mode 0: the panel on CE0 (16 MHz in the overlay), the touch controller on CE1
//!   (2 MHz); GPIO 24 is the panel's data/command line (low: command), GPIO 25 its reset
//!   (low: reset), GPIO 17 the touch controller's pen interrupt (low while pressed).
//! * Every command and every parameter is one 16-bit word, high byte zero: the shift registers
//!   load 16 bits per write strobe, so a transfer is always an even number of bytes. Pixels are
//!   RGB565, big-endian, one word each.
//!
//! * [`options`]: the `spilcd=` boot option.
//! * [`panel`]: the panel's start-up sequence, address modes by rotation, the window commands
//!   and the conversion of the system's 32-bit pixels to the panel's.
//! * [`touch`]: the XPT2046's conversion commands, filtering of a burst of samples, pressure,
//!   and calibration from raw readings to screen pixels.
//! * [`damage`]: the screen areas still to send, merged into a few rectangles.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod damage;
pub mod options;
pub mod panel;
pub mod touch;

/// A rectangle in screen pixels (`x`, `y` top-left; `w`, `h` size).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    pub const fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }

    /// Intersection with `[0, width) x [0, height)`; `None` if empty.
    pub fn clip(&self, width: u32, height: u32) -> Option<Rect> {
        let r = self.right().min(width);
        let b = self.bottom().min(height);
        (self.x < r && self.y < b).then(|| Rect::new(self.x, self.y, r - self.x, b - self.y))
    }

    /// Smallest rectangle holding both (an empty one is ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect::new(
            x,
            y,
            self.right().max(o.right()) - x,
            self.bottom().max(o.bottom()) - y,
        )
    }

    /// Do they overlap or touch (share an edge)?
    pub fn touches(&self, o: &Rect) -> bool {
        self.x <= o.right() && o.x <= self.right() && self.y <= o.bottom() && o.y <= self.bottom()
    }
}

#[cfg(test)]
mod tests;
