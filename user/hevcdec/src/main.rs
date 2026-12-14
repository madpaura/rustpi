// SPDX-License-Identifier: GPL-2.0-or-later (links vibe-hevc-rpi: libs/hevc-rpi/COPYING.md)

//! hevcdec: H.265 decoding on the Raspberry Pi 4's HEVC block, checked frame by frame. Needs
//! the `media` capability: the launcher's "H.265 check" entry runs `hevcdec test --wait`.
//!
//! ```text
//! hevcdec test [--wait]   every H.265 file in /data/hevc (.hevc, .h265, or .mp4 holding
//!                         H.265): decoded whole; one SHA-256 per output frame (the cropped
//!                         picture as planar 4:2:0, 16-bit samples above 8 bits) in
//!                         /data/hevc/NAME.sha256, and the decoding speed
//! hevcdec FILE [OUT]      the same for one file (OUT: where the hashes go)
//! ```
//!
//! The hashes are ffmpeg's frames' (`-f rawvideo -pix_fmt yuv420p` or `yuv420p10le`), so a
//! host can check the block's output exactly.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_crypto::hash::{Hash, Sha256};
use vibe_hevc::sand::Layout;
use vibe_hevc_rpi::session::{Format, PictureJob, SLOTS, Session};
use vibe_rt::abi::{hevc as abi, obj, vm};
use vibe_rt::cli::Io;
use vibe_rt::handle::{AsHandle, Handle};
use vibe_rt::hevc::Decoder;
use vibe_rt::time::Instant;
use vibe_rt::vmo::{Mapping, Vmo};
use vibe_rt::{process, start};

macro_rules! say {
    ($io:expr, $($a:tt)*) => {{
        let _ = writeln!($io.out, $($a)*);
        $io.out.flush();
    }};
}

vibe_rt::entry!(main);

/// A `VC_BUFFER` and its mapping.
struct Buf {
    vmo: Vmo,
    map: Mapping,
    size: usize,
}

impl Buf {
    fn new(res: &Handle, size: usize) -> Result<Buf, String> {
        let (vmo, _) =
            vibe_rt::vc::buffer(res, size).map_err(|e| format!("buffer of {size} bytes: {e:?}"))?;
        let map = vmo
            .map(0, size, vm::READ | vm::WRITE)
            .map_err(|e| format!("map: {e:?}"))?;
        Ok(Buf { vmo, map, size })
    }

    fn raw(&self) -> u32 {
        self.vmo.as_handle().raw()
    }
}

struct Run<'a> {
    res: &'a Handle,
    dec: Decoder,
    slots: Vec<Option<Buf>>,
    bits: Option<Buf>,
    format: Option<Format>,
    /// Cached copy of a picture (the buffers map non-cacheable: read once, in bulk).
    scratch: Vec<u8>,
    planar: Vec<u8>,
    hashes: String,
    frames: u32,
    decode_us: u64,
}

impl Run<'_> {
    fn picture(&mut self, j: &PictureJob) -> Result<(), String> {
        for &s in &j.output_before {
            self.output(s)?;
        }
        if self.format != Some(j.format) {
            // A new size: every slot's buffer is made again.
            self.slots.iter_mut().for_each(|s| *s = None);
            self.format = Some(j.format);
        }
        let need = j.format.picture_size() as usize;
        let mut used: Vec<usize> = j.refs.iter().flatten().copied().collect();
        used.push(j.slot);
        used.extend(j.col);
        for s in used {
            if self.slots[s].is_none() {
                self.slots[s] = Some(Buf::new(self.res, need)?);
            }
        }
        let bits_need = j.bitstream.len() + abi::BITSTREAM_PAD as usize;
        if self.bits.as_ref().is_none_or(|b| b.size < bits_need) {
            self.bits = None;
            self.bits = Some(Buf::new(
                self.res,
                bits_need.next_power_of_two().max(1 << 20),
            )?);
        }
        let bits = self.bits.as_ref().unwrap();
        // SAFETY: the mapping is ours and at least `bits_need` bytes long; nothing else maps it.
        unsafe {
            core::ptr::copy_nonoverlapping(
                j.bitstream.as_ptr(),
                bits.map.as_mut_ptr(),
                j.bitstream.len(),
            );
        }
        let handle = |s: usize| self.slots[s].as_ref().map_or(0, Buf::raw);
        let mut refs = [0u32; 16];
        for (r, s) in refs.iter_mut().zip(&j.refs) {
            *r = s.map_or(0, handle);
        }
        let f = j.format;
        let job = abi::Job {
            bitstream: bits.raw(),
            output: handle(j.slot),
            col: j.col.map_or(0, handle),
            refs,
            width: f.width as u16,
            height: f.height as u16,
            col_height: f.col_height(),
            bit_depth: f.bit_depth,
            config2: j.built.config2,
            currpoc: j.built.currpoc,
            flags: if j.built.write_mv {
                abi::JOB_WRITE_MV
            } else {
                0
            },
            ..Default::default()
        };
        let t = Instant::now();
        self.dec
            .decode(&job, &j.built.cmds)
            .map_err(|e| format!("POC {}: decode: {e:?}", j.poc))?;
        self.decode_us += t.elapsed().as_micros() as u64;
        for &s in &j.output_after {
            self.output(s)?;
        }
        Ok(())
    }

    fn output(&mut self, slot: usize) -> Result<(), String> {
        let (Some(f), Some(b)) = (self.format, self.slots[slot].as_ref()) else {
            return Err(format!("output of empty slot {slot}"));
        };
        let size = abi::image_size(f.width, f.col_height(), f.bit_depth) as usize;
        self.scratch.resize(size, 0);
        // SAFETY: the mapping holds the picture (`picture_size` > `image_size`); the block is
        // done with it (decodes are synchronous).
        unsafe {
            core::ptr::copy_nonoverlapping(b.map.as_ptr(), self.scratch.as_mut_ptr(), size);
        }
        let l = Layout {
            width: f.width,
            height: f.height,
            col_height: f.col_height(),
            bit_depth: f.bit_depth,
        };
        l.to_planar(&self.scratch, f.crop, &mut self.planar);
        let d = Sha256::digest(&self.planar);
        for b in d.as_ref() {
            let _ = write!(self.hashes, "{b:02x}");
        }
        self.hashes.push('\n');
        self.frames += 1;
        Ok(())
    }
}

/// The file's NAL units, in order.
fn units(data: &[u8], path: &str) -> Result<Vec<Vec<u8>>, String> {
    if !path.ends_with(".mp4") {
        return Ok(vibe_hevc::nal::annex_b(data).map(|u| u.to_vec()).collect());
    }
    let m = vibe_mp4::open(&mut &data[..], &vibe_mp4::Limits::default())
        .map_err(|e| format!("{e:?}"))?;
    let t = m.video().ok_or("no video track")?;
    let vibe_mp4::Codec::Hevc(c) = &t.codec else {
        return Err(String::from("not H.265"));
    };
    let mut out: Vec<Vec<u8>> = c.vps.iter().chain(&c.sps).chain(&c.pps).cloned().collect();
    for s in &t.samples {
        let d = data
            .get(s.offset as usize..s.offset as usize + s.size as usize)
            .ok_or("sample past the file")?;
        out.extend(
            vibe_hevc::nal::length_prefixed(d, c.nal_length_size as usize).map(|u| u.to_vec()),
        );
    }
    Ok(out)
}

fn decode_file(io: &mut Io, res: &Handle, path: &str, out: &str) -> Result<(), String> {
    let data = vibe_rt::fs::read(path).map_err(|e| format!("{path}: {e:?}"))?;
    let units = units(&data, path)?;
    drop(data);
    let dec = Decoder::open(res).map_err(|e| format!("cannot open the decoder: {e:?}"))?;
    let mut run = Run {
        res,
        dec,
        slots: (0..SLOTS).map(|_| None).collect(),
        bits: None,
        format: None,
        scratch: Vec::new(),
        planar: Vec::new(),
        hashes: String::new(),
        frames: 0,
        decode_us: 0,
    };
    let mut s = Session::new();
    let mut pictures = 0u32;
    let t = Instant::now();
    for u in &units {
        if let Some(j) = s.push(u).map_err(|e| format!("{e:?}"))? {
            run.picture(&j)?;
            pictures += 1;
        }
    }
    let (last, rest) = s.finish().map_err(|e| format!("{e:?}"))?;
    if let Some(j) = last {
        run.picture(&j)?;
        pictures += 1;
    }
    for o in rest {
        run.output(o)?;
    }
    let total = t.elapsed().as_millis().max(1);
    vibe_rt::fs::write(out, run.hashes.as_bytes()).map_err(|e| format!("{out}: {e:?}"))?;
    let f = run.format.unwrap_or(Format {
        width: 0,
        height: 0,
        bit_depth: 0,
        crop: (0, 0, 0, 0),
        bt709: false,
        full_range: false,
    });
    let fps = pictures as u64 * 1_000_000 / run.decode_us.max(1);
    say!(
        io,
        "{path}: {}x{} {}-bit, {pictures} pictures ({} skipped), {} output, {} ms in all; the block alone: {fps} pictures/s",
        f.width,
        f.height,
        f.bit_depth,
        s.skipped,
        run.frames,
        total
    );
    Ok(())
}

fn test(io: &mut Io, res: &Handle) -> i32 {
    let Ok(dir) = vibe_rt::fs::read_dir("/data/hevc") else {
        say!(io, "hevcdec: no /data/hevc (put H.265 files there)");
        return 1;
    };
    let mut names: Vec<String> = dir
        .flatten()
        .map(|e| e.name)
        .filter(|n| n.ends_with(".hevc") || n.ends_with(".h265") || n.ends_with(".mp4"))
        .collect();
    names.sort();
    let mut failed = 0;
    for n in names {
        let path = format!("/data/hevc/{n}");
        if n.ends_with(".mp4") {
            // Only H.265 ones.
            let h265 = vibe_rt::fs::read(&path).ok().is_some_and(|d| {
                vibe_mp4::open(&mut &d[..], &vibe_mp4::Limits::default())
                    .ok()
                    .and_then(|m| {
                        m.video()
                            .map(|t| matches!(t.codec, vibe_mp4::Codec::Hevc(_)))
                    })
                    .unwrap_or(false)
            });
            if !h265 {
                continue;
            }
        }
        let out = format!("/data/hevc/{n}.sha256");
        if let Err(e) = decode_file(io, res, &path, &out) {
            say!(io, "hevcdec: {path}: {e}");
            failed += 1;
        }
    }
    if failed > 0 { 1 } else { 0 }
}

fn main() -> i32 {
    let mut io = Io::take();
    let args: Vec<String> = process::args().skip(1).map(String::from).collect();
    let Some(res) = start::take_startup_handle_of_type(obj::RESOURCE) else {
        say!(
            io,
            "hevcdec: needs the media capability (the launcher's \"H.265 check\" entry)"
        );
        return 2;
    };
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match a.as_slice() {
        ["test"] | [] => test(&mut io, &res),
        ["test", "--wait"] => {
            let s = test(&mut io, &res);
            say!(io, "\nPress Enter to close.");
            if let Some(input) = io.input.as_mut() {
                let mut b = [0u8; 1];
                let _ = vibe_rt::io::Read::read(input, &mut b);
            }
            s
        }
        [file] | [file, _] => {
            let out = a
                .get(1)
                .map_or_else(|| format!("{file}.sha256"), |o| String::from(*o));
            match decode_file(&mut io, &res, file, &out) {
                Ok(()) => 0,
                Err(e) => {
                    say!(io, "hevcdec: {e}");
                    1
                }
            }
        }
        _ => {
            say!(io, "usage: hevcdec test [--wait] | hevcdec FILE [OUT]");
            2
        }
    }
}
