//! Times drawing the built-in wallpapers at thumbnail size (as Settings does at startup).
fn main() {
    let sans = vibe_gfx::Font::from_vec(std::fs::read("assets/fonts/Lato-Regular.ttf").unwrap()).unwrap();
    let mono = vibe_gfx::Font::from_vec(std::fs::read("assets/fonts/SourceCodePro-Regular.ttf").unwrap()).unwrap();
    for id in vibe_proto::BUILTIN_WALLPAPERS {
        let mut cache = vibe_gfx::GlyphCache::new(256 << 10);
        let mut f = vibe_brand::Fonts { sans: &sans, mono: &mono, cache: &mut cache };
        let t = std::time::Instant::now();
        let _ = vibe_brand::wallpapers::render_builtin(id, vibe_gfx::Size::new(320, 180), false, &mut f);
        println!("{id}: {:?}", t.elapsed());
    }
}
