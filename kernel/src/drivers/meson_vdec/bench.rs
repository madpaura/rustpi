//! `vdec=test`: the board check. A kernel thread, once the file systems are up, decodes streams
//! made by `vibe_vdec::synth` (and first two x264 clips with ffmpeg's hashes of their pictures,
//! `libs/vdec/tests/data`: CABAC, B pictures, prediction, transforms, deblocking) and compares every output picture's visible area (luma and
//! chroma) with what it must be ([`vibe_vdec::check`]); each stream runs twice (a second session
//! after a close), then a stream cut inside a picture (a clean error or end, never a hang) and
//! one more session after it; then, not counted, a picture of the known size limit. One line per run, register values on a failure, and a final
//! `vdec: test PASS` / `vdec: test FAIL`. Everything is over in a few seconds (the bench's
//! watchdog resets the board 60 s after the kernel starts).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_vdec::annexb;
use vibe_vdec::check::{self, Report, Source};
use vibe_vdec::session::Config;
use vibe_vdec::synth::{self, Spec};

use crate::time::Instant;
use crate::{info, warn};

/// The streams: (name, spec). Sizes: one that is not a multiple of 16 (cropped by 8 on the
/// right and at the bottom), VGA, 1280x720. IDR pictures every few pictures, more pictures than
/// the firmware's output buffers (so they are recycled). The first one is also cut short.
const STREAMS: &[(&str, Spec)] = &[
    ("crop", Spec::new(328, 184, 30, 10, 0x51)),
    ("vga", Spec::new(640, 480, 24, 7, 0x52)),
    ("720p", Spec::new(1280, 720, 16, 8, 0x53)),
];

/// The encoder clips (libs/vdec/tests/data), installed by xtask for the Amlogic boards.
const CLIP_DIR: &str = "/lib/vdec-test";
const CLIPS: &[&str] = &["x264-baseline", "x264-high"];

fn read(path: &str) -> Option<Vec<u8>> {
    let (node, _) = crate::fs::lookup(path).ok()?;
    let mut buf = alloc::vec![0u8; node.size() as usize];
    let mut at = 0;
    while at < buf.len() {
        let n = node.read_at(at as u64, &mut buf[at..]).ok()?;
        if n == 0 {
            return None;
        }
        at += n;
    }
    Some(buf)
}

fn log(name: &str, run: u32, r: &Report) {
    let s = check::summary(&format!("vdec: test {} #{}:", name, run), r);
    if r.pass() {
        info!("{}", s);
    } else {
        warn!("{}", s);
    }
    info!(
        "vdec: test {} #{}: {} packets, {} KiB, {} mailbox, {} recycled ({} waits), firmware errors {}, check {} ms",
        name,
        run,
        r.stats.packets,
        r.stats.bytes / 1024,
        r.stats.mailbox,
        r.stats.recycled,
        r.stats.recycle_waits,
        r.stats.error_count,
        r.check_us / 1000
    );
    if !r.dump.is_empty() {
        let mut line = String::new();
        for (k, (reg, v)) in r.dump.iter().enumerate() {
            line.push_str(&format!(" {}={:#x}", reg.name, v));
            if k % 4 == 3 || k + 1 == r.dump.len() {
                warn!("vdec: regs{}", line);
                line.clear();
            }
        }
    }
}

pub fn run() {
    let t0 = Instant::now();
    info!("vdec: test: start");
    let cfg = Config::default();
    let mut runs = 0u32;
    let mut failed = 0u32;
    let clips: Vec<(&str, Vec<u8>, String)> = CLIPS
        .iter()
        .filter_map(|&name| {
            let s = read(&format!("{}/{}.h264", CLIP_DIR, name));
            let h = read(&format!("{}/{}.fnv", CLIP_DIR, name));
            match (s, h) {
                (Some(s), Some(h)) => Some((name, s, String::from_utf8_lossy(&h).into_owned())),
                _ => {
                    warn!(
                        "vdec: test: no {}/{}.h264 or .fnv in the system image: skipped",
                        CLIP_DIR, name
                    );
                    None
                }
            }
        })
        .collect();
    let res = super::with_hardware(|hw, fw| {
        let mut one = |name: &str, n: u32, src: &Source<'_>, counted: bool| {
            let _ = super::take_trace();
            let r = check::run(hw, fw, cfg, src);
            log(name, n, &r);
            if !r.pass() {
                // `vdec=trace`: the last protocol events of a failed run.
                for (us, what, a, b) in super::take_trace().iter().rev().take(24).rev() {
                    info!(
                        "vdec: trace {}.{:06} {} {:#010x} {:#010x}",
                        us / 1_000_000,
                        us % 1_000_000,
                        what,
                        a,
                        b
                    );
                }
            }
            if counted {
                runs += 1;
                if !r.pass() {
                    failed += 1;
                }
            }
        };
        for (name, stream, text) in &clips {
            let Some((width, height, hashes)) = check::parse_hashes(text) else {
                warn!("vdec: test: {}.fnv unreadable", name);
                continue;
            };
            for n in 1..=2 {
                one(
                    name,
                    n,
                    &Source::Clip {
                        stream,
                        hashes: &hashes,
                        width,
                        height,
                    },
                    true,
                );
            }
        }
        for &(name, spec) in STREAMS {
            for n in 1..=2 {
                one(name, n, &Source::Generated(spec), true);
            }
        }
        // Cut in the middle of the second IDR picture's slice, then a session after it.
        let (name, spec) = STREAMS[0];
        let s = synth::stream(spec).expect("spec");
        let aus = annexb::access_units(&s);
        let k = spec.gop as usize;
        let cut = (aus[k].0 + aus[k].1) / 2;
        one("truncated", 1, &Source::Truncated(spec, cut), true);
        one(name, 3, &Source::Generated(spec), true);
        // The known limit, not counted: pictures 256 pixels wide or less do not decode
        // (docs/bpi-m5-display-video.md, "The decoder on the board").
        one(
            "limit-qcif",
            1,
            &Source::Generated(Spec::new(176, 144, 6, 3, 0x54)),
            false,
        );
    });
    let ms = t0.elapsed().as_millis();
    match res {
        Ok(()) if failed == 0 => info!("vdec: test PASS ({} runs in {} ms)", runs, ms),
        Ok(()) => warn!(
            "vdec: test FAIL ({} of {} runs failed, {} ms)",
            failed, runs, ms
        ),
        Err(e) => warn!("vdec: test FAIL: {:?}", e),
    }
}
