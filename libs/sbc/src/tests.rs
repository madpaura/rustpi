extern crate std;

use std::format;
use std::vec::Vec;

use super::*;

/// A test signal: two tones and a slow sweep, per channel different.
fn signal(rate: u32, n: usize, nch: usize) -> Vec<i16> {
    let mut v = Vec::with_capacity(n * nch);
    for i in 0..n {
        let t = i as f64 / rate as f64;
        for ch in 0..nch {
            let f1 = 440.0 * (ch + 1) as f64;
            let sweep = 200.0 + 3000.0 * t;
            let s = 9000.0 * (2.0 * core::f64::consts::PI * f1 * t).sin()
                + 6000.0 * (2.0 * core::f64::consts::PI * sweep * t).sin()
                + 2000.0 * (2.0 * core::f64::consts::PI * 5000.0 * t).sin();
            v.push(s as i16);
        }
    }
    v
}

fn encode_all(cfg: Config, pcm: &[i16]) -> Vec<u8> {
    let mut e = Encoder::new(cfg).unwrap();
    let per = cfg.samples() * cfg.channels();
    let mut out = Vec::new();
    let mut f = [0u8; MAX_FRAME];
    for chunk in pcm.chunks_exact(per) {
        let n = e.encode(chunk, &mut f);
        assert_eq!(n, cfg.frame_len());
        out.extend_from_slice(&f[..n]);
    }
    out
}

fn decode_all(frames: &[u8]) -> (Vec<i16>, Option<Config>) {
    let mut d = Decoder::new();
    let mut pcm = Vec::new();
    let mut at = 0;
    let mut buf = [0i16; 16 * 8 * 2];
    let mut cfg = None;
    while at < frames.len() {
        let (c, n) = d.decode(&frames[at..], &mut buf).unwrap();
        pcm.extend_from_slice(&buf[..c.samples() * c.channels()]);
        at += n;
        cfg = Some(c);
    }
    (pcm, cfg)
}

/// Signal-to-noise ratio of `got` against `want` delayed by the best delay in 0..300 samples
/// (per channel samples, interleaved data), and that delay.
fn snr(want: &[i16], got: &[i16], nch: usize) -> (f64, usize) {
    let mut best = (f64::MIN, 0);
    for delay in 0..300 {
        let (mut sig, mut err) = (0f64, 0f64);
        let n = (want.len() / nch).min(got.len() / nch).saturating_sub(delay + 400);
        for i in 200..n {
            for ch in 0..nch {
                let w = want[i * nch + ch] as f64;
                let g = got[(i + delay) * nch + ch] as f64;
                sig += w * w;
                err += (w - g) * (w - g);
            }
        }
        let db = 10.0 * (sig / err.max(1e-9)).log10();
        if db > best.0 {
            best = (db, delay);
        }
    }
    best
}

#[test]
fn frame_sizes() {
    assert_eq!(Config::HIGH_44100.frame_len(), 119);
    assert_eq!(Config::HIGH_44100.bitrate(), 327_993);
    assert_eq!(Config::MSBC.frame_len(), 57);
    assert_eq!(Config::MSBC.samples(), 120);
    let mono = Config {
        mode: Mode::Mono,
        bitpool: 31,
        ..Config::HIGH_44100
    };
    assert_eq!(mono.frame_len(), 4 + 4 + 62);
    assert!(!Config { bitpool: 1, ..Config::HIGH_44100 }.valid());
    assert!(!Config { blocks: 5, ..Config::HIGH_44100 }.valid());
    assert!(!Config { mode: Mode::Mono, bitpool: 129, ..Config::HIGH_44100 }.valid());
}

#[test]
fn headers_round_trip() {
    for rate in 0..4 {
        for blocks in [4, 8, 12, 16] {
            for mode in [Mode::Mono, Mode::DualChannel, Mode::Stereo, Mode::JointStereo] {
                for subbands in [4, 8] {
                    for allocation in [Allocation::Loudness, Allocation::Snr] {
                        let c = Config {
                            rate,
                            blocks,
                            mode,
                            allocation,
                            subbands,
                            bitpool: 20,
                            msbc: false,
                        };
                        let h = c.header();
                        assert_eq!(Config::from_header(&[SYNC, h[0], h[1]]), Some(c));
                    }
                }
            }
        }
    }
    assert_eq!(Config::from_header(&[0x12, 0, 0]), None);
    assert_eq!(Config::from_header(&[SYNC_MSBC, 0, 0]), Some(Config::MSBC));
}

#[test]
fn allocation_spends_the_bitpool() {
    // Stereo: exactly the bitpool when there is need enough; never more than 16 bits a band.
    let cfg = Config::HIGH_44100;
    let sf = [[10, 9, 8, 7, 6, 5, 4, 3], [11, 8, 8, 6, 6, 4, 4, 2]];
    let b = allocate(&cfg, &sf);
    let total: u32 = b.iter().flat_map(|c| c.iter()).map(|&x| x as u32).sum();
    assert_eq!(total, cfg.bitpool as u32);
    assert!(b.iter().flat_map(|c| c.iter()).all(|&x| x <= 16 && x != 1));
    // Silence: nothing to spend on.
    let b = allocate(&Config { mode: Mode::Mono, ..cfg }, &[[0; 8]; 2]);
    assert!(b[0].iter().all(|&x| x <= 16));
}

#[test]
fn round_trips_through_our_decoder() {
    for (cfg, min_db) in [
        (Config::HIGH_44100, 30.0),
        (Config { mode: Mode::Stereo, ..Config::HIGH_44100 }, 30.0),
        (Config { mode: Mode::DualChannel, bitpool: 32, ..Config::HIGH_44100 }, 28.0),
        (Config { mode: Mode::Mono, bitpool: 31, ..Config::HIGH_44100 }, 28.0),
        (Config { subbands: 4, blocks: 8, bitpool: 30, rate: 3, ..Config::HIGH_44100 }, 22.0),
        (Config { allocation: Allocation::Snr, ..Config::HIGH_44100 }, 30.0),
        (Config::MSBC, 20.0),
    ] {
        let nch = cfg.channels();
        let pcm = signal(cfg.sample_rate(), cfg.samples() * 300, nch);
        let frames = encode_all(cfg, &pcm);
        let (out, got) = decode_all(&frames);
        assert_eq!(got, Some(cfg));
        let (db, delay) = snr(&pcm, &out, nch);
        std::println!("{cfg:?}: {db:.1} dB, delay {delay}");
        assert!(db > min_db, "{cfg:?}: {db:.1} dB");
    }
}

#[test]
fn bad_frames_are_refused() {
    let cfg = Config::HIGH_44100;
    let pcm = signal(44_100, cfg.samples() * 4, 2);
    let mut frames = encode_all(cfg, &pcm);
    let mut d = Decoder::new();
    let mut buf = [0i16; 256];
    assert_eq!(d.decode(&frames[..50], &mut buf), Err(Error::Truncated));
    frames[5] ^= 0x10; // a scale factor
    assert_eq!(d.decode(&frames, &mut buf), Err(Error::Crc));
    assert_eq!(d.decode(&[0x00, 1, 2, 3], &mut buf), Err(Error::Header));
    // Garbage never panics.
    let mut x = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..20_000 {
        let mut f = [0u8; 160];
        for b in f.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        f[0] = if x & 1 == 0 { SYNC } else { SYNC_MSBC };
        let _ = d.decode(&f, &mut buf);
    }
}

#[test]
fn silence_is_silence() {
    let cfg = Config::HIGH_44100;
    let pcm = std::vec![0i16; cfg.samples() * 2 * 8];
    let (out, _) = decode_all(&encode_all(cfg, &pcm));
    assert!(out.iter().all(|&s| s.abs() <= 1), "{:?}", &out[..16]);
}

// ---- against ffmpeg ---------------------------------------------------------------------

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("vibe-sbc-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

fn ffmpeg(args: &[&str]) {
    let st = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .expect("ffmpeg");
    assert!(st.success(), "ffmpeg {args:?}");
}

fn read_s16(p: &std::path::Path) -> Vec<i16> {
    std::fs::read(p)
        .unwrap()
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

#[test]
#[ignore]
fn ffmpeg_decodes_our_frames() {
    for (cfg, min_db) in [
        (Config::HIGH_44100, 30.0),
        (Config { mode: Mode::Stereo, rate: 3, ..Config::HIGH_44100 }, 30.0),
        (Config { mode: Mode::Mono, bitpool: 31, ..Config::HIGH_44100 }, 28.0),
        (Config { subbands: 4, blocks: 8, bitpool: 30, ..Config::HIGH_44100 }, 22.0),
    ] {
        let nch = cfg.channels();
        let pcm = signal(cfg.sample_rate(), cfg.samples() * 400, nch);
        let f = tmp("ours.sbc");
        std::fs::write(&f, encode_all(cfg, &pcm)).unwrap();
        let o = tmp("ours.raw");
        ffmpeg(&["-f", "sbc", "-i", f.to_str().unwrap(), "-f", "s16le", o.to_str().unwrap()]);
        let out = read_s16(&o);
        let (db, delay) = snr(&pcm, &out, nch);
        std::println!("ffmpeg decoding ours {cfg:?}: {db:.1} dB, delay {delay}");
        assert!(db > min_db, "{cfg:?}: {db:.1} dB");
        // And our decoder gives what ffmpeg's does (it decodes in fixed point: a few units
        // apart, more than 70 dB below the signal).
        let (mine, _) = decode_all(&std::fs::read(&f).unwrap());
        assert_eq!(decoders_agree(&mine, &out), true);
    }
}

#[test]
#[ignore]
fn we_decode_ffmpegs_frames() {
    let pcm = signal(44_100, 128 * 400, 2);
    let raw = tmp("in.raw");
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&raw, bytes).unwrap();
    let f = tmp("theirs.sbc");
    ffmpeg(&[
        "-f", "s16le", "-ar", "44100", "-ac", "2", "-i", raw.to_str().unwrap(),
        "-c:a", "sbc", "-b:a", "328k", "-f", "sbc", f.to_str().unwrap(),
    ]);
    let o = tmp("theirs.raw");
    ffmpeg(&["-f", "sbc", "-i", f.to_str().unwrap(), "-f", "s16le", o.to_str().unwrap()]);
    let theirs = read_s16(&o);
    let (mine, _) = decode_all(&std::fs::read(&f).unwrap());
    assert!(decoders_agree(&mine, &theirs));
}

/// Two decodings of the same frames: the same length, at most 8 units apart, and their
/// difference more than 70 dB below the signal.
fn decoders_agree(a: &[i16], b: &[i16]) -> bool {
    let (mut sig, mut err, mut most) = (0f64, 0f64, 0i32);
    for (x, y) in a.iter().zip(b) {
        let d = *x as i32 - *y as i32;
        sig += (*y as f64).powi(2);
        err += (d as f64).powi(2);
        most = most.max(d.abs());
    }
    let db = 10.0 * (sig / err.max(1e-9)).log10();
    std::println!("decoders: {} and {} samples, largest difference {most}, {db:.1} dB", a.len(), b.len());
    a.len() == b.len() && most <= 8 && db > 70.0
}
