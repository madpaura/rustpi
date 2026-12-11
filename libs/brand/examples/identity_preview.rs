//! Writes the RustPi identities as PNG files to look at:
//! `cargo run -p vibe-brand --example identity_preview --release -- OUT_DIR` (run from the
//! repository root). Per identity (`rustpi`, `banana`): the wallpaper at 1920x1080 and
//! 1280x720 and as a Settings thumbnail (320x180), the logo on a dark and a light ground at
//! 400 px and at 48 px, and boot animation frames at 1280x720.
use vibe_brand::*;
use vibe_gfx::{Color, Font, GlyphCache, Rasterizer, Rect, Size, Surface};

#[path = "../../ui/examples/common/png.rs"]
mod png;

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&dir).unwrap();
    let sans = Font::from_vec(std::fs::read("assets/fonts/Lato-Regular.ttf").unwrap()).unwrap();
    let mono = Font::from_vec(std::fs::read("assets/fonts/SourceCodePro-Regular.ttf").unwrap()).unwrap();
    let mut cache = GlyphCache::new(1 << 20);
    let mut r = Rasterizer::new();
    let save = |name: &str, s: &Surface<'_>| png::write_surface(dir.join(name), s).unwrap();
    for (tag, id) in [("rustpi", Identity::RaspberryPi), ("banana", Identity::BananaPi)] {
        let mut f = Fonts { sans: &sans, mono: &mono, cache: &mut cache };
        for (w, h) in [(1920, 1080), (1280, 720), (320, 180)] {
            let t = std::time::Instant::now();
            let s = wallpapers::render_builtin(id.wallpaper(), Size::new(w, h), true, &mut f);
            println!("{tag} wallpaper {w}x{h}: {:?}", t.elapsed());
            save(&format!("{tag}-wallpaper-{w}x{h}.png"), &s);
        }
        for (ground, style, gname) in [
            (palette::FORGE, ON_DARK, "dark"),
            (Color::hex(0xFFFFFF), ON_LIGHT, "light"),
        ] {
            for size in [400, 48] {
                let mut s = Surface::new(size, size);
                s.canvas().fill_rect(Rect::new(0, 0, size, size), ground);
                draw_logo_of(id, &mut s.canvas(), &mut r, 0.0, 0.0, size as f32, style, None);
                save(&format!("{tag}-logo-{gname}-{size}.png"), &s);
            }
        }
        for t in [0.8f32, 1.2, 1.6, 2.4, 5.2] {
            let mut s = Surface::new(1280, 720);
            draw_boot_frame_of(id, &mut s.canvas(), &mut r, &mut f, t, true);
            save(&format!("{tag}-boot-{t:.1}.png"), &s);
        }
    }
}
