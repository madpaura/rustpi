//! Windows animating on the display (`vibe_wm::Engine::set_anim_planes`): each animating
//! window's snapshot is copied once into memory the display reads (a `VC_BUFFER`, from the
//! VideoCore's share of RAM), then each frame only says where its parts go and how faded
//! (`DISPLAY_VIDEO` ARGB planes over the framebuffer). The display scales them: no pixel is
//! drawn per frame. A buffer is given back when its window stops animating (the display keeps
//! what it still shows alive).

use alloc::vec::Vec;

use vibe_rt::abi::{DisplayRect, VideoPlane, display, vm};
use vibe_rt::handle::AsHandle;
use vibe_rt::time::Instant;
use vibe_rt::vmo::Vmo;
use vibe_rt::{Handle, println};
use vibe_wm::{AnimPlane, Engine};

struct Snap {
    window: u32,
    generation: u32,
    width: u32,
    height: u32,
    vmo: Vmo,
}

pub struct AnimPlanes {
    media: Handle,
    snaps: Vec<Snap>,
    /// The animation running: when it started and how many display updates it got.
    running: Option<(Instant, u32)>,
    /// Upload times, for the log.
    uploads: u32,
    upload_us: u64,
}

impl AnimPlanes {
    pub fn new(media: Handle) -> AnimPlanes {
        AnimPlanes { media, snaps: Vec::new(), running: None, uploads: 0, upload_us: 0 }
    }

    /// The planes for `parts` (the engine's, bottom to top), uploading snapshots not yet on
    /// the display; buffers of windows no longer animating are let go.
    pub fn planes(&mut self, eng: &Engine, parts: &[AnimPlane], out: &mut Vec<VideoPlane>) {
        self.snaps.retain(|s| parts.iter().any(|p| p.window == s.window && p.snap == s.generation));
        // The frame rate the display gave the animation (each update is one frame of it).
        match (&mut self.running, parts.is_empty()) {
            (None, false) => self.running = Some((Instant::now(), 1)),
            (Some((_, n)), false) => *n += 1,
            (Some((t, n)), true) => {
                let ms = t.elapsed().as_millis().max(1) as u32;
                println!(
                    "compositor: animation on the display: {} updates in {} ms ({} per second)",
                    n,
                    ms,
                    *n * 1000 / ms
                );
                self.running = None;
            }
            (None, true) => {}
        }
        for p in parts {
            if !self.snaps.iter().any(|s| s.window == p.window && s.generation == p.snap)
                && !self.upload(eng, p.window)
            {
                continue;
            }
            let Some(s) = self.snaps.iter().find(|s| s.window == p.window && s.generation == p.snap) else {
                continue;
            };
            let r = |x: vibe_gfx::Rect| DisplayRect::new(x.x as u32, x.y as u32, x.w as u32, x.h as u32);
            out.push(VideoPlane {
                vmo: s.vmo.as_handle().raw(),
                format: display::VIDEO_ARGB,
                flags: display::VIDEO_ABOVE | ((255 - p.alpha as u32) << display::VIDEO_FADE_SHIFT),
                width: s.width,
                height: s.height,
                offsets: [0; 3],
                pitches: [s.width * 4, 0, 0],
                src: r(p.src),
                dst: r(p.dst),
            });
        }
    }

    /// Copies window `id`'s snapshot into a new display buffer.
    fn upload(&mut self, eng: &Engine, id: u32) -> bool {
        let Some((surface, generation)) = eng.anim_snapshot(id) else { return false };
        let t = Instant::now();
        let (w, h) = (surface.width() as usize, surface.height() as usize);
        let bytes = w * h * 4;
        let Ok((vmo, _)) = vibe_rt::vc::buffer(&self.media, bytes.max(1)) else {
            println!("compositor: no display memory for a {}x{} window animation", w, h);
            return false;
        };
        let Ok(map) = vmo.map(0, bytes, vm::READ | vm::WRITE) else { return false };
        let px = surface.pixels();
        let stride = surface.stride();
        let dst = map.as_mut_ptr();
        for y in 0..h {
            let row = &px[y * stride..y * stride + w];
            // Whole rows (the buffer is uncached: wide sequential writes are what it takes
            // well); the pixels are the display's format already (little-endian 0xAARRGGBB).
            // SAFETY: a fresh buffer only we know of, mapped writable for `bytes`; the row is
            // `w` pixels in our snapshot and in the buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(row.as_ptr() as *const u8, dst.add(y * w * 4), w * 4);
            }
        }
        drop(map);
        self.snaps.push(Snap { window: id, generation, width: w as u32, height: h as u32, vmo });
        self.uploads += 1;
        self.upload_us += t.elapsed().as_micros() as u64;
        if self.uploads.is_power_of_two() {
            println!(
                "compositor: animation snapshots on the display: {} so far, {} us each ({}x{} last)",
                self.uploads,
                self.upload_us / self.uploads as u64,
                w,
                h
            );
        }
        true
    }
}
