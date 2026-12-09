//! The Bay style's app icons: full-bleed tiles drawn as vectors (so every UI scale gets
//! crisp ones), in vibeOS's own design: a smooth rounded square, a diagonal two-tone gradient,
//! a soft top highlight, a thin glass edge, and white or coloured artwork with a faint shadow.
//! Apps are told apart by their `vibe_ui::Icon`; one without a drawing of its own gets its
//! line icon, large and white, on a tint of its own.
//!
//! Icons are rendered once per size into a small cache ([`AppIcons`]).

use alloc::vec::Vec;
use vibe_gfx::{Canvas, Color, GradientStop, Path, PointF, Rect, Surface, Transform};
use vibe_ui::{Icon, IconCache};

/// What a tile shows: an app's icon, or the launcher.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tile {
    App(Icon),
    Launcher,
}

/// Rendered icons by tile and size (bounded: the oldest goes first).
pub(crate) struct AppIcons {
    cache: Vec<(Tile, i32, Surface<'static>)>,
}

const CACHE_MAX: usize = 40;

impl AppIcons {
    pub fn new() -> AppIcons {
        AppIcons { cache: Vec::new() }
    }

    /// The icon for `t` at `size` pixels square, rendered on first use.
    pub fn get(&mut self, t: Tile, size: i32, icons: &mut IconCache) -> &Surface<'static> {
        let k = match self.cache.iter().position(|(a, s, _)| *a == t && *s == size) {
            Some(k) => k,
            None => {
                if self.cache.len() >= CACHE_MAX {
                    self.cache.remove(0);
                }
                self.cache.push((t, size, render(t, size, icons)));
                self.cache.len() - 1
            }
        };
        &self.cache[k].2
    }
}

/// The tile's outline: a rounded square whose corners ease into the sides (no visible joint,
/// unlike a circular arc), `s` pixels square at `(x, y)`.
pub(crate) fn outline(x: f32, y: f32, s: f32) -> Path {
    let a = s * 0.40; // how far along each side the corner curve reaches
    let k = a * 0.16; // control points close to the corner: a squarer, smoother turn
    let (x1, y1) = (x + s, y + s);
    let mut p = Path::new();
    p.move_to(x + a, y)
        .line_to(x1 - a, y)
        .cubic_to(x1 - k, y, x1, y + k, x1, y + a)
        .line_to(x1, y1 - a)
        .cubic_to(x1, y1 - k, x1 - k, y1, x1 - a, y1)
        .line_to(x + a, y1)
        .cubic_to(x + k, y1, x, y1 - k, x, y1 - a)
        .line_to(x, y + a)
        .cubic_to(x, y + k, x + k, y, x + a, y)
        .close();
    p
}

fn render(t: Tile, size: i32, icons: &mut IconCache) -> Surface<'static> {
    let mut out = Surface::new(size, size);
    let s = size as f32;
    {
        let mut c = out.canvas();
        let full = Rect::new(0, 0, size, size);
        let (top, bottom) = colors(t);
        c.fill_gradient_angle(full, 70.0, &[GradientStop::new(0.0, top), GradientStop::new(1.0, bottom)]);
        art(&mut c, t, s, icons);
        // Light from above: a soft sheen over the upper part.
        c.fill_gradient_angle(
            Rect::new(0, 0, size, size / 2),
            90.0,
            &[GradientStop::new(0.0, Color::rgba(255, 255, 255, 46)), GradientStop::new(1.0, Color::rgba(255, 255, 255, 0))],
        );
    }
    // Cut to the outline (premultiplied: every channel scales with the coverage).
    let mut mask = Surface::new(size, size);
    mask.canvas().fill_path(&outline(0.0, 0.0, s), Color::rgba(255, 255, 255, 255));
    for (p, m) in out.pixels_mut().iter_mut().zip(mask.pixels()) {
        let a = m >> 24;
        if a == 255 {
            continue;
        }
        let sc = |v: u32| ((v & 0xff) * a + 127) / 255;
        *p = sc(*p >> 24) << 24 | sc(*p >> 16) << 16 | sc(*p >> 8) << 8 | sc(*p);
    }
    // A thin glass edge.
    let e = (s / 64.0).max(0.75);
    out.canvas().stroke_path(&outline(e / 2.0, e / 2.0, s - e), e, Color::rgba(255, 255, 255, 52));
    out
}

/// The background gradient (top-left, bottom-right).
fn colors(t: Tile) -> (Color, Color) {
    let (a, b) = match t {
        Tile::Launcher => (0x3FD6C2, 0x0B7F8F),
        Tile::App(i) => match i {
            Icon::Folder => (0x6CB8FF, 0x1E66D8),
            Icon::Terminal => (0x41464F, 0x14161A),
            Icon::Edit | Icon::FileText => (0xFFC25A, 0xF0741C),
            Icon::Note => (0xFFE27A, 0xF5B82E),
            Icon::Calculator => (0x3A3D45, 0x131418),
            Icon::Cpu | Icon::Memory => (0x2BD39B, 0x0A7E66),
            Icon::Settings => (0xD9DDE3, 0x868D98),
            Icon::Star => (0x9B6BFF, 0xF2589E),
            Icon::Info => (0xF06A45, 0x9C2A17),
            Icon::Grid => (0x6A72F5, 0x3436B8),
            Icon::Wifi => (0x5CC8FF, 0x1C82E0),
            Icon::Bluetooth => (0x3D7BFF, 0x1638B0),
            Icon::Play => (0xFF5A6E, 0xB81F6E),
            Icon::Clock => (0xB8F05A, 0x1C9C78),
            Icon::Image => (0xFFB36B, 0xE84B6A),
            Icon::Volume => (0xFF7AB6, 0xC2307A),
            Icon::Network => (0x52D6FF, 0x2470D0),
            _ => {
                // Any other app: a hue from its icon, so neighbours differ.
                const HUES: [(u32, u32); 6] =
                    [(0x7FD8C8, 0x168A80), (0x8FB4F5, 0x2F5FC0), (0xF7C27A, 0xC8741A), (0xF59AAE, 0xB83A62), (0xB9A6F5, 0x6046B8), (0xA4DB8E, 0x3D8A3A)];
                let (a, b) = HUES[i as usize % HUES.len()];
                (a, b)
            }
        },
    };
    (Color::hex(a), Color::hex(b))
}

/// `(cos a, sin a)` without `libm`.
fn dir(a: f32) -> (f32, f32) {
    let p = Transform::rotate(a).apply(PointF::new(1.0, 0.0));
    (p.x, p.y)
}

/// Fills `p` with `col` over a faint shadow just below it.
fn shadowed(c: &mut Canvas<'_>, p: &Path, s: f32, col: Color) {
    let mut sh = Path::new();
    sh.append(p, &Transform::translate(0.0, s * 0.022));
    c.fill_path(&sh, Color::rgba(0, 0, 0, 46));
    c.fill_path(p, col);
}

fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let mut p = Path::new();
    p.rounded_rect(x, y, w, h, r);
    p
}

const WHITE: Color = Color(0xffff_ffff);

/// The artwork, in a `s`-pixel square.
fn art(c: &mut Canvas<'_>, t: Tile, s: f32, icons: &mut IconCache) {
    let u = |v: f32| v * s;
    let line = |c: &mut Canvas<'_>, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, col: Color| {
        c.draw_line(PointF::new(u(x0), u(y0)), PointF::new(u(x1), u(y1)), u(w), col);
    };
    match t {
        Tile::Launcher => {
            // Nine soft dots: everything, one click away.
            for k in 0..9 {
                let (cx, cy) = (0.29 + 0.21 * (k % 3) as f32, 0.29 + 0.21 * (k / 3) as f32);
                let mut p = Path::new();
                p.rounded_rect(u(cx - 0.075), u(cy - 0.075), u(0.15), u(0.15), u(0.045));
                shadowed(c, &p, s, if k == 4 { Color::hex(0xFFE27A) } else { WHITE });
            }
        }
        Tile::App(Icon::Folder) => {
            let back = {
                let mut p = Path::new();
                p.move_to(u(0.18), u(0.30))
                    .line_to(u(0.42), u(0.30))
                    .line_to(u(0.48), u(0.36))
                    .line_to(u(0.82), u(0.36))
                    .line_to(u(0.82), u(0.74))
                    .line_to(u(0.18), u(0.74))
                    .close();
                p
            };
            shadowed(c, &back, s, Color::hex(0xCFE6FF));
            shadowed(c, &rrect(u(0.16), u(0.42), u(0.68), u(0.36), u(0.05)), s, WHITE);
            line(c, 0.30, 0.55, 0.70, 0.55, 0.025, Color::hex(0xB7D5F7));
        }
        Tile::App(Icon::Terminal) => {
            // A prompt in mint, on faint scan lines.
            for k in 0..7 {
                let y = 0.2 + 0.1 * k as f32;
                line(c, 0.14, y, 0.86, y, 0.006, Color::rgba(255, 255, 255, 14));
            }
            let mint = Color::hex(0x5BF0BC);
            let mut p = Path::new();
            p.move_to(u(0.24), u(0.34)).line_to(u(0.44), u(0.50)).line_to(u(0.24), u(0.66));
            c.stroke_path(&p, u(0.075), mint);
            c.fill_path(&rrect(u(0.50), u(0.62), u(0.26), u(0.075), u(0.03)), mint);
        }
        Tile::App(Icon::Edit) | Tile::App(Icon::FileText) => {
            let mut page = Path::new();
            page.rounded_rect(u(0.24), u(0.16), u(0.46), u(0.64), u(0.05));
            shadowed(c, &page, s, WHITE);
            for k in 0..4 {
                let y = 0.32 + 0.11 * k as f32;
                line(c, 0.32, y, if k == 3 { 0.48 } else { 0.62 }, y, 0.03, Color::hex(0xF6B97A));
            }
            // A pencil across the corner.
            let (x0, y0, x1, y1) = (0.50, 0.80, 0.84, 0.46);
            line(c, x0 + 0.04, y0 - 0.04, x1, y1, 0.11, Color::hex(0x2E3440));
            line(c, x0 + 0.06, y0 - 0.06, x1 - 0.02, y1 + 0.02, 0.07, Color::hex(0xFFD45A));
            line(c, x0, y0, x0 + 0.05, y0 - 0.05, 0.05, Color::hex(0x2E3440));
        }
        Tile::App(Icon::Note) => {
            shadowed(c, &rrect(u(0.20), u(0.18), u(0.60), u(0.64), u(0.06)), s, Color::hex(0xFFFBEA));
            c.fill_path(&rrect(u(0.20), u(0.18), u(0.60), u(0.12), u(0.06)), Color::hex(0xF2A23A));
            for k in 0..4 {
                let y = 0.42 + 0.1 * k as f32;
                line(c, 0.28, y, 0.72, y, 0.02, Color::hex(0xE8D7A8));
            }
        }
        Tile::App(Icon::Calculator) => {
            let keys = [(0, 0, 0xA6ADBA), (1, 0, 0xA6ADBA), (2, 0, 0xFF9F2E), (0, 1, 0x5A5F6B), (1, 1, 0x5A5F6B), (2, 1, 0xFF9F2E), (0, 2, 0x5A5F6B), (1, 2, 0x5A5F6B), (2, 2, 0xFF9F2E)];
            for (x, y, col) in keys {
                let (cx, cy) = (0.30 + 0.20 * x as f32, 0.30 + 0.20 * y as f32);
                let mut p = Path::new();
                p.circle(u(cx), u(cy), u(0.078));
                shadowed(c, &p, s, Color::hex(col));
            }
        }
        Tile::App(Icon::Cpu) | Tile::App(Icon::Memory) => {
            // A chip with a heartbeat across it.
            for k in 0..4 {
                let o = 0.33 + 0.11 * k as f32;
                for (a, b, cc, d) in [(o, 0.17, o, 0.25), (o, 0.75, o, 0.83), (0.17, o, 0.25, o), (0.75, o, 0.83, o)] {
                    line(c, a, b, cc, d, 0.035, Color::rgba(255, 255, 255, 200));
                }
            }
            shadowed(c, &rrect(u(0.25), u(0.25), u(0.50), u(0.50), u(0.07)), s, WHITE);
            let mut p = Path::new();
            p.move_to(u(0.31), u(0.52))
                .line_to(u(0.42), u(0.52))
                .line_to(u(0.47), u(0.38))
                .line_to(u(0.54), u(0.64))
                .line_to(u(0.59), u(0.50))
                .line_to(u(0.69), u(0.50));
            c.stroke_path(&p, u(0.045), Color::hex(0x0E9A75));
        }
        Tile::App(Icon::Settings) => {
            // A gear: twelve teeth round a ring, a dark hub.
            let (cx, cy) = (u(0.5), u(0.5));
            let mut g = Path::new();
            let n = 12;
            for k in 0..n * 4 {
                let a = core::f32::consts::TAU * k as f32 / (n * 4) as f32;
                let r = if (k % 4) < 2 { u(0.36) } else { u(0.28) };
                let (cs, sn) = dir(a);
                if k == 0 {
                    g.move_to(cx + r * cs, cy + r * sn);
                } else {
                    g.line_to(cx + r * cs, cy + r * sn);
                }
            }
            g.close();
            shadowed(c, &g, s, Color::hex(0x4A505C));
            c.fill_circle(cx, cy, u(0.20), Color::hex(0x6B7280));
            c.fill_circle(cx, cy, u(0.09), Color::hex(0xD9DDE3));
        }
        Tile::App(Icon::Star) => {
            // A four-point spark and a small one: the agent.
            let spark = |cx: f32, cy: f32, r: f32| {
                let mut p = Path::new();
                let w = r * 0.22;
                p.move_to(cx, cy - r)
                    .quad_to(cx + w, cy - w, cx + r, cy)
                    .quad_to(cx + w, cy + w, cx, cy + r)
                    .quad_to(cx - w, cy + w, cx - r, cy)
                    .quad_to(cx - w, cy - w, cx, cy - r)
                    .close();
                p
            };
            shadowed(c, &spark(u(0.46), u(0.54), u(0.30)), s, WHITE);
            shadowed(c, &spark(u(0.73), u(0.27), u(0.12)), s, Color::rgba(255, 255, 255, 220));
        }
        Tile::App(Icon::Info) => {
            let mut p = Path::new();
            p.circle(u(0.5), u(0.5), u(0.30));
            shadowed(c, &p, s, WHITE);
            c.fill_circle(u(0.5), u(0.36), u(0.045), Color::hex(0xC23A22));
            c.fill_path(&rrect(u(0.465), u(0.45), u(0.07), u(0.24), u(0.03)), Color::hex(0xC23A22));
        }
        Tile::App(Icon::Grid) => {
            let cols = [0xFFFFFF, 0xFFD45A, 0x7FE3C8, 0xFF8FB0];
            for (k, col) in cols.iter().enumerate() {
                let (x, y) = (0.22 + 0.30 * (k % 2) as f32, 0.22 + 0.30 * (k / 2) as f32);
                shadowed(c, &rrect(u(x), u(y), u(0.26), u(0.26), u(0.07)), s, Color::hex(*col));
            }
        }
        Tile::App(Icon::Wifi) => {
            let (cx, cy) = (u(0.5), u(0.70));
            for (k, r) in [0.42f32, 0.29, 0.16].iter().enumerate() {
                let mut p = Path::new();
                let a0 = core::f32::consts::PI * 1.25;
                let (cs, sn) = dir(a0);
                p.move_to(cx + u(*r) * cs, cy + u(*r) * sn);
                p.arc(cx, cy, u(*r), a0, core::f32::consts::PI * 1.75);
                c.stroke_path(&p, u(0.075), Color::rgba(255, 255, 255, 255 - 40 * k as u8));
            }
            c.fill_circle(cx, cy, u(0.055), WHITE);
        }
        Tile::App(Icon::Bluetooth) => {
            let mut p = Path::new();
            p.move_to(u(0.34), u(0.36))
                .line_to(u(0.64), u(0.62))
                .line_to(u(0.50), u(0.76))
                .line_to(u(0.50), u(0.24))
                .line_to(u(0.64), u(0.38))
                .line_to(u(0.34), u(0.64));
            let mut sh = Path::new();
            sh.append(&p, &Transform::translate(0.0, s * 0.022));
            c.stroke_path(&sh, u(0.06), Color::rgba(0, 0, 0, 46));
            c.stroke_path(&p, u(0.06), WHITE);
        }
        Tile::App(Icon::Play) => {
            // A frame of film with a play button.
            shadowed(c, &rrect(u(0.16), u(0.24), u(0.68), u(0.52), u(0.07)), s, Color::rgba(255, 255, 255, 235));
            for k in 0..5 {
                let x = 0.22 + 0.13 * k as f32;
                c.fill_path(&rrect(u(x), u(0.27), u(0.07), u(0.05), u(0.015)), Color::hex(0xE0405E));
                c.fill_path(&rrect(u(x), u(0.68), u(0.07), u(0.05), u(0.015)), Color::hex(0xE0405E));
            }
            let mut p = Path::new();
            p.move_to(u(0.43), u(0.38)).line_to(u(0.62), u(0.50)).line_to(u(0.43), u(0.62)).close();
            c.fill_path(&p, Color::hex(0xD12F5C));
        }
        Tile::App(Icon::Clock) => {
            // A gauge with its needle near the top: a benchmark.
            let (cx, cy) = (u(0.5), u(0.58));
            let mut p = Path::new();
            p.circle(cx, cy, u(0.33));
            shadowed(c, &p, s, WHITE);
            for k in 0..9 {
                let a = core::f32::consts::PI * (0.85 + 1.3 * k as f32 / 8.0);
                let (cs, sn) = dir(a);
                let (r0, r1) = (u(0.24), u(0.29));
                c.draw_line(PointF::new(cx + r0 * cs, cy + r0 * sn), PointF::new(cx + r1 * cs, cy + r1 * sn), u(0.03), Color::hex(0x8A94A0));
            }
            let (cs, sn) = dir(core::f32::consts::PI * 1.72);
            c.draw_line(PointF::new(cx, cy), PointF::new(cx + u(0.25) * cs, cy + u(0.25) * sn), u(0.05), Color::hex(0x16A37E));
            c.fill_circle(cx, cy, u(0.05), Color::hex(0x2E3440));
        }
        Tile::App(Icon::Image) => {
            c.fill_circle(u(0.66), u(0.34), u(0.09), Color::hex(0xFFF1B0));
            let mut far = Path::new();
            far.move_to(u(0.10), u(0.80)).line_to(u(0.40), u(0.42)).line_to(u(0.62), u(0.66)).line_to(u(0.90), u(0.80)).close();
            c.fill_path(&far, Color::rgba(255, 255, 255, 140));
            let mut near = Path::new();
            near.move_to(u(0.30), u(0.90)).line_to(u(0.62), u(0.52)).line_to(u(0.96), u(0.90)).close();
            shadowed(c, &near, s, WHITE);
        }
        Tile::App(icon) => {
            // No drawing of its own: the line icon, large and white.
            icons.draw_centered(c, icon, Rect::new(0, (s * 0.022) as i32, s as i32, s as i32), u(0.56) as i32, Color::rgba(0, 0, 0, 46));
            icons.draw_centered(c, icon, Rect::new(0, 0, s as i32, s as i32), u(0.56) as i32, WHITE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_are_opaque_inside_and_clear_at_the_corners() {
        let mut icons = IconCache::new();
        let mut cache = AppIcons::new();
        for t in [Tile::Launcher, Tile::App(Icon::Folder), Tile::App(Icon::Settings), Tile::App(Icon::Search)] {
            let s = cache.get(t, 64, &mut icons);
            assert_eq!(s.size(), vibe_gfx::Size::new(64, 64));
            assert_eq!(s.pixels()[0] >> 24, 0, "{t:?}: corner");
            assert_eq!(s.pixels()[32 * 64 + 2] >> 24, 255, "{t:?}: edge middle");
        }
        // Cached: the same size again is the same surface.
        let p = cache.get(Tile::Launcher, 64, &mut icons).pixels().as_ptr();
        assert_eq!(cache.get(Tile::Launcher, 64, &mut icons).pixels().as_ptr(), p);
    }
}

/// `APPICON_SHEET=out.ppm cargo test -p vibe-wm --lib icon_sheet`: every drawn icon at 128
/// and 48 pixels on a light and a dark strip, for looking at the set.
#[cfg(test)]
#[test]
fn icon_sheet() {
    use std::io::Write;
    let Ok(path) = std::env::var("APPICON_SHEET") else { return };
    let tiles = [
        Tile::Launcher, Tile::App(Icon::Folder), Tile::App(Icon::Terminal), Tile::App(Icon::Edit), Tile::App(Icon::Note),
        Tile::App(Icon::Calculator), Tile::App(Icon::Cpu), Tile::App(Icon::Settings), Tile::App(Icon::Star), Tile::App(Icon::Info),
        Tile::App(Icon::Grid), Tile::App(Icon::Wifi), Tile::App(Icon::Bluetooth), Tile::App(Icon::Play), Tile::App(Icon::Clock),
        Tile::App(Icon::Image), Tile::App(Icon::Volume), Tile::App(Icon::Search),
    ];
    let (cell, cols) = (150, 9);
    let rows = tiles.len().div_ceil(cols) as i32;
    let (w, h) = (cell * cols as i32, rows * cell * 2);
    let mut sheet = Surface::new(w, h);
    let mut icons = IconCache::new();
    let mut cache = AppIcons::new();
    {
        let mut c = sheet.canvas();
        c.fill_rect(Rect::new(0, 0, w, h / 2), Color::hex(0xE9EEF1));
        c.fill_rect(Rect::new(0, h / 2, w, h / 2), Color::hex(0x1C2226));
        for half in 0..2 {
            for (k, t) in tiles.iter().enumerate() {
                let (x, y) = ((k % cols) as i32 * cell, half * h / 2 + (k / cols) as i32 * cell);
                let big = cache.get(*t, 112, &mut icons);
                c.blit(&big.view(), big.bounds(), vibe_gfx::Point::new(x + 4, y + 4), vibe_gfx::BlitMode::Over);
                let small = cache.get(*t, 32, &mut icons);
                c.blit(&small.view(), small.bounds(), vibe_gfx::Point::new(x + 116, y + 84), vibe_gfx::BlitMode::Over);
            }
        }
    }
    let mut f = std::fs::File::create(path).unwrap();
    writeln!(f, "P6 {} {} 255", w, h).unwrap();
    let bytes: Vec<u8> = sheet.pixels().iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    f.write_all(&bytes).unwrap();
}
