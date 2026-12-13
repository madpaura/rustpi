//! Streams from the host's x265 (through ffmpeg): every syntax element this parser reads must be
//! what ffmpeg's `trace_headers` reads, in order, with the same value; and the DPB must output
//! every picture once, in POC order within each coded video sequence.
//! `cargo test -p vibe-hevc --release -- --ignored` (needs ffmpeg with libx265).

use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_hevc::dpb::Dpb;
use vibe_hevc::nal::{self, Header, kind};
use vibe_hevc::poc::PocState;
use vibe_hevc::pps::Pps;
use vibe_hevc::slice::SliceHeader;
use vibe_hevc::sps::Sps;

fn dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hevc-ffmpeg");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Encodes a test pattern (`size`, then lavfi filters `extra`, e.g. a fade) with x265
/// parameters `params`.
fn make(name: &str, size: &str, extra: &str, params: &str, pix_fmt: &str) -> PathBuf {
    let out = dir().join(format!("{name}.hevc"));
    let st = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size={size}:rate=25:duration=1{extra}"))
        .args(["-pix_fmt", pix_fmt, "-c:v", "libx265", "-x265-params"])
        .arg(format!("log-level=error:{params}"))
        .arg(&out)
        .status()
        .expect("ffmpeg");
    assert!(st.success(), "ffmpeg for {name}");
    out
}

/// ffmpeg's trace: one entry per SPS, PPS and slice segment header, in stream order, each the
/// (name without array indices, value) of its syntax elements.
fn theirs(file: &Path) -> Vec<(String, Vec<(String, i64)>)> {
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "trace", "-i"])
        .arg(file)
        .args(["-c", "copy", "-bsf:v", "trace_headers", "-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    let text = String::from_utf8_lossy(&o.stderr);
    let mut out: Vec<(String, Vec<(String, i64)>)> = Vec::new();
    let mut current: Option<usize> = None;
    // The extradata (a copy of the first parameter sets) is traced before the packets.
    let mut in_packets = false;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("[trace_headers @ ") else {
            continue;
        };
        let Some((_, body)) = rest.split_once("] ") else {
            continue;
        };
        if body.starts_with("Packet:") {
            in_packets = true;
            continue;
        }
        if !in_packets {
            continue;
        }
        match body {
            "Sequence Parameter Set" | "Picture Parameter Set" | "Slice Segment Header" => {
                out.push((body.to_string(), Vec::new()));
                current = Some(out.len() - 1);
                continue;
            }
            _ => {}
        }
        if !body.starts_with(|c: char| c.is_ascii_digit()) {
            // Another structure (VPS, SEI, ...): not compared.
            if !body.starts_with(' ') && body.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            {
                current = None;
            }
            continue;
        }
        let Some(i) = current else { continue };
        let mut words = body.split_whitespace();
        let (Some(_pos), Some(name)) = (words.next(), words.next()) else {
            continue;
        };
        let Some(v) = body
            .rsplit_once("= ")
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
        else {
            continue;
        };
        let name = name.split('[').next().unwrap().to_string();
        if name == "rbsp_stop_one_bit" || name == "rbsp_alignment_zero_bit" {
            continue;
        }
        out[i].1.push((name, v));
    }
    out
}

/// Ours, the same way; plus each picture's POC and the DPB's output (in POC) for the order check.
struct Ours {
    traces: Vec<(String, Vec<(String, i64)>)>,
    /// POCs in output order, with a marker (`None`) where a new coded video sequence starts.
    output: Vec<Option<i32>>,
    pictures: usize,
}

fn ours(file: &Path) -> Ours {
    let data = std::fs::read(file).unwrap();
    let mut spss: Vec<Option<Sps>> = vec![None; 16];
    let mut ppss: Vec<Option<Pps>> = vec![None; 64];
    let mut traces = Vec::new();
    let mut prev: Option<SliceHeader> = None;
    let mut poc_state = PocState::default();
    let mut dpb = Dpb::new(17);
    let mut slot_poc = [0i32; 17];
    let mut output = Vec::new();
    let mut pictures = 0;
    for unit in nal::annex_b(&data) {
        let mut r = vibe_hevc::bits::Reader::new(unit);
        let h = Header::read(&mut r).unwrap();
        let mut t: Vec<(String, i64)> = Vec::new();
        let mut rec = |n: &'static str, v: i64| t.push((n.to_string(), v));
        match h.kind {
            kind::SPS => {
                let s = Sps::parse(unit, Some(&mut rec)).unwrap_or_else(|e| panic!("SPS: {e:?}"));
                let id = s.id as usize;
                spss[id] = Some(s);
                traces.push(("Sequence Parameter Set".to_string(), t));
            }
            kind::PPS => {
                let p = Pps::parse(unit, &spss, Some(&mut rec))
                    .unwrap_or_else(|e| panic!("PPS: {e:?}"));
                let id = p.id as usize;
                ppss[id] = Some(p);
                traces.push(("Picture Parameter Set".to_string(), t));
            }
            k if k < 32 => {
                let sh = SliceHeader::parse(unit, &spss, &ppss, prev.as_ref(), Some(&mut rec))
                    .unwrap_or_else(|e| panic!("slice: {e:?}"));
                traces.push(("Slice Segment Header".to_string(), t));
                if sh.first_slice_segment_in_pic {
                    let pps = ppss[sh.pps_id as usize].as_ref().unwrap();
                    let sps = spss[pps.sps_id as usize].as_ref().unwrap();
                    let no_rasl = h.is_irap() && poc_state.no_rasl_output(&h);
                    let poc = poc_state.picture(&sh, sps.log2_max_poc_lsb);
                    let pic = dpb
                        .begin(&sh, sps, poc, no_rasl)
                        .unwrap_or_else(|e| panic!("DPB at POC {poc}: {e:?}"));
                    if no_rasl {
                        output.extend(pic.output.iter().map(|&s| Some(slot_poc[s])));
                        output.push(None);
                    } else {
                        output.extend(pic.output.iter().map(|&s| Some(slot_poc[s])));
                    }
                    slot_poc[pic.slot] = poc;
                    pictures += 1;
                    let out = dpb.end(sps);
                    output.extend(out.iter().map(|&s| Some(slot_poc[s])));
                }
                if !sh.dependent {
                    prev = Some(sh);
                }
            }
            _ => {}
        }
    }
    output.extend(dpb.flush().iter().map(|&s| Some(slot_poc[s])));
    Ours {
        traces,
        output,
        pictures,
    }
}

fn check(name: &str, size: &str, params: &str, pix_fmt: &str) {
    check_with(name, size, "", params, pix_fmt)
}

fn check_with(name: &str, size: &str, extra: &str, params: &str, pix_fmt: &str) {
    let file = make(name, size, extra, params, pix_fmt);
    let t = theirs(&file);
    let o = ours(&file);
    assert_eq!(o.traces.len(), t.len(), "{name}: number of headers");
    for (i, ((kind_o, a), (kind_t, b))) in o.traces.iter().zip(&t).enumerate() {
        assert_eq!(kind_o, kind_t, "{name}: header {i}");
        // Our trace has the NAL header too (as ffmpeg's): compare all.
        let n = a.len().min(b.len());
        for j in 0..n {
            assert_eq!(a[j], b[j], "{name}: {kind_o} #{i}, element {j}");
        }
        assert_eq!(
            a.len(),
            b.len(),
            "{name}: {kind_o} #{i}: element count (ours {:?} / theirs {:?})",
            a.get(n),
            b.get(n)
        );
    }
    // Output: every picture once, increasing POC within each sequence.
    let shown = o.output.iter().filter(|p| p.is_some()).count();
    assert_eq!(shown, o.pictures, "{name}: pictures output");
    let mut last = i32::MIN;
    for p in &o.output {
        match p {
            None => last = i32::MIN,
            Some(poc) => {
                assert!(*poc > last, "{name}: output order {:?}", o.output);
                last = *poc;
            }
        }
    }
    println!("{name}: {} headers, {} pictures match", t.len(), o.pictures);
}

#[test]
#[ignore]
fn x265_streams_parse_as_ffmpeg_reads_them() {
    check("basic", "320x240", "keyint=10:bframes=3", "yuv420p");
    check("wpp", "640x368", "keyint=25:bframes=0:wpp=1", "yuv420p");
    check(
        "scaling",
        "352x288",
        "keyint=25:scaling-list=default",
        "yuv420p",
    );
    check(
        "weighted",
        "320x240",
        "keyint=25:weightp=1:weightb=1:bframes=2",
        "yuv420p",
    );
    check("refs", "320x240", "keyint=50:bframes=0:ref=4", "yuv420p");
    check("main10", "320x240", "keyint=12:bframes=2", "yuv420p10le");
    check(
        "slices",
        "640x360",
        "keyint=25:slices=4:bframes=2",
        "yuv420p",
    );
    check(
        "cra_open_gop",
        "320x240",
        "keyint=8:open-gop=1:bframes=3",
        "yuv420p",
    );
    // Weights actually signalled: a fade makes x265 use them, in P and B slices.
    check_with(
        "fade",
        "320x240",
        ",fade=in:0:20",
        "keyint=25:weightp=1:weightb=1:bframes=3",
        "yuv420p",
    );
    // Scaling lists actually signalled: x265 reads HM's list file format.
    let file = dir().join("lists.txt");
    std::fs::write(&file, scaling_list_file()).unwrap();
    check(
        "lists",
        "320x240",
        &format!("keyint=10:bframes=2:scaling-list={}", file.display()),
        "yuv420p",
    );
}

/// Every list of HM's format with values that are neither flat nor the defaults (some lists
/// equal to an earlier one, so the encoder predicts them).
fn scaling_list_file() -> String {
    let mut out = String::new();
    let mut seed = 12345u32;
    let mut next = || {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        8 + (seed >> 16) % 83
    };
    for (size, n) in [("4X4", 16), ("8X8", 64), ("16X16", 64), ("32X32", 64)] {
        let comps: &[&str] = if size == "32X32" {
            &["LUMA"]
        } else {
            &["LUMA", "CHROMAU", "CHROMAV"]
        };
        for mode in ["INTRA", "INTER"] {
            let mut first: Option<(String, Option<u32>)> = None;
            for (k, comp) in comps.iter().enumerate() {
                let (list, dc) = match (&first, k) {
                    (Some(f), 2) => f.clone(),
                    _ => {
                        let l: Vec<String> = (0..n).map(|_| next().to_string()).collect();
                        let dc = (size == "16X16" || size == "32X32").then(&mut next);
                        (l.join(","), dc)
                    }
                };
                if first.is_none() {
                    first = Some((list.clone(), dc));
                }
                out += &format!("{mode}{size}_{comp} =\n{list}\n");
                if let Some(dc) = dc {
                    out += &format!("{mode}{size}_{comp}_DC =\n{dc}\n");
                }
            }
        }
    }
    out
}
