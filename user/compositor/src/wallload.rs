//! Wallpaper pictures, loaded off the frame loop: one thread reads and decodes a PNG
//! ([`vibe_brand::wallpapers::picture`], scaled to the screen as it decodes) or a JPEG (the
//! VideoCore's decoder, `vibe_rt::vcodec::decode_jpeg`, then
//! [`vibe_brand::wallpapers::picture_i420`]; Raspberry Pi only) while the loop keeps
//! drawing; the loop waits on the thread's handle and hands the result to the engine. A request
//! made while a load runs waits for it (only the latest is kept). Also the slideshow's choice
//! of the next wallpaper.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_gfx::{Size, Surface};
use vibe_rt::fs;
use vibe_rt::thread::{self, JoinHandle};
use vibe_rt::time::Instant;

/// Larger files are refused before being read (a 16-bit 6016 × 3384 photo is ~60 MiB).
const MAX_FILE: u64 = 96 << 20;

/// A finished load.
pub struct Done {
    pub path: String,
    pub size: Size,
    pub picture: Result<Surface<'static>, String>,
    /// Time taken (ms) and the file's size.
    pub ms: u64,
    pub bytes: u64,
}

#[derive(Default)]
pub struct Loader {
    job: Option<JoinHandle<Done>>,
    wanted: Option<(String, Size)>,
    /// A resource reduced to `MEDIA` (JPEG pictures go through the VideoCore's decoder).
    pub media: Option<vibe_rt::Handle>,
}

fn load(path: String, size: Size, media: Option<vibe_rt::Handle>) -> Done {
    let t0 = Instant::now();
    let mut bytes = 0;
    let picture = (|| {
        let len = fs::metadata(&path).map_err(|e| alloc::format!("{:?}", e))?.len();
        bytes = len;
        if len > MAX_FILE {
            return Err(alloc::format!("{} MiB, larger than {} MiB", len >> 20, MAX_FILE >> 20));
        }
        let data = fs::read(&path).map_err(|e| alloc::format!("{:?}", e))?;
        if vibe_brand::wallpapers::is_jpeg(&data) {
            let res = media.ok_or_else(|| String::from("a JPEG picture needs the Raspberry Pi's decoder"))?;
            let (l, px) = vibe_rt::vcodec::decode_jpeg(&res, &data, vibe_brand::wallpapers::MAX_PICTURE_PIXELS)
                .map_err(|e| alloc::format!("JPEG: {:?}", e))?;
            return vibe_brand::wallpapers::picture_i420(&px, l.width, l.height, l.stride, l.rows, size)
                .ok_or_else(|| String::from("JPEG: an unexpected picture layout"));
        }
        vibe_brand::wallpapers::picture(&data, size).map_err(|e| e.to_string())
    })();
    Done {
        path,
        size,
        picture,
        ms: t0.elapsed().as_millis() as u64,
        bytes,
    }
}

impl Loader {
    /// Loads `path` for a `size` screen (after the load in progress, if any). Returns the
    /// result at once only if no thread could be started (then it was loaded here).
    #[must_use]
    pub fn request(&mut self, path: String, size: Size) -> Option<Done> {
        if self.job.is_some() {
            self.wanted = Some((path, size));
            return None;
        }
        let p = path.clone();
        let media = self.media_handle();
        match thread::Builder::new().spawn(move || load(p, size, media)) {
            Ok(j) => {
                self.job = Some(j);
                None
            }
            Err(e) => {
                vibe_rt::println!("compositor: wallpaper: cannot start a loader thread: {:?}", e);
                // Loaded here instead (the frame loop pauses for it).
                Some(load(path, size, self.media_handle()))
            }
        }
    }

    /// A duplicate of the media resource for one load.
    fn media_handle(&self) -> Option<vibe_rt::Handle> {
        let rights = vibe_rt::abi::rights::BASIC | vibe_rt::abi::rights::MEDIA;
        self.media.as_ref().and_then(|h| h.duplicate(rights).ok())
    }

    /// The running load's thread, to wait for (`TERMINATED`).
    pub fn handle(&self) -> Option<&JoinHandle<Done>> {
        self.job.as_ref()
    }

    /// The finished load once its thread ended, then the queued request's result if it had
    /// to be loaded here at once (see [`Loader::request`]).
    pub fn take_done(&mut self) -> (Option<Done>, Option<Done>) {
        let Some(j) = self.job.take() else { return (None, None) };
        let done = j.join().ok();
        let next = self.wanted.take().and_then(|(p, s)| self.request(p, s));
        (done, next)
    }
}

/// The wallpaper after `current` for the slideshow: the pictures in the wallpaper folder by
/// name, round; with none, the built-in ones. `None` when there is nothing else to show.
pub fn next_after(current: &str) -> Option<String> {
    let mut names: Vec<String> = match fs::read_dir(vibe_proto::WALLPAPER_DIR) {
        Ok(d) => d
            .flatten()
            .filter(|e| e.is_file())
            .map(|e| alloc::format!("{}/{}", vibe_proto::WALLPAPER_DIR, e.name))
            .filter(|n| vibe_proto::wallpaper_ok(n))
            .collect(),
        Err(_) => Vec::new(),
    };
    if names.is_empty() {
        names = vibe_proto::BUILTIN_WALLPAPERS.iter().map(|s| s.to_string()).collect();
    }
    names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
    let next = match names.iter().position(|n| n == current) {
        Some(i) => names[(i + 1) % names.len()].clone(),
        None => names.first()?.clone(),
    };
    (next != current).then_some(next)
}
