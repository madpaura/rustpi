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
