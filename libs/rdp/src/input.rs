//! Input from the client (MS-RDPBCGR 2.2.8.1.1.3 slow path, 2.2.8.1.2 fast path), decoded to
//! [`Input`]: keys as Linux evdev codes (what the compositor's input stream carries), Unicode
//! characters, pointer moves, buttons and wheels in desktop coordinates, lock-key state.

use alloc::vec::Vec;

use crate::wire::{Bad, Reader, Res};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// A key by evdev code (`pressed` false: released).
    Key { code: u16, pressed: bool },
    /// A character the client typed by Unicode (an IME, an on-screen keyboard).
    Unicode { ch: u16, pressed: bool },
    Move { x: u16, y: u16 },
    Button { button: Button, pressed: bool, x: u16, y: u16 },
    /// Wheel steps (120 per notch; positive: away from the user / right).
    Wheel { vertical: i16, horizontal: i16 },
    /// Lock keys' state: scroll, num, caps (bits 0, 1, 2).
    Sync { locks: u8 },
}

/// Evdev code of a PC (set 1) scancode, `extended` for the E0-prefixed ones. 0: unknown.
pub fn evdev(scancode: u8, extended: bool) -> u16 {
    if !extended {
        // Set 1 scancodes 1..=0x58 are the evdev codes (KEY_ESC .. KEY_F12), as Linux's
        // atkbd table has them; a few above.
        return match scancode {
            0x01..=0x58 => scancode as u16,
            0x70 => 93,  // KEY_KATAKANAHIRAGANA
            0x73 => 89,  // KEY_RO
            0x79 => 92,  // KEY_HENKAN
            0x7b => 94,  // KEY_MUHENKAN
            0x7d => 124, // KEY_YEN
            _ => 0,
        };
    }
    match scancode {
        0x1c => 96,  // KEY_KPENTER
        0x1d => 97,  // KEY_RIGHTCTRL
        0x35 => 98,  // KEY_KPSLASH
        0x37 => 99,  // KEY_SYSRQ
        0x38 => 100, // KEY_RIGHTALT
        0x47 => 102, // KEY_HOME
        0x48 => 103, // KEY_UP
        0x49 => 104, // KEY_PAGEUP
        0x4b => 105, // KEY_LEFT
        0x4d => 106, // KEY_RIGHT
        0x4f => 107, // KEY_END
        0x50 => 108, // KEY_DOWN
        0x51 => 109, // KEY_PAGEDOWN
        0x52 => 110, // KEY_INSERT
        0x53 => 111, // KEY_DELETE
        0x5b => 125, // KEY_LEFTMETA
        0x5c => 126, // KEY_RIGHTMETA
        0x5d => 127, // KEY_COMPOSE
        0x5e => 116, // KEY_POWER
        0x5f => 142, // KEY_SLEEP
        0x20 => 113, // KEY_MUTE
        0x2e => 114, // KEY_VOLUMEDOWN
        0x30 => 115, // KEY_VOLUMEUP
        0x22 => 164, // KEY_PLAYPAUSE
        0x24 => 166, // KEY_STOPCD
        0x10 => 165, // KEY_PREVIOUSSONG
        0x19 => 163, // KEY_NEXTSONG
        _ => 0,
    }
}

/// Pointer flags (mouse events).
const PTR_HWHEEL: u16 = 0x0400;
const PTR_WHEEL: u16 = 0x0200;
const PTR_WHEEL_NEGATIVE: u16 = 0x0100;
const PTR_MOVE: u16 = 0x0800;
const PTR_DOWN: u16 = 0x8000;
const PTR_BUTTON1: u16 = 0x1000;
const PTR_BUTTON2: u16 = 0x2000;
const PTR_BUTTON3: u16 = 0x4000;
/// Extended mouse flags.
const PTRX_DOWN: u16 = 0x8000;
const PTRX_BUTTON1: u16 = 0x0001;
const PTRX_BUTTON2: u16 = 0x0002;

fn mouse(flags: u16, x: u16, y: u16, out: &mut Vec<Input>) {
    if flags & (PTR_WHEEL | PTR_HWHEEL) != 0 {
        let mut steps = (flags & 0x01ff) as i16;
        if flags & PTR_WHEEL_NEGATIVE != 0 {
            steps -= 0x200;
        }
        out.push(if flags & PTR_HWHEEL != 0 {
            Input::Wheel {
                vertical: 0,
                horizontal: steps,
            }
        } else {
            Input::Wheel {
                vertical: steps,
                horizontal: 0,
            }
        });
        return;
    }
    if flags & PTR_MOVE != 0 {
        out.push(Input::Move { x, y });
    }
    let pressed = flags & PTR_DOWN != 0;
    for (bit, button) in [
        (PTR_BUTTON1, Button::Left),
        (PTR_BUTTON2, Button::Right),
        (PTR_BUTTON3, Button::Middle),
    ] {
        if flags & bit != 0 {
            out.push(Input::Button {
                button,
                pressed,
                x,
                y,
            });
        }
    }
}

fn mouse_x(flags: u16, x: u16, y: u16, out: &mut Vec<Input>) {
    let pressed = flags & PTRX_DOWN != 0;
    for (bit, button) in [(PTRX_BUTTON1, Button::Back), (PTRX_BUTTON2, Button::Forward)] {
        if flags & bit != 0 {
            out.push(Input::Button {
                button,
                pressed,
                x,
                y,
            });
        }
    }
}

/// The events of a fast-path input PDU (the whole PDU, header included).
pub fn fast_path(pdu: &[u8]) -> Res<Vec<Input>> {
    let mut r = Reader::new(pdu);
    let h = r.u8()?;
    if h & 0x03 != 0 {
        return Err(Bad("not a fast-path input PDU"));
    }
    if h & 0xc0 != 0 {
        return Err(Bad("encrypted fast-path input (no RDP security here)"));
    }
    let l1 = r.u8()?;
    if l1 & 0x80 != 0 {
        r.u8()?;
    }
    let mut n = ((h >> 2) & 0x0f) as usize;
    if n == 0 {
        n = r.u8()? as usize;
    }
    let mut out = Vec::new();
    for _ in 0..n {
        let eh = r.u8()?;
        let (flags, code) = (eh & 0x1f, eh >> 5);
        match code {
            0 => {
                let sc = r.u8()?;
                out.push(Input::Key {
                    code: evdev(sc, flags & 0x02 != 0),
                    pressed: flags & 0x01 == 0,
                });
            }
            1 => {
                let f = r.u16()?;
                let (x, y) = (r.u16()?, r.u16()?);
                mouse(f, x, y, &mut out);
            }
            2 => {
                let f = r.u16()?;
                let (x, y) = (r.u16()?, r.u16()?);
                mouse_x(f, x, y, &mut out);
            }
            3 => out.push(Input::Sync { locks: flags & 0x07 }),
            4 => out.push(Input::Unicode {
                ch: r.u16()?,
                pressed: flags & 0x01 == 0,
            }),
            5 => {
                // Relative mouse (RDP 10): flags, dx, dy; not offered, skipped.
                r.skip(6)?;
            }
            _ => return Err(Bad("unknown fast-path input event")),
        }
    }
    out.retain(|e| !matches!(e, Input::Key { code: 0, .. }));
    Ok(out)
}

/// The events of a slow-path Input Event PDU (after its share data header).
pub fn slow_path(r: &mut Reader<'_>) -> Res<Vec<Input>> {
    let n = r.u16()? as usize;
    r.u16()?;
    let mut out = Vec::new();
    for _ in 0..n.min(256) {
        r.u32()?; // event time
        let t = r.u16()?;
        match t {
            0x0000 => {
                r.u16()?;
                let locks = r.u32()? as u8 & 0x07;
                out.push(Input::Sync { locks });
            }
            0x0004 => {
                let f = r.u16()?;
                let sc = r.u16()? as u8;
                r.u16()?;
                let code = evdev(sc, f & 0x0100 != 0);
                if code != 0 {
                    out.push(Input::Key {
                        code,
                        pressed: f & 0x8000 == 0,
                    });
                }
            }
            0x0005 => {
                let f = r.u16()?;
                let ch = r.u16()?;
                r.u16()?;
                out.push(Input::Unicode {
                    ch,
                    pressed: f & 0x8000 == 0,
                });
            }
            0x8001 => {
                let f = r.u16()?;
                let (x, y) = (r.u16()?, r.u16()?);
                mouse(f, x, y, &mut out);
            }
            0x8002 => {
                let f = r.u16()?;
                let (x, y) = (r.u16()?, r.u16()?);
                mouse_x(f, x, y, &mut out);
            }
            _ => {
                // Unknown event: its size is not known; stop here.
                break;
            }
        }
    }
    Ok(out)
}
