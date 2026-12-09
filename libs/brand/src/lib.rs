//! RustPi, the identity of vibeOS on the Raspberry Pi: the logo (a cog from Rust holding a
//! raspberry from Pi), the wallpaper and the boot animation, drawn from the design's geometry
//! (RustPi.html: the logo's 200-unit view box, the 1920x1080 wallpaper and boot animation).
//! Pure computation on `vibe-gfx` canvases (host-tested), used by the compositor (wallpaper,
//! boot animation) and the About app (logo).

#![no_std]

extern crate alloc;

mod dots;
mod ember;
mod lagoon;
pub mod wallpapers;

use vibe_gfx::{
    Canvas, Color, Font, GlyphCache, Path, Rasterizer, Rect, Size, TextStyle, Transform,
};

/// The palette.
pub mod palette {
    use vibe_gfx::Color;
    /// From Rust (Ferris).
    pub const RUST_ORANGE: Color = Color::hex(0xF74C00);
    /// 50/50 blend: the primary colour.
    pub const RUSTBERRY: Color = Color::hex(0xDE3325);
    /// From Raspberry Pi.
    pub const RASPBERRY: Color = Color::hex(0xC51A4A);
    pub const LEAF: Color = Color::hex(0x75A928);
    /// Ink, the dark ground.
    pub const FORGE: Color = Color::hex(0x16110F);
    /// The light ground.
    pub const BONE: Color = Color::hex(0xF5EFE9);
    /// Drupelet rows, top to bottom: orange into raspberry.
    pub const ROWS: [Color; 5] = [
        Color::hex(0xF74C00),
        Color::hex(0xEA4012),
        Color::hex(0xDE3325),
        Color::hex(0xD22638),
        Color::hex(0xC51A4A),
    ];
}

use palette::*;

/// The logo's two colours besides the fruit: the cog (`ink`) and the outline separating the
/// drupelets and leaves (`gap`: the background colour).
#[derive(Clone, Copy, Debug)]
pub struct LogoStyle {
    pub ink: Color,
    pub gap: Color,
}

/// On dark grounds (the boot animation, dark themes).
pub const ON_DARK: LogoStyle = LogoStyle {
    ink: BONE,
    gap: FORGE,
};
/// On light grounds.
pub const ON_LIGHT: LogoStyle = LogoStyle {
    ink: FORGE,
    gap: Color::hex(0xFFFFFF),
};

/// The drupelets: centre (view box units) and row.
const DRUPES: [(f32, f32, usize); 14] = [
    (91.0, 85.0, 0),
    (109.0, 85.0, 0),
    (82.0, 101.0, 1),
    (100.0, 101.0, 1),
    (118.0, 101.0, 1),
    (73.0, 116.0, 2),
    (91.0, 116.0, 2),
    (109.0, 116.0, 2),
    (127.0, 116.0, 2),
    (82.0, 131.0, 3),
    (100.0, 131.0, 3),
    (118.0, 131.0, 3),
    (91.0, 147.0, 4),
    (109.0, 147.0, 4),
];
const CENTER: (f32, f32) = (100.0, 110.0);
/// The boot animation's loop, seconds.
pub const BOOT_LOOP: f32 = 6.0;

// ---- timing --------------------------------------------------------------------------------

/// CSS `cubic-bezier(x1, y1, x2, y2)` at `x` (0..1).
fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let curve = |a: f32, b: f32, s: f32| {
        let u = 1.0 - s;
        3.0 * u * u * s * a + 3.0 * u * s * s * b + s * s * s
    };
    // Bisection on x(s) (monotonic for 0 <= x1, x2 <= 1).
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if curve(x1, x2, mid) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    curve(y1, y2, (lo + hi) * 0.5)
}

/// Progress of a keyframe step from `a` to `b` (fractions of the loop) at `f`, eased.
fn step(f: f32, a: f32, b: f32, ease: (f32, f32, f32, f32)) -> f32 {
    let x = ((f - a) / (b - a)).clamp(0.0, 1.0);
    bezier(ease.0, ease.1, ease.2, ease.3, x)
}

const EASE_RING: (f32, f32, f32, f32) = (0.6, 0.0, 0.2, 1.0);
const EASE_OUT: (f32, f32, f32, f32) = (0.2, 0.8, 0.2, 1.0);
const EASE_POP: (f32, f32, f32, f32) = (0.3, 1.5, 0.5, 1.0);
const EASE_LEAF: (f32, f32, f32, f32) = (0.3, 1.6, 0.5, 1.0);
const EASE_FILL: (f32, f32, f32, f32) = (0.4, 0.0, 0.2, 1.0);
const LINEAR: (f32, f32, f32, f32) = (0.0, 0.0, 1.0, 1.0);

/// Where every part of the logo is at time `t` (seconds into the loop; `None`: finished).
struct Pose {
    ring: f32,
    teeth_alpha: f32,
    teeth_deg: f32,
    teeth_scale: f32,
    drupes: [(f32, f32); 14],
    leaf_scale: f32,
    leaf_alpha: f32,
}

fn pose(t: Option<f32>) -> Pose {
    let Some(t) = t else {
        return Pose {
            ring: 1.0,
            teeth_alpha: 1.0,
            teeth_deg: 0.0,
            teeth_scale: 1.0,
            drupes: [(1.0, 1.0); 14],
            leaf_scale: 1.0,
            leaf_alpha: 1.0,
        };
    };
    let f = (t / BOOT_LOOP).clamp(0.0, 1.0);
    let teeth = step(f, 0.06, 0.16, EASE_OUT);
    let spin = step(f, 0.16, 0.92, LINEAR) * 60.0;
    let mut drupes = [(0.0, 0.0); 14];
    for (i, d) in drupes.iter_mut().enumerate() {
        let a = 0.16 + 0.011 * i as f32;
        let p = step(f, a, a + 0.05, EASE_POP);
        *d = (p, p.min(1.0));
    }
    let leaf = step(f, 0.36, 0.43, EASE_LEAF);
    Pose {
        ring: step(f, 0.0, 0.12, EASE_RING),
        teeth_alpha: teeth.min(1.0),
        teeth_deg: -45.0 * (1.0 - teeth) + spin,
        teeth_scale: 0.85 + 0.15 * teeth,
        drupes,
        leaf_scale: leaf,
        leaf_alpha: leaf.clamp(0.0, 1.0),
    }
}

fn alpha(c: Color, a: f32) -> Color {
    c.fade((a.clamp(0.0, 1.0) * 255.0) as u8)
}

// ---- logo ----------------------------------------------------------------------------------

/// Draws the logo with its view box (200x200 units) scaled to `size` pixels, top-left at
/// `(x, y)`; `t`: time into the boot animation (seconds), `None` for the finished logo.
pub fn draw_logo(
    canvas: &mut Canvas<'_>,
    rast: &mut Rasterizer,
    x: f32,
    y: f32,
    size: f32,
    style: LogoStyle,
    t: Option<f32>,
) {
    let k = size / 200.0;
    // View box (0, 10)-(200, 210) to the canvas.
    let view = Transform::scale(k, k).then(&Transform::translate(x, y - 10.0 * k));
    let p = pose(t);
    let (cx, cy) = CENTER;
    // Teeth: twelve rounded rectangles around the centre, turning and growing in.
    if p.teeth_alpha > 0.0 {
        let mut tooth = Path::new();
        tooth.rounded_rect(93.0, 32.0, 14.0, 16.0, 3.0);
        let deg = core::f32::consts::PI / 180.0;
        let mut all = Path::new();
        for i in 0..12 {
            let a = (30.0 * i as f32 + p.teeth_deg) * deg;
            let xf = Transform::translate(-cx, -cy)
                .then(&Transform::scale(p.teeth_scale, p.teeth_scale))
                .then(&Transform::rotate(a))
                .then(&Transform::translate(cx, cy));
            all.append(&tooth, &xf);
        }
        rast.fill_path(canvas, &all, &view, alpha(style.ink, p.teeth_alpha));
    }
    // The ring, drawn clockwise from the top.
    if p.ring > 0.0 {
        let mut ring = Path::new();
        let a0 = -core::f32::consts::FRAC_PI_2;
        ring.arc(cx, cy, 62.0, a0, a0 + p.ring * core::f32::consts::TAU);
        rast.stroke_path(canvas, &ring, &view, 14.0 * k, style.ink);
    }
    // Drupelets: each outlined in the ground colour (over its neighbours, as in the design).
    for (i, &(dx, dy, row)) in DRUPES.iter().enumerate() {
        let (s, a) = p.drupes[i];
        if s <= 0.0 || a <= 0.0 {
            continue;
        }
        let mut outer = Path::new();
        outer.circle(dx, dy, (9.5 + 1.25) * s);
        rast.fill_path(canvas, &outer, &view, alpha(style.gap, a));
        let mut inner = Path::new();
        inner.circle(dx, dy, (9.5 - 1.25) * s);
        rast.fill_path(canvas, &inner, &view, alpha(ROWS[row], a));
    }
    // Leaves, growing from the stem.
    if p.leaf_alpha > 0.0 {
        let mut leaves = Path::new();
        leaves
            .move_to(100.0, 80.0)
            .cubic_to(86.0, 80.0, 70.0, 66.0, 64.0, 42.0)
            .cubic_to(86.0, 44.0, 98.0, 58.0, 100.0, 80.0)
            .close()
            .move_to(100.0, 80.0)
            .cubic_to(114.0, 80.0, 130.0, 66.0, 136.0, 42.0)
            .cubic_to(114.0, 44.0, 102.0, 58.0, 100.0, 80.0)
            .close();
        let s = p.leaf_scale;
        let grow = Transform::translate(-100.0, -80.0)
            .then(&Transform::scale(s, s))
            .then(&Transform::translate(100.0, 80.0))
            .then(&view);
        rast.fill_path(canvas, &leaves, &grow, alpha(LEAF, p.leaf_alpha));
        rast.stroke_path(
            canvas,
            &leaves,
            &grow,
            5.0 * k * s,
            alpha(style.gap, p.leaf_alpha),
        );
    }
}

// ---- text ----------------------------------------------------------------------------------

/// Fonts for the wordmark and the tagline.
pub struct Fonts<'a, 'f> {
    /// The wordmark's face (drawn emboldened).
    pub sans: &'a Font<'f>,
    pub mono: &'a Font<'f>,
    pub cache: &'a mut GlyphCache,
}

/// "Rust" in `ink` and "Pi" in Rustberry, `size` pixels, baseline `y`, starting at `x`;
/// emboldened by a second pass (the design's face is bold). Returns the width.
pub fn draw_wordmark(
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts<'_, '_>,
    x: f32,
    y: f32,
    size: f32,
    ink: Color,
) -> f32 {
    let rust = TextStyle::new(fonts.sans, size, ink);
    let pi = TextStyle::new(fonts.sans, size, RUSTBERRY);
    let bold = (size * 0.035).max(0.5);
    let w = vibe_gfx::measure(&rust, "Rust");
    for dx in [0.0, bold * 0.5, bold] {
        vibe_gfx::draw_text_at(canvas, fonts.cache, &rust, x + dx, y as i32, "Rust");
        vibe_gfx::draw_text_at(canvas, fonts.cache, &pi, x + w + dx, y as i32, "Pi");
    }
    w + vibe_gfx::measure(&pi, "Pi") + bold
}

// ---- boot animation ------------------------------------------------------------------------

/// The part of a `w`x`h` screen the boot animation changes (beyond the first frame, which
/// paints the whole screen): redraw and present only this.
pub fn boot_area(w: i32, h: i32) -> Rect {
    let (k, ox, oy) = fit(w, h);
    let x0 = ox + 700.0 * k;
    let y0 = oy + 280.0 * k;
    Rect::new(
        x0 as i32,
        y0 as i32,
        (520.0 * k) as i32 + 2,
        (640.0 * k) as i32 + 2,
    )
}

/// The 1920x1080 design scaled to fit `w`x`h` (letterboxed): scale and offset.
fn fit(w: i32, h: i32) -> (f32, f32, f32) {
    let k = (w as f32 / 1920.0).min(h as f32 / 1080.0);
    (
        k,
        (w as f32 - 1920.0 * k) / 2.0,
        (h as f32 - 1080.0 * k) / 2.0,
    )
}

/// One frame of the boot animation at `t` seconds: the logo assembling, the wordmark rising,
/// the progress bar filling (the design's 6 s loop; the boot shows it once). `full`: paint
/// the whole screen, else only [`boot_area`].
pub fn draw_boot_frame(
    canvas: &mut Canvas<'_>,
    rast: &mut Rasterizer,
    fonts: &mut Fonts<'_, '_>,
    t: f32,
    full: bool,
) {
    let Size { w, h } = canvas.size();
    let (k, ox, oy) = fit(w, h);
    let area = if full {
        Rect::new(0, 0, w, h)
    } else {
        boot_area(w, h)
    };
    canvas.fill_rect(area, FORGE);
    let f = (t / BOOT_LOOP).clamp(0.0, 1.0);
    // The logo, 300 px in the design, centred above the wordmark.
    draw_logo(
        canvas,
        rast,
        ox + 810.0 * k,
        oy + 308.0 * k,
        300.0 * k,
        ON_DARK,
        Some(t),
    );
    // The wordmark fades in and rises 14 px.
    let wp = step(f, 0.40, 0.48, EASE_OUT);
    if wp > 0.0 {
        let size = 64.0 * k;
        let ink = alpha(BONE, wp);
        let rust = TextStyle::new(fonts.sans, size, ink);
        let width = vibe_gfx::measure(&rust, "Rust")
            + vibe_gfx::measure(&TextStyle::new(fonts.sans, size, ink), "Pi");
        let baseline = oy + (648.0 + 52.0 + 14.0 * (1.0 - wp)) * k;
        draw_wordmark_faded(
            canvas,
            fonts,
            ox + 960.0 * k - width / 2.0,
            baseline,
            size,
            wp,
        );
    }
    // The progress track and its fill.
    let tp = step(f, 0.44, 0.46, LINEAR);
    if tp > 0.0 {
        let track = Rect::new(
            (ox + 800.0 * k) as i32,
            (oy + 900.0 * k) as i32,
            (320.0 * k).max(1.0) as i32,
            (4.0 * k).max(2.0) as i32,
        );
        let r = track.h as f32 / 2.0;
        canvas.fill_rounded_rect(track, r, alpha(Color::hex(0x2E2420), tp));
        let fp = step(f, 0.46, 0.88, EASE_FILL);
        let fw = (track.w as f32 * fp) as i32;
        if fw > 0 {
            // Orange -> Rustberry -> Raspberry along the bar.
            let stops = [
                vibe_gfx::GradientStop::new(0.0, RUST_ORANGE),
                vibe_gfx::GradientStop::new(0.5, RUSTBERRY),
                vibe_gfx::GradientStop::new(1.0, RASPBERRY),
            ];
            let g = vibe_gfx::LinearGradient::horizontal(track, &stops);
            let saved = canvas.clip();
            canvas.intersect_clip(Rect::new(track.x, track.y, fw, track.h));
            canvas.fill_gradient(track, &g);
            canvas.set_clip(saved);
        }
    }
}

fn pi_fade(a: f32) -> Color {
    alpha(RUSTBERRY, a)
}

/// The wordmark with both colours faded by `a`.
fn draw_wordmark_faded(
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts<'_, '_>,
    x: f32,
    y: f32,
    size: f32,
    a: f32,
) {
    let rust = TextStyle::new(fonts.sans, size, alpha(BONE, a));
    let pi = TextStyle::new(fonts.sans, size, pi_fade(a));
    let bold = (size * 0.035).max(0.5);
    let w = vibe_gfx::measure(&rust, "Rust");
    for dx in [0.0, bold * 0.5, bold] {
        vibe_gfx::draw_text_at(canvas, fonts.cache, &rust, x + dx, y as i32, "Rust");
        vibe_gfx::draw_text_at(canvas, fonts.cache, &pi, x + w + dx, y as i32, "Pi");
    }
}

// ---- wallpaper -----------------------------------------------------------------------------

/// The RustPi wallpaper on a `w`x`h` canvas: the hexagonal dot field, the large dotted
/// raspberry inside its cog, and the wordmark with "Rust × Raspberry Pi" at the bottom left
/// (the 1920x1080 design scaled to cover the screen).
pub fn draw_wallpaper(canvas: &mut Canvas<'_>, rast: &mut Rasterizer, fonts: &mut Fonts<'_, '_>) {
    let Size { w, h } = canvas.size();
    canvas.fill_rect(Rect::new(0, 0, w, h), FORGE);
    // Cover: scale so the design fills the screen, centred.
    let k = (w as f32 / 1920.0).max(h as f32 / 1080.0);
    let ox = (w as f32 - 1920.0 * k) / 2.0;
    let oy = (h as f32 - 1080.0 * k) / 2.0;
    let _ = rast;
    // The field: a hexagonal lattice (24 x 41.569 tile, two dots per tile).
    let base = Color::hex(0x1F1815);
    let (dx, dy) = (24.0, 41.569);
    let rows = (1080.0 / dy) as i32 + 2;
    let cols = (1920.0 / dx) as i32 + 2;
    for j in 0..rows {
        for i in 0..cols {
            for (sx, sy) in [(0.0, 0.0), (12.0, 20.785)] {
                let (x, y) = (i as f32 * dx + sx, j as f32 * dy + sy);
                canvas.fill_circle(ox + x * k, oy + y * k, 8.0 * k, base);
            }
        }
    }
    for &(x, y, c) in dots::DOTS {
        canvas.fill_circle(
            ox + x as f32 / 10.0 * k,
            oy + y as f32 / 10.0 * k,
            8.5 * k,
            Color::hex(c),
        );
    }
    // Bottom-left text block: 120 px from the left, 110 px from the bottom (of the screen,
    // scaled by the smaller factor so it stays inside).
    let s = (w as f32 / 1920.0).min(h as f32 / 1080.0);
    let left = 120.0 * s;
    let tag_base = h as f32 - 110.0 * s - 5.0 * s;
    let mark_base = tag_base - (16.0 * 1.2 + 14.0) * s - 14.0 * s;
    draw_wordmark(canvas, fonts, left, mark_base, 72.0 * s, BONE);
    let tag = TextStyle::new(fonts.mono, 16.0 * s, Color::hex(0xA08F86));
    vibe_gfx::draw_text_at(
        canvas,
        fonts.cache,
        &tag,
        left,
        tag_base as i32,
        "Rust \u{d7} Raspberry Pi",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_ends_and_overshoots() {
        assert_eq!(bezier(0.6, 0.0, 0.2, 1.0, 0.0), 0.0);
        assert_eq!(bezier(0.6, 0.0, 0.2, 1.0, 1.0), 1.0);
        // The pop easing overshoots 1 before settling.
        let peak = (1..100)
            .map(|i| bezier(0.3, 1.5, 0.5, 1.0, i as f32 / 100.0))
            .fold(0.0f32, f32::max);
        assert!(peak > 1.05, "{peak}");
    }

    #[test]
    fn pose_timeline() {
        let start = pose(Some(0.0));
        assert_eq!(start.ring, 0.0);
        assert_eq!(start.teeth_alpha, 0.0);
        assert!(start.drupes.iter().all(|d| d.1 == 0.0));
        let done = pose(Some(BOOT_LOOP * 0.5));
        assert_eq!(done.ring, 1.0);
        assert!((done.drupes[13].0 - 1.0).abs() < 1e-3);
        assert!((done.leaf_scale - 1.0).abs() < 1e-3);
    }
}
