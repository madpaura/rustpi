//! The ILI9486 panel of the 3.5" board: start-up, address modes, windows, pixels.
//!
//! The panel itself is 320x480 (portrait); the address mode turns it (`MV` swaps rows and
//! columns, `MX`/`MY` mirror), so the window commands and the pixel stream are in the picture's
//! orientation and no pixel is moved by software.

use alloc::vec::Vec;

use crate::Rect;

/// The panel's own width and height (portrait).
pub const NATIVE: (u32, u32) = (320, 480);

/// Commands (MIPI DCS numbering, which the ILI9486 follows).
pub mod cmd {
    pub const SLEEP_OUT: u8 = 0x11;
    pub const DISPLAY_ON: u8 = 0x29;
    pub const COLUMN_ADDRESS: u8 = 0x2a;
    pub const PAGE_ADDRESS: u8 = 0x2b;
    pub const MEMORY_WRITE: u8 = 0x2c;
    pub const ADDRESS_MODE: u8 = 0x36;
    pub const PIXEL_FORMAT: u8 = 0x3a;
}

/// Address-mode bits.
pub mod madctl {
    /// Row address order (mirror vertically).
    pub const MY: u8 = 0x80;
    /// Column address order (mirror horizontally).
    pub const MX: u8 = 0x40;
    /// Row/column exchange.
    pub const MV: u8 = 0x20;
    /// Blue-green-red order.
    pub const BGR: u8 = 0x08;
}

/// One step of the start-up sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A command with its parameters.
    Cmd(u8, &'static [u8]),
    /// The address-mode command with the rotation's byte ([`madctl`]).
    AddressMode,
    /// Wait this many milliseconds.
    Delay(u32),
}

/// The start-up sequence after the hardware reset: Linux's `waveshare35a` overlay's `init`
/// (interface mode, sleep out and its 255 ms, 16 bits per pixel, power control, VCOM, the
/// positive, negative and digital gamma tables, sleep out, display on), with the address mode
/// at both places it sets one.
pub const INIT: &[Step] = &[
    Step::Cmd(0xb0, &[0x00]),
    Step::Cmd(cmd::SLEEP_OUT, &[]),
    Step::Delay(255),
    Step::Cmd(cmd::PIXEL_FORMAT, &[0x55]),
    Step::AddressMode,
    Step::Cmd(0xc2, &[0x44]),
    Step::Cmd(0xc5, &[0x00, 0x00, 0x00, 0x00]),
    Step::Cmd(
        0xe0,
        &[
            0x0f, 0x1f, 0x1c, 0x0c, 0x0f, 0x08, 0x48, 0x98, 0x37, 0x0a, 0x13, 0x04, 0x11, 0x0d,
            0x00,
        ],
    ),
    Step::Cmd(
        0xe1,
        &[
            0x0f, 0x32, 0x2e, 0x0b, 0x0d, 0x05, 0x47, 0x75, 0x37, 0x06, 0x10, 0x03, 0x24, 0x20,
            0x00,
        ],
    ),
    Step::Cmd(
        0xe2,
        &[
            0x0f, 0x32, 0x2e, 0x0b, 0x0d, 0x05, 0x47, 0x75, 0x37, 0x06, 0x10, 0x03, 0x24, 0x20,
            0x00,
        ],
    ),
    Step::AddressMode,
    Step::Cmd(cmd::SLEEP_OUT, &[]),
    // The datasheet's 5 ms after sleep out before the next command.
    Step::Delay(10),
    Step::Cmd(cmd::DISPLAY_ON, &[]),
];

/// The picture's size for a rotation (90 and 270: landscape).
pub fn size(rotate: u16) -> (u32, u32) {
    match rotate {
        90 | 270 => (NATIVE.1, NATIVE.0),
        _ => NATIVE,
    }
}

/// The address-mode byte for a rotation, as Linux's fbtft sets it for these panels (90 is
/// `MV | BGR`, the overlay's own `0x28`).
pub fn madctl(rotate: u16, bgr: bool) -> u8 {
    use madctl::*;
    let m = match rotate {
        90 => MV,
        180 => MY,
        270 => MY | MX | MV,
        _ => MX,
    };
    if bgr { m | BGR } else { m }
}

/// Appends `bytes` as the bus's 16-bit words (high byte zero), the form of every command and
/// parameter.
pub fn words(bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(bytes.len() * 2);
    for &b in bytes {
        out.extend_from_slice(&[0, b]);
    }
}

/// The parameters of the column and page address commands that open a window on `r`
/// (non-empty): first and last column, first and last row, big-endian.
pub fn window(r: Rect) -> ([u8; 4], [u8; 4]) {
    let (x0, x1) = (r.x as u16, (r.right() - 1) as u16);
    let (y0, y1) = (r.y as u16, (r.bottom() - 1) as u16);
    let be = |a: u16, b: u16| [(a >> 8) as u8, a as u8, (b >> 8) as u8, b as u8];
    (be(x0, x1), be(y0, y1))
}

/// How a board may differ from Linux's description of it: what the diagnostic mode tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wiring {
    /// The reset line is active high (pulsed high, left low).
    pub reset_high: bool,
    /// A 16-bit word's significant byte goes first on the bus (`[0, b]`, Linux's), else last.
    pub be_words: bool,
    /// The data/command line is high for a command.
    pub dc_high_cmd: bool,
}

/// Linux's: reset active low, big-endian words, data/command low for a command.
pub const LINUX: Wiring = Wiring {
    reset_high: false,
    be_words: true,
    dc_high_cmd: false,
};

/// The diagnostic mode's variants, in order: trial `n` (from 1) draws `n` bars.
pub const DIAG: [Wiring; 8] = {
    let mut v = [LINUX; 8];
    let mut i = 0;
    while i < 8 {
        v[i] = Wiring {
            reset_high: i & 4 != 0,
            be_words: i & 2 == 0,
            dc_high_cmd: i & 1 != 0,
        };
        i += 1;
    }
    v
};

/// [`words`] in a wiring's byte order.
pub fn words_in(w: Wiring, bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(bytes.len() * 2);
    for &b in bytes {
        out.extend_from_slice(&if w.be_words { [0, b] } else { [b, 0] });
    }
}

/// `n` vertical bars across a `width`-pixel row, alternating a colour and black, as RGB565 in
/// a wiring's byte order (the row to repeat for every line).
pub fn bars_row(w: Wiring, n: u32, width: u32) -> Vec<u8> {
    let n = n.max(1);
    let mut row = Vec::with_capacity(width as usize * 2);
    for x in 0..width {
        // 2n - 1 equal stripes: bars on the even ones, black between.
        let stripe = x * (2 * n - 1) / width;
        let px: u16 = if stripe.is_multiple_of(2) { 0xf800 } else { 0 };
        let b = if w.be_words {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        row.extend_from_slice(&b);
    }
    row
}

/// A system pixel (`0xAARRGGBB`, alpha ignored as by every scanout) as the panel's RGB565.
#[inline]
pub fn rgb565(px: u32) -> u16 {
    let (r, g, b) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
    ((r >> 3) << 11 | (g >> 2) << 5 | b >> 3) as u16
}

/// Converts a row of system pixels into the panel's big-endian RGB565 (`dst` holds two bytes
/// per pixel; the shorter of the two decides).
pub fn pack_row(src: &[u32], dst: &mut [u8]) {
    for (px, out) in src.iter().zip(dst.as_chunks_mut::<2>().0) {
        *out = rgb565(*px).to_be_bytes();
    }
}
