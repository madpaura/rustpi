//! ffmpeg's H.264 decoder must decode every generated stream to exactly the generator's model,
//! without a single warning. `cargo test -p vibe-vdec --release -- --ignored` (needs ffmpeg).
//! The always-on check is the crate's own independent reader (`sim::reader`); this one is a
//! second opinion from a decoder that was not written here.

use std::path::PathBuf;
use std::process::Command;

use vibe_vdec::synth::{self, Model, Spec};

fn dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vdec-ffmpeg");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// ffmpeg's decode of `stream` as planar 4:2:0 frames, and what it printed.
fn ffmpeg(name: &str, stream: &[u8]) -> (Vec<u8>, String) {
    let d = dir();
    let src = d.join(format!("{name}.h264"));
    let out = d.join(format!("{name}.yuv"));
    std::fs::write(&src, stream).unwrap();
    let o = Command::new("ffmpeg")
        // The probe must see a few pictures: 1080p IDR pictures of raw samples are 3 MB each, and
        // with the default 5 MB probe ffmpeg warns that it cannot estimate a frame rate.
        .args([
            "-y",
            "-v",
            "warning",
            "-probesize",
            "64M",
            "-f",
            "h264",
            "-i",
        ])
        .arg(&src)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .arg(&out)
        .output()
        .expect("ffmpeg");
    assert!(o.status.success(), "ffmpeg failed on {name}");
    (
        std::fs::read(&out).unwrap(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
#[ignore = "needs ffmpeg"]
fn generated_streams_decode_exactly_in_ffmpeg() {
    let specs = [
        Spec::new(16, 16, 1, 1, 1),
        Spec::new(176, 144, 24, 10, 2),
        Spec::new(100, 72, 20, 7, 3),
        Spec::new(98, 50, 9, 4, 6),
        Spec::new(1280, 720, 12, 6, 4),
        Spec::new(1920, 1080, 4, 2, 5),
        Spec::new(176, 144, 24, 10, 7).without_deblocking(),
        Spec::new(1280, 720, 12, 6, 8).without_deblocking(),
    ];
    for spec in specs {
        let name = format!(
            "{}x{}{}",
            spec.width,
            spec.height,
            if spec.deblock { "" } else { "-nodeblock" }
        );
        let s = synth::stream(spec).unwrap();
        let (yuv, log) = ffmpeg(&name, &s);
        assert!(log.trim().is_empty(), "{name}: ffmpeg said:\n{log}");
        let (w, h) = (spec.width as usize, spec.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let frame = w * h + 2 * cw * ch;
        assert_eq!(
            yuv.len(),
            frame * spec.pictures as usize,
            "{name}: frame count"
        );
        let mut m = Model::new(spec).unwrap();
        for (i, f) in yuv.chunks_exact(frame).enumerate() {
            assert!(m.advance());
            for y in 0..h {
                assert_eq!(
                    &f[y * w..(y + 1) * w],
                    m.luma_row(y as u32),
                    "{name} picture {i} luma row {y}"
                );
            }
            let (u, v) = f[w * h..].split_at(cw * ch);
            for y in 0..ch {
                for x in 0..cw {
                    assert_eq!(
                        (u[y * cw + x], v[y * cw + x]),
                        m.chroma(x as u32, y as u32),
                        "{name} picture {i} chroma ({x}, {y})"
                    );
                }
            }
        }
        println!("{name}: {} pictures identical in ffmpeg", spec.pictures);
    }
    // The end-of-stream sequence too.
    let (yuv, log) = ffmpeg("eos", &synth::eos_stream());
    assert!(log.trim().is_empty(), "eos: ffmpeg said:\n{log}");
    assert_eq!(yuv.len(), 16 * 16 * 3 / 2);
}

/// The encoder clips the board check also decodes (`tests/data/README.md`): x264 from ffmpeg's
/// own test source, Baseline and High (CABAC, B pictures), 320x180 (cropped: 180 is not a
/// multiple of 16), 30 pictures each.
const CLIPS: &[(&str, &str, &[&str])] = &[
    ("x264-baseline", "320x180", &["-profile:v", "baseline"]),
    ("x264-high", "320x180", &["-profile:v", "high", "-bf", "3"]),
];

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
}

/// ffmpeg's decode of a clip as NV12 frames, hashed per picture ([`vibe_vdec::hash`]'s order is
/// NV12's own layout for even widths).
fn clip_hashes(path: &std::path::Path, w: usize, h: usize) -> Vec<u64> {
    let o = Command::new("ffmpeg")
        .args(["-v", "warning", "-f", "h264", "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "nv12", "-"])
        .output()
        .expect("ffmpeg");
    assert!(
        o.status.success() && o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let frame = w * h + w * h.div_ceil(2);
    assert_eq!(o.stdout.len() % frame, 0);
    o.stdout
        .chunks_exact(frame)
        .map(vibe_vdec::hash::of)
        .collect()
}

/// Makes the clips and their hash files again: `VDEC_CLIPS_OUT=DIR cargo test -p vibe-vdec
/// --release --test ffmpeg -- --ignored make_clips` (DIR: this crate's `tests/data`).
#[test]
#[ignore = "needs ffmpeg with libx264; writes files"]
fn make_clips() {
    let Some(out) = std::env::var_os("VDEC_CLIPS_OUT") else {
        println!("VDEC_CLIPS_OUT not set: nothing written");
        return;
    };
    let out = PathBuf::from(out);
    for (name, size, args) in CLIPS {
        let clip = out.join(format!("{name}.h264"));
        let st = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={size}:rate=30"))
            .args(["-frames:v", "30", "-c:v", "libx264"])
            .args(*args)
            .args(["-pix_fmt", "yuv420p", "-f", "h264"])
            .arg(&clip)
            .status()
            .expect("ffmpeg");
        assert!(st.success());
        let (w, h) = size.split_once('x').unwrap();
        let hs = clip_hashes(&clip, w.parse().unwrap(), h.parse().unwrap());
        let mut text = format!("{size} {}\n", hs.len());
        for h in hs {
            text.push_str(&format!("{h:016x}\n"));
        }
        std::fs::write(out.join(format!("{name}.fnv")), text).unwrap();
        println!("{name}: {} bytes", std::fs::metadata(&clip).unwrap().len());
    }
}

/// The committed clips decode in ffmpeg to the committed hashes.
#[test]
#[ignore = "needs ffmpeg"]
fn committed_clips_match_ffmpeg() {
    for (name, _, _) in CLIPS {
        let clip = data_dir().join(format!("{name}.h264"));
        let text = std::fs::read_to_string(data_dir().join(format!("{name}.fnv"))).unwrap();
        let (w, h, want) = vibe_vdec::check::parse_hashes(&text).unwrap();
        assert_eq!(clip_hashes(&clip, w as usize, h as usize), want, "{name}");
        println!("{name}: {} pictures as committed", want.len());
    }
}
