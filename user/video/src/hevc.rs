// SPDX-License-Identifier: GPL-2.0-or-later
// This module links vibe-hevc-rpi (GPL-2.0-or-later, libs/hevc-rpi/COPYING.md), which makes the
// Video app, as a program, GPL-2.0-or-later too.

//! H.265 playback on the Raspberry Pi 4's HEVC block. The decode thread reads the MP4's
//! samples (one picture each), runs them through a `vibe_hevc_rpi` session and the block
//! (`vibe_rt::hevc`), and queues the pictures the session outputs, in display order, timed by
//! the samples they came from.
//!
//! Pictures live in a pool of `VC_BUFFER`s (SAND columns), which the display shows on its
//! video planes as they are. The session's DPB slots are mapped onto the pool: a slot keeps its
//! buffer while that buffer holds the slot's picture; when the slot gets a new picture and its
//! old buffer is still the window's (queued or on screen), the slot moves to a free buffer,
//! and the pool grows when there is none.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_hevc_rpi::session::{Format, PictureJob, SLOTS, Session};
use vibe_mp4::hevc::HevcConfig;
use vibe_mp4::{Movie, Source, Track};
use vibe_rt::Handle;
use vibe_rt::abi::{hevc as abi, vm};
use vibe_rt::handle::AsHandle;
use vibe_rt::hevc::Decoder;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::{Mapping, Vmo};

use crate::decoder::Layout;
use crate::player::{FileSource, Frame, Info, NewBuffer, QUEUE, Shared};

/// The most picture buffers (the compositor takes 96 per window).
const POOL_MAX: usize = 40;

struct Buf {
    vmo: Vmo,
    /// Copy mode only: the picture read back (non-cacheable memory).
    map: Option<Mapping>,
}

struct Pictures<'a> {
    shared: &'a Shared,
    resource: &'a Handle,
    zero_copy: bool,
    format: Option<Format>,
    pool: Vec<Buf>,
    /// The window has it (queued or on screen).
    out: Vec<bool>,
    slot_buf: [Option<usize>; SLOTS],
    slot_pts: [i64; SLOTS],
    bits: Option<(Vmo, Mapping, usize)>,
    scratch: Vec<u8>,
}

impl Pictures<'_> {
    fn layout(f: &Format) -> Layout {
        let (w, h) = (
            f.width - f.crop.0 - f.crop.1,
            f.height - f.crop.2 - f.crop.3,
        );
        Layout {
            stride: w,
            rows: h,
            width: w,
            height: h,
        }
    }

    /// A buffer no slot holds and the window does not have; a new one if there is none.
    fn free_buffer(&mut self) -> Result<usize, String> {
        let taken = |b: usize| self.slot_buf.contains(&Some(b)) || self.out[b];
        if let Some(b) = (0..self.pool.len()).find(|&b| !taken(b)) {
            return Ok(b);
        }
        if self.pool.len() >= POOL_MAX {
            return Err(String::from("out of picture buffers"));
        }
        let f = self.format.ok_or("no format")?;
        let size = f.picture_size() as usize;
        let (vmo, _) = vibe_rt::vc::buffer(self.resource, size)
            .map_err(|e| alloc::format!("no memory for a picture ({size} bytes): {e:?}"))?;
        let index = self.pool.len();
        let map = if self.zero_copy {
            let keep = vmo
                .as_handle()
                .duplicate(vibe_rt::abi::rights::SAME)
                .map_err(|e| alloc::format!("{e:?}"))?;
            let l = Self::layout(&f);
            let ten = f.bit_depth > 8;
            self.shared.state.lock().new_buffers.push(NewBuffer {
                index: index as u8,
                vmo: vmo.into_handle(),
                layout: vibe_app::VideoLayout {
                    width: l.width,
                    height: l.height,
                    offsets: [0, abi::align8(f.height) * 128, 0],
                    pitches: [f.col_height(), f.col_height(), 0],
                    bt709: f.bt709,
                    format: if ten {
                        vibe_app::VIDEO_SAND10
                    } else {
                        vibe_app::VIDEO_SAND8
                    },
                },
            });
            self.pool.push(Buf {
                vmo: Vmo::from_handle(keep),
                map: None,
            });
            self.out.push(false);
            return Ok(index);
        } else {
            Some(
                vmo.map(0, size, vm::READ)
                    .map_err(|e| alloc::format!("{e:?}"))?,
            )
        };
        self.pool.push(Buf { vmo, map });
        self.out.push(false);
        Ok(index)
    }

    /// Decodes `j` into its slot (moving the slot to a free buffer if the window has its old
    /// one), the picture timed `pts`.
    fn decode(&mut self, dec: &Decoder, j: &PictureJob, pts: i64) -> Result<(), String> {
        if self.format.is_some_and(|f| f != j.format) {
            return Err(String::from("the picture size changes: not supported"));
        }
        self.format = Some(j.format);
        let slot = j.slot;
        // The slot's old picture is gone from the DPB: its buffer can take the new one unless
        // the window still has it.
        let b = match self.slot_buf[slot] {
            Some(b) if !self.out[b] => b,
            _ => {
                self.slot_buf[slot] = None;
                self.free_buffer()?
            }
        };
        self.slot_buf[slot] = Some(b);
        self.slot_pts[slot] = pts;
        let need = j.bitstream.len() + abi::BITSTREAM_PAD as usize;
        if self.bits.as_ref().is_none_or(|b| b.2 < need) {
            let size = need.next_power_of_two().max(1 << 20);
            let (vmo, _) =
                vibe_rt::vc::buffer(self.resource, size).map_err(|e| alloc::format!("{e:?}"))?;
            let map = vmo
                .map(0, size, vm::READ | vm::WRITE)
                .map_err(|e| alloc::format!("{e:?}"))?;
            self.bits = Some((vmo, map, size));
        }
        let (bvmo, bmap, _) = self.bits.as_ref().unwrap();
        // SAFETY: the mapping is ours and holds `need` bytes; nothing else writes it.
        unsafe {
            core::ptr::copy_nonoverlapping(
                j.bitstream.as_ptr(),
                bmap.as_mut_ptr(),
                j.bitstream.len(),
            );
        }
        let handle = |s: usize| self.slot_buf[s].map_or(0, |b| self.pool[b].vmo.as_handle().raw());
        let mut refs = [0u32; 16];
        for (r, s) in refs.iter_mut().zip(&j.refs) {
            *r = s.map_or(0, handle);
        }
        let f = j.format;
        let job = abi::Job {
            bitstream: bvmo.as_handle().raw(),
            output: handle(slot),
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
        dec.decode(&job, &j.built.cmds)
            .map_err(|e| alloc::format!("the H.265 decoder failed: {e:?}"))
    }

    /// Queues the pictures of `slots` for the window, in order (waiting while its queue is
    /// full); `when`: the seek target, a frame's duration, the seek generation.
    fn emit(&mut self, slots: &[usize], when: (i64, i64, u32)) {
        let (start_us, frame_us, generation) = when;
        for &slot in slots {
            let Some(frame) = self.frame(slot, start_us, frame_us, generation) else {
                continue;
            };
            let shared = self.shared;
            let mut s = shared.state.lock();
            while s.frames.len() >= QUEUE && s.seek.is_none() && !s.quit {
                s = shared
                    .cv
                    .wait_deadline(s, Some(Instant::now() + Duration::from_millis(200)))
                    .0;
                // Buffers given back meanwhile are free for the next decode.
                for b in core::mem::take(&mut s.released) {
                    if b < self.out.len() {
                        self.out[b] = false;
                    }
                }
            }
            if s.generation == generation && s.seek.is_none() {
                s.frames.push_back(frame);
            } else if let Some(b) = frame.buffer {
                self.out[b] = false;
            }
        }
    }

    /// The picture in `slot`, for the window (or `None`: before the seek target).
    fn frame(
        &mut self,
        slot: usize,
        start_us: i64,
        frame_us: i64,
        generation: u32,
    ) -> Option<Frame> {
        let pts = self.slot_pts[slot];
        let b = self.slot_buf[slot]?;
        if pts < start_us - frame_us / 2 {
            return None;
        }
        let f = self.format?;
        let layout = Self::layout(&f);
        if self.zero_copy {
            self.out[b] = true;
            return Some(Frame {
                pts,
                layout,
                data: Vec::new(),
                buffer: Some(b),
                generation,
            });
        }
        // Copy mode: the picture as I420.
        let m = self.pool[b].map.as_ref()?;
        let size = abi::image_size(f.width, f.col_height(), f.bit_depth) as usize;
        self.scratch.resize(size, 0);
        // SAFETY: the mapping holds the picture; the block is done with it.
        unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), self.scratch.as_mut_ptr(), size) };
        let l = vibe_hevc::sand::Layout {
            width: f.width,
            height: f.height,
            col_height: f.col_height(),
            bit_depth: 8,
        };
        let mut data = Vec::new();
        if f.bit_depth > 8 {
            return None; // 10-bit pictures need the video plane
        }
        l.to_planar(&self.scratch, f.crop, &mut data);
        Some(Frame {
            pts,
            layout,
            data,
            buffer: None,
            generation,
        })
    }
}

/// Plays the H.265 `track` of `movie` (its setup `cfg`) until told to quit.
pub fn run(
    shared: Arc<Shared>,
    resource: Handle,
    mut src: FileSource,
    movie: &Movie,
    track: &Track,
    cfg: &HevcConfig,
) {
    let fps = (track.samples.len() as u64 * track.timescale as u64)
        .checked_div(track.duration)
        .unwrap_or(0) as u32;
    let frame_us = if fps > 0 {
        1_000_000 / fps as i64
    } else {
        33_333
    };
    let duration_us = movie.duration_us() as i64;
    shared.state.lock().info = Some(Info {
        duration_us,
        video: true,
        description: alloc::format!(
            "{}x{} H.265 {}, {} fps",
            cfg.width,
            cfg.height,
            cfg.profile_name(),
            fps
        ),
    });
    if cfg.chroma_format != 1 || cfg.bit_depth_luma > 10 {
        return shared.fail(String::from(
            "This H.265 video is not 4:2:0 at 8 or 10 bits: the Pi 4 decodes Main and Main 10 only",
        ));
    }
    if cfg.width as u32 > abi::WIDTH_MAX || cfg.height as u32 > abi::HEIGHT_MAX {
        return shared.fail(alloc::format!(
            "This video is {}x{}: the Pi 4's H.265 decoder goes up to 4096x2304",
            cfg.width,
            cfg.height
        ));
    }
    let dec = match Decoder::open(&resource) {
        Ok(d) => d,
        Err(vibe_rt::Error::UNSUPPORTED) => {
            return shared.fail(String::from(
                "H.265 video needs a Raspberry Pi 4 (its hardware decoder)",
            ));
        }
        Err(vibe_rt::Error::BUSY) => {
            return shared.fail(String::from(
                "Another video is using the H.265 decoder: close it first",
            ));
        }
        Err(e) => return shared.fail(alloc::format!("cannot open the H.265 decoder: {e:?}")),
    };
    let zero_copy = {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut s = shared.state.lock();
        while s.zero_copy.is_none() && !s.quit && Instant::now() < deadline {
            s = shared.cv.wait_deadline(s, Some(deadline)).0;
        }
        s.zero_copy == Some(true)
    };
    let mut p = Pictures {
        shared: &shared,
        resource: &resource,
        zero_copy,
        format: None,
        pool: Vec::new(),
        out: Vec::new(),
        slot_buf: [None; SLOTS],
        slot_pts: [0; SLOTS],
        bits: None,
        scratch: Vec::new(),
    };
    let mut start_us = 0i64;
    let mut generation = shared.state.lock().generation;
    let mut sample = Vec::new();
    let (mut st_n, mut st_us, mut st_since) = (0u32, 0u64, Instant::now());
    'session: loop {
        let mut session = Session::new();
        for ps in cfg.vps.iter().chain(&cfg.sps).chain(&cfg.pps) {
            if let Err(e) = session.push(ps) {
                return shared.fail(alloc::format!("bad parameter sets: {e:?}"));
            }
        }
        // A new session knows no picture: the slots forget their buffers (the window keeps
        // the ones it has until it gives them back).
        p.slot_buf = [None; SLOTS];
        let mut next = track.seek_index(start_us).unwrap_or(0);
        loop {
            {
                let mut s = shared.state.lock();
                if s.quit {
                    return;
                }
                for b in core::mem::take(&mut s.released) {
                    if b < p.out.len() {
                        p.out[b] = false;
                    }
                }
                if let Some(us) = s.seek.take() {
                    generation = s.generation;
                    start_us = us.clamp(0, duration_us.max(0));
                    continue 'session;
                }
            }
            let when = (start_us, frame_us, generation);
            if next < track.samples.len() {
                let smp = track.samples[next];
                let pts = track.to_us(smp.pts);
                sample.resize(smp.size as usize, 0);
                if src.read_at(smp.offset, &mut sample).is_err() {
                    return shared.fail(alloc::format!("cannot read frame {next}"));
                }
                next += 1;
                let size = cfg.nal_length_size as usize;
                for unit in vibe_hevc::nal::length_prefixed(&sample, size) {
                    match session.push(unit) {
                        Ok(None) => {}
                        Ok(Some(_)) => {
                            // A picture ended inside a sample: samples are whole pictures here.
                            return shared
                                .fail(String::from("a sample holds more than one picture"));
                        }
                        Err(e) => return shared.fail(alloc::format!("bad H.265 data: {e:?}")),
                    }
                }
                match session.end_picture() {
                    Ok(Some(j)) => {
                        // Before decoding: the slot of a picture output now may take this one.
                        p.emit(&j.output_before, when);
                        let t = Instant::now();
                        if let Err(e) = p.decode(&dec, &j, pts) {
                            return shared.fail(e);
                        }
                        st_us += t.elapsed().as_micros() as u64;
                        st_n += 1;
                        p.emit(&j.output_after, when);
                    }
                    Ok(None) => {}
                    Err(e) => return shared.fail(alloc::format!("bad H.265 data: {e:?}")),
                }
            } else {
                match session.finish() {
                    Ok((last, rest)) => {
                        if let Some(j) = last {
                            p.emit(&j.output_before, when);
                            if let Err(e) = p.decode(&dec, &j, duration_us) {
                                return shared.fail(e);
                            }
                            p.emit(&j.output_after, when);
                        }
                        p.emit(&rest, when);
                    }
                    Err(e) => return shared.fail(alloc::format!("bad H.265 data: {e:?}")),
                }
            }
            if st_since.elapsed() >= Duration::from_secs(5) {
                vibe_rt::println!(
                    "video: H.265: {} pictures, {} us each on the block (pool of {})",
                    st_n,
                    st_us / st_n.max(1) as u64,
                    p.pool.len()
                );
                (st_n, st_us, st_since) = (0, 0, Instant::now());
            }
            if next >= track.samples.len() {
                let mut s = shared.state.lock();
                if s.generation == generation {
                    s.ended = true;
                }
                while s.seek.is_none() && !s.quit {
                    s = shared.cv.wait(s);
                    for b in core::mem::take(&mut s.released) {
                        if b < p.out.len() {
                            p.out[b] = false;
                        }
                    }
                }
            }
        }
    }
}
