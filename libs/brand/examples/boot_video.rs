//! The RustPi boot animation as raw video frames (BGRA, W x H) on stdout, for ffmpeg:
//! `cargo run -p vibe-brand --release --example boot_video 1920 1080 30 5.4 | ffmpeg -f rawvideo
//! -pix_fmt bgra -s 1920x1080 -r 30 -i - ...`. The same drawing code the compositor plays at boot.
use std::io::Write;
use vibe_gfx::{Font, GlyphCache, Rasterizer, Surface};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (w, h): (i32, i32) = (a[1].parse().unwrap(), a[2].parse().unwrap());
    let (fps, secs): (f32, f32) = (a[3].parse().unwrap(), a[4].parse().unwrap());
    let sans = Font::from_vec(std::fs::read("assets/fonts/Lato-Regular.ttf").unwrap()).unwrap();
    let mono = Font::from_vec(std::fs::read("assets/fonts/SourceCodePro-Regular.ttf").unwrap()).unwrap();
    let mut cache = GlyphCache::new(16 << 20);
    let mut rast = Rasterizer::new();
    let mut s = Surface::new(w, h);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let frames = (fps * secs).round() as u32;
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..frames {
        let t = i as f32 / fps;
        {
            let mut f = vibe_brand::Fonts { sans: &sans, mono: &mono, cache: &mut cache };
            let mut c = s.canvas();
            vibe_brand::draw_boot_frame(&mut c, &mut rast, &mut f, t, true);
        }
        bytes.clear();
        for p in s.pixels() {
            bytes.extend_from_slice(&p.to_le_bytes());
        }
        out.write_all(&bytes).unwrap();
    }
}
