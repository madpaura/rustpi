//! The decode thread: reads the file, feeds the hardware decoder and queues decoded pictures
//! (copied out of the decoder's buffers) for the window, a few ahead of their time. A seek
//! starts a fresh decoder at the key frame before the target and drops pictures before it.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_mp4::{Codec, Limits, Movie, Source};
use vibe_rt::Handle;
use vibe_rt::fs::File;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::time::{Duration, Instant};

use crate::decoder::{Decoder, Layout};

/// Pictures decoded ahead of the one on screen.
const QUEUE: usize = 4;

/// A decoded picture (I420) and when to show it.
pub struct Frame {
    pub pts: i64,
    pub layout: Layout,
    pub data: Vec<u8>,
    /// The seek generation it belongs to.
    pub generation: u32,
}

/// What the file holds.
#[derive(Clone, Debug)]
pub struct Info {
    pub duration_us: i64,
    pub description: String,
}

#[derive(Default)]
pub struct State {
    pub frames: VecDeque<Frame>,
    /// A seek asked for (microseconds), and its generation.
    pub seek: Option<i64>,
    pub generation: u32,
    pub quit: bool,
    /// Every picture up to the end is queued (or was shown).
    pub ended: bool,
    pub error: Option<String>,
    pub info: Option<Info>,
}

pub struct Shared {
    pub state: Mutex<State>,
    pub cv: Condvar,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        })
    }

    /// Asks the thread to start over at `us`.
    pub fn seek(&self, us: i64) -> u32 {
        let mut s = self.state.lock();
        s.generation = s.generation.wrapping_add(1);
        s.seek = Some(us);
        s.frames.clear();
        s.ended = false;
        let g = s.generation;
        drop(s);
        self.cv.notify_all();
        g
    }

    pub fn stop(&self) {
        self.state.lock().quit = true;
        self.cv.notify_all();
    }

    fn fail(&self, e: String) {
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

/// The thread body: plays `path` until told to quit.
pub fn run(shared: Arc<Shared>, resource: Handle, path: String) {
    let (mut src, movie) = match open(&path) {
        Ok(x) => x,
        Err(e) => return shared.fail(e),
    };
    let Some(track) = movie.video() else {
        return shared.fail(String::from("no H.264 video in this file"));
    };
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
    shared.state.lock().info = Some(Info {
        duration_us,
        description: alloc::format!(
            "{}x{} H.264 {}, {} fps",
            avc.width,
            avc.height,
            avc.profile_name(),
            fps
        ),
    });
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
        let mut dec = match Decoder::new(&resource, avc.width as u32, avc.height as u32, fps) {
            Ok(d) => d,
            Err(e) => return shared.fail(alloc::format!("the hardware decoder failed: {e:?}")),
        };
        let mut next = track.seek_index(start_us).unwrap_or(0);
        let mut first = true;
        let mut sent_end = false;
        // After the end was sent: the last time a picture came (the decoder marks the real end
        // with EOS; this only guards against one that never does).
        let mut last_picture = Instant::now();
        loop {
            {
                let s = shared.state.lock();
                if s.quit {
                    return;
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
            // Before the seek target: decoded only to reach it.
            if p.pts < start_us - frame_us / 2 {
                let _ = dec.recycle(p);
                continue;
            }
            let t = Instant::now();
            let frame = Frame {
                pts: p.pts,
                layout: dec.layout,
                data: dec.pixels(&p).to_vec(),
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
                s.frames.push_back(frame);
            }
        }
    }
}
