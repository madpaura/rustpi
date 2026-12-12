//! vcenc: the VideoCore's hardware encoders (H.264 video, JPEG stills) through MMAL, on a test
//! pattern for now (the camera and screen recording will feed it the same way). Needs the
//! `media` capability: the launcher's "Hardware encoder" entry runs `vcenc test` in a terminal.
//!
//! ```text
//! vcenc test [--wait]                        a 640x360 H.264 clip and a JPEG on /data, checked
//!                                            (`--wait`: until Enter, for the launcher's terminal)
//! vcenc h264 OUT [W H FRAMES FPS BITRATE]    a test-pattern clip (Annex B .h264)
//! vcenc jpeg OUT [W H]                       a test-pattern still
//! vcenc decode IN.jpg                        decodes a JPEG (its size and the time taken)
//! ```

#![no_std]
#![no_main]

extern crate alloc;

mod codec;

use alloc::vec::Vec;

use codec::Codec;
use vibe_mmal as mmal;
use vibe_rt::abi::obj;
use vibe_rt::fs::File;
use vibe_rt::time::{Duration, Instant};
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::{Handle, process, start};

/// A line to the terminal (the program's output), at once.
macro_rules! say {
    ($io:expr, $($a:tt)*) => {{
        let _ = writeln!($io.out, $($a)*);
        $io.out.flush();
    }};
}

vibe_rt::entry!(main);

/// The test pattern, frame `f`, as I420 into `buf` (rows `stride` bytes apart, `rows` rows):
/// a moving diagonal ramp in luma, eight colour bars in chroma.
fn pattern(buf: &mut [u8], w: u32, h: u32, stride: u32, rows: u32, f: u32) -> usize {
    let (s, r) = (stride as usize, rows as usize);
    let need = s * r * 3 / 2;
    if buf.len() < need {
        return 0;
    }
    for y in 0..h as usize {
        for x in 0..w as usize {
            buf[y * s + x] = ((x + y + f as usize * 6) & 0xff) as u8;
        }
    }
    const BARS: [(u8, u8); 8] = [(128, 128), (16, 146), (166, 16), (54, 34), (202, 222), (90, 240), (240, 110), (128, 128)];
    let (cs, cr) = (s / 2, r / 2);
    for y in 0..(h as usize / 2) {
        for x in 0..(w as usize / 2) {
            let (u, v) = BARS[x * 8 / (w as usize / 2).max(1)];
            buf[s * r + y * cs + x] = u;
            buf[s * r + cs * cr + y * cs + x] = v;
        }
    }
    need
}

/// Encodes `frames` pattern frames with `component` into `out`; returns its bytes.
#[allow(clippy::too_many_arguments)]
fn encode(res: &Handle, component: &str, enc: u32, w: u32, h: u32, frames: u32, fps: u32, bitrate: u32) -> Result<Vec<u8>, codec::CodecError> {
    let mut c = Codec::new(res, component, enc, w, h, fps, bitrate)?;
    let (stride, rows) = (w.next_multiple_of(32), h.next_multiple_of(16));
    let mut out = Vec::new();
    let mut sent = 0;
    let mut ended = false;
    let mut last_out = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !c.eos && Instant::now() < deadline {
        // The encoder does not always signal the end: once everything is in and nothing has
        // come out for half a second, it is done.
        if (ended || (frames == 1 && sent == 1)) && last_out.elapsed() > Duration::from_millis(500) && !out.is_empty() {
            break;
        }
        if sent < frames && c.can_send() {
            let pts = sent as i64 * 1_000_000 / fps.max(1) as i64;
            let flags = if frames == 1 { mmal::flag::EOS } else { 0 };
            c.send(pts, flags, |buf| pattern(buf, w, h, stride, rows, sent))?;
            sent += 1;
            continue;
        }
        if sent == frames && !ended && frames > 1 {
            c.end()?;
            ended = true;
        }
        if let Some(p) = c.poll(Duration::from_millis(100))? {
            last_out = Instant::now();
            out.extend_from_slice(c.pixels(&p));
            let eos = p.flags & mmal::flag::EOS != 0;
            c.recycle(p)?;
            if eos {
                break;
            }
        }
    }
    Ok(out)
}

/// Decodes a JPEG file with the VideoCore (up to 64 Mpixels).
fn decode_jpeg(res: &Handle, data: &[u8]) -> Result<(codec::Layout, Vec<u8>), codec::CodecError> {
    codec::decode_jpeg(res, data, 64 << 20)
}

fn save(io: &mut Io, path: &str, data: &[u8]) -> bool {
    match File::create(path).and_then(|f| f.write_all(data)) {
        Ok(()) => true,
        Err(e) => {
            say!(io, "vcenc: {path}: {e:?}");
            false
        }
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<&str> = process::args().skip(1).collect();
    let Some(res) = start::take_startup_handle_of_type(obj::RESOURCE) else {
        say!(io, "vcenc: needs the media capability (the launcher's \"Hardware encoder\" entry)");
        return 2;
    };
    let num = |s: Option<&&str>, d: u32| s.and_then(|v| v.parse().ok()).unwrap_or(d);
    match args.as_slice() {
        ["test"] | [] => test(&mut io, &res),
        ["test", "--wait"] => {
            // From the launcher: the terminal closes when the program ends, so keep the results
            // on screen until Enter.
            let s = test(&mut io, &res);
            say!(io, "\nPress Enter to close.");
            if let Some(input) = io.input.as_mut() {
                let mut b = [0u8; 1];
                let _ = vibe_rt::io::Read::read(input, &mut b);
            }
            s
        }
        ["h264", out, rest @ ..] => {
            let (w, h, n, fps, br) = (num(rest.first(), 640), num(rest.get(1), 360), num(rest.get(2), 60), num(rest.get(3), 30), num(rest.get(4), 2_000_000));
            match encode(&res, "ril.video_encode", mmal::encoding::H264, w, h, n, fps, br) {
                Ok(d) if save(&mut io, out, &d) => {
                    say!(io, "vcenc: {out}: {} frames, {} bytes", n, d.len());
                    0
                }
                Ok(_) => 1,
                Err(e) => {
                    say!(io, "vcenc: {e:?}");
                    1
                }
            }
        }
        ["jpeg", out, rest @ ..] => {
            let (w, h) = (num(rest.first(), 1280), num(rest.get(1), 720));
            match encode(&res, "ril.image_encode", mmal::encoding::JPEG, w, h, 1, 1, 0) {
                Ok(d) if save(&mut io, out, &d) => {
                    say!(io, "vcenc: {out}: {} bytes", d.len());
                    0
                }
                Ok(_) => 1,
                Err(e) => {
                    say!(io, "vcenc: {e:?}");
                    1
                }
            }
        }
        ["decode", input] => {
            let data = match vibe_rt::fs::read(input) {
                Ok(d) => d,
                Err(e) => {
                    say!(io, "vcenc: {input}: {e:?}");
                    return 1;
                }
            };
            let t = Instant::now();
            match decode_jpeg(&res, &data) {
                Ok((l, px)) => {
                    say!(io, "vcenc: {input}: {}x{} in {} ms ({} bytes of I420, stride {})", l.width, l.height, t.elapsed().as_millis(), px.len(), l.stride);
                    0
                }
                Err(e) => {
                    say!(io, "vcenc: {input}: {e:?}");
                    1
                }
            }
        }
        _ => {
            say!(io, "usage: vcenc test | h264 OUT [W H FRAMES FPS BITRATE] | jpeg OUT [W H] | decode IN.jpg");
            2
        }
    }
}

/// Encodes both, checks what came out looks like what it should, keeps the files.
fn test(io: &mut Io, res: &Handle) -> i32 {
    let mut failed = false;
    let t = Instant::now();
    match encode(res, "ril.video_encode", mmal::encoding::H264, 640, 360, 60, 30, 2_000_000) {
        Ok(d) => {
            let ms = t.elapsed().as_millis();
            let annexb = d.starts_with(&[0, 0, 0, 1]) || d.starts_with(&[0, 0, 1]);
            let ok = annexb && d.len() > 1000;
            failed |= !ok;
            say!(io, "{} H.264: 60 frames of 640x360 in {} ms, {} bytes{}", if ok { "ok  " } else { "FAIL" }, ms, d.len(), if annexb { "" } else { " (no start code)" });
            save(io, "/data/vcenc-test.h264", &d);
        }
        Err(e) => {
            failed = true;
            say!(io, "FAIL H.264: {e:?}");
        }
    }
    let t = Instant::now();
    match encode(res, "ril.image_encode", mmal::encoding::JPEG, 1280, 720, 1, 1, 0) {
        Ok(d) => {
            let ms = t.elapsed().as_millis();
            let ok = d.starts_with(&[0xff, 0xd8]) && d.ends_with(&[0xff, 0xd9]);
            failed |= !ok;
            say!(io, "{} JPEG: 1280x720 in {} ms, {} bytes", if ok { "ok  " } else { "FAIL" }, ms, d.len());
            if !ok {
                let head = &d[..d.len().min(16)];
                let tail = &d[d.len().saturating_sub(8)..];
                say!(io, "     first bytes {:02x?}, last {:02x?}", head, tail);
            }
            save(io, "/data/vcenc-test.jpg", &d);
            // Back through the decoder: the size, and the brightness close to the pattern's
            // (JPEG is lossy: the mean difference stays small).
            let t = Instant::now();
            match decode_jpeg(res, &d) {
                Ok((l, px)) => {
                    let ms = t.elapsed().as_millis();
                    let (stride, rows) = (l.stride, l.rows);
                    let mut want = alloc::vec![0u8; (stride * rows * 3 / 2) as usize];
                    pattern(&mut want, 1280, 720, stride, rows, 0);
                    let mut diff = 0u64;
                    for y in 0..720usize {
                        for x in 0..1280usize {
                            let i = y * stride as usize + x;
                            diff += (px.get(i).copied().unwrap_or(0) as i32 - want[i] as i32).unsigned_abs() as u64;
                        }
                    }
                    let mean = diff / (1280 * 720);
                    let ok = l.width == 1280 && l.height == 720 && mean <= 6;
                    failed |= !ok;
                    say!(io, "{} JPEG decode: {}x{} in {} ms, mean luma difference {}", if ok { "ok  " } else { "FAIL" }, l.width, l.height, ms, mean);
                }
                Err(e) => {
                    failed = true;
                    say!(io, "FAIL JPEG decode: {e:?}");
                }
            }
        }
        Err(e) => {
            failed = true;
            say!(io, "FAIL JPEG: {e:?}");
        }
    }
    say!(io, "{}", if failed { "vcenc test: FAILED (files in /data)" } else { "vcenc test: passed (/data/vcenc-test.h264, /data/vcenc-test.jpg)" });
    failed as i32
}
