//! Writes Ember at 1920x1080 (light and dark) as PPM files and times it:
//! `cargo run -p vibe-brand --example ember_preview --release -- OUT_DIR`.
use std::io::Write;
fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let sans = vibe_gfx::Font::from_vec(std::fs::read("assets/fonts/Lato-Regular.ttf").unwrap()).unwrap();
    let mono = vibe_gfx::Font::from_vec(std::fs::read("assets/fonts/SourceCodePro-Regular.ttf").unwrap()).unwrap();
    {
        let mut cache = vibe_gfx::GlyphCache::new(256 << 10);
        let mut f = vibe_brand::Fonts { sans: &sans, mono: &mono, cache: &mut cache };
        let t = std::time::Instant::now();
        let _ = vibe_brand::wallpapers::render_builtin("lagoon", vibe_gfx::Size::new(1920, 1080), false, &mut f);
        println!("lagoon: {:?}", t.elapsed());
    }
    for dark in [false, true] {
        let mut cache = vibe_gfx::GlyphCache::new(256 << 10);
        let mut f = vibe_brand::Fonts { sans: &sans, mono: &mono, cache: &mut cache };
        let t = std::time::Instant::now();
        let s = vibe_brand::wallpapers::render_builtin("ember", vibe_gfx::Size::new(1920, 1080), dark, &mut f);
        println!("ember dark={dark}: {:?}", t.elapsed());
        let mut out = std::fs::File::create(format!("{dir}/ember-{}.ppm", if dark { "dark" } else { "light" })).unwrap();
        writeln!(out, "P6 1920 1080 255").unwrap();
        let b: Vec<u8> = s.pixels().iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
        out.write_all(&b).unwrap();
    }
}
