//! The Amlogic boards' hardware decoder (`vibe_rt::vdec`): the decode thread of a movie when
//! the machine has one (the Banana Pi BPI-M5 / BPI-M2 Pro).
//!
//! MP4 samples become Annex B access units (the parameter sets before the first and after a
//! seek) fed with their presentation time; the kernel's session decodes them in the background
//! and hands out NV12 pictures in a fixed set of buffers. With a video plane that takes NV12 the
//! buffers are registered with the compositor once and pictures go to the display zero-copy:
//! a picture goes back to the decoder only once the window let go of it (no longer on screen).
//! Without one each picture is turned into I420 and drawn by the window.
//!
//! The thread waits on the decoder's handle (an event, room for input) and the window's wake
//! channel, nothing else: no polling. A seek is a flush (the decoder restarts with the same
//! buffers) and a feed from the key frame before the target; pictures before it are given back
//! undrawn. The window hides the picture meanwhile (the decoder may write the buffer on screen).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_mp4::avc::AvcConfig;
use vibe_mp4::{Codec, Movie, Source, Track};
use vibe_rt::Error;
use vibe_rt::handle::{AsHandle, wait_item, wait_many};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vdec::{BufferLayout, Decoder, Event, Format, Picture};
use vibe_rt::vmo::{self, Mapping, Vmo};

use crate::decoder::Layout;
use crate::player::{FileSource, Frame, Info, NewBuffer, Shared};

/// Pictures decoded ahead of the one on screen. With the picture on screen and the one before
/// it the window holds four buffers; a set has the stream's references + 6, so the decoder
/// always has its references and one more to decode into.
const QUEUE: usize = 2;
/// Packets fed ahead of the pictures out: well inside the 64 packets whose timestamps the
/// decoder keeps (the stream ring would take the whole film).
const AHEAD: u32 = 24;
/// Timestamps are presentation times plus this (an edit list makes the first ones negative).
const BIAS: i64 = 1 << 40;
/// No picture for this long while packets are in: the decoder stopped.
const STALL: Duration = Duration::from_secs(5);

/// A buffer set as the thread keeps it.
struct Set {
    format: Format,
    layout: BufferLayout,
    /// Copy mode: each buffer mapped read-only.
    maps: Vec<(Vmo, Mapping)>,
    /// Zero copy: the buffers were given to the window to register.
    registered: bool,
}

/// The stream as fed: the next sample, whether the parameter sets go first, the drain sent.
struct Feed {
    next: usize,
    first: bool,
    drained: bool,
    /// The packet built but not taken yet (no room), and its timestamp.
    pending: Option<(Vec<u8>, u64)>,
    fed: u32,
    out: u32,
    sample: Vec<u8>,
}

impl Feed {
    fn at(next: usize) -> Feed {
        Feed {
            next,
            first: true,
            drained: false,
            pending: None,
            fed: 0,
            out: 0,
            sample: Vec::new(),
        }
    }

    fn wants(&self, total: usize) -> bool {
        self.pending.is_some()
            || (self.next < total && self.fed.saturating_sub(self.out) < AHEAD)
            || (self.next >= total && !self.drained)
    }

    /// Feeds what may go now. `Err`: a message for the window.
    fn pump(
        &mut self,
        dec: &Decoder,
        src: &mut FileSource,
        track: &Track,
        avc: &AvcConfig,
    ) -> Result<(), String> {
        let total = track.samples.len();
        while self.wants(total) {
            if self.pending.is_none() {
                if self.next >= total {
                    match dec.drain() {
                        Ok(()) => self.drained = true,
                        Err(e) => return Err(alloc::format!("the decoder refused the end: {e:?}")),
                    }
                    continue;
                }
                let s = track.samples[self.next];
                self.sample.resize(s.size as usize, 0);
                if src.read_at(s.offset, &mut self.sample).is_err() {
                    return Err(alloc::format!("cannot read frame {}", self.next));
                }
                let mut au = Vec::with_capacity(s.size as usize + 128);
                if self.first {
                    avc.annexb_header(&mut au);
                }
                let ts = (track.to_us(s.pts) + BIAS).max(0) as u64;
                if avc.to_annexb(&self.sample, &mut au).is_err()
                    || au.len() > vibe_rt::abi::vdec::PACKET_MAX
                {
                    // Damaged or larger than the decoder takes: skipped whole.
                    vibe_rt::println!("video: frame {} not fed (damaged or too large)", self.next);
                    self.next += 1;
                    continue;
                }
                self.pending = Some((au, ts));
            }
            let (au, ts) = self.pending.as_ref().expect("built above");
            match dec.feed(au, *ts) {
                Ok(()) => {
                    self.pending = None;
                    self.next += 1;
                    self.first = false;
                    self.fed += 1;
                }
                Err(Error::SHOULD_WAIT) | Err(Error::BAD_STATE) => break,
                Err(e) => return Err(alloc::format!("decoding failed: {e:?}")),
            }
        }
        Ok(())
    }
}

/// Waits on the decoder (`signals`) and the window's wake channel until `deadline`; the wake
/// channel is emptied.
fn wait(shared: &Shared, dec: &Decoder, signals: u32, deadline: Option<Instant>) {
    let mut items = alloc::vec![wait_item(dec, signals)];
    if let Some((_, rx)) = &shared.wake {
        items.push(wait_item(rx, vibe_rt::abi::signals::READABLE));
    }
    let _ = wait_many(&mut items, deadline);
    if let Some((_, rx)) = &shared.wake {
        let (mut b, mut h) = (Vec::new(), Vec::new());
        while rx.read(&mut b, &mut h).is_ok() {}
    }
}

fn layout_of(l: &BufferLayout) -> Layout {
    Layout {
        stride: l.pitches[0],
        rows: l.luma_rows,
        width: l.width,
        height: l.height,
    }
}

/// The thread body for a movie on the Amlogic decoder: plays it until told to quit.
pub fn run(shared: Arc<Shared>, dec: Decoder, mut src: FileSource, movie: &Movie) {
    let Some(track) = movie.video() else { return };
    let Codec::Avc(avc) = &track.codec else {
        return;
    };
    let (width, height) = (avc.width as u32, avc.height as u32);
    let fps = (track.samples.len() as u64 * track.timescale as u64)
        .checked_div(track.duration)
        .unwrap_or(0) as u32;
    let frame_us = if fps > 0 {
        1_000_000 / fps as i64
    } else {
        33_333
    };
    let duration_us = movie.duration_us() as i64;
    // The last picture's time. A seek aims no later: pictures before the target are decoded
    // only to reach it, so a target past the last one (the end of the film, where the slider
    // and the right arrow can land) would discard them all and leave the window black.
    let last_us = track
        .samples
        .iter()
        .map(|s| track.to_us(s.pts))
        .max()
        .unwrap_or(0)
        .max(0);
    {
        let mut s = shared.state.lock();
        s.info = Some(Info {
            duration_us,
            video: true,
            frame_us,
            description: alloc::format!(
                "{}x{} H.264 {}, {} fps",
                width,
                height,
                avc.profile_name(),
                fps
            ),
        });
        s.hide_on_seek = true;
        s.clock_from_first = true;
    }
    if let Some(why) = video::check::refusal(avc.profile, avc.profile_name(), width, height) {
        return shared.fail(why);
    }
    // Zero copy if the display's plane takes NV12 (the window asked the compositor; not long).
    let zero_copy = {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut s = shared.state.lock();
        while s.video_formats.is_none() && !s.quit && Instant::now() < deadline {
            s = shared.cv.wait_deadline(s, Some(deadline)).0;
        }
        let nv12 = vibe_proto::video_format_bit(vibe_proto::VIDEO_NV12);
        s.video_formats.unwrap_or(0) & nv12 != 0
    };
    vibe_rt::println!(
        "video: the Amlogic hardware decoder, {}",
        if zero_copy {
            "pictures on the video plane (zero copy)"
        } else {
            "no video plane for NV12: pictures converted and drawn"
        }
    );
    let measure = shared.state.lock().measure;
    let mut set: Option<Set> = None;
    if measure {
        match decode_pass(&shared, &dec, &mut src, track, avc) {
            Ok(f) => {
                set = f.map(|format| Set {
                    format,
                    layout: BufferLayout::default(),
                    maps: Vec::new(),
                    registered: false,
                })
            }
            Err(e) => return shared.fail(e),
        }
        if dec.flush().is_err() {
            return shared.fail(String::from("the decoder did not restart"));
        }
    }
    let mut generation = shared.state.lock().generation;
    let mut start_us = 0i64;
    let mut feed = Feed::at(track.seek_index(0).unwrap_or(0));
    let mut progress = Instant::now();
    let mut seek_at: Option<Instant> = None;
    let mut rgb = Vec::new();
    loop {
        // The window's requests.
        {
            let mut s = shared.state.lock();
            if s.quit {
                return;
            }
            for (i, t) in core::mem::take(&mut s.released) {
                let _ = dec.release_ticket(i as u32, t);
            }
            if let Some(us) = s.seek.take() {
                generation = s.generation;
                drop(s);
                start_us = us.clamp(0, last_us);
                if dec.flush().is_err() {
                    return shared.fail(String::from("the decoder did not restart"));
                }
                feed = Feed::at(track.seek_index(start_us).unwrap_or(0));
                progress = Instant::now();
                seek_at = Some(Instant::now());
                continue;
            }
        }
        if let Err(e) = feed.pump(&dec, &mut src, track, avc) {
            return shared.fail(e);
        }
        // Pictures out, while the window's queue has room.
        let mut room = shared.state.lock().frames.len() < QUEUE;
        while room {
            let ev = match dec.next() {
                Ok(ev) => ev,
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => return shared.fail(alloc::format!("decoding failed: {e:?}")),
            };
            match ev {
                Event::Format(f) => {
                    vibe_rt::println!(
                        "video: {}x{} pictures in {} buffers (set {})",
                        f.width,
                        f.height,
                        f.count,
                        f.set
                    );
                    set = Some(Set {
                        format: f,
                        layout: BufferLayout::default(),
                        maps: Vec::new(),
                        registered: false,
                    });
                }
                Event::Picture(p) => {
                    feed.out += 1;
                    progress = Instant::now();
                    if let Err(e) = buffers(&shared, &dec, &mut set, zero_copy) {
                        return shared.fail(e);
                    }
                    let Some(st) = set.as_ref().filter(|st| st.format.set == p.set) else {
                        let _ = dec.release(&p);
                        continue;
                    };
                    let pts = p.timestamp.map_or(start_us, |t| t as i64 - BIAS);
                    // Before the seek target: decoded only to reach it.
                    if pts < start_us - frame_us / 2 {
                        let _ = dec.release(&p);
                        continue;
                    }
                    if let Some(t) = seek_at.take() {
                        vibe_rt::println!(
                            "video: seek: first picture decoded after {} ms",
                            t.elapsed().as_millis()
                        );
                    }
                    let frame = match picture(&dec, st, &p, pts, generation, zero_copy, &mut rgb) {
                        Some(f) => f,
                        None => continue,
                    };
                    let mut s = shared.state.lock();
                    if s.generation == generation && s.seek.is_none() {
                        s.decoded += 1;
                        s.frames.push_back(frame);
                        room = s.frames.len() < QUEUE;
                    } else {
                        drop(s);
                        let _ = dec.release(&p);
                    }
                }
                Event::End => {
                    let mut s = shared.state.lock();
                    if s.generation == generation {
                        s.ended = true;
                    }
                }
                Event::Error(f) => {
                    vibe_rt::println!(
                        "video: the decoder stopped: {} ({:?}, reason {})",
                        f.text(),
                        f.error,
                        f.reason
                    );
                    return shared.fail(String::from(f.text()));
                }
            }
        }
        // Wait for what can move: an event (when the window has room), room for a packet,
        // the window. A decoder with packets in and no picture for long has stopped.
        let mut signals = 0;
        if room {
            signals |= vibe_rt::vdec::READABLE;
        }
        if feed.wants(track.samples.len()) {
            signals |= vibe_rt::vdec::WRITABLE;
        }
        let waiting = feed.fed > feed.out && room && !shared.state.lock().ended;
        if waiting && progress.elapsed() > STALL {
            return shared.fail(String::from("The hardware decoder stopped answering"));
        }
        let deadline = waiting.then(|| progress + STALL + Duration::from_millis(10));
        wait(&shared, &dec, signals, deadline);
    }
}

/// The set's buffers once: registered with the compositor (zero copy) or mapped (copy mode).
fn buffers(
    shared: &Shared,
    dec: &Decoder,
    set: &mut Option<Set>,
    zero_copy: bool,
) -> Result<(), String> {
    let Some(st) = set.as_mut() else {
        return Ok(());
    };
    if st.registered || !st.maps.is_empty() {
        return Ok(());
    }
    let f = st.format;
    if zero_copy && f.count > vibe_proto::MAX_VIDEO_BUFFERS as u32 {
        return Err(alloc::format!(
            "This video needs {} picture buffers: the window shows at most {}",
            f.count,
            vibe_proto::MAX_VIDEO_BUFFERS
        ));
    }
    let mut give = Vec::new();
    for i in 0..f.count {
        let (vmo, l) = dec
            .buffer(f.set, i)
            .map_err(|e| alloc::format!("no picture buffer {i}: {e:?}"))?;
        st.layout = l;
        if zero_copy {
            give.push(NewBuffer {
                index: i as u8,
                vmo: vmo.into_handle(),
                layout: vibe_app::VideoLayout::nv12(
                    l.width & !1,
                    l.height & !1,
                    (l.offsets[0], l.pitches[0]),
                    (l.offsets[1], l.pitches[1]),
                    l.height >= 720,
                ),
                format: vibe_proto::VIDEO_NV12,
            });
        } else {
            let map = vmo
                .map(0, l.size as usize, vmo::READ)
                .map_err(|e| alloc::format!("cannot map picture buffer {i}: {e:?}"))?;
            st.maps.push((vmo, map));
        }
    }
    if zero_copy {
        st.registered = true;
        shared.state.lock().new_buffers = give;
    }
    Ok(())
}

/// The window's frame for picture `p`: its buffer (zero copy), or its pixels in I420 (the
/// buffer goes back to the decoder at once).
fn picture(
    dec: &Decoder,
    st: &Set,
    p: &Picture,
    pts: i64,
    generation: u32,
    zero_copy: bool,
    tmp: &mut Vec<u8>,
) -> Option<Frame> {
    let l = st.layout;
    let mut layout = layout_of(&l);
    layout.width = p.width;
    layout.height = p.height;
    if zero_copy {
        return Some(Frame {
            pts,
            layout,
            data: Vec::new(),
            buffer: Some(p.index as usize),
            ticket: p.ticket,
            generation,
        });
    }
    let nv = video::nv12::Nv12 {
        pitch: l.pitches[0],
        rows: l.luma_rows,
        chroma_offset: l.offsets[1],
        chroma_rows: l.chroma_rows,
    };
    let ok = st.maps.get(p.index as usize).is_some_and(|(_, m)| {
        // SAFETY: the decoder wrote this picture and gives the buffer back only after the
        // release below; the mapping is read-only for us and nobody else writes it meanwhile.
        let src = unsafe { m.as_slice() };
        video::nv12::to_i420(src, &nv, tmp)
    });
    let _ = dec.release(p);
    ok.then(|| Frame {
        pts,
        layout,
        data: core::mem::take(tmp),
        buffer: None,
        ticket: 0,
        generation,
    })
}

/// `videomeasure`: decodes the whole film as fast as the decoder goes (pictures given back at
/// once) and logs the time per picture. The buffer set announced on the way is returned (the
/// flush after keeps it).
fn decode_pass(
    shared: &Shared,
    dec: &Decoder,
    src: &mut FileSource,
    track: &Track,
    avc: &AvcConfig,
) -> Result<Option<Format>, String> {
    let mut feed = Feed::at(0);
    let t0 = Instant::now();
    let (mut n, mut lat_sum, mut lat_max, mut damaged) = (0u64, 0u64, 0u32, 0u32);
    let mut format = None;
    let mut first_at = None;
    loop {
        if shared.state.lock().quit {
            return Err(String::from("stopped"));
        }
        feed.pump(dec, src, track, avc)?;
        loop {
            match dec.next() {
                Ok(Event::Format(f)) => format = Some(f),
                Ok(Event::Picture(p)) => {
                    feed.out += 1;
                    n += 1;
                    first_at.get_or_insert_with(Instant::now);
                    lat_sum += p.latency_us as u64;
                    lat_max = lat_max.max(p.latency_us);
                    damaged += p.damaged as u32;
                    let _ = dec.release(&p);
                }
                Ok(Event::End) => {
                    let us = t0.elapsed().as_micros() as u64;
                    vibe_rt::println!(
                        "video: measure: decode pass: {} pictures in {} ms: {} us per picture ({} per second), first after {} ms, latency {} us on average, {} at most, {} flagged damaged",
                        n,
                        us / 1000,
                        us / n.max(1),
                        n * 1_000_000 / us.max(1),
                        first_at.map_or(0, |t: Instant| (t - t0).as_millis()),
                        lat_sum / n.max(1),
                        lat_max,
                        damaged
                    );
                    return Ok(format);
                }
                Ok(Event::Error(f)) => return Err(String::from(f.text())),
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => return Err(alloc::format!("decoding failed: {e:?}")),
            }
        }
        let mut signals = vibe_rt::vdec::READABLE;
        if feed.wants(track.samples.len()) {
            signals |= vibe_rt::vdec::WRITABLE;
        }
        let _ = dec.as_handle().wait(signals, Some(Instant::now() + STALL));
        if t0.elapsed() > Duration::from_secs(60) {
            return Err(String::from("the decode pass did not end"));
        }
    }
}
