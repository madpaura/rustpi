//! Interop (ignored: needs python3 with PIL): pictures written by PIL in each of its modes,
//! and any PNG under /usr/share/backgrounds (real wallpapers, often 3840 × 2160), decoded here
//! and by PIL; every pixel must agree. `cargo test -p vibe-png --release -- --ignored`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn premul(r: u32, g: u32, b: u32, a: u32) -> u32 {
    let m = |c: u32| {
        let t = c * a + 128;
        (t + (t >> 8)) >> 8
    };
    if a == 255 { 0xff00_0000 | r << 16 | g << 8 | b } else { a << 24 | m(r) << 16 | m(g) << 8 | m(b) }
}

/// PIL's reading of `png` as RGBA, premultiplied.
fn pil_pixels(png: &Path, tmp: &Path) -> (u32, u32, Vec<u32>) {
    let raw = tmp.join(format!("{}.rgba", png.file_name().unwrap().to_string_lossy()));
    let ok = Command::new("python3")
        .args(["-I", "-c", "import sys; from PIL import Image\nim=Image.open(sys.argv[1]); im.load()\nr=im.convert('RGBA')\nopen(sys.argv[2],'wb').write(r.tobytes())\nprint(r.width, r.height)"])
        .arg(png)
        .arg(&raw)
        .output()
        .expect("python3");
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    let out = String::from_utf8(ok.stdout).unwrap();
    let mut it = out.split_whitespace().map(|v| v.parse::<u32>().unwrap());
    let (w, h) = (it.next().unwrap(), it.next().unwrap());
    let bytes = std::fs::read(&raw).unwrap();
    let px = bytes.as_chunks::<4>().0.iter().map(|p| premul(p[0] as u32, p[1] as u32, p[2] as u32, p[3] as u32)).collect();
    (w, h, px)
}

fn check(png: &Path, tmp: &Path) {
    let data = std::fs::read(png).unwrap();
    let t = std::time::Instant::now();
    let (info, px) = vibe_png::decode(&data, vibe_png::Limits::default()).unwrap_or_else(|e| panic!("{}: {e}", png.display()));
    let ms = t.elapsed().as_millis();
    let (w, h, want) = pil_pixels(png, tmp);
    assert_eq!((info.width, info.height), (w, h), "{}", png.display());
    if let Some(i) = (0..px.len()).find(|&i| px[i] != want[i]) {
        panic!("{}: pixel ({}, {}) is {:08x}, PIL says {:08x}", png.display(), i as u32 % w, i as u32 / w, px[i], want[i]);
    }
    println!("{}: {}x{} {:?}{} ok, {} ms", png.display(), w, h, info.format, if info.interlaced { " interlaced" } else { "" }, ms);
}

fn tmpdir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("png-pil");
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
#[ignore]
fn pil_modes() {
    let tmp = tmpdir();
    let script = r#"
import sys, random
from PIL import Image
d = sys.argv[1]
random.seed(7)
w, h = 97, 61
base = Image.new('RGBA', (w, h))
base.putdata([((x*5) % 256, (y*9) % 256, (x*y) % 256, (x+y*3) % 256) for y in range(h) for x in range(w)])
for i in range(400):
    base.putpixel((random.randrange(w), random.randrange(h)), tuple(random.randrange(256) for _ in range(4)))
base.convert('1').save(d + '/m1.png')
base.convert('L').save(d + '/l.png')
base.convert('LA').save(d + '/la.png')
base.convert('RGB').save(d + '/rgb.png')
base.save(d + '/rgba.png')
base.save(d + '/rgba-opt.png', optimize=True)
p = base.convert('RGB').quantize(16)
p.save(d + '/p4.png', bits=4)
p.save(d + '/p-trns.png', transparency=3)
base.convert('RGB').quantize(200).save(d + '/p8.png')
l = base.convert('L'); l.save(d + '/l-trns.png', transparency=40)
base.convert('RGB').save(d + '/rgb-trns.png', transparency=(5, 9, 0))
"#;
    let ok = Command::new("python3").args(["-I", "-c", script]).arg(&tmp).status().expect("python3");
    assert!(ok.success());
    for n in ["m1", "l", "la", "rgb", "rgba", "rgba-opt", "p4", "p-trns", "p8", "l-trns", "rgb-trns"] {
        check(&tmp.join(format!("{n}.png")), &tmp);
    }
}

#[test]
#[ignore]
fn real_wallpapers() {
    let tmp = tmpdir();
    let Ok(dir) = std::fs::read_dir("/usr/share/backgrounds") else {
        println!("no /usr/share/backgrounds: skipped");
        return;
    };
    let mut n = 0;
    for e in dir.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "png") {
            check(&p, &tmp);
            n += 1;
        }
    }
    println!("{n} wallpaper(s) checked");
}
