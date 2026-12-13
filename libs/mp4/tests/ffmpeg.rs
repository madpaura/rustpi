//! Real files from the host's ffmpeg (libx264 with B frames, AAC), checked sample by sample
//! against ffprobe. `cargo test -p vibe-mp4 -- --ignored` (needs ffmpeg and ffprobe).

use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_mp4::{Codec, Limits, open};

fn make(name: &str, extra: &[&str]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mp4-ffmpeg");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join(name);
    let mut args: Vec<&str> = vec![
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240:rate=30",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100",
        "-t",
        "3",
        "-c:v",
        "libx264",
        "-bf",
        "2",
        "-g",
        "30",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "96k",
    ];
    args.extend_from_slice(extra);
    let o = out.to_str().unwrap();
    args.push(o);
    let st = Command::new("ffmpeg").args(&args).status().expect("ffmpeg");
    assert!(st.success());
    out
}

/// ffprobe's packets of stream `sel` (`v:0`, `a:0`) in file order: (pts, size, pos, key).
fn probe(file: &Path, sel: &str) -> Vec<(i64, u32, u64, bool)> {
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            sel,
            "-show_entries",
            "packet=pts,size,pos,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("ffprobe");
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split(',').collect();
            (
                f[0].parse().unwrap_or(i64::MIN),
                f[1].parse().unwrap(),
                f[2].parse().unwrap(),
                f[3].contains('K'),
            )
        })
        .collect()
}

fn check(file: &Path) {
    let bytes = std::fs::read(file).unwrap();
    let m = open(&mut &bytes[..], &Limits::default()).unwrap();
    let v = m.video().expect("video track");
    let Codec::Avc(c) = &v.codec else { panic!() };
    assert_eq!((c.width, c.height, c.nal_length_size), (320, 240, 4));
    let want = probe(file, "v:0");
    assert_eq!(v.samples.len(), want.len());
    for (s, w) in v.samples.iter().zip(&want) {
        assert_eq!((s.pts, s.size, s.offset, s.sync), *w, "video sample");
    }
    // Every sample converts to Annex B and starts with a start code.
    for s in &v.samples {
        let data = &bytes[s.offset as usize..s.offset as usize + s.size as usize];
        let mut out = Vec::new();
        c.to_annexb(data, &mut out).unwrap();
        assert_eq!(&out[..4], &[0, 0, 0, 1]);
    }
    let a = m.audio().expect("audio track");
    let Codec::Aac(ac) = &a.codec else { panic!() };
    assert_eq!((ac.object_type, ac.sample_rate, ac.channels), (2, 44100, 1));
    let want = probe(file, "a:0");
    assert_eq!(a.samples.len(), want.len());
    // ffmpeg shows the encoder's priming frame at its own time: compare from the second
    // packet, and sizes and positions everywhere.
    for (s, w) in a.samples.iter().zip(&want) {
        assert_eq!((s.size, s.offset), (w.1, w.2), "audio sample");
    }
    for (s, w) in a.samples.iter().zip(&want).skip(1) {
        assert_eq!(s.pts, w.0, "audio pts");
    }
    assert!((2_900_000..=3_100_000).contains(&m.duration_us()));
}

/// An x265 file: its `hvcC`, samples as ffprobe sees them, and every sample's NAL units read
/// by vibe-hevc (parameter sets from the `hvcC`, or in the samples too for `hev1`).
fn check_hevc(file: &Path, in_band: bool) {
    use vibe_hevc::{nal, pps::Pps, slice::SliceHeader, sps::Sps};
    let bytes = std::fs::read(file).unwrap();
    let m = open(&mut &bytes[..], &Limits::default()).unwrap();
    let v = m.video().expect("video track");
    let Codec::Hevc(c) = &v.codec else {
        panic!("{:?}", v.codec)
    };
    assert_eq!((c.width, c.height, c.nal_length_size), (320, 240, 4));
    assert_eq!(
        (
            c.profile,
            c.chroma_format,
            c.bit_depth_luma,
            c.bit_depth_chroma
        ),
        (1, 1, 8, 8)
    );
    assert_eq!(c.in_band, in_band);
    assert_eq!((c.vps.len(), c.sps.len(), c.pps.len()), (1, 1, 1));
    let want = probe(file, "v:0");
    assert_eq!(v.samples.len(), want.len());
    for (s, w) in v.samples.iter().zip(&want) {
        assert_eq!((s.pts, s.size, s.offset, s.sync), *w, "video sample");
    }
    let mut stream = Vec::new();
    c.annexb_header(&mut stream);
    for s in &v.samples {
        let data = &bytes[s.offset as usize..s.offset as usize + s.size as usize];
        c.to_annexb(data, &mut stream).unwrap();
    }
    let (mut spss, mut ppss) = (vec![None; 16], vec![None; 64]);
    let mut slices = 0;
    for unit in nal::annex_b(&stream) {
        match unit[0] >> 1 & 0x3f {
            33 => {
                let s = Sps::parse(unit, None).unwrap();
                assert_eq!((s.width, s.height), (320, 240));
                let id = s.id as usize;
                spss[id] = Some(s);
            }
            34 => {
                let p = Pps::parse(unit, &spss, None).unwrap();
                let id = p.id as usize;
                ppss[id] = Some(p);
            }
            k if k < 32 => {
                SliceHeader::parse(unit, &spss, &ppss, None, None).unwrap();
                slices += 1;
            }
            _ => {}
        }
    }
    assert_eq!(slices, v.samples.len(), "one slice per picture");
}

#[test]
#[ignore = "needs ffmpeg (with libx265) and ffprobe"]
fn x265_files_match_ffprobe() {
    let x265 = [
        "-c:v",
        "libx265",
        "-x265-params",
        "log-level=error:bframes=3",
    ];
    let mut hvc1 = x265.to_vec();
    hvc1.extend_from_slice(&["-tag:v", "hvc1"]);
    check_hevc(&make("x265-hvc1.mp4", &hvc1), false);
    let mut hev1 = x265.to_vec();
    hev1.extend_from_slice(&["-tag:v", "hev1"]);
    check_hevc(&make("x265-hev1.mp4", &hev1), true);
}

#[test]
#[ignore = "needs ffmpeg and ffprobe"]
fn ffmpeg_files_match_ffprobe() {
    check(&make("moov-at-end.mp4", &[]));
    check(&make("faststart.mp4", &["-movflags", "+faststart"]));
}
