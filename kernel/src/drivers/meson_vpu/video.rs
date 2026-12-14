//! The video plane VD1 on the Amlogic VPU: `DisplayDevice::set_video` for one NV12 picture in
//! physically contiguous memory, applied in the vertical-sync interrupt, and the `vpu=video`
//! bench self-test.
//!
//! The arithmetic and the state machine are `vibe_vpu::video` (host-tested): a picture becomes
//! a [`video::Plan`] here (thread context), [`video::Plane::queue`] holds it, and the next
//! vertical sync takes it ([`video::Plane::vsync`]): the two canvas entries only when the
//! layout is the same (a new picture every frame), else the whole register set with
//! `VD1_BLEND_SRC_CTRL` last; removing the pictures writes every register back as it was found
//! before the first picture, `VD1_BLEND_SRC_CTRL` first. The interrupt is on while a change
//! waits or a replaced picture waits to be let go of; replaced pictures are dropped in thread
//! context (the next `set_video`), never in the interrupt.
//!
//! What `set_video` expects of a picture (a decoder's output): NV12 (`VIDEO_NV12`) in one
//! physically contiguous VMO below 4 GiB; the luma and chroma planes' offsets 8-byte aligned,
//! their pitches multiples of 8 (canvas entries, `vibe_vpu::canvas`); even crop; at most 5
//! times larger or smaller; already in memory (the display does no cache maintenance: a CPU
//! writer cleans, a device writer such as the decoder writes memory directly). A picture
//! replaced by `set_video` may be read until the vertical sync after the call (at most two
//! frames); its memory is held until then and let go of at a later `set_video`. More than one
//! picture: the topmost is shown and 1 returned.
//!
//! While video shows, OSD1 blends with its pixels' alpha (`VIU_OSD1_CTRL_STAT2` bit 14
//! cleared), its global alpha is 0x100 (opaque) and the OSD blend block and postblend are set
//! for premultiplied pixels as `vibe_vpu::video::Blend` says (default `Blend::DEFAULT`, the
//! vendor kernel's path: OSD1 through the blend core marked premultiplied, the core's alpha
//! divide, a straight postblend; other modes are `vpu=` experiment words). The compositor's
//! pixels are premultiplied ARGB with alpha 0xFF where opaque and 0 over the video.
//!
//! `vpu=video` and `vpu=blend` are bench self-tests run before the desktop starts (see
//! `vibe_vpu::video::bench` and `bench::blend`): every stage logged with what a person (or a
//! captured HDMI frame) should show, every register written with its read-back.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::fmt::Write as _;
use core::sync::atomic::Ordering;
use core::time::Duration;

use vibe_vpu::canvas;
use vibe_vpu::flip::{self, Stats};
use vibe_vpu::regs::{self, Bases, Reg};
use vibe_vpu::video::{
    self, Blend, Change, Colour, Plane, Saved, Target, Write, Writes, bench, bench::blend,
};

use super::super::display::{
    ContiguousMemory, DisplayDevice, DisplayError, MemoryKind, PictureMemory, Rect, VideoPicture,
};
use super::{FLIP_WAIT, State, Vpu, blanking_text, canvas_write, copy_firmware, mhz_text};
use crate::arch::cpu;
use crate::drivers::meson_usb::Io;
use crate::mm::frame::PhysPages;
use crate::time::{self, Instant};
use crate::{info, warn};

/// The video side of the driver's state (under its lock).
pub(super) struct VideoState {
    pub plane: Plane<VideoPicture>,
    /// The last list written, read-modify-writes resolved to the values written.
    pub last: Writes,
    /// Vertical syncs that changed the plane, since boot.
    pub changes: u64,
    /// The bench test's vertical-sync statistics (reset per stage) and the syncs it saw with
    /// nothing queued while the interrupt was on.
    pub stats: Stats,
    pub idle_syncs: u64,
    /// The registers as found were logged.
    pub saved_logged: bool,
    /// The bench test: read each register again right after writing it, into `last_now` (a
    /// register that latches at the next vertical sync still reads its old value then).
    pub probe: bool,
    pub last_now: [u32; video::MAX_WRITES],
    /// The bench test: switch OSD1 on or off (`VIU_OSD1_CTRL_STAT` bit 21) at the next
    /// vertical sync; what was written and read right after it.
    pub osd_switch: Option<bool>,
    pub osd_written: Option<(u32, u32)>,
}

impl VideoState {
    /// On the heap (the register record is kilobytes: kept off the stacks).
    pub fn new() -> Box<VideoState> {
        Box::new(VideoState {
            plane: Plane::new(),
            last: Writes::new(),
            changes: 0,
            stats: Stats::default(),
            idle_syncs: 0,
            saved_logged: false,
            probe: false,
            last_now: [0; video::MAX_WRITES],
            osd_switch: None,
            osd_written: None,
        })
    }

    /// The interrupt is needed for the plane or the test's OSD switch.
    pub fn busy(&self) -> bool {
        self.plane.busy() || self.osd_switch.is_some()
    }

    /// Takes the queued change and makes its accesses as they come (in the interrupt: no list
    /// on the stack), recording them in [`last`](Self::last) (the record of the previous change
    /// stays until a new one is made).
    fn make_change(&mut self, io: &mut dyn Io, b: &Bases) -> Option<Change> {
        let VideoState {
            plane,
            last,
            probe,
            last_now,
            ..
        } = self;
        let mut started = false;
        plane.vsync(&mut |x| {
            if !started {
                *last = Writes::new();
                started = true;
            }
            let done = access(io, b, x);
            if *probe
                && let Write::Set(r, _) = done
                && let Some(slot) = last_now.get_mut(last.len())
            {
                *slot = io.read(b.pa(r));
            }
            last.push(done);
        })
    }

    /// The test's OSD switch, if one is queued: the word video shows with (from the values
    /// found, never from a read here) with bit 21 set or clear.
    fn switch_osd(&mut self, io: &mut dyn Io, b: &Bases) -> bool {
        let Some(on) = self.osd_switch.take() else {
            return false;
        };
        let Some(saved) = self.plane.saved() else {
            return false;
        };
        let pa = b.pa(regs::VIU_OSD1_CTRL_STAT);
        let v = video::osd_ctrl_stat(saved) & !video::OSD_ENABLE
            | if on { video::OSD_ENABLE } else { 0 };
        io.write(pa, v);
        self.osd_written = Some((v, io.read(pa)));
        true
    }
}

/// Makes one access (writes only: nothing is read-modified-written in the interrupt, see
/// `vibe_vpu::video::Write`).
fn access(io: &mut dyn Io, b: &Bases, x: Write) -> Write {
    match x {
        Write::Set(r, v) => {
            io.write(b.pa(r), v);
            x
        }
        Write::Canvas {
            index,
            datal,
            datah,
        } => {
            canvas_write(io, b, index, (datal, datah));
            x
        }
    }
}

/// The plan of `p` on a `screen` (the topmost picture of a `set_video`).
pub(super) fn picture_plan(
    p: &VideoPicture,
    screen: (u32, u32),
    blend: Blend,
) -> Result<video::Plan, DisplayError> {
    if p.format != vibe_abi::display::VIDEO_NV12 {
        return Err(DisplayError::InvalidArgument);
    }
    let Some(mem) = p.buffer.contiguous() else {
        return Err(DisplayError::WrongMemory);
    };
    let base = mem.base.as_u64();
    let r = |r: Rect| flip::Rect::new(r.x, r.y, r.w, r.h);
    let pic = video::Picture {
        luma: base + p.offsets[0] as u64,
        luma_pitch: p.pitches[0],
        chroma: base + p.offsets[1] as u64,
        chroma_pitch: p.pitches[1],
        width: p.width,
        height: p.height,
        crop: r(p.src),
        dst: r(p.dst),
        colour: if p.bt709 {
            Colour::Bt709
        } else {
            Colour::Bt601
        },
    };
    video::plan(&pic, screen, blend).map_err(|_| DisplayError::InvalidArgument)
}

impl Vpu {
    /// The interrupt's part: makes the queued change, if any. Returns whether the plane still
    /// needs the interrupt and whether it changed.
    pub(super) fn video_vsync(
        &self,
        st: &mut State,
        now: u64,
        entry: u32,
        in_blank: bool,
    ) -> (bool, bool) {
        let info = self.bases.pa(regs::ENCP_INFO_READ);
        let t = self.adopted.timing;
        let busy_before = st.video.busy();
        let switched = st.video.switch_osd(&mut *st.io, &self.bases);
        if st.video.make_change(&mut *st.io, &self.bases).is_none() {
            let busy = st.video.busy();
            if switched {
                return (busy, true);
            }
            if busy_before {
                st.video.idle_syncs += 1;
                st.video.stats.vsync(now, entry, in_blank, None, busy);
            }
            return (busy, false);
        }
        let after = time_line(&mut *st.io, info);
        // Over before the active picture starts: what it replaced is no longer read.
        st.video
            .plane
            .written(!self.opts.late && in_blank && t.in_vblank(after));
        st.video.changes += 1;
        let busy = st.video.busy();
        st.video
            .stats
            .vsync(now, entry, in_blank, Some(after), busy);
        st.video.stats.flip(now);
        (busy, true)
    }

    /// Queues `target` (thread context); without a working interrupt it is written at once.
    /// Pictures let go of are dropped after the lock is released.
    pub(super) fn video_queue(&self, target: Target<VideoPicture>) {
        let mut drop_later: Vec<VideoPicture> = Vec::with_capacity(video::RETIRED_MAX + 1);
        let first_save;
        {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            let had_saved = st.video.plane.saved().is_some();
            let bases = self.bases;
            let io = &mut st.io;
            if let Some(p) = st
                .video
                .plane
                .queue(target, || Saved::read(|r| io.read(bases.pa(r))))
            {
                drop_later.push(p);
            }
            first_save = !had_saved && st.video.plane.saved().is_some();
            if st.flip.degraded() {
                // No vertical-sync interrupt: written now (tearing possible), and what this
                // replaces is let go of at the next call.
                if st.video.make_change(&mut *st.io, &self.bases).is_some() {
                    st.video.plane.written(false);
                    st.video.changes += 1;
                }
            } else if st.video.plane.busy() {
                self.set_irq(st, true);
            }
            st.video.plane.release(|p| drop_later.push(p));
        }
        drop(drop_later);
        if first_save {
            self.log_saved();
        }
    }

    /// Logs the registers as found before the first picture (once).
    fn log_saved(&self) {
        let saved = {
            let mut st = self.st.lock();
            if core::mem::replace(&mut st.video.saved_logged, true) {
                return;
            }
            st.video.plane.saved().copied()
        };
        let Some(s) = saved else { return };
        let all: Vec<(Reg, u32)> = s.all().collect();
        for chunk in all.chunks(5) {
            let mut line = String::new();
            for (r, v) in chunk {
                let _ = write!(line, " {}={:#x}", r.name, v);
            }
            info!("vpu: video plane: found{}", line);
        }
    }

    /// `set_video`: the topmost picture (or none) to the plane.
    pub(super) fn video_set(&self, mut pics: Vec<VideoPicture>) -> Result<usize, DisplayError> {
        if pics.len() > vibe_abi::display::VIDEO_PLANES_MAX {
            return Err(DisplayError::InvalidArgument);
        }
        if pics
            .iter()
            .any(|p| p.buffer.kind() != MemoryKind::Contiguous)
        {
            return Err(DisplayError::WrongMemory);
        }
        let target = match pics.pop() {
            None => Target::Off,
            Some(p) => {
                let screen = (self.mode.width, self.mode.height);
                let blend = Blend::from_u8(self.video_blend.load(Ordering::Relaxed));
                let plan = picture_plan(&p, screen, blend)?;
                Target::Show(p, plan)
            }
        };
        let shown = matches!(target, Target::Show(..)) as usize;
        // The pictures below the topmost are not shown: dropped here.
        drop(pics);
        self.video_queue(target);
        Ok(shown)
    }

    /// Waits (bounded) until the queued change was made.
    fn video_wait_applied(&self) -> bool {
        self.flipped.wait_timeout(
            || {
                let st = self.st.lock();
                !st.video.plane.pending() && st.video.osd_switch.is_none()
            },
            FLIP_WAIT,
        )
    }

    /// The bench test: OSD1 on or off at the next vertical sync (its control word latches
    /// there: a write elsewhere reads back old, and a read-modify-write before the latch would
    /// undo it). Logs what was written and read.
    fn video_test_osd_switch(&self, on: bool) {
        {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            st.video.osd_switch = Some(on);
            if st.flip.degraded() {
                st.video.switch_osd(&mut *st.io, &self.bases);
            } else {
                self.set_irq(st, true);
            }
        }
        if !self.video_wait_applied() {
            warn!("vpu: video test: the OSD switch was not written within 100 ms");
        }
        // Read again in thread context, after the sync that wrote it.
        crate::sched::sleep(Duration::from_millis(40));
        let (w, later) = {
            let mut st = self.st.lock();
            let later = st.io.read(self.bases.pa(regs::VIU_OSD1_CTRL_STAT));
            (st.video.osd_written.take(), later)
        };
        if let Some((v, now)) = w {
            info!(
                "vpu: video test: VIU_OSD1_CTRL_STAT = {:#x} in the vertical sync (OSD1 {}): \
                 read {:#x} right after the write, {:#x} two frames later",
                v,
                if on { "on" } else { "off" },
                now,
                later
            );
        }
    }
}

fn time_line(io: &mut dyn Io, info: u64) -> u32 {
    vibe_vpu::timing::scan_pos(io.read(info)).line
}

// ---------------------------------------------------------------------------------------------
// The bench self-test (`vpu=video`).

/// A test picture's memory: luma `W x H` then chroma `W x H / 2`, pitch `W`.
struct TestPicture {
    pages: Arc<PhysPages>,
}

const LUMA_BYTES: usize = (bench::W * bench::H) as usize;
const PICTURE_BYTES: usize = LUMA_BYTES * 3 / 2;

impl TestPicture {
    fn new(v: bench::Variant) -> Option<TestPicture> {
        let pages = PhysPages::zeroed(PICTURE_BYTES.div_ceil(crate::mm::frame::PAGE_SIZE))?;
        if pages.pa().as_u64() + pages.len() as u64 > 1 << 32 {
            return None;
        }
        // SAFETY: the pages were just allocated for this picture and are reached through the
        // direct map; nothing else refers to them yet.
        let bytes = unsafe { core::slice::from_raw_parts_mut(pages.as_mut_ptr(), PICTURE_BYTES) };
        let (luma, chroma) = bytes.split_at_mut(LUMA_BYTES);
        let pitch = bench::W as usize;
        bench::fill(v, luma, pitch, chroma, pitch);
        // The VPU does not see the CPU's caches.
        cpu::dcache_clean_poc(pages.as_mut_ptr() as usize, PICTURE_BYTES);
        Some(TestPicture {
            pages: Arc::new(pages),
        })
    }

    fn picture(&self, v: bench::Variant, crop: flip::Rect, dst: flip::Rect) -> VideoPicture {
        let p = &self.pages;
        VideoPicture {
            buffer: PictureMemory::Contiguous(ContiguousMemory {
                base: p.pa(),
                size: p.len(),
                owner: p.clone(),
            }),
            format: vibe_abi::display::VIDEO_NV12,
            bt709: v.colour == Colour::Bt709,
            argb: false,
            sand: 0,
            above: false,
            alpha: 255,
            width: bench::W,
            height: bench::H,
            offsets: [0, LUMA_BYTES as u32, 0],
            pitches: [bench::W, bench::W, 0],
            src: Rect::new(crop.x, crop.y, crop.w, crop.h),
            dst: Rect::new(dst.x, dst.y, dst.w, dst.h),
        }
    }
}

impl Vpu {
    /// Draws what OSD1 shows for a stage into the shadow and presents it.
    fn video_test_osd(&self, osd: bench::Osd, dst: flip::Rect) {
        let (w, h) = (self.mode.width, self.mode.height);
        let full = Rect::new(0, 0, w, h);
        let r = |r: flip::Rect| Rect::new(r.x, r.y, r.w, r.h);
        match osd {
            bench::Osd::Off => return,
            bench::Osd::Hole => {
                self.video_test_boot_picture();
                self.shadow.fill_rect(r(dst), 0);
            }
            bench::Osd::Clear => self.shadow.fill_rect(full, 0),
        }
        let (t, refc) = bench::band(dst);
        self.shadow.fill_rect(r(t), bench::BAND_TRANSLUCENT);
        self.shadow.fill_rect(r(refc), bench::BAND_REFERENCE);
        let _ = self.present(&[full]);
        self.wait_presented();
    }

    /// U-Boot's picture in the shadow, opaque (its alpha bytes are whatever U-Boot left: with
    /// the pixels' alpha in use they must be 0xFF).
    fn video_test_boot_picture(&self) {
        if !copy_firmware(&self.adopted, &self.shadow) {
            self.shadow.fill_rect(
                Rect::new(0, 0, self.mode.width, self.mode.height),
                0xFF20_2020,
            );
            return;
        }
        // SAFETY: the display is not registered yet (no userspace mapping of the shadow) and
        // presents are serialised with this thread: nothing else holds a reference.
        let px = unsafe { self.shadow.pixels_mut() };
        for p in px.iter_mut() {
            *p |= 0xFF00_0000;
        }
    }

    /// Reads back every register of the last list written and logs them: all on the first
    /// call (`full`), else only those that changed since `prev` or did not read back.
    fn video_test_log_writes(
        &self,
        tag: &str,
        stage: usize,
        prev: &mut Vec<(Reg, u32)>,
        full: bool,
    ) {
        // The record and its read-back, copied to the heap (a list is kilobytes).
        let written: Vec<(Write, u32, u32)> = {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            let io = &mut st.io;
            let b = self.bases;
            let now = &st.video.last_now;
            let probe = st.video.probe;
            st.video
                .last
                .as_slice()
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    let rb = match *w {
                        Write::Set(r, _) => io.read(b.pa(r)),
                        Write::Canvas { .. } => 0,
                    };
                    (*w, rb, if probe { now[i] } else { rb })
                })
                .collect()
        };
        let mut line = String::new();
        let mut n_line = 0;
        let (mut same, mut differ, mut canv, mut latched) = (0, 0, 0, 0);
        let flush = |line: &mut String, n: &mut usize| {
            if !line.is_empty() {
                info!("vpu: {} test: stage {} wrote{}", tag, stage, line);
                line.clear();
                *n = 0;
            }
        };
        for (w, rb, at_once) in written {
            match w {
                Write::Set(r, v) => {
                    if rb == v {
                        same += 1;
                    } else {
                        differ += 1;
                    }
                    if at_once != v {
                        latched += 1;
                    }
                    let changed = prev.iter().find(|(x, _)| *x == r).is_none_or(|e| e.1 != v);
                    prev.retain(|(x, _)| *x != r);
                    prev.push((r, v));
                    if full || changed || rb != v || at_once != v {
                        let _ = write!(line, " {}={:#x}", r.name, v);
                        if rb != v {
                            let _ = write!(line, "(read {:#x})", rb);
                        }
                        if at_once != v {
                            let _ = write!(line, "(at once {:#x})", at_once);
                        }
                        n_line += 1;
                    }
                }
                Write::Canvas {
                    index,
                    datal,
                    datah,
                } => {
                    canv += 1;
                    let e = canvas::decode(datal, datah);
                    let _ = write!(
                        line,
                        " canvas{:#04x}={:#x}/{:#x}(addr {:#x} stride {} lines {} swap {})",
                        index, datal, datah, e.addr, e.stride, e.height, e.endian
                    );
                    n_line += 1;
                }
            }
            if n_line >= 4 {
                flush(&mut line, &mut n_line);
            }
        }
        flush(&mut line, &mut n_line);
        let (dl, dh, addr) = {
            let mut st = self.st.lock();
            let b = self.bases;
            (
                st.io.read(b.pa(regs::DMC_CAV_LUT_DATAL)),
                st.io.read(b.pa(regs::DMC_CAV_LUT_DATAH)),
                st.io.read(b.pa(regs::DMC_CAV_LUT_ADDR)),
            )
        };
        info!(
            "vpu: {} test: stage {}: {} registers read back as written, {} differ; {} read \
             their old value right after the write in the interrupt (latched later); {} canvas \
             entries (the canvas registers now read DATAL {:#x} DATAH {:#x} ADDR {:#x}: the last \
             entry written)",
            tag, stage, same, differ, latched, canv, dl, dh, addr
        );
    }

    fn video_test_stats(&self, tag: &str, stage: usize, name: &str, start: Instant) {
        let (s, changes, idle, last) = {
            let mut st = self.st.lock();
            let s = st.video.stats;
            st.video.stats = Stats::default();
            let idle = core::mem::take(&mut st.video.idle_syncs);
            (s, st.video.changes, idle, st.video.plane.last_change())
        };
        info!(
            "vpu: {} test: stage {} \"{}\" over at +{} ms: {} vertical syncs with the plane \
             busy, {} changes made ({}; last: {:?}; {} since boot), {} syncs with nothing \
             queued; interrupt entered at lines {}..{}, writes ended at lines {}..{} (blanking \
             {}), {} entered outside the blanking; {} intervals {}..{} us ({})",
            tag,
            stage,
            name,
            start.elapsed().as_millis(),
            s.vsyncs,
            s.flips,
            match s.flip_mhz() {
                Some(m) => format!("one every {} us on average", 1_000_000_000 / m.max(1)),
                None => String::from("one"),
            },
            last,
            changes,
            idle,
            s.entry.min,
            s.entry.max,
            s.after.min,
            s.after.max,
            blanking_text(&self.adopted.timing),
            s.late,
            s.intervals,
            s.interval_min_ns / 1000,
            s.interval_max_ns / 1000,
            mhz_text(s.vsync_mhz())
        );
    }

    /// The test pictures `which` (indices into `bench::PICTURES`), or a warning.
    fn video_test_pictures(&self, tag: &str, which: &[usize]) -> Option<Vec<TestPicture>> {
        let p: Option<Vec<TestPicture>> = which
            .iter()
            .map(|i| TestPicture::new(bench::PICTURES[*i]))
            .collect();
        if p.is_none() {
            warn!(
                "vpu: {} test: no contiguous memory below 4 GiB for the pictures",
                tag
            );
        }
        p
    }

    /// U-Boot's picture for two seconds before a test's first stage.
    fn video_test_boot_wait(&self) {
        self.video_test_boot_picture();
        let _ = self.present(&[Rect::new(0, 0, self.mode.width, self.mode.height)]);
        self.wait_presented();
        crate::sched::sleep(Duration::from_secs(2));
    }

    /// `vpu=video`: the video plane's bench test (see `vibe_vpu::video::bench`), before the
    /// desktop starts. Every stage is logged with what should be seen.
    pub(super) fn video_test(&self) {
        let Some(pictures) = self.video_test_pictures("video", &[0, 1, 2]) else {
            return;
        };
        let (sw, sh) = (self.mode.width, self.mode.height);
        let stages = bench::stages(sw, sh);
        info!(
            "vpu: video test: three NV12 pictures {}x{} at {:#x}, {:#x}, {:#x} (luma, then \
             chroma at +{:#x}; pitch {}); bars {} ({}); {} stages, {} ms; the boot picture \
             stays 2 s first",
            bench::W,
            bench::H,
            pictures[0].pages.pa().as_u64(),
            pictures[1].pages.pa().as_u64(),
            pictures[2].pages.pa().as_u64(),
            LUMA_BYTES,
            bench::W,
            bench::BAR_NAMES.join(", "),
            "Y/Cb/Cr BT.709 limited range",
            stages.len(),
            stages.iter().map(|s| s.ms).sum::<u32>()
        );
        self.video_test_boot_wait();
        let start = Instant::now();
        let mut prev: Vec<(Reg, u32)> = Vec::new();
        let mut osd_off = false;
        self.st.lock().video.probe = true;
        for (i, s) in stages.iter().enumerate() {
            let n = i + 1;
            self.video_test_osd(s.osd, s.dst);
            self.video_blend.store(s.blend.to_u8(), Ordering::Relaxed);
            let v = bench::PICTURES[s.picture];
            info!(
                "vpu: video test: +{} ms stage {}/{} \"{}\" for {} ms: picture {} ({:?}{}), crop \
                 {}x{}+{}+{} -> {}x{}+{}+{} on screen, OSD1 {}, blend mode {}; expect: {}",
                start.elapsed().as_millis(),
                n,
                stages.len(),
                s.name,
                s.ms,
                s.picture,
                v.colour,
                if s.per_frame {
                    " alternating with picture 1 every frame"
                } else {
                    ""
                },
                s.crop.w,
                s.crop.h,
                s.crop.x,
                s.crop.y,
                s.dst.w,
                s.dst.h,
                s.dst.x,
                s.dst.y,
                match s.osd {
                    bench::Osd::Hole => "the boot picture with the destination transparent",
                    bench::Osd::Clear => "transparent but for the band",
                    bench::Osd::Off => "switched off",
                },
                s.blend.word(),
                s.see
            );
            let _ = self.video_set(vec![pictures[s.picture].picture(v, s.crop, s.dst)]);
            if !self.video_wait_applied() {
                warn!("vpu: video test: stage {} not written within 100 ms", n);
            }
            self.video_test_log_writes("video", n, &mut prev, i == 0);
            if s.osd == bench::Osd::Off {
                self.video_test_osd_switch(false);
                osd_off = true;
            }
            let stage_start = Instant::now();
            let until = Duration::from_millis(s.ms as u64);
            if s.per_frame {
                let mut k = 0usize;
                let mut late = 0u64;
                while stage_start.elapsed() < until {
                    k += 1;
                    let pv = bench::PICTURES[k % 2];
                    let pic = pictures[k % 2].picture(pv, s.crop, s.dst);
                    let _ = self.video_set(vec![pic]);
                    if !self.video_wait_applied() {
                        late += 1;
                    }
                }
                info!(
                    "vpu: video test: stage {}: {} pictures queued, {} not written within 100 ms",
                    n, k, late
                );
                self.video_test_log_writes("video", n, &mut prev, false);
            } else {
                crate::sched::sleep(until);
            }
            self.video_test_stats("video", n, s.name, start);
        }
        if osd_off {
            self.video_test_osd_switch(true);
        }
        self.video_test_end("video", stages.len() + 1, &mut prev, start, pictures);
    }

    /// The end of a test: the plane off, every register checked against what was found, the
    /// boot picture, the blend mode of the options, the pictures dropped, the interrupt's state.
    fn video_test_end(
        &self,
        tag: &str,
        stage: usize,
        prev: &mut Vec<(Reg, u32)>,
        start: Instant,
        pictures: Vec<TestPicture>,
    ) {
        let _ = self.video_set(Vec::new());
        if !self.video_wait_applied() {
            warn!(
                "vpu: {} test: the restore was not written within 100 ms",
                tag
            );
        }
        self.video_test_log_writes(tag, stage, prev, false);
        let checked = {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            st.video.plane.saved().copied().map(|saved| {
                let b = self.bases;
                let mut list = Vec::new();
                for (r, v) in saved.all() {
                    let now = st.io.read(b.pa(r));
                    let mut mask = video::restored_bits(r);
                    if r == regs::VIU_OSD1_CTRL_STAT {
                        mask |= video::OSD_ENABLE;
                    }
                    if now & mask != v & mask {
                        list.push((r, now, v));
                    }
                }
                (list, saved.all().count())
            })
        };
        match checked {
            Some((mismatch, n)) if mismatch.is_empty() => info!(
                "vpu: {} test: restored: all {} registers read back as found (OSD1's words \
                 compared on the bits the plane changes, and on its enable bit)",
                tag, n
            ),
            Some((mismatch, _)) => {
                for (r, now, was) in &mismatch {
                    warn!(
                        "vpu: {} test: restored: {} reads {:#x}, found {:#x}",
                        tag, r.name, now, was
                    );
                }
            }
            None => {}
        }
        self.video_test_boot_picture();
        let _ = self.present(&[Rect::new(0, 0, self.mode.width, self.mode.height)]);
        self.wait_presented();
        self.video_blend
            .store(self.opts.blend.to_u8(), Ordering::Relaxed);
        self.st.lock().video.probe = false;
        // Drop the test pictures: the plane let go of them (the restore made its sync).
        {
            let mut drop_later = Vec::new();
            self.st.lock().video.plane.release(|p| drop_later.push(p));
            drop(drop_later);
        }
        drop(pictures);
        let intctrl = {
            let mut st = self.st.lock();
            st.io.read(self.bases.pa(regs::VENC_INTCTRL))
        };
        info!(
            "vpu: {} test: done at +{} ms ({} uptime): the boot picture again, \
             VENC_INTCTRL = {:#x} ({})",
            tag,
            start.elapsed().as_millis(),
            format!("{} ms", time::now_ns() / 1_000_000),
            intctrl,
            if intctrl == 0 {
                "vertical-sync interrupt off: idle"
            } else {
                "vertical-sync interrupt still on"
            }
        );
    }

    /// Draws a blend stage's OSD1 into the shadow and presents it: transparent, the patches
    /// (premultiplied, or straight for the reference) unless it is a geometry stage, and `n`
    /// white marker squares.
    fn blend_test_osd(&self, s: &blend::Stage, n: usize) {
        let (w, h) = (self.mode.width, self.mode.height);
        let full = Rect::new(0, 0, w, h);
        let r = |r: flip::Rect| Rect::new(r.x, r.y, r.w, r.h);
        self.shadow.fill_rect(full, 0);
        if s.geometry.is_none() {
            for p in blend::patches(w) {
                let c = blend::COLOURS[p.colour].1;
                let a = blend::ALPHAS[p.alpha];
                self.shadow
                    .fill_rect(r(p.rect), blend::pixel(c, a, !s.straight_pixels));
            }
        }
        for m in blend::markers(n) {
            self.shadow.fill_rect(r(m), 0xFFFF_FFFF);
        }
        let _ = self.present(&[full]);
        self.wait_presented();
    }

    /// Logs the expected colour of every patch: correct ("over") and straight (the fault).
    fn blend_test_expectations(&self) {
        let rgb = |c: (u8, u8, u8)| format!("{},{},{}", c.0, c.1, c.2);
        for (vi, v) in blend::VIDEO_RGB.iter().enumerate() {
            for (ci, (name, c)) in blend::COLOURS.iter().enumerate() {
                let mut line = String::new();
                for (ai, a) in blend::ALPHAS.iter().enumerate() {
                    let p = blend::patches(self.mode.width)
                        .find(|p| p.video == vi && p.colour == ci && p.alpha == ai);
                    let at = p.map_or((0, 0), |p| {
                        (p.rect.x + p.rect.w / 2, p.rect.y + p.rect.h / 2)
                    });
                    let _ = write!(
                        line,
                        " | a={} at ({},{}): correct {} straight {}",
                        a,
                        at.0,
                        at.1,
                        rgb(blend::correct(*c, *a, *v)),
                        rgb(blend::straight(*c, *a, *v))
                    );
                }
                info!(
                    "vpu: blend test: expect {} patches over the {} (RGB {}){}",
                    name,
                    blend::VIDEO_NAMES[vi],
                    v,
                    line
                );
            }
        }
    }

    /// Reads the OSD blend registers and the blend core's position three times (thread
    /// context) and logs them.
    fn blend_test_read(&self, n: usize) {
        let mut line = String::new();
        let mut xy = [0u32; 3];
        {
            let mut st = self.st.lock();
            for r in video::BLEND_REGS {
                let _ = write!(line, " {}={:#x}", r.name, st.io.read(self.bases.pa(r)));
            }
        }
        for (i, slot) in xy.iter_mut().enumerate() {
            if i > 0 {
                crate::sched::sleep(Duration::from_millis(3));
            }
            *slot = self
                .st
                .lock()
                .io
                .read(self.bases.pa(regs::VIU_OSD_BLEND_RO_CURRENT_XY));
        }
        info!(
            "vpu: blend test: stage {} reads{}; VIU_OSD_BLEND_RO_CURRENT_XY {:#x}, {:#x}, {:#x} \
             ({})",
            n,
            line,
            xy[0],
            xy[1],
            xy[2],
            if xy[0] != xy[1] || xy[1] != xy[2] {
                "moving: the blend core scans"
            } else {
                "still"
            }
        );
    }

    /// `vpu=blend`: OSD1's premultiplied patches over a video, one blend mode per stage, then
    /// two geometry stages (see `vibe_vpu::video::bench::blend`), before the desktop starts.
    pub(super) fn blend_test(&self) {
        let (sw, sh) = (self.mode.width, self.mode.height);
        if !blend::fits(sw, sh) {
            warn!(
                "vpu: blend test: needs a screen of at least 1280x720 for its patches, not {}x{}",
                sw, sh
            );
            return;
        }
        let Some(pictures) = self.video_test_pictures("blend", &[0, bench::HALVES]) else {
            return;
        };
        let stages = blend::stages(sw, sh);
        info!(
            "vpu: blend test: {} stages of {} ms after 2 s of the boot picture; the video {}x{} \
             full screen, black on the left half, grey (Y {}, RGB {}) on the right; OSD1 \
             patches {}x{} in rows {} and columns alpha {:?} over each half; stage N shows N \
             white squares at the top left; default blend mode {}",
            stages.len(),
            blend::STAGE_MS,
            bench::W,
            bench::H,
            blend::VIDEO_GREY_Y,
            blend::VIDEO_RGB[1],
            blend::PATCH,
            blend::PATCH,
            blend::COLOURS.map(|c| c.0).join(", "),
            blend::ALPHAS,
            Blend::DEFAULT.word()
        );
        self.blend_test_expectations();
        self.video_test_boot_wait();
        let start = Instant::now();
        let mut prev: Vec<(Reg, u32)> = Vec::new();
        self.st.lock().video.probe = true;
        let screen = flip::Rect::new(0, 0, sw, sh);
        let halves = flip::Rect::new(0, 0, bench::W, bench::H);
        for (i, s) in stages.iter().enumerate() {
            let n = i + 1;
            self.blend_test_osd(s, n);
            self.video_blend.store(s.mode.to_u8(), Ordering::Relaxed);
            let (k, crop, dst) = match s.geometry {
                Some((pic, crop, dst)) => (if pic == 0 { 0 } else { 1 }, crop, dst),
                None => (1, halves, screen),
            };
            let v = bench::PICTURES[if k == 0 { 0 } else { bench::HALVES }];
            info!(
                "vpu: blend test: +{} ms stage {}/{} \"{}\" ({} white squares) for {} ms: blend \
                 mode {}, {}, picture {}x{}+{}+{} -> {}x{}+{}+{}; expect: {}",
                start.elapsed().as_millis(),
                n,
                stages.len(),
                s.name,
                n,
                blend::STAGE_MS,
                s.mode.word(),
                match (s.geometry.is_some(), s.straight_pixels) {
                    (true, _) => "no patches",
                    (false, true) => "patches with straight alpha (the reference)",
                    (false, false) => "patches premultiplied",
                },
                crop.w,
                crop.h,
                crop.x,
                crop.y,
                dst.w,
                dst.h,
                dst.x,
                dst.y,
                s.see
            );
            let _ = self.video_set(vec![pictures[k].picture(v, crop, dst)]);
            if !self.video_wait_applied() {
                warn!("vpu: blend test: stage {} not written within 100 ms", n);
            }
            self.video_test_log_writes("blend", n, &mut prev, i == 0);
            crate::sched::sleep(Duration::from_millis(40));
            self.blend_test_read(n);
            let left = Duration::from_millis(blend::STAGE_MS as u64)
                .saturating_sub(Duration::from_millis(50));
            crate::sched::sleep(left);
            self.video_test_stats("blend", n, s.name, start);
        }
        self.video_test_end("blend", stages.len() + 1, &mut prev, start, pictures);
    }
}
