//! The primary display, as the kernel sees it (userspace reaches it through the `Display`
//! object in `object::display`).
//!
//! * [`get`] — the display, if any (headless boots have none: callers must cope with `None`).
//! * [`DisplayDevice::mode`] / [`DisplayDevice::framebuffer`] — mode info and the scanout
//!   framebuffer: pages ([`Framebuffer::page`], [`Framebuffer::page_count`]) that can be mapped
//!   into the compositor as a shared memory object, and that the kernel sees linearly
//!   ([`Framebuffer::as_ptr`]). They are one physically contiguous run, except that virtio-gpu
//!   pieces a framebuffer together from several runs ([`Framebuffer::new_pieced`],
//!   [`Framebuffer::runs`]) when fragmented free memory has no run large enough: a mode change
//!   must not fail while plenty of memory is free. ramfb needs one run (fw_cfg takes one
//!   address); a firmware framebuffer is wherever the firmware put it.
//! * [`DisplayDevice::present`] — push damage rectangles to the screen. Returns once the
//!   commands are queued (it only waits if two earlier presents are still in flight); completion
//!   is reported by [`DisplayDevice::presented_seq`] and the observer.
//! * Hardware cursor: [`DisplayDevice::set_cursor`] (64x64 ARGB image + hotspot),
//!   [`DisplayDevice::move_cursor`] (no recomposition, no wait).
//!
//! Pixels are `u32` `0xAARRGGBB` (little-endian B,G,R,A bytes). The scanout ignores alpha.
//!
//! Drivers, in order of preference ([`init`], late-init stage `display`, after virtio): virtio-gpu
//! (registers itself while virtio devices are probed), the Amlogic VPU taking over the picture its
//! boot loader left ([`super::meson_vpu`], page flips; it declines to `simplefb` when anything does
//! not fit), a firmware `simple-framebuffer` from the device tree, a framebuffer from the
//! Raspberry Pi firmware's mailbox ([`super::bcm2835_fb`]), QEMU `ramfb` (through fw_cfg), else
//! headless. `display=virtio|meson|simplefb|bcm2835|ramfb|none` on the kernel command line forces
//! one (or none; `meson` still falls back to `simplefb`). Before all of them on a Raspberry Pi,
//! `spilcd=` takes a small panel on the header as the display ([`super::spi_lcd`]). The two
//! framebuffer drivers ([`super::lfb`]) have no hardware cursor
//! ([`DisplayDevice::has_hw_cursor`]) and the firmware one cannot change mode
//! ([`DisplayDevice::fixed_mode`]).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::mm::frame::{MAX_ORDER, PAGE_SIZE, PhysPages};
use crate::mm::{MapFlags, PhysAddr, VirtAddr, kernel_space, vm};
use crate::sync::{Once, SpinLock};
use crate::{bootargs, info, warn};

pub use super::observer::Observer;

/// A rectangle in pixels (`x`,`y` top-left; `w`,`h` size).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    /// Intersection with `[0, width) x [0, height)`; `None` if empty.
    pub fn clip(&self, width: u32, height: u32) -> Option<Rect> {
        let r = self.right().min(width);
        let b = self.bottom().min(height);
        (self.x < r && self.y < b).then(|| Rect::new(self.x, self.y, r - self.x, b - self.y))
    }

    /// Smallest rectangle containing both (an empty side is ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(
            x,
            y,
            self.right().max(o.right()) - x,
            self.bottom().max(o.bottom()) - y,
        )
    }

    pub const fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// `u32` `0xXXRRGGBB` little-endian (memory: B, G, R, X). virtio-gpu `B8G8R8X8_UNORM`.
    Xrgb8888,
    /// `u32` `0xAARRGGBB` premultiplied (memory: B, G, R, A). virtio-gpu `B8G8R8A8_UNORM`.
    Argb8888,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeInfo {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub format: PixelFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayError {
    InvalidArgument,
    NoMemory,
    /// The device rejected a command.
    Device,
    /// The device cannot do this (no hardware cursor, fixed mode).
    Unsupported,
    /// A video picture in memory of a kind the display's plane cannot read.
    WrongMemory,
}

/// Cursor images are `CURSOR_SIZE x CURSOR_SIZE` `0xAARRGGBB` premultiplied pixels.
pub const CURSOR_SIZE: u32 = 64;

/// Where a framebuffer's pages come from.
enum Backing {
    /// Allocated by the kernel as one run (virtio-gpu, ramfb), freed with the framebuffer.
    Owned(PhysPages),
    /// Allocated by the kernel in several runs because no single free run was large enough
    /// (virtio-gpu only: the device takes a list of entries).
    Pieced(Pieced),
    /// Set up by firmware (`simple-framebuffer`): never freed. `va` is the kernel mapping
    /// (the direct map when the pages are RAM, else a write-combining vmap mapping).
    Fixed {
        pa: PhysAddr,
        count: usize,
        va: usize,
        uncached: bool,
    },
}

/// Most runs a pieced framebuffer may have (one page of virtio-gpu backing entries).
pub const MAX_RUNS: usize = PAGE_SIZE / 16;
/// Largest framebuffer, in pages (what one buddy block could hold before framebuffers could
/// be pieced; also the size of a kernel view slot).
const MAX_FB_PAGES: usize = 1 << MAX_ORDER;

/// Kernel view slots for pieced framebuffers: `MAX_FB_PAGES` pages of the vmap window each
/// (plus a guard page), reused once their framebuffer is gone, so mode changes neither use up
/// kernel address space nor pile up page tables (a slot keeps its tables for the next user).
static VIEW_SLOTS: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());

/// The runs of a pieced framebuffer, mapped in order at `va` for the kernel.
struct Pieced {
    view: View,
    /// `(index of the run's first page in the framebuffer, run)`, in page order.
    runs: Vec<(usize, PhysPages)>,
}

/// A kernel view slot; dropped (unmapped, TLBs invalidated) before the runs are freed:
/// `Pieced` declares it first.
struct View {
    va: usize,
}

impl View {
    fn new() -> Option<Self> {
        let va = VIEW_SLOTS.lock().pop();
        let va = va.or_else(|| Some(vm::vmap_reserve(MAX_FB_PAGES * PAGE_SIZE)?.as_usize()))?;
        Some(Self { va })
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let va = VirtAddr::new(self.va);
        let _ = kernel_space().unmap(va, MAX_FB_PAGES * PAGE_SIZE, |_, _| {});
        let mut slots = VIEW_SLOTS.lock();
        // Without room to record it the slot is lost (address space only).
        if slots.try_reserve(1).is_ok() {
            slots.push(self.va);
        }
    }
}

impl Pieced {
    /// Maps `runs` (at least two, `(first page, run)` in page order) into a kernel view slot.
    fn map(runs: Vec<(usize, PhysPages)>) -> Option<Self> {
        let view = View::new()?;
        let mut ks = kernel_space();
        for (first, run) in &runs {
            let va = VirtAddr::new(view.va + first * PAGE_SIZE);
            ks.map(va, run.pa(), run.len(), MapFlags::RW).ok()?;
        }
        drop(ks);
        Some(Self { view, runs })
    }

    fn page(&self, idx: usize) -> PhysAddr {
        let i = self.runs.partition_point(|(first, _)| *first <= idx) - 1;
        let (first, run) = &self.runs[i];
        run.pa().add((idx - first) * PAGE_SIZE)
    }
}

/// `pages` zeroed pages in at most [`MAX_RUNS`] runs, `(first page, run)` in page order: one
/// run when free memory has one that long, else the longest runs available.
fn zeroed_runs(pages: usize) -> Option<Vec<(usize, PhysPages)>> {
    let mut runs: Vec<(usize, PhysPages)> = Vec::new();
    let mut have = 0;
    while have < pages {
        if runs.len() == MAX_RUNS {
            return None;
        }
        let run = PhysPages::zeroed_upto(pages - have)?;
        let n = run.count();
        runs.try_reserve(1).ok()?;
        runs.push((have, run));
        have += n;
    }
    Some(runs)
}

/// A scanout framebuffer: page aligned, `mode.stride * mode.height` bytes (rounded up to whole
/// pages), physically contiguous unless made by [`Framebuffer::new_pieced`]. The kernel sees it
/// linearly at [`as_ptr`](Self::as_ptr) either way. Kept alive by `Arc`: after a mode change the
/// old buffer lives on until its last user (e.g. a userspace mapping) drops it.
pub struct Framebuffer {
    backing: Backing,
    mode: ModeInfo,
}

impl Framebuffer {
    fn alloc(width: u32, height: u32, format: PixelFormat, pieces: bool) -> Option<Self> {
        let stride = width.checked_mul(4)?;
        let bytes = (stride as usize).checked_mul(height as usize)?;
        let pages = bytes.div_ceil(PAGE_SIZE).max(1);
        if pages > MAX_FB_PAGES {
            return None;
        }
        let backing = if pieces {
            let mut runs = zeroed_runs(pages)?;
            if runs.len() == 1 {
                Backing::Owned(runs.pop()?.1)
            } else {
                Backing::Pieced(Pieced::map(runs)?)
            }
        } else {
            Backing::Owned(PhysPages::zeroed(pages)?)
        };
        Some(Self {
            backing,
            mode: ModeInfo {
                width,
                height,
                stride,
                format,
            },
        })
    }

    /// Zeroed, physically contiguous framebuffer for `width x height` 32-bit pixels.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Option<Self> {
        Self::alloc(width, height, format, false)
    }

    /// [`new`](Self::new) below the machine's DMA limit (`mm::dma`): for a display engine that
    /// reads it (the Pi 4's HVS reaches only the first GiB).
    pub fn new_dma(width: u32, height: u32, format: PixelFormat) -> Option<Self> {
        let stride = width.checked_mul(4)?;
        let bytes = (stride as usize).checked_mul(height as usize)?;
        let pages = bytes.div_ceil(PAGE_SIZE).max(1);
        if pages > MAX_FB_PAGES {
            return None;
        }
        Some(Self {
            backing: Backing::Owned(PhysPages::zeroed_dma(pages)?),
            mode: ModeInfo {
                width,
                height,
                stride,
                format,
            },
        })
    }

    /// Like [`new`](Self::new), but when free memory has no run large enough the buffer is
    /// made of up to [`MAX_RUNS`] runs ([`runs`](Self::runs)): for devices that take a list of
    /// entries, so a mode change does not fail while plenty of memory is free.
    pub fn new_pieced(width: u32, height: u32, format: PixelFormat) -> Option<Self> {
        Self::alloc(width, height, format, true)
    }

    /// A framebuffer the firmware set up at `pa` (page aligned, `mode.stride * mode.height`
    /// bytes). RAM is reached through the direct map (the range must be excluded from the frame
    /// allocator, which `mm::init` does for `simple-framebuffer` nodes); anything else is
    /// mapped write-combining (normal non-cacheable).
    pub fn firmware(pa: u64, mode: ModeInfo, in_ram: bool) -> Result<Self, DisplayError> {
        let bytes = mode.stride as usize * mode.height as usize;
        if !(pa as usize).is_multiple_of(PAGE_SIZE) || bytes == 0 {
            return Err(DisplayError::InvalidArgument);
        }
        let count = bytes.div_ceil(PAGE_SIZE);
        let pa = PhysAddr::new(pa as usize);
        let va = if in_ram {
            pa.to_virt().as_usize()
        } else {
            let va = vm::vmap_reserve(count * PAGE_SIZE).ok_or(DisplayError::NoMemory)?;
            kernel_space()
                .map(va, pa, count * PAGE_SIZE, MapFlags::RW | MapFlags::UNCACHED)
                .map_err(|_| DisplayError::NoMemory)?;
            va.as_usize()
        };
        Ok(Self {
            backing: Backing::Fixed {
                pa,
                count,
                va,
                uncached: !in_ram,
            },
            mode,
        })
    }

    pub fn mode(&self) -> ModeInfo {
        self.mode
    }

    /// Physical address of the first pixel (page aligned).
    pub fn phys_base(&self) -> PhysAddr {
        self.page(0)
    }

    /// Number of 4 KiB pages backing the framebuffer.
    pub fn page_count(&self) -> usize {
        match &self.backing {
            Backing::Owned(p) => p.count(),
            Backing::Pieced(p) => p.runs.iter().map(|(_, r)| r.count()).sum(),
            Backing::Fixed { count, .. } => *count,
        }
    }

    /// Physical address of page `idx` (`idx < page_count()`).
    pub fn page(&self, idx: usize) -> PhysAddr {
        match &self.backing {
            Backing::Owned(p) => p.pa().add(idx * PAGE_SIZE),
            Backing::Pieced(p) => p.page(idx),
            Backing::Fixed { pa, .. } => pa.add(idx * PAGE_SIZE),
        }
    }

    /// The physically contiguous runs of pages, in order: `(first page, pages)`. One run
    /// unless the framebuffer was pieced together.
    pub fn runs(&self) -> impl Iterator<Item = (PhysAddr, usize)> + '_ {
        let (one, many) = match &self.backing {
            Backing::Pieced(p) => (None, p.runs.as_slice()),
            _ => (Some((self.page(0), self.page_count())), &[][..]),
        };
        one.into_iter()
            .chain(many.iter().map(|(_, r)| (r.pa(), r.count())))
    }

    /// The pages are not RAM and must be mapped non-cacheable everywhere.
    pub fn uncached(&self) -> bool {
        matches!(self.backing, Backing::Fixed { uncached: true, .. })
    }

    /// Bytes of pixel data (`stride * height`).
    pub fn size_bytes(&self) -> usize {
        self.mode.stride as usize * self.mode.height as usize
    }

    /// Kernel virtual address of the first pixel (the direct map, or the kernel view of a
    /// pieced or non-RAM framebuffer); all `page_count` pages follow linearly.
    pub fn as_ptr(&self) -> *mut u32 {
        match &self.backing {
            Backing::Owned(p) => p.as_mut_ptr() as *mut u32,
            Backing::Pieced(p) => p.view.va as *mut u32,
            Backing::Fixed { va, .. } => *va as *mut u32,
        }
    }

    /// The pixels as a mutable slice (`stride / 4` pixels per row).
    ///
    /// # Safety
    /// The framebuffer is shared memory: the caller must be the only one creating a reference
    /// to these pixels for the lifetime of the slice (other writers — the device reading it, a
    /// userspace mapping — are fine as long as no other Rust reference aliases it).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn pixels_mut(&self) -> &mut [u32] {
        // SAFETY: the pages are owned by `self`, mapped linearly at `as_ptr` and at least
        // `size_bytes` long; exclusivity is the caller's contract.
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr(), self.size_bytes() / 4) }
    }

    /// Fills `r` (clipped) with `color`.
    pub fn fill_rect(&self, r: Rect, color: u32) {
        let Some(r) = r.clip(self.mode.width, self.mode.height) else {
            return;
        };
        let pitch = (self.mode.stride / 4) as usize;
        for y in r.y..r.bottom() {
            let row = y as usize * pitch;
            for x in r.x..r.right() {
                // SAFETY: (x, y) is inside the clipped mode, so the offset is inside the pages.
                unsafe { self.as_ptr().add(row + x as usize).write_volatile(color) };
            }
        }
    }

    /// Sets one pixel (ignored outside the framebuffer).
    pub fn put(&self, x: u32, y: u32, color: u32) {
        if x < self.mode.width && y < self.mode.height {
            let off = y as usize * (self.mode.stride / 4) as usize + x as usize;
            // SAFETY: bounds checked above.
            unsafe { self.as_ptr().add(off).write_volatile(color) };
        }
    }
}

/// Physically contiguous memory holding a picture: `size` bytes at `base`, kept alive by
/// `owner` (a VMO, or the driver's own pages) for as long as the picture is held.
#[derive(Clone)]
pub struct ContiguousMemory {
    pub base: PhysAddr,
    pub size: usize,
    pub owner: Arc<dyn core::any::Any + Send + Sync>,
}

/// The memory behind a video picture: what each display's video plane can read.
#[derive(Clone)]
pub enum PictureMemory {
    /// Memory given to the Raspberry Pi's firmware (`VC_BUFFER`): the HVS reads it by bus
    /// address.
    Vc(Arc<crate::drivers::vcsm::VcBuffer>),
    /// Physically contiguous RAM (the Amlogic VPU reads it through canvas entries).
    Contiguous(ContiguousMemory),
}

/// Which [`PictureMemory`] a display takes (`DisplayInfo::video_caps`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    Vc,
    Contiguous,
}

impl PictureMemory {
    pub fn kind(&self) -> MemoryKind {
        match self {
            PictureMemory::Vc(_) => MemoryKind::Vc,
            PictureMemory::Contiguous(_) => MemoryKind::Contiguous,
        }
    }

    /// Bytes the picture's planes may span.
    pub fn size(&self) -> usize {
        match self {
            PictureMemory::Vc(b) => b.size(),
            PictureMemory::Contiguous(c) => c.size,
        }
    }

    /// The firmware buffer, if that is the kind.
    pub fn vc(&self) -> Option<&crate::drivers::vcsm::VcBuffer> {
        match self {
            PictureMemory::Vc(b) => Some(b),
            PictureMemory::Contiguous(_) => None,
        }
    }

    /// The contiguous memory, if that is the kind.
    pub fn contiguous(&self) -> Option<&ContiguousMemory> {
        match self {
            PictureMemory::Contiguous(c) => Some(c),
            PictureMemory::Vc(_) => None,
        }
    }
}

/// A picture for a video plane (YUV video, or the ARGB snapshot of an animating window),
/// checked against its buffer and the screen.
#[derive(Clone)]
pub struct VideoPicture {
    /// The memory (kept alive while shown).
    pub buffer: PictureMemory,
    /// `vibe_abi::display::VIDEO_I420`, `VIDEO_NV12`, `VIDEO_SAND8`, `VIDEO_SAND10` or
    /// `VIDEO_ARGB`.
    pub format: u32,
    pub bt709: bool,
    /// One premultiplied ARGB plane (`offsets[0]`, `pitches[0]`; `format` is `VIDEO_ARGB`),
    /// else YUV (I420, NV12 or SAND).
    pub argb: bool,
    /// SAND (0: not; else the bit depth, 8 or 10): columns of `pitches[0]` rows, luma rows
    /// from `offsets[0]`, chroma rows from `offsets[1]`.
    pub sand: u8,
    /// Over the framebuffer (an animating window), else under it.
    pub above: bool,
    /// The plane's own opacity, multiplied with its per-pixel alpha (255: as drawn).
    pub alpha: u8,
    /// Picture size; the planes' byte offsets in the buffer and their pitches (Y, U, V for
    /// I420; Y, CbCr and a zero entry for NV12; one plane for ARGB).
    pub width: u32,
    pub height: u32,
    pub offsets: [u32; 3],
    pub pitches: [u32; 3],
    /// Shown part of the picture, and where on screen (inside the mode).
    pub src: Rect,
    pub dst: Rect,
}

/// A display device (implemented by virtio-gpu and the linear framebuffers in `lfb`).
pub trait DisplayDevice: Send + Sync {
    /// Driver name for logs (`virtio-gpu`, `simplefb`, `ramfb`).
    fn name(&self) -> &'static str;

    /// The device composes a hardware cursor (otherwise cursor images fail with
    /// [`DisplayError::Unsupported`] and moves only record the position).
    fn has_hw_cursor(&self) -> bool {
        true
    }

    /// The mode cannot be changed ([`set_mode`](Self::set_mode) fails with
    /// [`DisplayError::Unsupported`]).
    fn fixed_mode(&self) -> bool {
        false
    }

    /// The framebuffer is scanned out directly: presents complete before they return.
    fn direct_scanout(&self) -> bool {
        false
    }

    /// Presents complete at a vertical sync of a real display, which refreshes at this rate
    /// (millihertz, as measured where the driver can): `vibe_abi::display::FLAG_VSYNC`, and the
    /// rate reported to userspace instead of the 60 Hz hint. `None` (the default): no vertical
    /// sync to pace by (virtio-gpu, plain framebuffers, a driver that gave up on its interrupt).
    fn vsync_refresh_mhz(&self) -> Option<u32> {
        None
    }

    /// Current mode of the framebuffer.
    fn mode(&self) -> ModeInfo;

    /// The scanout framebuffer currently on screen.
    fn framebuffer(&self) -> Arc<Framebuffer>;

    /// Copies `damage` (clipped to the mode; empty rects ignored) from the framebuffer to the
    /// screen. Commands for all rectangles are queued together with a single device
    /// notification; returns the sequence number of this present once queued. Blocks only
    /// while the two previous presents are still in flight (back-pressure).
    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError>;

    /// Sequence number of the last present the device has completed (0 = none).
    fn presented_seq(&self) -> u64;

    /// Waits until every queued present has completed.
    fn wait_presented(&self);

    /// Defines the cursor image (`CURSOR_SIZE^2` pixels, row-major) with its hotspot, and
    /// shows it.
    fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<(), DisplayError>;

    fn hide_cursor(&self) -> Result<(), DisplayError>;

    /// Moves the cursor hotspot to `(x, y)` in screen pixels. Never blocks and never fails for
    /// lack of queue space: if the device lags behind, moves are coalesced (latest wins).
    /// IRQ-safe.
    fn move_cursor(&self, x: u32, y: u32) -> Result<(), DisplayError>;

    /// The modes [`set_mode`](Self::set_mode) takes, when the device has a list (a monitor
    /// behind firmware: what it and the link support). Empty: any size within the limits.
    fn modes(&self) -> Vec<vibe_abi::DisplayMode> {
        Vec::new()
    }

    /// Switches to a new framebuffer of `width x height` (the old `Arc<Framebuffer>` stays
    /// valid until dropped).
    fn set_mode(&self, width: u32, height: u32) -> Result<ModeInfo, DisplayError>;

    /// Mode the host would like (e.g. after the window was resized), if it differs from the
    /// current one.
    fn preferred_mode(&self) -> Option<(u32, u32)>;

    /// Called (possibly from IRQ context) when a present completes or the host's preferred
    /// mode changes.
    fn set_observer(&self, obs: Option<Observer>);

    /// The device has a video plane ([`set_video`](Self::set_video)).
    fn has_video_plane(&self) -> bool {
        false
    }

    /// The formats [`set_video`](Self::set_video) takes: bit `f` for
    /// `vibe_abi::display::VIDEO_*` format `f` (`video_format_bit`).
    fn video_formats(&self) -> u32 {
        0
    }

    /// The picture memory [`set_video`](Self::set_video) takes (meaningful with
    /// [`has_video_plane`](Self::has_video_plane)).
    fn video_memory(&self) -> MemoryKind {
        MemoryKind::Vc
    }

    /// Shows `pics` (bottom to top) on video planes under the framebuffer (which then blends
    /// with per-pixel alpha); empty removes them. Takes effect at the next frame. Returns how
    /// many are shown (the topmost ones the hardware has room for). Pictures in another
    /// memory kind than [`video_memory`](Self::video_memory) or another format than
    /// [`video_formats`](Self::video_formats) are refused (`WrongMemory`, `InvalidArgument`).
    fn set_video(&self, pics: Vec<VideoPicture>) -> Result<usize, DisplayError> {
        let _ = pics;
        Err(DisplayError::Unsupported)
    }

    /// True while a host mode-change event has not been consumed by
    /// [`preferred_mode`](Self::preferred_mode). Lock-free, IRQ-safe (for observers).
    fn mode_event_pending(&self) -> bool {
        false
    }
}

static PRIMARY: Once<&'static dyn DisplayDevice> = Once::new();
/// The most displays the kernel keeps: the primary and up to three more outputs.
pub const MAX_DISPLAYS: usize = 4;
/// Displays after the primary (a second HDMI port, more virtio-gpu scanouts), in order.
static EXTRA: SpinLock<Vec<&'static dyn DisplayDevice>> = SpinLock::new(Vec::new());
/// `width << 32 | height` of the primary display, readable from IRQ context.
static SCREEN: AtomicU64 = AtomicU64::new(0);

/// Installs the primary display (first one wins).
pub fn register(d: &'static dyn DisplayDevice) -> bool {
    let ok = PRIMARY.set(d).is_ok();
    if ok {
        update_screen_size(d.mode());
    }
    ok
}

/// The primary display, or `None` on a headless machine.
pub fn get() -> Option<&'static dyn DisplayDevice> {
    PRIMARY.get().copied()
}

/// Installs another display after the primary (the primary itself if there is none yet).
/// `false` when [`MAX_DISPLAYS`] are already registered.
pub fn register_extra(d: &'static dyn DisplayDevice) -> bool {
    if get().is_none() {
        return register(d);
    }
    let mut e = EXTRA.lock();
    if e.len() + 1 >= MAX_DISPLAYS {
        return false;
    }
    e.push(d);
    true
}

/// Display `i`: 0 is the primary ([`get`]), then the others in registration order.
pub fn get_nth(i: usize) -> Option<&'static dyn DisplayDevice> {
    match i {
        0 => get(),
        _ => EXTRA.lock().get(i - 1).copied(),
    }
}

/// How many displays there are (0 when headless).
pub fn count() -> usize {
    get().map_or(0, |_| 1 + EXTRA.lock().len())
}

/// Size of the primary display in pixels (lock-free, IRQ-safe).
pub fn screen_size() -> Option<(u32, u32)> {
    match SCREEN.load(Ordering::Relaxed) {
        0 => None,
        v => Some(((v >> 32) as u32, v as u32)),
    }
}

pub(crate) fn update_screen_size(m: ModeInfo) {
    SCREEN.store((m.width as u64) << 32 | m.height as u64, Ordering::Relaxed);
}

/// Display drivers `display=` may name.
const KINDS: [&str; 6] = ["virtio", "meson", "simplefb", "bcm2835", "ramfb", "none"];

/// May the driver of kind `kind` (`virtio`, `simplefb`, `ramfb`) take the display? Yes unless
/// `display=` names another (an unknown value is ignored, with a warning from [`init`]).
pub fn wanted(kind: &str) -> bool {
    match bootargs::value("display") {
        Some(k) if KINDS.contains(&k) => k == kind,
        _ => true,
    }
}

/// Late-init stage `display` (after `virtio`, which registers virtio-gpu): falls back to a
/// firmware framebuffer, then to ramfb; logs the result. Headless is fine: the system still
/// boots to the serial shell.
pub fn init() {
    if let Some(k) = bootargs::value("display")
        && !KINDS.contains(&k)
    {
        warn!(
            "display: unknown display={} ignored (virtio, meson, simplefb, bcm2835, ramfb or none)",
            k
        );
    }
    // A panel on the Pi's header that `spilcd=` names is the display: HDMI is then not probed.
    if get().is_none() {
        super::spi_lcd::probe();
    }
    if get().is_none() && wanted("meson") {
        super::meson_vpu::probe();
    }
    // `display=meson` that declined keeps today's picture: never less than the plain driver.
    if get().is_none() && (wanted("simplefb") || bootargs::value("display") == Some("meson")) {
        super::lfb::probe_simplefb();
    }
    if get().is_none() && wanted("bcm2835") {
        super::bcm2835_fb::probe();
    }
    if get().is_none() && wanted("ramfb") {
        super::lfb::probe_ramfb();
    }
    for i in 1..count() {
        if let Some(d) = get_nth(i) {
            let m = d.mode();
            info!("display {}: {} {}x{}", i, d.name(), m.width, m.height);
        }
    }
    match get() {
        Some(d) => {
            let m = d.mode();
            info!(
                "display: {} {}x{} (stride {}){}{}",
                d.name(),
                m.width,
                m.height,
                m.stride,
                if d.has_hw_cursor() {
                    ""
                } else {
                    ", no hardware cursor"
                },
                if d.fixed_mode() { ", fixed mode" } else { "" }
            );
        }
        None => info!("display: none, headless"),
    }
    #[cfg(feature = "selftest")]
    super::gfxdemo::display_ready();
}
