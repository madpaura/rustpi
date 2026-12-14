//! Renders RustPi's logo and wordmark for print/promo art: raw RGBA files (premultiplied
//! alpha undone), `cargo run -p vibe-brand --release --example poster_art OUTDIR LOGO_PX WORD_PX`.
use vibe_brand::{palette, LogoStyle};
use vibe_gfx::{Canvas, Color, Font, GlyphCache, Rasterizer, Surface};

fn save(s: &Surface<'_>, path: &str) {
    let mut out = Vec::with_capacity(s.pixels().len() * 4);
    for &p in s.pixels() {
        let a = p >> 24;
        let un = |c: u32| if a == 0 { 0 } else { ((c * 255 + a / 2) / a).min(255) as u8 };
        out.extend_from_slice(&[un(p >> 16 & 0xff), un(p >> 8 & 0xff), un(p & 0xff), a as u8]);
    }
    std::fs::write(path, out).unwrap();
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, logo_px, word_px): (&str, i32, f32) = (&a[1], a[2].parse().unwrap(), a[3].parse().unwrap());
    // The logo on the dark ground (its gaps in Forge), as the boot animation draws it.
    let mut s = Surface::new(logo_px, logo_px);
    {
        let mut c: Canvas<'_> = s.canvas();
        c.clear(Color::TRANSPARENT);
        let style = LogoStyle { ink: palette::BONE, gap: palette::FORGE };
        vibe_brand::draw_logo(&mut c, &mut Rasterizer::new(), 0.0, 0.0, logo_px as f32, style, None);
    }
    save(&s, &format!("{dir}/logo.rgba"));
    // The wordmark: "Rust" in Bone, "Pi" in Rustberry, on transparency.
    let sans = Font::from_vec(std::fs::read("assets/fonts/Lato-Regular.ttf").unwrap()).unwrap();
    let mono = Font::from_vec(std::fs::read("assets/fonts/SourceCodePro-Regular.ttf").unwrap()).unwrap();
    let mut cache = GlyphCache::new(8 << 20);
    let (w, h) = ((word_px * 3.2) as i32, (word_px * 1.3) as i32);
    let mut s = Surface::new(w, h);
    let width = {
        let mut f = vibe_brand::Fonts { sans: &sans, mono: &mono, cache: &mut cache };
        let mut c = s.canvas();
        c.clear(Color::TRANSPARENT);
        vibe_brand::draw_wordmark(&mut c, &mut f, 0.0, word_px * 0.95, word_px, palette::BONE)
    };
    save(&s, &format!("{dir}/wordmark.rgba"));
    println!("logo {logo_px}x{logo_px}, wordmark {w}x{h} (ink width {width:.0})");
}
