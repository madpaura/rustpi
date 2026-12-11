//! Renders the logo, the wallpaper and boot animation frames: checks pixels where the design
//! puts known colours, and with `BRAND_PNG=DIR` also writes PNGs to look at.

use vibe_brand::*;
use vibe_gfx::{Color, Font, GlyphCache, Rasterizer, Surface};

#[path = "../../ui/examples/common/png.rs"]
mod png;

fn fonts() -> (&'static Font<'static>, &'static Font<'static>) {
    let sans: &'static [u8] = Box::leak(
        std::fs::read("../../assets/fonts/Lato-Regular.ttf")
            .unwrap()
            .into_boxed_slice(),
    );
    let mono: &'static [u8] = Box::leak(
        std::fs::read("../../assets/fonts/SourceCodePro-Regular.ttf")
            .unwrap()
            .into_boxed_slice(),
    );
    (
        Box::leak(Box::new(Font::from_bytes(sans).unwrap())),
        Box::leak(Box::new(Font::from_bytes(mono).unwrap())),
    )
}

fn save(name: &str, s: &Surface<'_>) {
    if let Ok(dir) = std::env::var("BRAND_PNG") {
        let path = std::path::Path::new(&dir).join(name);
        png::write_surface(&path, s).unwrap();
    }
}

fn px(s: &Surface<'_>, x: i32, y: i32) -> Color {
    Color(s.pixel(x, y).unwrap())
}

#[test]
fn logo_colours() {
    let mut s = Surface::new(400, 400);
    s.canvas()
        .fill_rect(vibe_gfx::Rect::new(0, 0, 400, 400), Color::hex(0xFFFFFF));
    let mut r = Rasterizer::new();
    draw_logo(&mut s.canvas(), &mut r, 0.0, 0.0, 400.0, ON_LIGHT, None);
    save("logo-light.png", &s);
    // View box (0,10)-(200,210) at 2x: a drupelet centre of each row, a leaf, the ring.
    assert_eq!(px(&s, 182, 150), palette::ROWS[0]); // (91, 85)
    assert_eq!(px(&s, 182, 274), palette::ROWS[4]); // (91, 147)
    assert_eq!(px(&s, 200, 2 * (110 - 10) - 2 * 62), palette::FORGE); // ring top
}

#[test]
fn wallpaper_and_boot() {
    let (sans, mono) = fonts();
    let mut cache = GlyphCache::new(1 << 20);
    let mut r = Rasterizer::new();
    let mut f = Fonts {
        sans,
        mono,
        cache: &mut cache,
    };
    let mut wall = Surface::new(1920, 1080);
    draw_wallpaper(&mut wall.canvas(), &mut r, &mut f);
    save("wallpaper.png", &wall);
    assert_eq!(px(&wall, 5, 540).0 | 0xff00_0000, px(&wall, 5, 540).0); // opaque
    for (i, t) in [0.3f32, 0.8, 1.2, 1.6, 2.4, 2.9, 4.0, 5.2]
        .iter()
        .enumerate()
    {
        let mut s = Surface::new(1920, 1080);
        draw_boot_frame(&mut s.canvas(), &mut r, &mut f, *t, true);
        save(&format!("boot-{i}-{t}.png"), &s);
        if *t >= 4.0 {
            // Finished logo: a top-row drupelet at its design colour.
            let k = 1.5; // 300 px / 200 units
            let (x, y) = (810.0 + 91.0 * k, 308.0 + (85.0 - 10.0) * k);
            assert_eq!(px(&s, x as i32, y as i32), palette::ROWS[0], "t {t}");
        }
    }
}

/// A banana-yellow pixel (the raspberry's identity has none: its warmest are Rust orange).
fn yellow(c: Color) -> bool {
    let (r, g, b) = ((c.0 >> 16) & 0xff, (c.0 >> 8) & 0xff, c.0 & 0xff);
    r > 220 && g > 170 && b < 120
}

fn count(s: &Surface<'_>, f: impl Fn(Color) -> bool) -> usize {
    s.pixels().iter().filter(|&&p| f(Color(p))).count()
}

#[test]
fn banana_logo() {
    let mut s = Surface::new(400, 400);
    s.canvas()
        .fill_rect(vibe_gfx::Rect::new(0, 0, 400, 400), Color::hex(0xFFFFFF));
    let mut r = Rasterizer::new();
    draw_logo_of(Identity::BananaPi, &mut s.canvas(), &mut r, 0.0, 0.0, 400.0, ON_LIGHT, None);
    save("banana-logo-light.png", &s);
    // The same cog: the ring's top.
    assert_eq!(px(&s, 200, 2 * (110 - 10) - 2 * 62), palette::FORGE);
    // A yellow fruit, nothing of the raspberry's, and the stalk's green.
    assert!(count(&s, yellow) > 2500, "{}", count(&s, yellow));
    assert_eq!(count(&s, |c| palette::ROWS.contains(&c) || c == palette::RASPBERRY), 0);
    assert!(count(&s, |c| c == palette::LEAF) > 100);
    // The cog's middle (above the belly) is the ground.
    assert_eq!(px(&s, 200, 2 * (90 - 10)), Color::hex(0xFFFFFF));
    // The raspberry's logo is not the banana's.
    let mut p = Surface::new(400, 400);
    draw_logo(&mut p.canvas(), &mut r, 0.0, 0.0, 400.0, ON_LIGHT, None);
    assert_eq!(count(&p, yellow), 0);
}

#[test]
fn banana_wallpaper_at_every_size() {
    let (sans, mono) = fonts();
    let mut cache = GlyphCache::new(1 << 20);
    let mut f = Fonts { sans, mono, cache: &mut cache };
    // The Banana Pi's board runs 1280x720; the design is 1920x1080; a thumbnail, a portrait
    // screen and degenerate sizes must not panic either.
    for (w, h) in [(1920, 1080), (1280, 720), (320, 180), (800, 1280), (3840, 2160), (1, 1), (0, 0)] {
        let size = vibe_gfx::Size::new(w, h);
        let b = wallpapers::render_builtin("banana", size, true, &mut f);
        assert_eq!(b.size(), size);
        assert!(b.pixels().iter().all(|p| p >> 24 == 0xff), "{w}x{h}: opaque");
        if w < 320 {
            continue;
        }
        save(&format!("banana-wallpaper-{w}x{h}.png"), &b);
        // Unlike the raspberry's: the banana's yellow, and the same in both themes.
        let p = wallpapers::render_builtin("rustpi", size, true, &mut f);
        assert_ne!(b.pixels(), p.pixels(), "{w}x{h}");
        assert!(count(&b, yellow) * 400 > (w * h) as usize, "{w}x{h}: {} yellow", count(&b, yellow));
        assert_eq!(count(&p, yellow), 0, "{w}x{h}");
        let light = wallpapers::render_builtin("banana", size, false, &mut f);
        assert_eq!(light.pixels(), b.pixels());
    }
    // Every built-in differs from every other.
    let size = vibe_gfx::Size::new(320, 180);
    let all: Vec<_> = vibe_proto::BUILTIN_WALLPAPERS
        .iter()
        .map(|id| wallpapers::render_builtin(id, size, false, &mut f))
        .collect();
    for i in 0..all.len() {
        for j in i + 1..all.len() {
            assert_ne!(all[i].pixels(), all[j].pixels(), "{} {}", vibe_proto::BUILTIN_WALLPAPERS[i], vibe_proto::BUILTIN_WALLPAPERS[j]);
        }
    }
}

#[test]
fn banana_boot() {
    let (sans, mono) = fonts();
    let mut cache = GlyphCache::new(1 << 20);
    let mut r = Rasterizer::new();
    let mut f = Fonts { sans, mono, cache: &mut cache };
    let (w, h) = (1280, 720);
    let area = boot_area(w, h);
    for (i, t) in [0.3f32, 1.0, 1.4, 2.4, 5.2].iter().enumerate() {
        let mut s = Surface::new(w, h);
        draw_boot_frame_of(Identity::BananaPi, &mut s.canvas(), &mut r, &mut f, *t, true);
        save(&format!("banana-boot-{i}-{t}.png"), &s);
        let n = count(&s, yellow);
        if *t < 0.9 {
            // The cog first, no fruit yet.
            assert_eq!(n, 0, "t {t}");
        } else if *t > 2.0 {
            assert!(n > 500, "t {t}: {n}");
        }
        // Everything that moves stays in the area redrawn each frame.
        let mut only = Surface::new(w, h);
        draw_boot_frame_of(Identity::BananaPi, &mut only.canvas(), &mut r, &mut f, 0.0, true);
        draw_boot_frame_of(Identity::BananaPi, &mut only.canvas(), &mut r, &mut f, *t, false);
        for y in 0..h {
            for x in 0..w {
                if !area.contains(vibe_gfx::Point::new(x, y)) {
                    assert_eq!(only.pixel(x, y), s.pixel(x, y), "t {t} ({x}, {y}) outside the boot area");
                }
            }
        }
    }
}

#[test]
fn identity_by_board() {
    use Identity::*;
    for (model, id) in [
        ("Raspberry Pi 3 Model B Rev 1.2", Some(RaspberryPi)),
        ("Raspberry Pi 3 Model B", Some(RaspberryPi)),
        ("Banana Pi BPI-M5", Some(BananaPi)),
        ("Banana Pi BPI-M2-PRO", Some(BananaPi)),
        ("BananaPi M2 Pro", Some(BananaPi)),
        ("BPI-M5", Some(BananaPi)),
        ("QEMU virt (emulated)", None),
        ("unknown", None),
        ("", None),
    ] {
        assert_eq!(Identity::of_model(model), id, "{model}");
    }
    // The board wins; without one, `wallpaper=` (the last) says; otherwise none.
    let cmd = |s: &'static str| s.split(' ');
    assert_eq!(Identity::detect(Some("Banana Pi BPI-M5"), cmd("deftheme=dark bootanim data=none")), Some(BananaPi));
    assert_eq!(Identity::detect(Some("Banana Pi BPI-M5"), cmd("wallpaper=rustpi")), Some(BananaPi));
    assert_eq!(Identity::detect(Some("Raspberry Pi 3 Model B Rev 1.2"), cmd("wallpaper=banana")), Some(RaspberryPi));
    assert_eq!(Identity::detect(Some("QEMU virt (emulated)"), cmd("wallpaper=banana")), Some(BananaPi));
    assert_eq!(Identity::detect(None, cmd("wallpaper=rustpi bootanim")), Some(RaspberryPi));
    assert_eq!(Identity::detect(None, cmd("wallpaper=banana wallpaper=rustpi")), Some(RaspberryPi));
    assert_eq!(Identity::detect(None, cmd("wallpaper=lagoon")), None);
    assert_eq!(Identity::detect(None, cmd("")), None);
    // Each identity's wallpaper is a built-in one, and names it back.
    for id in [RaspberryPi, BananaPi] {
        assert!(vibe_proto::BUILTIN_WALLPAPERS.contains(&id.wallpaper()));
        assert_eq!(Identity::of_wallpaper(id.wallpaper()), Some(id));
        assert!(id.tagline().ends_with(id.board()));
        assert!(!wallpapers::follows_theme(id.wallpaper()));
    }
    assert!(wallpapers::follows_theme("lagoon") && wallpapers::follows_theme("ember"));
    assert_eq!(BananaPi.tagline(), "Rust \u{d7} Banana Pi");
    assert_eq!(wallpapers::title("banana"), "RustPi Banana");
}

/// With `BRAND_FRAMES=DIR`: the boot animation at 30 frames per second as PNGs (for the README's
/// GIF: `ffmpeg -i DIR/f%03d.png ...`). Off by default (a few seconds of rendering).
#[test]
fn boot_frames() {
    let Ok(dir) = std::env::var("BRAND_FRAMES") else { return };
    let (sans, mono) = fonts();
    let mut cache = GlyphCache::new(1 << 20);
    let mut r = Rasterizer::new();
    let mut f = Fonts { sans, mono, cache: &mut cache };
    let frames = (BOOT_LOOP * 0.9 * 30.0) as usize;
    for i in 0..frames {
        let mut s = Surface::new(960, 540);
        draw_boot_frame(&mut s.canvas(), &mut r, &mut f, i as f32 / 30.0, true);
        png::write_surface(std::path::Path::new(&dir).join(format!("f{i:03}.png")), &s).unwrap();
    }
}
