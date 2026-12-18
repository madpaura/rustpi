//! Client input as the evdev events the compositor takes, and typed characters for the login
//! screen.

use alloc::vec::Vec;

use vibe_proto::mirror::Ev;
use vibe_rdp::input::{Button, Input};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const KEY_LEFTSHIFT: u16 = 42;

fn ev(typ: u16, code: u16, value: i32) -> Ev {
    Ev { typ, code, value }
}

fn button_code(b: Button) -> u16 {
    match b {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
        Button::Back => 0x113,
        Button::Forward => 0x114,
    }
}

/// The evdev key and whether Shift goes with it, for an ASCII character on a US layout.
fn ascii_key(c: char) -> Option<(u16, bool)> {
    const ROW: &[(&str, &str, u16)] = &[
        ("1234567890", "!@#$%^&*()", 2),
        ("qwertyuiop", "QWERTYUIOP", 16),
        ("asdfghjkl", "ASDFGHJKL", 30),
        ("zxcvbnm", "ZXCVBNM", 44),
    ];
    for (plain, shifted, first) in ROW {
        if let Some(i) = plain.find(c) {
            return Some((first + i as u16, false));
        }
        if let Some(i) = shifted.find(c) {
            return Some((first + i as u16, true));
        }
    }
    Some(match c {
        ' ' => (57, false),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        '\n' | '\r' => (28, false),
        '\t' => (15, false),
        _ => return None,
    })
}

/// The events for a batch of client input (each followed by a report).
pub fn to_evdev(input: &[Input]) -> Vec<Ev> {
    let mut v = Vec::new();
    for i in input {
        match *i {
            Input::Key { code, pressed } => v.push(ev(EV_KEY, code, pressed as i32)),
            Input::Unicode { ch, pressed } => {
                if let Some((code, shift)) = char::from_u32(ch as u32).and_then(ascii_key) {
                    if shift && pressed {
                        v.push(ev(EV_KEY, KEY_LEFTSHIFT, 1));
                    }
                    v.push(ev(EV_KEY, code, pressed as i32));
                    if shift && !pressed {
                        v.push(ev(EV_KEY, KEY_LEFTSHIFT, 0));
                    }
                }
            }
            Input::Move { x, y } => {
                v.push(ev(EV_ABS, 0, x as i32));
                v.push(ev(EV_ABS, 1, y as i32));
            }
            Input::Button { button, pressed, x, y } => {
                v.push(ev(EV_ABS, 0, x as i32));
                v.push(ev(EV_ABS, 1, y as i32));
                v.push(ev(EV_SYN, 0, 0));
                v.push(ev(EV_KEY, button_code(button), pressed as i32));
            }
            Input::Wheel { vertical, horizontal } => {
                let notches = |s: i16| {
                    let n = s as i32 / 120;
                    if n == 0 && s != 0 { s.signum() as i32 } else { n }
                };
                if vertical != 0 {
                    v.push(ev(EV_REL, REL_WHEEL, notches(vertical)));
                }
                if horizontal != 0 {
                    v.push(ev(EV_REL, REL_HWHEEL, notches(horizontal)));
                }
            }
            Input::Sync { .. } => continue,
        }
        v.push(ev(EV_SYN, 0, 0));
    }
    v
}

/// A typed character from a key press (US layout, `shift` held), for the login screen.
pub fn char_of(code: u16, shift: bool) -> Option<char> {
    (32u8..127)
        .map(|b| b as char)
        .find(|&c| ascii_key(c) == Some((code, shift)))
}
