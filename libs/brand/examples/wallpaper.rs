//! `cargo run -p vibe-brand --release --example wallpaper FILE.png W H OUT.ppm`: a picture as
//! the desktop would show it at `W × H` (time printed), written as a PPM.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let png = std::fs::read(&a[1]).unwrap();
    let size = vibe_gfx::Size::new(a[2].parse().unwrap(), a[3].parse().unwrap());
    let t = std::time::Instant::now();
    let s = vibe_brand::wallpapers::picture(&png, size).unwrap();
    println!("{} -> {}x{} in {:?}", a[1], size.w, size.h, t.elapsed());
    let mut out = format!("P6\n{} {}\n255\n", size.w, size.h).into_bytes();
    for p in s.pixels() {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    std::fs::write(&a[4], out).unwrap();
}
