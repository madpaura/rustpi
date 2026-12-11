//! RustPi, the identity of vibeOS on the Raspberry Pi: the logo (a cog from Rust holding a
//! raspberry from Pi), the wallpaper and the boot animation, drawn from the design's geometry
//! (RustPi.html: the logo's 200-unit view box, the 1920x1080 wallpaper and boot animation).
//! On a Banana Pi the same design holds a banana instead ([`Identity::BananaPi`], `banana.rs`):
//! the cog, the dot field, the wordmark and the animation are shared, the fruit, its colours
//! and the tagline are the board's.
//! Pure computation on `vibe-gfx` canvases (host-tested), used by the compositor (wallpaper,
//! boot animation) and the About app (logo).

#![no_std]

extern crate alloc;

mod banana;
mod dots;
mod ember;
mod lagoon;
pub mod wallpapers;

/// The board's identity: which fruit the cog holds. RustPi is the system's name on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    /// The raspberry (the original design).
    RaspberryPi,
    /// The banana (Banana Pi boards: BPI-M5, BPI-M2 Pro...).
    BananaPi,
}

impl Identity {
    /// The board family as people call it ("Raspberry Pi desktop").
    pub const fn board(self) -> &'static str {
        match self {
            Identity::RaspberryPi => "Raspberry Pi",
            Identity::BananaPi => "Banana Pi",
        }
    }

    /// The built-in wallpaper of this identity ([`vibe_proto::BUILTIN_WALLPAPERS`]).
    pub const fn wallpaper(self) -> &'static str {
        match self {
            Identity::RaspberryPi => "rustpi",
            Identity::BananaPi => "banana",
        }
    }

    /// The identity a built-in wallpaper belongs to (`wallpaper=rustpi` names the Raspberry
    /// Pi's, `wallpaper=banana` the Banana Pi's).
    pub fn of_wallpaper(id: &str) -> Option<Identity> {
        [Identity::RaspberryPi, Identity::BananaPi].into_iter().find(|i| i.wallpaper() == id)
    }

    /// The identity of a board by its model (the device tree's `model`, the hardware report's
    /// `board.model`, what `uname -a` prints): "Raspberry Pi 3 Model B Rev 1.2", "Banana Pi
    /// BPI-M5", "Banana Pi BPI-M2-PRO"... `None` for anything else (QEMU, unknown boards).
    pub fn of_model(model: &str) -> Option<Identity> {
        let has = |needle: &str| {
            model.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
        };
        if has("raspberry pi") {
            Some(Identity::RaspberryPi)
        } else if has("banana pi") || has("bananapi") || model.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("bpi-")) {
            Some(Identity::BananaPi)
        } else {
            None
        }
    }

    /// The identity to show: the board's, from its model; failing that (an emulator, an
    /// unknown board) the one the command line's `wallpaper=` names (the last such word),
    /// so `wallpaper=banana` in QEMU shows the Banana Pi's; else none (vibeOS).
    pub fn detect<'a>(model: Option<&str>, cmdline: impl IntoIterator<Item = &'a str>) -> Option<Identity> {
        if let Some(i) = model.and_then(Identity::of_model) {
            return Some(i);
        }
        cmdline
            .into_iter()
            .filter_map(|w| w.strip_prefix("wallpaper="))
            .filter_map(Identity::of_wallpaper)
            .last()
    }

    /// "Pi" in the wordmark: Rust orange blended with the fruit.
    pub const fn accent(self) -> Color {
        match self {
            Identity::RaspberryPi => RUSTBERRY,
            Identity::BananaPi => AMBER,
        }
    }

    /// The wallpaper's tagline.
    pub const fn tagline(self) -> &'static str {
        match self {
            Identity::RaspberryPi => "Rust \u{d7} Raspberry Pi",
            Identity::BananaPi => "Rust \u{d7} Banana Pi",
        }
    }

    /// The boot progress bar's colours, left to right.
    const fn bar(self) -> [Color; 3] {
        match self {
            Identity::RaspberryPi => [RUST_ORANGE, RUSTBERRY, RASPBERRY],
            Identity::BananaPi => [RUST_ORANGE, AMBER, BANANA],
        }
    }
}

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
    /// The Banana Pi's fruit: a ripe banana's yellow.
    pub const BANANA: Color = Color::hex(0xFFD23F);
    /// 50/50 blend of Rust orange and banana: the Banana Pi's "Pi".
    pub const AMBER: Color = Color::hex(0xFB8F20);
    /// The banana's slices (their backs; the bellies lean towards Rust orange), stalk end first:
    /// amber into banana yellow.
    pub const BANANA_RAMP: [Color; 5] = crate::banana::RAMP;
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
    draw_logo_of(Identity::RaspberryPi, canvas, rast, x, y, size, style, t);
}

/// [`draw_logo`] with `id`'s fruit in the cog.
#[allow(clippy::too_many_arguments)]
pub fn draw_logo_of(
    id: Identity,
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
    if id == Identity::BananaPi {
        draw_banana(canvas, rast, &view, k, style, &p);
        return;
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

/// The banana in the cog (`banana.rs`): its ten pieces pop in on the drupelets' timings, the
/// stalk grows where the leaves do. Each piece is filled, then outlined in the ground colour,
/// so neighbours end up separated by a gap as wide as the drupelets' (2.5 units).
fn draw_banana(canvas: &mut Canvas<'_>, rast: &mut Rasterizer, view: &Transform, k: f32, style: LogoStyle, p: &Pose) {
    let place = banana::placement().then(view);
    for i in 0..banana::PIECES {
        let (s, a) = p.drupes[i];
        if s <= 0.0 || a <= 0.0 {
            continue;
        }
        let (path, colour, c) = banana::piece(i);
        let pop = Transform::translate(-c.x, -c.y)
            .then(&Transform::scale(s, s))
            .then(&Transform::translate(c.x, c.y))
            .then(&place);
        rast.fill_path(canvas, &path, &pop, alpha(colour, a));
        rast.stroke_path(canvas, &path, &pop, 2.5 * k * s, alpha(style.gap, a));
        if i == banana::PIECES - 1 {
            // The tip's nub comes with the last slice.
            let (nub, _) = banana::tip();
            rast.stroke_path(canvas, &nub, &pop, 2.5 * k * s, alpha(style.gap, a));
            rast.fill_path(canvas, &nub, &pop, alpha(banana::TIP, a));
        }
    }
    if p.leaf_alpha > 0.0 {
        let (stalk, end) = banana::stalk();
        let root = banana::stalk_root();
        let s = p.leaf_scale;
        let grow = banana::placement()
            .then(&Transform::translate(-root.x, -root.y))
            .then(&Transform::scale(s, s))
            .then(&Transform::translate(root.x, root.y))
            .then(view);
        rast.stroke_path(canvas, &stalk, &grow, 3.0 * k * s, alpha(style.gap, p.leaf_alpha));
        rast.fill_path(canvas, &stalk, &grow, alpha(banana::STALK_GREEN, p.leaf_alpha));
        rast.fill_path(canvas, &end, &grow, alpha(banana::STALK_END, p.leaf_alpha));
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
    wordmark(canvas, fonts, x, y, size, ink, RUSTBERRY)
}

/// The wordmark with "Pi" in `accent`.
fn wordmark(
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts<'_, '_>,
    x: f32,
    y: f32,
    size: f32,
    ink: Color,
    accent: Color,
) -> f32 {
    let rust = TextStyle::new(fonts.sans, size, ink);
    let pi = TextStyle::new(fonts.sans, size, accent);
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
    draw_boot_frame_of(Identity::RaspberryPi, canvas, rast, fonts, t, full);
}

/// [`draw_boot_frame`] with `id`'s fruit and colours.
pub fn draw_boot_frame_of(
    id: Identity,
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
    draw_logo_of(
        id,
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
            id.accent(),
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
            // Orange -> Rustberry -> Raspberry along the bar (the banana's: amber, yellow).
            let [a, b, c] = id.bar();
            let stops = [
                vibe_gfx::GradientStop::new(0.0, a),
                vibe_gfx::GradientStop::new(0.5, b),
                vibe_gfx::GradientStop::new(1.0, c),
            ];
            let g = vibe_gfx::LinearGradient::horizontal(track, &stops);
            let saved = canvas.clip();
            canvas.intersect_clip(Rect::new(track.x, track.y, fw, track.h));
            canvas.fill_gradient(track, &g);
            canvas.set_clip(saved);
        }
    }
}

/// The wordmark with both colours faded by `a`.
fn draw_wordmark_faded(
    canvas: &mut Canvas<'_>,
    fonts: &mut Fonts<'_, '_>,
    x: f32,
    y: f32,
    size: f32,
    a: f32,
    accent: Color,
) {
    let rust = TextStyle::new(fonts.sans, size, alpha(BONE, a));
    let pi = TextStyle::new(fonts.sans, size, alpha(accent, a));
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
    draw_wallpaper_of(Identity::RaspberryPi, canvas, rast, fonts);
}

/// [`draw_wallpaper`] with `id`'s fruit, wordmark colour and tagline. The Banana Pi's keeps
/// the design's cog and the scattered dots of its field (those inside the cog's hole left out)
/// and makes its banana of the same lattice's dots, each the colour of the part of the logo's
/// banana it falls on (the logo mapped onto the design: its cog centre at (1296, 540.4), 5 px
/// per unit), varied a little like the raspberry's.
pub fn draw_wallpaper_of(id: Identity, canvas: &mut Canvas<'_>, rast: &mut Rasterizer, fonts: &mut Fonts<'_, '_>) {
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
    if id == Identity::BananaPi {
        banana_dots(canvas, k, ox, oy);
    } else {
        for &(x, y, c) in dots::DOTS {
            canvas.fill_circle(
                ox + x as f32 / 10.0 * k,
                oy + y as f32 / 10.0 * k,
                8.5 * k,
                Color::hex(c),
            );
        }
    }
    // Bottom-left text block: 120 px from the left, 110 px from the bottom (of the screen,
    // scaled by the smaller factor so it stays inside).
    let s = (w as f32 / 1920.0).min(h as f32 / 1080.0);
    let left = 120.0 * s;
    let tag_base = h as f32 - 110.0 * s - 5.0 * s;
    let mark_base = tag_base - (16.0 * 1.2 + 14.0) * s - 14.0 * s;
    wordmark(canvas, fonts, left, mark_base, 72.0 * s, BONE, id.accent());
    let tag = TextStyle::new(fonts.mono, 16.0 * s, Color::hex(0xA08F86));
    vibe_gfx::draw_text_at(canvas, fonts.cache, &tag, left, tag_base as i32, id.tagline());
}

/// The design's cog dots.
const COG_DOT: Color = Color::hex(0x3A2D27);
/// The design's scattered field dots.
const FIELD_DOT: Color = Color::hex(0x2A201C);
/// The wallpaper's cog centre (design pixels) and the logo units' size there.
const WALL_COG: (f32, f32) = (1296.0, 540.4);
const WALL_UNIT: f32 = 5.0;

/// A small integer hash (the same dots every time).
fn hash(x: i32, y: i32) -> u32 {
    let mut v = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
    v ^= v >> 15;
    v = v.wrapping_mul(0x2C1B_3C6D);
    v ^ (v >> 12)
}

/// `c` with its brightness varied by `f` (0.9 ..= 1.04 or so).
fn vary(c: Color, f: f32) -> Color {
    let ch = |k: u32| ((((c.0 >> k) & 0xff) as f32 * f + 0.5) as u32).min(255) << k;
    Color(0xff00_0000 | ch(16) | ch(8) | ch(0))
}

/// The Banana Pi wallpaper's dots: the design's cog and field, and the banana on the lattice
/// (24 × 20.785, odd rows shifted by 12), design scaled by `k` and placed at `(ox, oy)`.
fn banana_dots(canvas: &mut Canvas<'_>, k: f32, ox: f32, oy: f32) {
    let hole = 300.0 * 300.0;
    for &(x, y, c) in dots::DOTS {
        let (fx, fy) = (x as f32 / 10.0, y as f32 / 10.0);
        let (dx, dy) = (fx - WALL_COG.0, fy - WALL_COG.1);
        let keep = c == COG_DOT.0 & 0xff_ffff || (c == FIELD_DOT.0 & 0xff_ffff && dx * dx + dy * dy > hole);
        if keep {
            canvas.fill_circle(ox + fx * k, oy + fy * k, 8.5 * k, Color::hex(c));
        }
    }
    // The banana: lattice points over the logo's banana (its view box mapped onto the design).
    let (dx, dy) = (24.0, 20.785);
    for j in 0..(1080.0 / dy) as i32 + 1 {
        let shift = if j % 2 == 1 { 12.0 } else { 0.0 };
        for i in 0..(1920.0 / dx) as i32 + 1 {
            let (x, y) = (i as f32 * dx + shift, j as f32 * dy);
            let (u, v) = (100.0 + (x - WALL_COG.0) / WALL_UNIT, 110.0 + (y - WALL_COG.1) / WALL_UNIT);
            let Some(part) = banana::hit(u, v, 0.9) else { continue };
            let n = hash(i, j);
            let f = 0.9 + (n % 15) as f32 / 100.0;
            let c = match part {
                banana::Part::Piece { seg, back } => banana::piece_colour(seg, back),
                banana::Part::Tip => banana::TIP,
                banana::Part::Stalk => banana::STALK_GREEN,
                banana::Part::StalkEnd => banana::STALK_END,
            };
            canvas.fill_circle(ox + x * k, oy + y * k, 8.5 * k, vary(c, f));
        }
    }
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
