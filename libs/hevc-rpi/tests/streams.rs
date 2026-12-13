// SPDX-License-Identifier: GPL-2.0-or-later (see COPYING.md)

//! x265 streams through a whole session: every picture becomes a job whose command list the
//! kernel's own check accepts, whose references and collocated picture are slots holding
//! earlier pictures, and every picture is output exactly once.
//! `cargo test -p vibe-hevc-rpi --release -- --ignored` (needs ffmpeg with libx265).

use std::path::PathBuf;
use std::process::Command;

use vibe_hevc::nal;
use vibe_hevc_rpi::session::{SLOTS, Session};

fn make(name: &str, size: &str, extra: &str, params: &str, pix_fmt: &str) -> Vec<u8> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hevc-rpi");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join(format!("{name}.hevc"));
    let st = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size={size}:rate=25:duration=2{extra}"))
        .args(["-pix_fmt", pix_fmt, "-c:v", "libx265", "-x265-params"])
        .arg(format!("log-level=error:{params}"))
        .arg(&out)
        .status()
        .expect("ffmpeg");
    assert!(st.success(), "ffmpeg for {name}");
    std::fs::read(out).unwrap()
}

fn run(name: &str, data: &[u8]) {
    let mut s = Session::new();
    // What each slot holds: the POC decoded into it, until output and reused.
    let mut slot_poc: [Option<i32>; SLOTS] = [None; SLOTS];
    let mut decoded = 0usize;
    let mut output = Vec::new();
    let mut max_cmds = 0;
    let mut job_check = |j: vibe_hevc_rpi::session::PictureJob,
                         slot_poc: &mut [Option<i32>; SLOTS],
                         output: &mut Vec<i32>| {
        for &o in &j.output_before {
            output.push(slot_poc[o].expect("output of an empty slot"));
        }
        let size = j.bitstream.len() as u64 + vibe_abi::hevc::BITSTREAM_PAD;
        vibe_abi::hevc::check(&j.built.cmds, size, |_, _| {})
            .unwrap_or_else(|e| panic!("{name}: POC {}: {e:?}", j.poc));
        max_cmds = max_cmds.max(j.built.cmds.len());
        for r in j.refs.iter().flatten() {
            assert!(
                *r != j.slot,
                "{name}: POC {} references its own slot",
                j.poc
            );
            assert!(
                slot_poc[*r].is_some(),
                "{name}: POC {} references an empty slot",
                j.poc
            );
        }
        if let Some(c) = j.col {
            assert!(
                j.refs.contains(&Some(c)),
                "{name}: collocated picture not a reference"
            );
        }
        slot_poc[j.slot] = Some(j.poc);
        for &o in &j.output_after {
            output.push(slot_poc[o].expect("output of an empty slot"));
        }
    };
    for unit in nal::annex_b(data) {
        if let Some(j) = s.push(unit).unwrap_or_else(|e| panic!("{name}: {e:?}")) {
            decoded += 1;
            job_check(j, &mut slot_poc, &mut output);
        }
    }
    let (last, rest) = s.finish().unwrap();
    if let Some(j) = last {
        decoded += 1;
        job_check(j, &mut slot_poc, &mut output);
    }
    for o in rest {
        output.push(slot_poc[o].unwrap());
    }
    assert_eq!(s.skipped, 0, "{name}: pictures skipped");
    assert_eq!(output.len(), decoded, "{name}: outputs");
    println!("{name}: {decoded} pictures, at most {max_cmds} commands");
}

#[test]
#[ignore]
fn x265_streams_become_valid_jobs() {
    run(
        "basic",
        &make("basic", "320x240", "", "keyint=10:bframes=3", "yuv420p"),
    );
    run(
        "wpp",
        &make("wpp", "640x368", "", "keyint=25:bframes=2:wpp=1", "yuv420p"),
    );
    run(
        "nowpp",
        &make(
            "nowpp",
            "640x368",
            "",
            "keyint=25:bframes=2:wpp=0",
            "yuv420p",
        ),
    );
    run(
        "slices_wpp",
        &make(
            "slices_wpp",
            "640x360",
            "",
            "keyint=25:slices=3:bframes=2",
            "yuv420p",
        ),
    );
    run(
        "fade",
        &make(
            "fade",
            "320x240",
            ",fade=in:0:20",
            "keyint=25:weightp=1:weightb=1:bframes=3",
            "yuv420p",
        ),
    );
    run(
        "main10",
        &make(
            "main10",
            "320x240",
            "",
            "keyint=12:bframes=2",
            "yuv420p10le",
        ),
    );
    run(
        "refs",
        &make(
            "refs",
            "320x240",
            "",
            "keyint=50:bframes=0:ref=4",
            "yuv420p",
        ),
    );
    run(
        "open_gop",
        &make(
            "open_gop",
            "320x240",
            "",
            "keyint=8:open-gop=1:bframes=3",
            "yuv420p",
        ),
    );
    run(
        "hd",
        &make("hd", "1920x1080", "", "keyint=25:bframes=3", "yuv420p"),
    );
}
