//! `cargo run -p vibe-png --release --example speed FILE.png`: inflate alone vs the whole decode.
fn main() {
    let path = std::env::args().nth(1).expect("a PNG file");
    let data = std::fs::read(&path).unwrap();
    // The IDAT chunks, concatenated.
    let mut z = Vec::new();
    let mut at = 8;
    while at + 12 <= data.len() {
        let len = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        if &data[at + 4..at + 8] == b"IDAT" {
            z.extend_from_slice(&data[at + 8..at + 8 + len]);
        }
        at += 12 + len;
    }
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let (raw, _) = vibe_flate::zlib::decompress(&z, 1 << 30).unwrap();
        let inflate = t.elapsed();
        let t = std::time::Instant::now();
        let (info, _) = vibe_png::decode(&data, vibe_png::Limits::default()).unwrap();
        let all = t.elapsed();
        println!(
            "{}x{}: {} KiB compressed, {} MiB raw; inflate {:?} ({:.0} MiB/s), whole decode {:?}",
            info.width,
            info.height,
            z.len() / 1024,
            raw.len() >> 20,
            inflate,
            raw.len() as f64 / 1048576.0 / inflate.as_secs_f64(),
            all
        );
    }
}

