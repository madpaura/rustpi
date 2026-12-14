//! The decode thread: reads the file, feeds the hardware decoder and queues decoded pictures
//! for the window, a few ahead of their time. A seek starts a fresh decoder at the key frame
//! before the target and drops pictures before it.
//!
//! Pictures reach the window one of two ways. **Zero copy** (the display has a video plane):
//! the decoder writes into a pool of buffers shared with the firmware, the window has the
//! compositor show them on the video plane, and a buffer goes back to the decoder only once the
//! window released it (no longer on screen). **Copy**: each picture is copied out of the
//! decoder's buffer and the window converts it to RGB itself.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_mp4::{Codec, Limits, Movie, Source};
use vibe_rt::Handle;
use vibe_rt::channel::Channel;
use vibe_rt::fs::File;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::time::{Duration, Instant};

use crate::decoder::{DecodeError, Decoder, Layout};

/// What the window says when the firmware has no room for another decoder (its memory is
/// shared by every video playing).
const BUSY: &str = "The hardware decoder is out of memory: too many videos playing? Close one";

/// Pictures decoded ahead of the one on screen.
pub const QUEUE: usize = 4;
/// Zero copy: shared picture buffers (queued, on screen, up to [`HELD_MAX`] it replaced, the
/// decoder's two).
const POOL: usize = 11;
/// Zero copy: replaced pictures the window keeps from the decoder for a moment (the display
/// may still be showing them), unless the decoder's buffers allow fewer (`State::held_max`).
pub const HELD_MAX: usize = 4;

/// A decoded picture (I420) and when to show it.
pub struct Frame {
    pub pts: i64,
    pub layout: Layout,
    /// The pixels (copy mode; empty with zero copy).
    pub data: Vec<u8>,
    /// Zero copy: the shared buffer holding it (give it back with [`State::released`]).
    pub buffer: Option<usize>,
    /// The Amlogic decoder's ticket for that buffer (0 with the Pi's).
    pub ticket: u32,
    /// The seek generation it belongs to.
    pub generation: u32,
}

/// A shared picture buffer for the window to register with the compositor.
pub struct NewBuffer {
    pub index: u8,
    pub vmo: Handle,
    /// With its format: I420 or SAND (the Pi's decoders), NV12 (the Amlogic boards').
    pub layout: vibe_app::VideoLayout,
}

/// What the file holds.
#[derive(Clone, Debug)]
pub struct Info {
    pub duration_us: i64,
    pub description: String,
    /// There are pictures (else sound only).
    pub video: bool,
    /// The picture period (0: sound only).
    pub frame_us: i64,
}

pub struct State {
    pub frames: VecDeque<Frame>,
    /// A seek asked for (microseconds), and its generation; the sound thread's copy.
    pub seek: Option<i64>,
    pub audio_seek: Option<i64>,
    pub generation: u32,
    pub quit: bool,
    /// Every picture up to the end is queued (or was shown).
    pub ended: bool,
    pub error: Option<String>,
    pub info: Option<Info>,
    /// Whether to decode into shared buffers (the window says, once the compositor answered).
    pub zero_copy: Option<bool>,
    /// The formats the display's video plane takes (`vibe_proto::video_format_bit`; 0: no
    /// plane), once the compositor answered.
    pub video_formats: Option<u32>,
    /// Zero copy: buffers to register, and buffers the window no longer shows (with their
    /// tickets).
    pub new_buffers: Vec<NewBuffer>,
    pub released: Vec<(usize, u32)>,
    /// After a seek the decoder may write any of its buffers, the one on screen included (the
    /// Amlogic decoder's flush): the window hides the picture until the next one.
    pub hide_on_seek: bool,
    /// Zero copy: how many replaced pictures the window may keep from the decoder
    /// ([`HELD_MAX`]; one with the Amlogic decoder, whose buffer set leaves the window four
    /// buffers in all).
    pub held_max: usize,
    /// Without sound, the clock starts with the first picture shown after a start or a seek
    /// (the decoder takes a moment to start: those pictures would be late).
    pub clock_from_first: bool,
    /// Pictures the decoder handed to the window (measurements).
    pub decoded: u32,
    /// `videomeasure`: the decode thread measures a decode pass first.
    pub measure: bool,
    /// The window paused playback (the sound stops; pictures wait).
    pub paused: bool,
    /// The sound being heard: its position (microseconds) and when that was measured. The
    /// window's clock follows it when there is sound.
    pub audio_clock: Option<(i64, Instant)>,
    /// Where the sound goes and its attenuation (hundredths of a dB): the desktop's sound
    /// settings, applied while playing.
    pub sound: (vibe_rt::audio::Dest, i32),
}

impl Default for State {
    fn default() -> State {
        State {
            frames: VecDeque::new(),
            seek: None,
            audio_seek: None,
            generation: 0,
            quit: false,
            ended: false,
            error: None,
            info: None,
            zero_copy: None,
            video_formats: None,
            new_buffers: Vec::new(),
            released: Vec::new(),
            hide_on_seek: false,
            held_max: HELD_MAX,
            clock_from_first: false,
            decoded: 0,
            measure: false,
            paused: false,
            audio_clock: None,
            sound: (vibe_rt::audio::Dest::Auto, 0),
        }
    }
}

impl State {
    /// Gives a frame's buffer back (it will not be shown).
    pub fn release(&mut self, f: &Frame) {
        if let Some(b) = f.buffer {
            self.released.push((b, f.ticket));
        }
    }
}

pub struct Shared {
    pub state: Mutex<State>,
    pub cv: Condvar,
    /// A channel the window writes a byte into when the state changed: a decode thread that
    /// waits on its decoder's handle waits on this too ([`Shared::notify`]).
    pub wake: Option<(Channel, Channel)>,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            wake: Channel::create().ok(),
        })
    }

    /// Wakes the threads: those on the condition variable and the one on the wake channel (a
    /// queue already holding a byte is enough).
    pub fn notify(&self) {
        self.cv.notify_all();
        if let Some((tx, _)) = &self.wake {
            let _ = tx.write(&[1], &mut Vec::new());
        }
    }

    /// Asks the thread to start over at `us`.
    pub fn seek(&self, us: i64) -> u32 {
        let mut s = self.state.lock();
        s.generation = s.generation.wrapping_add(1);
        s.seek = Some(us);
        s.audio_seek = Some(us);
        let old: Vec<Frame> = s.frames.drain(..).collect();
        for f in &old {
            s.release(f);
        }
        s.ended = false;
        let g = s.generation;
        drop(s);
        self.notify();
        g
    }

    pub fn stop(&self) {
        self.state.lock().quit = true;
        self.notify();
    }

    pub fn fail(&self, e: String) {
        vibe_rt::println!("video: {}", e);
        self.state.lock().error = Some(e);
    }
}

/// A file as an MP4 source.
pub struct FileSource {
    pub f: File,
    pub len: u64,
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), vibe_mp4::Error> {
        let mut done = 0;
        while done < buf.len() {
            match self.f.read_at(&mut buf[done..], offset + done as u64) {
                Ok(0) | Err(_) => return Err(vibe_mp4::Error::Io),
                Ok(n) => done += n,
            }
        }
        Ok(())
    }
}

/// Opens `path` as a movie.
pub fn open(path: &str) -> Result<(FileSource, Movie), String> {
    let f = File::open(path).map_err(|e| alloc::format!("cannot open {path}: {e:?}"))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut src = FileSource { f, len };
    let movie = vibe_mp4::open(&mut src, &Limits::default())
        .map_err(|e| alloc::format!("not a playable MP4 file ({e:?})"))?;
    Ok((src, movie))
}

/// The thread body: plays `path` until told to quit, on the machine's hardware decoder: the
/// Amlogic boards' (`vibe_rt::vdec`, [`crate::hw`]) where there is one, else the Raspberry Pi
/// firmware's (MMAL, below).
pub fn run(shared: Arc<Shared>, resource: Handle, path: String) {
    let (mut src, movie) = match open(&path) {
        Ok(x) => x,
        Err(e) => return shared.fail(e),
    };
    let Some(track) = movie.video() else {
        return shared.fail(String::from("no H.264 or H.265 video in this file"));
    };
    if let Codec::Hevc(cfg) = &track.codec {
        return crate::hevc::run(shared.clone(), resource, src, &movie, track, cfg);
    }
    match vibe_rt::vdec::Decoder::open(&resource) {
        Ok(dec) => return crate::hw::run(shared, dec, src, &movie),
        // No such decoder: the Pi's firmware, as always.
        Err(vibe_rt::Error::UNSUPPORTED) => {}
        Err(vibe_rt::Error::BUSY) => {
            return shared.fail(String::from(
                "The hardware video decoder is playing another video: close it first",
            ));
        }
        Err(vibe_rt::Error::NO_MEMORY) => {
            return shared.fail(String::from(
                "Not enough memory is set aside for video to start the decoder (the boot option vdec=mem:N sets it)",
            ));
        }
        Err(vibe_rt::Error::ACCESS) => {
            return shared.fail(String::from(
                "Needs the media capability: start Video from the launcher",
            ));
        }
        Err(e) => {
            return shared.fail(alloc::format!(
                "The hardware video decoder does not start ({e:?})"
            ));
        }
    }
    let Codec::Avc(avc) = &track.codec else {
        return;
    };
    let fps = (track.samples.len() as u64 * track.timescale as u64)
        .checked_div(track.duration)
        .unwrap_or(0) as u32;
    let frame_us = if fps > 0 {
        1_000_000 / fps as i64
    } else {
        33_333
    };
    let duration_us = movie.duration_us() as i64;
    // Input buffers for the largest frame (with room for the stream headers before a key frame).
    let input_size = track
        .samples
        .iter()
        .map(|s| s.size as usize)
        .max()
        .unwrap_or(0)
        .saturating_add(64 << 10)
        .next_multiple_of(64 << 10);
    shared.state.lock().info = Some(Info {
        duration_us,
        video: true,
        frame_us,
        description: alloc::format!(
            "{}x{} H.264 {}, {} fps",
            avc.width,
            avc.height,
            avc.profile_name(),
            fps
        ),
    });
    if let Some(why) = too_large(avc.width as u32, avc.height as u32) {
        return shared.fail(why);
    }
    // Zero copy if the window says so (it asks the compositor first; not for long).
    let zero_copy = {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut s = shared.state.lock();
        while s.zero_copy.is_none() && !s.quit && Instant::now() < deadline {
            s = shared.cv.wait_deadline(s, Some(deadline)).0;
        }
        s.zero_copy == Some(true)
    };
    let pool = if zero_copy {
        make_pool(&shared, &resource, avc.width as u32, avc.height as u32)
    } else {
        None
    };
    // Zero copy: the pool's firmware handles, and which buffers the window has (queued or on
    // screen): the others are free or with the decoder.
    let handles: Option<Vec<u32>> = pool.as_ref().map(|p| p.iter().map(|b| b.1).collect());
    let mut out = [false; POOL];
    let mut start_us = 0i64;
    let mut generation = shared.state.lock().generation;
    let mut sample = Vec::new();
    let mut annexb = Vec::new();
    // Statistics (logged every 5 s): pictures, time copying them, waiting for room.
    let mut st_n = 0u32;
    let mut st_copy = 0u64;
    let mut st_wait = 0u64;
    let mut st_since = Instant::now();
    'session: loop {
        // Never start a decoder the firmware cannot hold (it would stall its media service).
        let need = crate::gpumem::decoder_need(avc.width as u32, avc.height as u32);
        if let Some(free) = crate::gpumem::free_reloc(&resource) {
            vibe_rt::println!(
                "video: firmware memory: {} MiB free, this video needs about {} MiB",
                free >> 20,
                need >> 20
            );
            if free < need {
                return shared.fail(alloc::format!(
                    "Not enough GPU memory: {} MiB free, this video needs about {} MiB. Close another video",
                    free >> 20,
                    need >> 20
                ));
            }
        }
        let mut dec = match Decoder::new(
            &resource,
            avc.width as u32,
            avc.height as u32,
            fps,
            input_size,
            handles.as_deref(),
        ) {
            Ok(d) => d,
            // The firmware does not answer when it has no memory left for another decoder.
            Err(DecodeError::Os(vibe_rt::Error::TIMED_OUT)) => {
                return shared.fail(String::from(BUSY));
            }
            Err(DecodeError::Mmal(vibe_mmal::Error::Status(3))) => {
                return shared.fail(String::from(
                    "The hardware decoder does not take this video (its size or H.264 profile)",
                ));
            }
            Err(e) => return shared.fail(alloc::format!("the hardware decoder failed: {e:?}")),
        };
        if handles.is_some() {
            for (i, o) in out.iter().enumerate() {
                if !o {
                    let _ = dec.give(i);
                }
            }
        }
        let mut next = track.seek_index(start_us).unwrap_or(0);
        let mut first = true;
        let mut sent_end = false;
        // After the end was sent: the last time a picture came (the decoder marks the real end
        // with EOS; this only guards against one that never does).
        let mut last_picture = Instant::now();
        // A decoder the firmware has no memory for takes input and never answers: after a few
        // seconds without a first picture, say so.
        let session_start = Instant::now();
        let mut pictures = 0u32;
        loop {
            {
                let mut s = shared.state.lock();
                if s.quit {
                    return;
                }
                // Buffers the window let go of: back to the decoder.
                for (i, _) in core::mem::take(&mut s.released) {
                    if i < POOL && out[i] {
                        out[i] = false;
                        let _ = dec.give(i);
                    }
                }
                if let Some(us) = s.seek {
                    drop(s);
                    let mut s = shared.state.lock();
                    s.seek = None;
                    generation = s.generation;
                    start_us = us.clamp(0, duration_us.max(0));
                    continue 'session;
                }
            }
            while next < track.samples.len() && dec.can_send() {
                let s = track.samples[next];
                sample.resize(s.size as usize, 0);
                if src.read_at(s.offset, &mut sample).is_err() {
                    return shared.fail(alloc::format!("cannot read frame {next}"));
                }
                annexb.clear();
                if first {
                    avc.annexb_header(&mut annexb);
                }
                if avc.to_annexb(&sample, &mut annexb).is_err() {
                    next += 1;
                    continue;
                }
                let pts = track.to_us(s.pts);
                if annexb.len() > crate::decoder::INPUT_MAX {
                    // Larger than any input buffer: dropped whole rather than cut short.
                    vibe_rt::println!(
                        "video: frame {} ({} bytes) too large: skipped",
                        next,
                        annexb.len()
                    );
                    next += 1;
                    continue;
                }
                match dec.send(pts, 0, |buf| {
                    let n = annexb.len().min(buf.len());
                    buf[..n].copy_from_slice(&annexb[..n]);
                    n
                }) {
                    Ok(true) => {
                        next += 1;
                        first = false;
                    }
                    Ok(false) => break,
                    Err(e) => return shared.fail(alloc::format!("decoding failed: {e:?}")),
                }
            }
            if next == track.samples.len() && !sent_end {
                let _ = dec.end();
                sent_end = true;
            }
            let pic = match dec.poll(Duration::from_millis(50)) {
                Ok(p) => p,
                Err(e) => return shared.fail(alloc::format!("decoding failed: {e:?}")),
            };
            if pic.is_none()
                && pictures == 0
                && next > 0
                && session_start.elapsed() > Duration::from_secs(4)
            {
                return shared.fail(String::from(BUSY));
            }
            let Some(p) = pic else {
                if dec.eos || (sent_end && last_picture.elapsed() > Duration::from_secs(2)) {
                    let mut s = shared.state.lock();
                    if s.generation == generation {
                        s.ended = true;
                    }
                    // Wait for a seek or the end of the window.
                    while s.seek.is_none() && !s.quit {
                        s = shared.cv.wait(s);
                    }
                }
                continue;
            };
            last_picture = Instant::now();
            pictures += 1;

            // Before the seek target: decoded only to reach it.
            if p.pts < start_us - frame_us / 2 {
                let _ = dec.recycle(p);
                let _ = dec.give(p.index);
                continue;
            }
            let t = Instant::now();
            let buffer = handles.is_some().then_some(p.index);
            let frame = Frame {
                pts: p.pts,
                layout: dec.layout,
                data: if buffer.is_some() {
                    Vec::new()
                } else {
                    dec.pixels(&p).to_vec()
                },
                buffer,
                ticket: 0,
                generation,
            };
            let _ = dec.recycle(p);
            st_copy += t.elapsed().as_micros() as u64;
            st_n += 1;
            let t = Instant::now();
            let mut s = shared.state.lock();
            while s.frames.len() >= QUEUE && s.seek.is_none() && !s.quit {
                s = shared
                    .cv
                    .wait_deadline(s, Some(Instant::now() + Duration::from_millis(200)))
                    .0;
            }
            st_wait += t.elapsed().as_micros() as u64;
            if st_since.elapsed() >= Duration::from_secs(5) {
                let n = st_n.max(1) as u64;
                vibe_rt::println!(
                    "video: decode: {} pictures, bulk {} us, copy {} us, waiting {} us each",
                    st_n,
                    dec.bulk_us / n,
                    st_copy / n,
                    st_wait / n
                );
                dec.bulk_us = 0;
                st_n = 0;
                st_copy = 0;
                st_wait = 0;
                st_since = Instant::now();
            }
            if s.generation == generation && s.seek.is_none() {
                if let Some(b) = frame.buffer {
                    out[b] = true;
                }
                s.frames.push_back(frame);
            } else if let Some(b) = frame.buffer {
                // Not shown: straight back to the decoder.
                let _ = dec.give(b);
            }
        }
    }
}

/// Zero copy: a pool of shared picture buffers for `width x height`, handed to the window to
/// register (VMOs) and kept here (firmware handles; a duplicate VMO each so the memory stays
/// while we use it). `None` (copy mode) if any cannot be had.
fn make_pool(
    shared: &Shared,
    resource: &Handle,
    width: u32,
    height: u32,
) -> Option<Vec<(Handle, u32)>> {
    let size = crate::decoder::output_size(width, height);
    let (stride, rows) = (width.next_multiple_of(32), height.next_multiple_of(16));
    let y = stride * rows;
    let layout = vibe_app::VideoLayout {
        width,
        height,
        offsets: [0, y, y + y / 4],
        pitches: [stride, stride / 2, stride / 2],
        bt709: height >= 720,
        format: vibe_app::VIDEO_I420,
    };
    let mut pool = Vec::new();
    let mut give = Vec::new();
    for i in 0..POOL {
        let (vmo, vc) = match vibe_rt::vc::buffer(resource, size) {
            Ok(b) => b,
            Err(e) => {
                vibe_rt::println!(
                    "video: no shared buffer {} of {} bytes ({:?}): copying pictures",
                    i,
                    size,
                    e
                );
                return None;
            }
        };
        let h = vibe_rt::handle::AsHandle::as_handle(&vmo);
        let keep = h.duplicate(vibe_rt::abi::rights::SAME).ok()?;
        give.push(NewBuffer {
            index: i as u8,
            vmo: vmo.into_handle(),
            layout,
        });
        pool.push((keep, vc));
    }
    vibe_rt::println!(
        "video: zero copy: {} shared buffers of {} bytes",
        POOL,
        size
    );
    shared.state.lock().new_buffers = give;
    Some(pool)
}

/// The Pi 3's H.264 decoder: pictures up to 1920x1088 (8160 macroblocks), sides up to 2048
/// (1440p and 4K are refused by the firmware: measured).
fn too_large(width: u32, height: u32) -> Option<String> {
    let mbs = width.div_ceil(16) * height.div_ceil(16);
    (mbs > 8160 || width > 2048 || height > 2048).then(|| {
        alloc::format!(
            "This video is {width}x{height}: the Pi 3's hardware decoder plays H.264 up to 1920x1080"
        )
    })
}
