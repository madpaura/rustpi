//! ffmpeg's AAC encoder makes files of various signals; this decoder and ffmpeg's must agree.
//! `cargo test -p vibe-aac --release -- --ignored` (needs ffmpeg).

use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_aac::Decoder;
use vibe_mp4::{Codec, Limits, open};

fn dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("aac-ffmpeg");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn ffmpeg(args: &[&str]) {
    let st = Command::new("ffmpeg")
        .args(["-y", "-v", "error"])
        .args(args)
        .status()
        .expect("ffmpeg");
    assert!(st.success(), "ffmpeg {args:?}");
}

/// Our decode of every frame of the file's sound: (interleaved samples, channels).
fn ours(file: &Path) -> (Vec<i16>, usize) {
    let bytes = std::fs::read(file).unwrap();
    let m = open(&mut &bytes[..], &Limits::default()).unwrap();
    let a = m.audio().expect("audio track");
    let Codec::Aac(c) = &a.codec else {
        panic!("not AAC")
    };
    let mut d = Decoder::new(c.core_sample_rate, c.channels);
    let mut out = Vec::new();
    for s in &a.samples {
        let f = &bytes[s.offset as usize..s.offset as usize + s.size as usize];
        d.decode(f, &mut out)
            .unwrap_or_else(|e| panic!("{}: {e:?}", file.display()));
    }
    println!("  {}: {:?}", file.display(), d.tools);
    (out, d.channels())
}

/// ffmpeg's decode, every sample (no edit list: the priming frame included).
fn theirs(file: &Path, channels: usize) -> Vec<i16> {
    let raw = file.with_extension("raw");
    let ch = channels.to_string();
    ffmpeg(&[
        "-ignore_editlist",
        "1",
        "-i",
        file.to_str().unwrap(),
        "-ac",
        &ch,
        "-f",
        "s16le",
        raw.to_str().unwrap(),
    ]);
    std::fs::read(&raw)
        .unwrap()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// Signal-to-error ratio (dB) of `a` against `b` at the best alignment (ffmpeg may drop the
/// priming samples), and the largest difference.
fn compare(a: &[i16], b: &[i16], channels: usize) -> (f64, i32, usize) {
    let mut best = (f64::MIN, 0, 0);
    for shift in (0..=4096 * channels).step_by(channels) {
        if shift >= a.len() {
            break;
        }
        let n = (a.len() - shift).min(b.len());
        let (mut sig, mut err, mut max) = (0f64, 0f64, 0i32);
        for i in 0..n {
            let (x, y) = (a[i + shift] as i32, b[i] as i32);
            sig += (y as f64).powi(2);
            err += ((x - y) as f64).powi(2);
            max = max.max((x - y).abs());
        }
        let snr = 10.0 * (sig.max(1.0) / err.max(1e-9)).log10();
        if snr > best.0 {
            best = (snr, max, shift / channels);
        }
    }
    best
}

fn check(name: &str, input: &[&str], extra: &[&str], min_snr: f64) {
    let file = dir().join(format!("{name}.m4a"));
    let mut args: Vec<&str> = input.to_vec();
    args.extend_from_slice(&["-t", "4", "-c:a", "aac"]);
    args.extend_from_slice(extra);
    args.push(file.to_str().unwrap());
    ffmpeg(&args);
    let (a, ch) = ours(&file);
    let b = theirs(&file, ch);
    let (snr, max, shift) = compare(&a, &b, ch);
    println!(
        "{name}: {} ch, {} samples, SNR {snr:.1} dB, max diff {max}, shift {shift}",
        ch,
        a.len() / ch
    );
    assert!(snr >= min_snr, "{name}: SNR {snr:.1} dB, max diff {max}");
}

#[test]
#[ignore = "needs ffmpeg"]
fn matches_ffmpeg() {
    let sine = ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100"];
    check("sine-mono", &sine, &["-ac", "1", "-b:a", "96k"], 60.0);
    let chord = [
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.3*sin(2*PI*330*t)+0.2*sin(2*PI*1250*t)|0.3*sin(2*PI*550*t)+0.1*sin(2*PI*5000*t):s=48000",
    ];
    check("chord-stereo", &chord, &["-b:a", "160k"], 60.0);
    // Transients (short windows) and noise (PNS, TNS, intensity at a low rate).
    let clicks = [
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=if(lt(mod(t\\,0.25)\\,0.01)\\,0.8*sin(2*PI*2000*t)\\,0.05*sin(2*PI*300*t))|0.5*sin(2*PI*700*t)*lt(mod(t\\,0.5)\\,0.05):s=44100",
    ];
    check("clicks", &clicks, &["-b:a", "128k"], 45.0);
    let noise = [
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=color=pink:amplitude=0.4:sample_rate=44100",
    ];
    check(
        "noise-lowrate",
        &noise,
        &[
            "-ac", "2", "-b:a", "48k", "-aac_pns", "1", "-aac_is", "1", "-aac_tns", "1",
        ],
        15.0,
    );
    check(
        "noise-ms",
        &noise,
        &["-ac", "2", "-b:a", "128k", "-aac_ms", "1", "-aac_tns", "1"],
        40.0,
    );
    check(
        "clicks-tns",
        &clicks,
        &["-b:a", "96k", "-aac_tns", "1"],
        45.0,
    );
    // Decaying bursts of noise (drum-like) and a fast chirp: TNS's cases.
    let drums = [
        "-f",
        "lavfi",
        "-i",
        r"aevalsrc=(random(0)-0.5)*exp(-30*mod(t\,0.3))|(random(1)-0.5)*exp(-20*mod(t+0.1\,0.4)):s=44100",
    ];
    check(
        "drums-tns",
        &drums,
        &["-b:a", "128k", "-aac_tns", "1"],
        45.0,
    );
    let chirp = [
        "-f",
        "lavfi",
        "-i",
        r"aevalsrc=0.5*sin(2*PI*(200+4000*mod(t\,0.5))*t):s=32000",
    ];
    check(
        "chirp-32k",
        &chirp,
        &["-ac", "1", "-b:a", "64k", "-aac_tns", "1"],
        45.0,
    );
    let low = ["-f", "lavfi", "-i", "sine=frequency=300:sample_rate=22050"];
    check("sine-22k", &low, &["-ac", "2", "-b:a", "64k"], 60.0);
}
