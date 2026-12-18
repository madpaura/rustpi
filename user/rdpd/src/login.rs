//! The login screen a client sees when it did not send the right password with its request
//! (Windows' Remote Desktop sends none unless saved): drawn here, at the desktop's size, with
//! a password field typed into over RDP.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, Color, Font, GlyphCache, Point, Rect, TextStyle, draw_text, measure};

pub struct Login {
    pub width: u32,
    pub height: u32,
    pub px: Vec<u32>,
    pub typed: String,
    pub message: String,
    shift: bool,
    font: Option<&'static Font<'static>>,
    cache: GlyphCache,
}

/// What a key did.
pub enum Key {
    Nothing,
    /// Enter: check this password.
    Submit(String),
}

fn font() -> Option<&'static Font<'static>> {
    let bytes = vibe_rt::fs::map_static("/fonts/Lato-Regular.ttf").ok()?;
    let f = Font::from_bytes(bytes).ok()?;
    Some(alloc::boxed::Box::leak(alloc::boxed::Box::new(f)))
}

impl Login {
    pub fn new(width: u32, height: u32, message: &str) -> Login {
        let mut l = Login {
            width,
            height,
            px: vec![0; width as usize * height as usize],
            typed: String::new(),
            message: String::from(message),
            shift: false,
            font: font(),
            cache: GlyphCache::new(256 * 1024),
        };
        l.draw();
        l
    }

    /// Redraws the whole screen.
    pub fn draw(&mut self) {
        let (w, h) = (self.width as i32, self.height as i32);
        let Some(mut c) = Canvas::new(&mut self.px, w, h, self.width as usize) else {
            return;
        };
        c.fill_rect(Rect::new(0, 0, w, h), Color::rgb(0x12, 0x3a, 0x44));
        let (cw, ch) = (420.min(w - 20), 230.min(h - 20));
        let (cx, cy) = ((w - cw) / 2, (h - ch) / 2);
        c.fill_rounded_rect(Rect::new(cx, cy, cw, ch), 14.0, Color::rgb(0xf4, 0xf6, 0xf7));
        let field = Rect::new(cx + 30, cy + 110, cw - 60, 40);
        c.fill_rounded_rect(field, 8.0, Color::rgb(0xff, 0xff, 0xff));
        c.stroke_rect(field, 1, Color::rgb(0x2a, 0x9d, 0x8f));
        let Some(font) = self.font else { return };
        let title = TextStyle::new(font, 26.0, Color::rgb(0x12, 0x3a, 0x44));
        let body = TextStyle::new(font, 15.0, Color::rgb(0x44, 0x55, 0x5a));
        let bad = TextStyle::new(font, 14.0, Color::rgb(0xc0, 0x39, 0x2b));
        let centre = |s: &TextStyle<'_>, t: &str| cx + (cw - measure(s, t) as i32) / 2;
        draw_text(&mut c, &mut self.cache, &title, Point::new(centre(&title, "RustPi"), cy + 50), "RustPi");
        let hint = "Enter the remote desktop password";
        draw_text(&mut c, &mut self.cache, &body, Point::new(centre(&body, hint), cy + 85), hint);
        let dots: String = core::iter::repeat_n('\u{2022}', self.typed.chars().count()).collect();
        draw_text(&mut c, &mut self.cache, &body, Point::new(field.x + 14, field.y + 26), &dots);
        if !self.message.is_empty() {
            let m = self.message.clone();
            draw_text(&mut c, &mut self.cache, &bad, Point::new(centre(&bad, &m), cy + 185), &m);
        }
    }

    /// A key from the client (evdev code). Shift is tracked here.
    pub fn key(&mut self, code: u16, pressed: bool) -> Key {
        if code == 42 || code == 54 {
            self.shift = pressed;
            return Key::Nothing;
        }
        if !pressed {
            return Key::Nothing;
        }
        match code {
            28 | 96 => return Key::Submit(core::mem::take(&mut self.typed)),
            14 => {
                self.typed.pop();
            }
            1 => self.typed.clear(),
            _ => {
                if let Some(c) = crate::keys::char_of(code, self.shift)
                    && self.typed.len() < 128
                {
                    self.typed.push(c);
                }
            }
        }
        self.draw();
        Key::Nothing
    }

    /// A character typed by Unicode (an IME, an on-screen keyboard).
    pub fn unicode(&mut self, ch: u16) -> Key {
        match char::from_u32(ch as u32) {
            Some('\r') | Some('\n') => Key::Submit(core::mem::take(&mut self.typed)),
            Some(c) if !c.is_control() && self.typed.len() < 128 => {
                self.typed.push(c);
                self.draw();
                Key::Nothing
            }
            _ => Key::Nothing,
        }
    }
}
