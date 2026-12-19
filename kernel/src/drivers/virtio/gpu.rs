//! virtio-gpu, 2D subset: scanouts backed by guest framebuffers, damage-rectangle presents
//! and a hardware cursor on each.
//!
//! Every enabled scanout (QEMU `max_outputs`, at most [`MAX_OUTPUTS`]) is a display of its own
//! ([`GpuOutput`]): the first is the primary (`display::register`), the others follow
//! (`display::register_extra`). They share the device's two queues and the `ctrl` lock; each
//! has its own framebuffer resource, present batches, pacing and cursor. `gpuoutputs=N` uses
//! the first N scanouts even when the host has not enabled them (a headless QEMU enables only
//! the first).
//!
//! Control queue commands are serialised by `ctrl` (a sleeping mutex). Synchronous commands
//! (resource setup, cursor image upload) wait for their response; presents are asynchronous:
//! the TRANSFER_TO_HOST_2D + RESOURCE_FLUSH pairs for all damage rectangles go into one of two
//! preallocated command buffers, are published together, notified once, and complete with a
//! single interrupt (`defer_irq_to_last`). `present` only sleeps when it needs a command buffer
//! whose previous present is still in flight.
//!
//! QEMU's control queue has only 64 entries, so commands use indirect descriptors (one ring
//! entry each) when offered, and every control-queue user (they all hold `ctrl`) makes room by
//! reclaiming its own in-flight batches rather than by waiting for space it holds itself.
//!
//! The cursor queue is fire-and-forget: commands are tiny, the device never answers them, so its
//! interrupts are disabled and used slots are reclaimed lazily on the next cursor command.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::drivers::display::{
    self, CURSOR_SIZE, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect,
};
use crate::drivers::observer::{Observer, ObserverSlot};
use crate::mm::{PAGE_SIZE, PhysAddr};
use crate::sync::{Mutex, Once, SpinLock};
use crate::{info, warn};

use super::dma::DmaBuf;
use super::mmio::{INT_CONFIG_CHANGE, feature};
use super::{
    Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, leak, register_irq,
};

pub const DRIVER: Driver = Driver {
    device_id: device_id::GPU,
    name: "virtio-gpu",
    probe,
};

mod cmd {
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    pub const RESOURCE_UNREF: u32 = 0x0102;
    pub const SET_SCANOUT: u32 = 0x0103;
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    pub const UPDATE_CURSOR: u32 = 0x0300;
    pub const MOVE_CURSOR: u32 = 0x0301;
    pub const RESP_OK_NODATA: u32 = 0x1100;
    pub const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
}

const FORMAT_B8G8R8A8: u32 = 1;
const FORMAT_B8G8R8X8: u32 = 2;

const CFG_EVENTS_READ: usize = 0;
const CFG_EVENTS_CLEAR: usize = 4;
const CFG_NUM_SCANOUTS: usize = 8;
const EVENT_DISPLAY: u32 = 1;

/// `virtio_gpu_ctrl_hdr`.
const HDR: usize = 24;
/// Response area inside the synchronous command page.
const RESP_OFF: usize = 2048;
const DISPLAY_INFO_LEN: usize = HDR + 16 * 24;
/// `virtio_gpu_mem_entry`: address, length, padding.
const MEM_ENTRY: usize = 16;

/// Damage rectangles per present; more are merged into their bounding box.
pub const MAX_RECTS: usize = 16;
/// Bytes per rectangle in a batch buffer: transfer @0, resp @64, flush @128, resp @192,
/// indirect tables @224 and @256.
const SLOT: usize = 320;
const NBATCH: usize = 2;
const CURSOR_SLOT: usize = 64;
const CURSOR_BYTES: usize = (CURSOR_SIZE * CURSOR_SIZE * 4) as usize;

const DEFAULT_MODE: (u32, u32) = (1280, 800);

/// Scanouts used as displays, at most.
pub const MAX_OUTPUTS: usize = display::MAX_DISPLAYS;

struct Batch {
    buf: DmaBuf,
    heads: Vec<u16>,
    seq: u64,
}

/// One scanout's state under `ctrl`.
struct OutCtrl {
    batches: [Batch; NBATCH],
    next: usize,
    fb: Arc<Framebuffer>,
    fb_res: u32,
    cursor_res: u32,
    cursor_img: DmaBuf,
    seq: u64,
}

struct Ctrl {
    cmd: DmaBuf,
    /// `virtio_gpu_mem_entry` list of a RESOURCE_ATTACH_BACKING (`display::MAX_RUNS` fit).
    entries: DmaBuf,
    next_res: u32,
    outs: Vec<OutCtrl>,
}

#[derive(Clone, Copy)]
struct CursorCmd {
    ty: u32,
    scanout: u32,
    x: u32,
    y: u32,
    res: u32,
    hot: (u32, u32),
}

/// The cursor queue (shared) and each scanout's cursor.
struct Cursor {
    buf: DmaBuf,
    /// Bit i set = command slot i free.
    free: u64,
    pos: [(u32, u32, bool); MAX_OUTPUTS],
    pending: [Option<CursorCmd>; MAX_OUTPUTS],
}

/// One scanout's state outside `ctrl` (read from IRQ context and lock-free paths).
struct Out {
    scanout: u32,
    cursor_res: AtomicU32,
    fb: SpinLock<Arc<Framebuffer>>,
    /// `(seq, last head)` of each in-flight batch (seq 0 = slot empty), for IRQ-side tracking.
    inflight: SpinLock<[(u64, u16); NBATCH]>,
    presented: AtomicU64,
    mode_event: AtomicBool,
    preferred: AtomicU64,
    observer: ObserverSlot,
}

pub struct VirtioGpu {
    t: Transport,
    ctrlq: Virtqueue,
    cursorq: Virtqueue,
    ctrl: Mutex<Ctrl>,
    cursor: SpinLock<Cursor>,
    outs: Vec<Out>,
    indirect: bool,
    max_rects: usize,
    /// Commands the device answered with an error.
    errors: AtomicU64,
}

/// One scanout as a display.
pub struct GpuOutput {
    gpu: &'static VirtioGpu,
    i: usize,
}

static GPU: Once<&'static VirtioGpu> = Once::new();

/// The virtio-gpu device (for diagnostics; everything else goes through `display::get()`).
pub fn device() -> Option<&'static VirtioGpu> {
    GPU.get().copied()
}

fn hdr(b: &DmaBuf, off: usize, ty: u32) {
    b.write::<u32>(off, ty);
    b.write::<u32>(off + 4, 0); // flags
    b.write::<u64>(off + 8, 0); // fence id
    b.write::<u32>(off + 16, 0); // ctx id + ring idx + padding
    b.write::<u32>(off + 20, 0);
}

fn rect(b: &DmaBuf, off: usize, r: Rect) {
    b.write::<u32>(off, r.x);
    b.write::<u32>(off + 4, r.y);
    b.write::<u32>(off + 8, r.w);
    b.write::<u32>(off + 12, r.h);
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    if !display::wanted("virtio") {
        info!("virtio-gpu: not used (display= names another driver)");
        return Ok(());
    }
    t.negotiate(feature::RING_EVENT_IDX | feature::RING_INDIRECT_DESC)?;
    let scanouts = t.config_read32(CFG_NUM_SCANOUTS);
    let ctrlq = t.setup_queue(0, 256)?;
    let indirect = t.has_feature(feature::RING_INDIRECT_DESC);
    // Two batches of `max_rects` must fit besides one synchronous command (2 descriptors).
    let per_rect = if indirect { 2 } else { 4 };
    let max_rects = ((ctrlq.size() as usize - 2) / (2 * per_rect)).clamp(1, MAX_RECTS);
    let cursorq = t.setup_queue(1, 64)?;
    cursorq.disable_irq();
    let nslots = (cursorq.size() as usize).min(64);
    let no_mem = || VirtioError::NoMemory;
    // State for every scanout we may use (output i = scanout i); which are used is decided once
    // the device answers GET_DISPLAY_INFO, below.
    let avail = (scanouts as usize).clamp(1, MAX_OUTPUTS);
    let batch = || -> Result<Batch, VirtioError> {
        Ok(Batch {
            buf: DmaBuf::new(MAX_RECTS * SLOT).ok_or(no_mem())?,
            heads: Vec::with_capacity(2 * max_rects),
            seq: 0,
        })
    };
    let placeholder = Arc::new(Framebuffer::new(1, 1, PixelFormat::Xrgb8888).ok_or(no_mem())?);
    let mut outs_ctrl = Vec::with_capacity(avail);
    let mut outs = Vec::with_capacity(avail);
    for scanout in 0..avail as u32 {
        outs_ctrl.push(OutCtrl {
            batches: [batch()?, batch()?],
            next: 0,
            fb: placeholder.clone(),
            fb_res: 0,
            cursor_res: 0,
            cursor_img: DmaBuf::new(CURSOR_BYTES).ok_or(no_mem())?,
            seq: 0,
        });
        outs.push(Out {
            scanout,
            cursor_res: AtomicU32::new(0),
            fb: SpinLock::new(placeholder.clone()),
            inflight: SpinLock::new([(0, 0); NBATCH]),
            presented: AtomicU64::new(0),
            mode_event: AtomicBool::new(false),
            preferred: AtomicU64::new(0),
            observer: ObserverSlot::new(),
        });
    }
    let g = leak(VirtioGpu {
        ctrl: Mutex::new(Ctrl {
            cmd: DmaBuf::new(4096).ok_or(no_mem())?,
            entries: DmaBuf::new(display::MAX_RUNS * MEM_ENTRY).ok_or(no_mem())?,
            next_res: 1,
            outs: outs_ctrl,
        }),
        cursor: SpinLock::new(Cursor {
            buf: DmaBuf::new(nslots * CURSOR_SLOT).ok_or(no_mem())?,
            free: if nslots == 64 {
                u64::MAX
            } else {
                (1u64 << nslots) - 1
            },
            pos: [(0, 0, false); MAX_OUTPUTS],
            pending: [None; MAX_OUTPUTS],
        }),
        outs,
        errors: AtomicU64::new(0),
        indirect,
        max_rects,
        t,
        ctrlq,
        cursorq,
    });
    register_irq(&g.t, gpu_irq, g)?;
    g.t.driver_ok();
    let _ = GPU.set(g);
    // The enabled scanouts (the first always), or the first `gpuoutputs=N`.
    let forced = crate::bootargs::value("gpuoutputs")
        .and_then(|v| v.parse::<usize>().ok())
        .map(|n| n.clamp(1, avail));
    let modes: Vec<Option<(u32, u32)>> = {
        let mut c = g.ctrl.lock();
        (0..avail as u32).map(|i| g.display_info(&mut c, i)).collect()
    };
    let chosen = modes.iter().enumerate().filter_map(|(i, m)| {
        let want = match forced {
            Some(n) => i < n,
            None => i == 0 || m.is_some(),
        };
        want.then(|| (i as u32, m.unwrap_or(DEFAULT_MODE)))
    });
    for (scanout, (w, h)) in chosen {
        let i = scanout as usize;
        g.setup(i, w, h).map_err(|_| VirtioError::DeviceError)?;
        let out = leak(GpuOutput { gpu: g, i });
        let m = out.mode();
        info!(
            "virtio-gpu: scanout {} {}x{} (stride {}, {} scanout(s), queues {}/{}), framebuffer {} KiB at {}",
            scanout,
            m.width,
            m.height,
            m.stride,
            scanouts,
            g.ctrlq.size(),
            g.cursorq.size(),
            out.framebuffer().page_count() * 4,
            out.framebuffer().phys_base()
        );
        let ok = if i == 0 {
            display::register(out)
        } else {
            display::register_extra(out)
        };
        if !ok {
            warn!("virtio-gpu: scanout {} not registered (too many displays)", scanout);
        }
    }
    Ok(())
}

fn gpu_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a leaked `VirtioGpu`.
    let g: &VirtioGpu = unsafe { irq_ctx(ctx) };
    let s = g.t.ack_interrupt();
    let mut notify = [false; MAX_OUTPUTS];
    if s & INT_CONFIG_CHANGE != 0 {
        let ev = g.t.config_read32(CFG_EVENTS_READ);
        if ev & EVENT_DISPLAY != 0 {
            g.t.config_write32(CFG_EVENTS_CLEAR, EVENT_DISPLAY);
            for (o, n) in g.outs.iter().zip(notify.iter_mut()) {
                o.mode_event.store(true, Ordering::Release);
                *n = true;
            }
        }
    }
    if g.ctrlq.complete_irq() > 0 {
        for (i, n) in notify.iter_mut().enumerate().take(g.outs.len()) {
            if g.track_presented(i) {
                *n = true;
            }
        }
    }
    g.cursor_irq();
    for (o, n) in g.outs.iter().zip(notify) {
        if n {
            o.observer.notify();
        }
    }
}

impl VirtioGpu {
    /// Initial setup of output `i`: mode, scanout framebuffer (presented once, black), cursor
    /// resource.
    fn setup(&self, i: usize, w: u32, h: u32) -> Result<(), DisplayError> {
        let mut c = self.ctrl.lock();
        let (fb, res) = self.create_scanout(&mut c, i, w, h)?;
        c.outs[i].fb = fb.clone();
        c.outs[i].fb_res = res;
        *self.outs[i].fb.lock() = fb;
        if i == 0 {
            display::update_screen_size(c.outs[0].fb.mode());
        }
        let cres = c.next_res;
        c.next_res += 1;
        self.create_resource(&mut c, cres, FORMAT_B8G8R8A8, CURSOR_SIZE, CURSOR_SIZE)?;
        let run = (c.outs[i].cursor_img.pa(0), CURSOR_BYTES);
        self.attach_backing(&mut c, cres, [run].into_iter())?;
        c.outs[i].cursor_res = cres;
        self.outs[i].cursor_res.store(cres, Ordering::Relaxed);
        drop(c);
        self.present(i, &[Rect::new(0, 0, w, h)])?;
        self.wait_presented(i);
        Ok(())
    }

    // --- synchronous control commands ------------------------------------------------------

    /// Sends the request at `c.cmd[0..req_len]`, waits, returns the response type.
    fn sync_cmd(&self, c: &mut Ctrl, req_len: usize, resp_len: usize) -> u32 {
        self.sync_cmd_entries(c, req_len, 0, resp_len)
    }

    /// Like [`sync_cmd`](Self::sync_cmd), the request continuing with `c.entries[0..entries_len]`
    /// (none if 0).
    fn sync_cmd_entries(
        &self,
        c: &mut Ctrl,
        req_len: usize,
        entries_len: usize,
        resp_len: usize,
    ) -> u32 {
        let req = Buf::out(c.cmd.pa(0), req_len as u32);
        let resp = Buf::inp(c.cmd.pa(RESP_OFF), resp_len as u32);
        let with = [req, Buf::out(c.entries.pa(0), entries_len as u32), resp];
        let bufs = if entries_len == 0 {
            &[req, resp][..]
        } else {
            &with[..]
        };
        c.cmd.write::<u32>(RESP_OFF, 0);
        self.make_room(c, bufs.len() as u16);
        match self.ctrlq.add(bufs, 0) {
            Ok(h) => {
                self.ctrlq.kick();
                self.ctrlq.wait(h);
                c.cmd.read::<u32>(RESP_OFF)
            }
            Err(_) => 0,
        }
    }

    /// Frees at least `n` control-queue descriptors by reclaiming in-flight presents of every
    /// output. Every descriptor in use belongs to one of them: synchronous commands complete
    /// before `ctrl` is released.
    fn make_room(&self, c: &mut Ctrl, n: u16) {
        for o in 0..c.outs.len() {
            for k in 0..NBATCH {
                if self.ctrlq.num_free() >= n {
                    return;
                }
                let bi = (c.outs[o].next + k) % NBATCH;
                self.reclaim(c, o, bi);
            }
        }
    }

    /// Publishes one command (request + response buffers) of a batch.
    fn add_cmd(&self, b: &Batch, table: usize, chain: &[Buf]) -> Option<u16> {
        if self.indirect {
            self.ctrlq.add_indirect(&b.buf, table, chain, 0).ok()
        } else {
            self.ctrlq.add(chain, 0).ok()
        }
    }

    /// Commands the device rejected since boot (should stay 0).
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn check(&self, what: &str, ty: u32) -> Result<(), DisplayError> {
        if ty == cmd::RESP_OK_NODATA {
            Ok(())
        } else {
            self.errors.fetch_add(1, Ordering::Relaxed);
            warn!("virtio-gpu: {} failed: response {:#x}", what, ty);
            Err(DisplayError::Device)
        }
    }

    /// Scanout `scanout`'s size if the host enabled it.
    fn display_info(&self, c: &mut Ctrl, scanout: u32) -> Option<(u32, u32)> {
        hdr(&c.cmd, 0, cmd::GET_DISPLAY_INFO);
        if self.sync_cmd(c, HDR, DISPLAY_INFO_LEN) != cmd::RESP_OK_DISPLAY_INFO {
            return None;
        }
        let p = RESP_OFF + HDR + scanout as usize * 24; // pmodes[scanout]
        let (w, h) = (c.cmd.read::<u32>(p + 8), c.cmd.read::<u32>(p + 12));
        let enabled = c.cmd.read::<u32>(p + 16) != 0;
        (enabled && w > 0 && h > 0).then_some((w, h))
    }

    fn create_resource(
        &self,
        c: &mut Ctrl,
        res: u32,
        fmt: u32,
        w: u32,
        h: u32,
    ) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::RESOURCE_CREATE_2D);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, fmt);
        c.cmd.write::<u32>(HDR + 8, w);
        c.cmd.write::<u32>(HDR + 12, h);
        self.check("RESOURCE_CREATE_2D", self.sync_cmd(c, HDR + 16, HDR))
    }

    /// Attaches the runs `(address, bytes)` (in order, at most `display::MAX_RUNS`) as the
    /// backing of `res`.
    fn attach_backing(
        &self,
        c: &mut Ctrl,
        res: u32,
        runs: impl Iterator<Item = (PhysAddr, usize)>,
    ) -> Result<(), DisplayError> {
        let mut n = 0;
        for (pa, len) in runs {
            if n == display::MAX_RUNS {
                return Err(DisplayError::InvalidArgument);
            }
            let e = n * MEM_ENTRY;
            c.entries.write::<u64>(e, pa.as_u64());
            c.entries.write::<u32>(e + 8, len as u32);
            c.entries.write::<u32>(e + 12, 0);
            n += 1;
        }
        hdr(&c.cmd, 0, cmd::RESOURCE_ATTACH_BACKING);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, n as u32);
        let ty = self.sync_cmd_entries(c, HDR + 8, n * MEM_ENTRY, HDR);
        self.check("RESOURCE_ATTACH_BACKING", ty)
    }

    fn set_scanout(&self, c: &mut Ctrl, scanout: u32, res: u32, r: Rect) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::SET_SCANOUT);
        rect(&c.cmd, HDR, r);
        c.cmd.write::<u32>(HDR + 16, scanout);
        c.cmd.write::<u32>(HDR + 20, res);
        self.check("SET_SCANOUT", self.sync_cmd(c, HDR + 24, HDR))
    }

    fn unref(&self, c: &mut Ctrl, res: u32) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::RESOURCE_UNREF);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, 0);
        self.check("RESOURCE_UNREF", self.sync_cmd(c, HDR + 8, HDR))
    }

    fn transfer_sync(
        &self,
        c: &mut Ctrl,
        res: u32,
        r: Rect,
        offset: u64,
    ) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::TRANSFER_TO_HOST_2D);
        rect(&c.cmd, HDR, r);
        c.cmd.write::<u64>(HDR + 16, offset);
        c.cmd.write::<u32>(HDR + 24, res);
        c.cmd.write::<u32>(HDR + 28, 0);
        self.check("TRANSFER_TO_HOST_2D", self.sync_cmd(c, HDR + 32, HDR))
    }

    /// New framebuffer + resource attached to output `i`'s scanout.
    fn create_scanout(
        &self,
        c: &mut Ctrl,
        i: usize,
        w: u32,
        h: u32,
    ) -> Result<(Arc<Framebuffer>, u32), DisplayError> {
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return Err(DisplayError::InvalidArgument);
        }
        let fb = Framebuffer::new_pieced(w, h, PixelFormat::Xrgb8888);
        let fb = Arc::new(fb.ok_or(DisplayError::NoMemory)?);
        let res = c.next_res;
        c.next_res += 1;
        self.create_resource(c, res, FORMAT_B8G8R8X8, w, h)?;
        // The device's backing is exactly the pixels: the last run is cut at `size_bytes`.
        let mut left = fb.size_bytes();
        let runs = fb.runs().map(|(pa, pages)| {
            let len = (pages * PAGE_SIZE).min(left);
            left -= len;
            (pa, len)
        });
        let scanout = self.outs[i].scanout;
        let r = self
            .attach_backing(c, res, runs)
            .and_then(|()| self.set_scanout(c, scanout, res, Rect::new(0, 0, w, h)));
        if let Err(e) = r {
            let _ = self.unref(c, res);
            return Err(e);
        }
        let n = fb.runs().count();
        if n > 1 {
            info!(
                "virtio-gpu: {}x{} framebuffer in {} runs (no free run of {} KiB)",
                w,
                h,
                n,
                fb.page_count() * PAGE_SIZE / 1024
            );
        }
        Ok((fb, res))
    }

    // --- presents --------------------------------------------------------------------------

    /// Waits for output `o`'s batch `bi` (if in flight), checks its responses and frees its
    /// descriptors.
    fn reclaim(&self, c: &mut Ctrl, o: usize, bi: usize) {
        let Some(&last) = c.outs[o].batches[bi].heads.last() else {
            return;
        };
        self.ctrlq.wait_done(last);
        let out = &self.outs[o];
        let advanced = {
            let mut inf = out.inflight.lock();
            inf[bi] = (0, 0);
            let seq = c.outs[o].batches[bi].seq;
            out.presented.fetch_max(seq, Ordering::AcqRel) < seq
        };
        let mut errors = 0;
        let b = &mut c.outs[o].batches[bi];
        for (i, &h) in b.heads.iter().enumerate() {
            self.ctrlq.wait(h);
            if b.buf.read::<u32>((i / 2) * SLOT + 64 + (i % 2) * 128) != cmd::RESP_OK_NODATA {
                errors += 1;
            }
        }
        b.heads.clear();
        if errors > 0 && self.errors.fetch_add(errors, Ordering::Relaxed) == 0 {
            warn!(
                "virtio-gpu: present rejected by the device ({} commands)",
                errors
            );
        }
        if advanced {
            out.observer.notify();
        }
    }

    /// IRQ side: advances output `o`'s `presented` for batches whose last command completed.
    fn track_presented(&self, o: usize) -> bool {
        let out = &self.outs[o];
        let mut adv = false;
        let mut inf = out.inflight.lock();
        for e in inf.iter_mut() {
            if e.0 != 0 && self.ctrlq.is_done(e.1) {
                adv |= out.presented.fetch_max(e.0, Ordering::AcqRel) < e.0;
                *e = (0, 0);
            }
        }
        adv
    }

    fn present(&self, o: usize, damage: &[Rect]) -> Result<u64, DisplayError> {
        let mut c = self.ctrl.lock();
        let m = c.outs[o].fb.mode();
        let mut rects = [Rect::default(); MAX_RECTS];
        let max = self.max_rects;
        let mut n = 0;
        for r in damage.iter().filter_map(|r| r.clip(m.width, m.height)) {
            if n < max {
                rects[n] = r;
                n += 1;
            } else {
                rects[max - 1] = rects[max - 1].union(&r);
            }
        }
        if n == 0 {
            return Ok(c.outs[o].seq);
        }
        let bi = c.outs[o].next;
        c.outs[o].next = (bi + 1) % NBATCH;
        self.reclaim(&mut c, o, bi);
        let per_cmd = if self.indirect { 1 } else { 2 };
        self.make_room(&mut c, (2 * n * per_cmd) as u16);
        c.outs[o].seq += 1;
        let (seq, res) = (c.outs[o].seq, c.outs[o].fb_res);
        let b = &mut c.outs[o].batches[bi];
        b.seq = seq;
        for (i, r) in rects[..n].iter().enumerate() {
            let base = i * SLOT;
            let t = &b.buf;
            hdr(t, base, cmd::TRANSFER_TO_HOST_2D);
            rect(t, base + HDR, *r);
            t.write::<u64>(
                base + HDR + 16,
                r.y as u64 * m.stride as u64 + r.x as u64 * 4,
            );
            t.write::<u32>(base + HDR + 24, res);
            t.write::<u32>(base + HDR + 28, 0);
            hdr(t, base + 128, cmd::RESOURCE_FLUSH);
            rect(t, base + 128 + HDR, *r);
            t.write::<u32>(base + 128 + HDR + 16, res);
            t.write::<u32>(base + 128 + HDR + 20, 0);
            let xfer = [Buf::out(t.pa(base), 56), Buf::inp(t.pa(base + 64), 24)];
            let flush = [
                Buf::out(t.pa(base + 128), 48),
                Buf::inp(t.pa(base + 192), 24),
            ];
            for (k, chain) in [&xfer, &flush].into_iter().enumerate() {
                let h = self
                    .add_cmd(b, base + 224 + 32 * k, chain)
                    .ok_or(DisplayError::Device)?;
                b.heads.push(h);
            }
        }
        let last = *b.heads.last().unwrap_or(&0);
        self.outs[o].inflight.lock()[bi] = (seq, last);
        self.ctrlq.defer_irq_to_last();
        self.ctrlq.kick();
        Ok(seq)
    }

    fn wait_presented(&self, o: usize) {
        let mut c = self.ctrl.lock();
        // Oldest first.
        let first = c.outs[o].next;
        for k in 0..NBATCH {
            self.reclaim(&mut c, o, (first + k) % NBATCH);
        }
    }

    /// Queues a cursor command without ever blocking. When all command slots are in flight
    /// (the device drains the cursor queue asynchronously), the command is kept as the output's
    /// `pending` one, coalesced with later ones (a move updates a pending update's position; an
    /// update replaces anything pending), and the cursor-queue interrupt is armed to send it.
    fn cursor_cmd(&self, o: usize, mut cmd: CursorCmd) -> Result<(), DisplayError> {
        let mut cs = self.cursor.lock();
        cs.pos[o].0 = cmd.x;
        cs.pos[o].1 = cmd.y;
        if cmd.ty == cmd::UPDATE_CURSOR {
            cs.pos[o].2 = cmd.res != 0;
        }
        if let Some(p) = cs.pending[o].take()
            && p.ty == cmd::UPDATE_CURSOR
            && cmd.ty == cmd::MOVE_CURSOR
        {
            cmd = CursorCmd {
                x: cmd.x,
                y: cmd.y,
                ..p
            };
        }
        let sent = self.cursor_submit(&mut cs, o, cmd);
        drop(cs);
        if sent {
            self.cursorq.kick();
        }
        Ok(())
    }

    /// Submits `cmd` or parks it as output `o`'s pending command. Returns whether it was
    /// submitted.
    fn cursor_submit(&self, cs: &mut Cursor, o: usize, cmd: CursorCmd) -> bool {
        loop {
            while let Some((slot, _)) = self.cursorq.pop_used() {
                cs.free |= 1 << slot;
            }
            if cs.free != 0 {
                let slot = cs.free.trailing_zeros() as usize;
                let off = slot * CURSOR_SLOT;
                hdr(&cs.buf, off, cmd.ty);
                cs.buf.write::<u32>(off + 24, cmd.scanout);
                cs.buf.write::<u32>(off + 28, cmd.x);
                cs.buf.write::<u32>(off + 32, cmd.y);
                cs.buf.write::<u32>(off + 36, 0);
                cs.buf.write::<u32>(off + 40, cmd.res);
                cs.buf.write::<u32>(off + 44, cmd.hot.0);
                cs.buf.write::<u32>(off + 48, cmd.hot.1);
                cs.buf.write::<u32>(off + 52, 0);
                let b = [Buf::out(cs.buf.pa(off), 56)];
                if self.cursorq.add(&b, slot).is_ok() {
                    cs.free &= !(1 << slot);
                    return true;
                }
            }
            cs.pending[o] = Some(cmd);
            if self.cursorq.enable_irq() {
                return false;
            }
            // The device used slots while we armed the interrupt: reclaim and retry.
            cs.pending[o] = None;
        }
    }

    /// IRQ side of the cursor queue: sends parked commands, disarms when nothing is left.
    fn cursor_irq(&self) {
        let mut cs = self.cursor.lock();
        let mut sent = false;
        for o in 0..self.outs.len() {
            if let Some(p) = cs.pending[o].take() {
                sent |= self.cursor_submit(&mut cs, o, p);
            }
        }
        if cs.pending.iter().all(Option::is_none) {
            self.cursorq.disable_irq();
        }
        drop(cs);
        if sent {
            self.cursorq.kick();
        }
    }
}

impl DisplayDevice for GpuOutput {
    fn name(&self) -> &'static str {
        "virtio-gpu"
    }

    fn mode(&self) -> ModeInfo {
        self.gpu.outs[self.i].fb.lock().mode()
    }

    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.gpu.outs[self.i].fb.lock().clone()
    }

    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        self.gpu.present(self.i, damage)
    }

    fn presented_seq(&self) -> u64 {
        self.gpu.outs[self.i].presented.load(Ordering::Acquire)
    }

    fn wait_presented(&self) {
        self.gpu.wait_presented(self.i);
    }

    fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<(), DisplayError> {
        if image.len() != (CURSOR_SIZE * CURSOR_SIZE) as usize
            || hot_x >= CURSOR_SIZE
            || hot_y >= CURSOR_SIZE
        {
            return Err(DisplayError::InvalidArgument);
        }
        let g = self.gpu;
        let mut c = g.ctrl.lock();
        for (i, px) in image.iter().enumerate() {
            c.outs[self.i].cursor_img.write::<u32>(i * 4, *px);
        }
        let full = Rect::new(0, 0, CURSOR_SIZE, CURSOR_SIZE);
        let cres = c.outs[self.i].cursor_res;
        g.transfer_sync(&mut c, cres, full, 0)?;
        drop(c);
        let (x, y, _) = g.cursor.lock().pos[self.i];
        g.cursor_cmd(
            self.i,
            CursorCmd {
                ty: cmd::UPDATE_CURSOR,
                scanout: g.outs[self.i].scanout,
                x,
                y,
                res: cres,
                hot: (hot_x, hot_y),
            },
        )
    }

    fn hide_cursor(&self) -> Result<(), DisplayError> {
        let g = self.gpu;
        let (x, y, _) = g.cursor.lock().pos[self.i];
        g.cursor_cmd(
            self.i,
            CursorCmd {
                ty: cmd::UPDATE_CURSOR,
                scanout: g.outs[self.i].scanout,
                x,
                y,
                res: 0,
                hot: (0, 0),
            },
        )
    }

    fn move_cursor(&self, x: u32, y: u32) -> Result<(), DisplayError> {
        let g = self.gpu;
        // QEMU treats MOVE_CURSOR's resource id as "visible": pass the current state along.
        let res = if g.cursor.lock().pos[self.i].2 {
            g.outs[self.i].cursor_res.load(Ordering::Relaxed)
        } else {
            0
        };
        g.cursor_cmd(
            self.i,
            CursorCmd {
                ty: cmd::MOVE_CURSOR,
                scanout: g.outs[self.i].scanout,
                x,
                y,
                res,
                hot: (0, 0),
            },
        )
    }

    fn set_mode(&self, width: u32, height: u32) -> Result<ModeInfo, DisplayError> {
        let g = self.gpu;
        let o = self.i;
        let mut c = g.ctrl.lock();
        // In-flight presents reference the old resource, which is unreferenced below.
        let first = c.outs[o].next;
        for k in 0..NBATCH {
            g.reclaim(&mut c, o, (first + k) % NBATCH);
        }
        let (fb, res) = g.create_scanout(&mut c, o, width, height)?;
        let old = c.outs[o].fb_res;
        c.outs[o].fb = fb.clone();
        c.outs[o].fb_res = res;
        *g.outs[o].fb.lock() = fb;
        let m = c.outs[o].fb.mode();
        if o == 0 {
            display::update_screen_size(m);
        }
        let _ = g.unref(&mut c, old);
        info!(
            "virtio-gpu: scanout {} mode set to {}x{}",
            g.outs[o].scanout, m.width, m.height
        );
        Ok(m)
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        let g = self.gpu;
        let out = &g.outs[self.i];
        if out.mode_event.swap(false, Ordering::AcqRel) {
            let mut c = g.ctrl.lock();
            if let Some((w, h)) = g.display_info(&mut c, out.scanout) {
                out.preferred
                    .store((w as u64) << 32 | h as u64, Ordering::Relaxed);
            }
        }
        let p = out.preferred.load(Ordering::Relaxed);
        let (w, h) = ((p >> 32) as u32, p as u32);
        let m = self.mode();
        (p != 0 && (w, h) != (m.width, m.height)).then_some((w, h))
    }

    fn set_observer(&self, obs: Option<Observer>) {
        self.gpu.outs[self.i].observer.set(obs);
    }

    fn mode_event_pending(&self) -> bool {
        self.gpu.outs[self.i].mode_event.load(Ordering::Acquire)
    }
}
