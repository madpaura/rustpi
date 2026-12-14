//! The Amlogic G12A/SM1 VPU (Banana Pi BPI-M5, BPI-M2 Pro): the picture U-Boot set up, taken
//! over without touching its mode, with tear-free page flips paced by the vertical-sync
//! interrupt. Display kind `meson` (`display=meson`), tried before `simplefb`.
//!
//! The pure half is `vibe-vpu` (register numbers, canvas words, the hand-over check, the flip
//! state machine, all host-tested); the facts are `docs/bpi-m5-display-video.md` Part A. This
//! module is the glue: device tree, register access, memory, the interrupt, `DisplayDevice`.
//!
//! # Hand-over
//!
//! Probed when the tree has an available `amlogic,meson-g12a-vpu` node and a usable
//! `simple-framebuffer` node (pipeline `vpu-hdmi` if it says one). The hand-over registers are
//! read once ([`vibe_vpu::snapshot::READS`], logged) and checked against the node
//! ([`vibe_vpu::snapshot::adopt`]); anything that does not fit is logged with the register and
//! value, the driver declines **before writing anything**, and `simplefb` shows the picture as
//! before. So do `vpu=off`, a canvas table it cannot find, and memory it cannot get.
//!
//! # Contexts
//!
//! * Present (the compositor's thread, serialised by `presenting`): waits (bounded) until no
//!   flip is in flight, copies the damage (and what the back buffer missed) from the cacheable
//!   shadow clients draw into to the back scanout buffer, cleans it to the point of coherency
//!   (the VPU does not snoop the CPU's caches), arms the flip and enables the interrupt
//!   (`VENC_INTCTRL` = 2) if it is off, and arms a 100 ms one-shot timer as a watchdog.
//! * Vertical-sync interrupt (SPI 3, edge; any CPU; under the state spinlock): reads
//!   `VENC_INTFLAG` first (as Linux does) and the scan line (`ENCP_INFO_READ`); an armed flip is
//!   written (the OSD's canvas entry rewritten with the back buffer's address: A.8 method 1, as
//!   Linux does; `vpu=w0`: the OSD's canvas index switched between two canvases of ours, method
//!   2) and completes at once when the write was seen to land in the blanking (on the bench the
//!   interrupt is entered on line 0 and the write is over on line 0, 25 lines before the active
//!   picture), else at the following interrupt (`vpu=late`: always at the following one); then
//!   the interrupt is disabled again. An idle screen takes no display interrupts at all.
//! * Watchdog (timer interrupt) or a present that waited 100 ms: no interrupt came, so the flip
//!   is written and completed at once, logged once, and every later present is shown at once
//!   with the interrupt left off (tearing possible, never a frozen screen).
//! * Video (`set_video`, module [`video`]): one NV12 picture in physically contiguous memory on
//!   the video plane VD1 under OSD1, queued in thread context and written in the same
//!   vertical-sync interrupt (which stays on while a change waits); see that module for what a
//!   picture must be. `FLAG_VIDEO_PLANE`, formats NV12 only, memory `Contiguous`.
//!
//! U-Boot's framebuffer is copied into the shadow at start (so nothing changes on screen) and
//! shown until the first flip; it is then left alone (it lies outside `/memory`: never freed or
//! reused). The scanout buffers are ordinary RAM from the buddy allocator, below 4 GiB.
//!
//! # Every register this driver writes
//!
//! * At start: `VPP_WRAP_OSD1_MATRIX_COEF22` = 0x1FD8, only when the other four coefficient
//!   words are U-Boot's (the bench's) and COEF22 is not already that (`vpu=keepmatrix`: never);
//!   `VENC_INTCTRL` = 0 only if it was found 2; `HHI_GCLK_MPEG2` bit 25 (read-modify-write,
//!   through `meson_clk`) only if found clear; with `vpu=w0`, the two canvas entries of its
//!   buffers (DMC_CAV_LUT_DATAL, DATAH, ADDR) at indices 0x40/0x41 (0x42/0x43 if the OSD uses
//!   one of those). On the bench's hand-over that is the one COEF22 write.
//! * Per flip: `VENC_INTCTRL` = 2 when armed and = 0 when nothing is left in flight; in the
//!   interrupt, the OSD's canvas entry (DMC_CAV_LUT_DATAL, DATAH, ADDR = 0x200 | index, then
//!   DATAH read back), or with `vpu=w0` `VIU_OSD1_BLK0_CFG_W0` with only bits 23:16 changed.
//! * While video is shown (`set_video`, in the interrupt): the registers of
//!   `vibe_vpu::video::SAVED` (VD1's interface, the VPP's video scaler and VD1 postblend
//!   window, `VD1_BLEND_SRC_CTRL`; OSD1's global alpha and alpha-replace bit; the OSD blend
//!   block's control words, sizes and dummy background, `VIU_OSD1_MALI_UNPACK_CTRL` bit 28 and
//!   the postblend's OSD1 word, as the blend mode `vibe_vpu::video::Blend` says), VD1's matrix
//!   for BT.601 pictures, and canvas entries 0x50 (luma) and 0x51 (chroma); all of them read
//!   once before the first picture and written back as found when the pictures are removed
//!   (whole words, from values read in thread context: nothing is read-modified-written in
//!   the interrupt). Canvas indices 0x80..=0xFF (the video decoder's) are never written.
//!
//! Nothing else: not the encoder's timing, the HDMI transmitter or PHY, the PLLs, the OSD's
//! window or format words, power domains or resets. Reads stay in the VPU,
//! HHI and canvas registers of the snapshot and of the video plane plus `VENC_INTFLAG` and
//! `ENCP_INFO_READ` in the interrupt; never the video decoder's or the GPU's (powered off: a
//! read may hang).
//!
//! # Logs
//!
//! `vpu: read ...` (the snapshot), `vpu: adopting ...` or `vpu: not used: REG = VALUE: why`,
//! the matrix line, the buffers line; once after [`flip::REPORT_AFTER`] flips the measured
//! vertical-sync rate and the scan lines seen at the interrupt and after the write, against
//! the blanking. With `debug`: one line per late interrupt (entered outside the blanking),
//! deferred write, or flip held over two frames. `vpu=test`: five seconds of a flip every frame
//! before the desktop ([`vibe_vpu::bench`]), with a summary line. `vpu=video`: the video
//! plane's stages before the desktop ([`vibe_vpu::video::bench`]): what should be seen, every
//! register written with its read-back, the vertical-sync statistics, the restore check.
//! `vpu=blend`: the blend modes one after the other over a video with flat patches of known
//! colour ([`vibe_vpu::video::bench::blend`]): the RGB each patch must show, then per stage
//! the registers and the blend core's position read back.

mod video;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use core::time::Duration;

use vibe_fdt::{Fdt, Node};
use vibe_vpu::bench::{self, BarTest};
use vibe_vpu::flip::{self, Arm, Flipper, Release, Shown, Stats};
use vibe_vpu::regs::{self, Bases};
use vibe_vpu::snapshot::{self, Adopted, FbNode, Format, Refusal, Snapshot};
use vibe_vpu::{canvas, matrix, options, osd, timing};

use super::display::{
    self, DisplayDevice, DisplayError, Framebuffer, MemoryKind, ModeInfo, PixelFormat, Rect,
    VideoPicture,
};
use super::lfb;
use super::meson_clk::{self, Gate};
use super::meson_usb::{Io, Windows};
use super::observer::{Observer, ObserverSlot};
use crate::arch::cpu;
use crate::dtb::{self, IrqSpec};
use crate::irq;
use crate::sync::{Mutex, Once, SpinLock, WaitQueue};
use crate::time::timer::{self, TimerAction, TimerId};
use crate::time::{self, Instant};
use crate::{bootargs, debug, info, warn};

const COMPATIBLE: &str = "amlogic,meson-g12a-vpu";
/// The vertical-sync interrupt's clock gate (`vpu_intr`, A.7).
const VPU_INTR: Gate = Gate::new(meson_clk::HHI_GCLK_MPEG2, regs::GCLK_VPU_INTR);
/// How long a flip may wait for its interrupts.
const FLIP_WAIT: Duration = Duration::from_nanos(flip::LOST_NS);

static VPU: Once<&'static Vpu> = Once::new();

/// What the device tree says.
#[derive(Debug)]
pub struct Found {
    pub bases: Bases,
    pub irq: IrqSpec,
    pub fb: lfb::SimpleFb,
}

fn reg_named(fdt: &Fdt<'_>, node: &Node<'_>, name: &str, index: usize) -> Option<(u64, u64)> {
    let i = node
        .prop_strs("reg-names")
        .position(|n| n == name)
        .or_else(|| node.prop("reg-names").is_none().then_some(index))?;
    fdt.translate_reg(node).nth(i)
}

/// The VPU's blocks, interrupt and the simple-framebuffer node. `Ok(None)`: no VPU here
/// (every machine but the Amlogic boards: silent).
pub fn find(fdt: &Fdt<'_>) -> Result<Option<Found>, String> {
    let Some(vpu) = fdt.find_available(COMPATIBLE).next() else {
        return Ok(None);
    };
    let (vpu_pa, vpu_len) = reg_named(fdt, &vpu, "vpu", 0).ok_or("vpu node without its vpu reg")?;
    let (hhi_pa, hhi_len) = reg_named(fdt, &vpu, "hhi", 1).ok_or("vpu node without its hhi reg")?;
    // The canvas table: Linux's tree names it (`amlogic,canvas`), U-Boot's gives the VPU the
    // DMC block as a third reg ("dmc", the table at +0x48).
    let canvas = vpu
        .prop_u32("amlogic,canvas")
        .and_then(|ph| fdt.find_phandle(ph))
        .or_else(|| fdt.find_available("amlogic,canvas").next())
        .and_then(|n| fdt.translate_reg(&n).next())
        .or_else(|| {
            let (pa, len) = reg_named(fdt, &vpu, "dmc", usize::MAX)?;
            Some((pa + 0x48, len.saturating_sub(0x48)))
        })
        .ok_or("no canvas table (no amlogic,canvas node, no dmc reg)")?;
    if vpu_len < regs::VPU_SPAN || hhi_len < regs::HHI_SPAN || canvas.1 < regs::CANVAS_SPAN {
        return Err(format!(
            "register blocks too small (vpu {:#x}, hhi {:#x}, canvas {:#x})",
            vpu_len, hhi_len, canvas.1
        ));
    }
    let irq = dtb::irq_spec(fdt, &vpu, 0).ok_or("vpu node without an interrupt")?;
    let mut fb = None;
    for n in fdt.find_compatible("simple-framebuffer") {
        let Ok(s) = lfb::parse_simplefb(&n) else {
            continue;
        };
        if let Some(p) = n.prop_str("amlogic,pipeline")
            && p != "vpu-hdmi"
        {
            return Err(format!(
                "the simple-framebuffer's pipeline is \"{}\", not vpu-hdmi",
                p
            ));
        }
        fb = Some(s);
        break;
    }
    let fb = fb.ok_or("no usable simple-framebuffer node")?;
    Ok(Some(Found {
        bases: Bases {
            vpu: vpu_pa,
            hhi: hhi_pa,
            canvas: canvas.0,
        },
        irq,
        fb,
    }))
}

/// Reads the hand-over registers and checks them against the node: reads only, so a refusal
/// has written nothing.
pub fn take_over(io: &mut dyn Io, found: &Found) -> (Snapshot, Result<Adopted, Refusal>) {
    let s = Snapshot::read(|r| io.read(found.bases.pa(r)));
    let m = found.fb.mode;
    let node = FbNode {
        base: found.fb.base,
        width: m.width,
        height: m.height,
        stride: m.stride,
        format: match m.format {
            PixelFormat::Xrgb8888 => Format::Xrgb8888,
            PixelFormat::Argb8888 => Format::Argb8888,
        },
    };
    let a = snapshot::adopt(&s, &node);
    (s, a)
}

/// What [`start`] did, for its log lines (written after the state lock is released).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Started {
    pub intctrl_cleared: bool,
    pub gate: Option<Result<bool, meson_clk::ClkError>>,
    pub coef22: Option<u32>,
    pub canvases: Option<[u8; 2]>,
}

/// The writes made once at start (see the module docs); `entries`: the two buffers' canvas
/// words, programmed at `indices` when flipping by canvas index.
pub fn start(
    io: &mut dyn Io,
    b: &Bases,
    a: &Adopted,
    opts: &options::Options,
    indices: [u8; 2],
    entries: [(u32, u32); 2],
) -> Started {
    let mut s = Started::default();
    if a.intctrl != 0 {
        io.write(b.pa(regs::VENC_INTCTRL), 0);
        s.intctrl_cleared = true;
    }
    if !a.gate_on {
        s.gate = Some(io.gate(VPU_INTR));
    }
    if !opts.keep_matrix
        && let matrix::Plan::WriteCoef22 { found } = a.matrix
    {
        io.write(b.pa(regs::VPP_WRAP_OSD1_MATRIX_COEF22), matrix::COEF22);
        s.coef22 = Some(found);
    }
    if opts.w0 {
        for (i, e) in indices.iter().zip(entries) {
            canvas_write(io, b, *i, e);
        }
        s.canvases = Some(indices);
    }
    s
}

/// One canvas entry: three writes and a read-back, one transaction under the table's lock
/// (`meson_canvas`, shared with the video decoder, which programs its entries from a thread
/// while this runs in the vertical-sync interrupt). The registers are reached through this
/// driver's own `Io` so the self-tests run against simulated ones.
fn canvas_write(io: &mut dyn Io, b: &Bases, index: u8, (datal, datah): (u32, u32)) {
    super::meson_canvas::locked(|| {
        for (r, v) in canvas::writes(index, datal, datah) {
            io.write(b.pa(r), v);
        }
        let _ = io.read(b.pa(regs::DMC_CAV_LUT_DATAH));
    })
}

/// The bench self-test in progress ([`Vpu::bench_test`]).
#[derive(Default)]
struct TestRun {
    /// Highest frame drawn and ready, and the frame on screen.
    ready: u64,
    shown: Option<u64>,
    /// Interrupts with nothing ready (the frame on screen shown again).
    repeats: u64,
    stats: Stats,
    /// The first interrupts entered outside the blanking: frame on screen after it, line.
    late: [(u64, u32); LATE_LISTED],
    late_n: usize,
}

/// Late interrupts the bench test lists one by one (the rest are counted).
const LATE_LISTED: usize = 8;

struct State {
    io: Box<dyn Io + Send>,
    flip: Flipper,
    stats: Stats,
    /// `VENC_INTCTRL` holds the enable bit.
    irq_on: bool,
    test: Option<TestRun>,
    watchdog: Option<TimerId>,
    lost_logged: bool,
    /// The frame period as the interrupts measure it (`DisplayInfo::refresh_mhz`).
    period: timing::Period,
    /// The video plane ([`video`]).
    video: Box<video::VideoState>,
}

pub struct Vpu {
    bases: Bases,
    adopted: Adopted,
    opts: options::Options,
    mode: ModeInfo,
    intid: u32,
    /// What clients draw into (cacheable RAM).
    shadow: Arc<Framebuffer>,
    /// The two scanout buffers, their canvas words, and the canvas each is shown through.
    bufs: [Framebuffer; 2],
    entries: [(u32, u32); 2],
    indices: [u8; 2],
    st: SpinLock<State>,
    /// One present at a time (the copy into the back buffer runs outside the state lock).
    presenting: Mutex<()>,
    flipped: WaitQueue,
    submitted: AtomicU64,
    presented: AtomicU64,
    observer: ObserverSlot,
    /// The real hardware: copy U-Boot's picture at start, arm watchdog timers.
    hw: bool,
    /// How OSD1 is blended over video (`vibe_vpu::video::Blend` as a number: the options'
    /// mode, changed by the bench tests).
    video_blend: AtomicU8,
}

/// Registers the VPU as the display if the hand-over checks out. Silent without a VPU node.
pub fn probe() {
    let fdt = dtb::get();
    let found = match find(fdt) {
        Ok(None) => return,
        Ok(Some(f)) => f,
        Err(why) => {
            info!("vpu: not used ({}): simplefb keeps the display", why);
            return;
        }
    };
    let (opts, unknown) = options::parse(bootargs::value("vpu").unwrap_or(""));
    if let Some(u) = unknown {
        warn!(
            "vpu: unknown word \"{}\" in vpu= ignored (off, test, video, blend, w0, keepmatrix, \
             late, and the blend modes straight, postpremult, divide, core, coredin, coreplain)",
            u
        );
    }
    if opts.off {
        info!("vpu: off (vpu=off): simplefb keeps the display");
        return;
    }
    let b = found.bases;
    let mut io = Windows::new();
    for (pa, len) in [
        (b.vpu, regs::VPU_SPAN),
        (b.hhi, regs::HHI_SPAN),
        (b.canvas, regs::CANVAS_SPAN),
    ] {
        if let Err(e) = io.map(pa, len) {
            info!("vpu: not used ({}): simplefb keeps the display", e.why);
            return;
        }
    }
    let (snap, adopted) = take_over(&mut io, &found);
    log_snapshot(&snap);
    if let Some(pa) = io.fault() {
        info!(
            "vpu: not used (read of {:#x} outside the mapped blocks): simplefb keeps the display",
            pa
        );
        return;
    }
    let a = match adopted {
        Ok(a) => a,
        Err(r) => {
            info!("vpu: not used: {}: simplefb keeps the display", r);
            return;
        }
    };
    log_adopted(&a);
    let v = match Vpu::new(Box::new(io), b, a, opts, found.irq.intid, true) {
        Ok(v) => v,
        Err(why) => {
            info!("vpu: not used ({}): simplefb keeps the display", why);
            return;
        }
    };
    if irq::register_spec(found.irq, vsync_irq, 0).is_err() {
        info!(
            "vpu: not used (interrupt {} already taken): simplefb keeps the display",
            found.irq.intid
        );
        return;
    }
    let v: &'static Vpu = crate::drivers::virtio::leak(v);
    let _ = VPU.set(v);
    v.start();
    crate::hwinfo::set("display.engine", "Amlogic VPU (vsync page flips)");
    if opts.test {
        v.bench_test();
    }
    if opts.video {
        v.video_test();
    }
    if opts.blend_test {
        v.blend_test();
    }
    display::register(v);
}

fn log_snapshot(s: &Snapshot) {
    for chunk in s.values.chunks(6) {
        let mut line = String::new();
        for (r, v) in chunk {
            let _ = write!(line, " {}={:#x}", r.name, v);
        }
        info!("vpu: read{}", line);
    }
}

fn blanking_text(t: &timing::Timing) -> String {
    match t.vblank() {
        (Some(a), Some(b)) => format!("{}..{} and {}..{}", a.0, a.1, b.0, b.1),
        (Some(a), None) | (None, Some(a)) => format!("{}..{}", a.0, a.1),
        (None, None) => String::from("none"),
    }
}

fn mhz_text(m: Option<u32>) -> String {
    match m {
        Some(m) => format!("{}.{:03} Hz", m / 1000, m % 1000),
        None => String::from("unknown"),
    }
}

fn log_adopted(a: &Adopted) {
    let t = &a.timing;
    info!(
        "vpu: adopting {}x{} (stride {}, {:?}) at {:#x} on canvas {:#04x}; encoder {}x{} total, \
         active pixels {}..{}, lines {}..{}, vertical blanking lines {}; refresh {} \
         ({}); vertical-sync gate {}",
        a.width,
        a.height,
        a.stride,
        a.format,
        a.fb_base,
        a.canvas,
        t.htotal,
        t.vtotal,
        t.hactive_begin,
        t.hactive_end,
        t.vactive_begin,
        t.vactive_end,
        blanking_text(t),
        mhz_text(a.refresh_mhz),
        match a.pixel_khz {
            Some(k) => format!("standard timing, {} kHz pixel clock", k),
            None => String::from("not a standard timing: measured after the first flips"),
        },
        if a.gate_on { "on" } else { "off" }
    );
}

/// Copies rectangle `r` (inside both) from `src` to `dst` row by row.
fn copy_rect(src: &Framebuffer, dst: &Framebuffer, r: &flip::Rect) {
    let (sm, dm) = (src.mode(), dst.mode());
    let Some(r) =
        Rect::new(r.x, r.y, r.w, r.h).clip(sm.width.min(dm.width), sm.height.min(dm.height))
    else {
        return;
    };
    let (s, d) = (src.as_ptr() as *const u8, dst.as_ptr() as *mut u8);
    for y in r.y..r.bottom() {
        let so = y as usize * sm.stride as usize + r.x as usize * 4;
        let do_ = y as usize * dm.stride as usize + r.x as usize * 4;
        // SAFETY: `r` is clipped to both framebuffers, so both rows lie inside their mappings
        // (`stride * height` bytes each); they are different allocations: no overlap.
        unsafe { core::ptr::copy_nonoverlapping(s.add(so), d.add(do_), r.w as usize * 4) };
    }
}

/// Writes rectangle `r` of `fb` back to memory (the VPU does not see the CPU's caches).
fn clean_rect(fb: &Framebuffer, r: &flip::Rect) {
    let m = fb.mode();
    let Some(r) = Rect::new(r.x, r.y, r.w, r.h).clip(m.width, m.height) else {
        return;
    };
    let stride = m.stride as usize;
    let base = fb.as_ptr() as usize;
    if r.x == 0 && r.w * 4 == m.stride {
        cpu::dcache_clean_poc(base + r.y as usize * stride, r.h as usize * stride);
        return;
    }
    for y in r.y..r.bottom() {
        cpu::dcache_clean_poc(
            base + y as usize * stride + r.x as usize * 4,
            r.w as usize * 4,
        );
    }
}

/// U-Boot's picture into `shadow`, so the first flip changes nothing on screen.
fn copy_firmware(a: &Adopted, shadow: &Framebuffer) -> bool {
    let mode = ModeInfo {
        width: a.width,
        height: a.height,
        stride: a.stride,
        format: shadow.mode().format,
    };
    let ram = lfb::in_ram(a.fb_base, a.stride as u64 * a.height as u64);
    let Ok(fw) = Framebuffer::firmware(a.fb_base, mode, ram) else {
        return false;
    };
    copy_rect(&fw, shadow, &flip::Rect::new(0, 0, a.width, a.height));
    true
}

fn vsync_irq(_intid: u32, _ctx: usize) {
    if let Some(v) = VPU.get() {
        v.on_vsync(time::now_ns());
    }
}

fn watchdog(seq: usize) {
    if let Some(v) = VPU.get() {
        v.on_watchdog(seq as u64);
    }
}

impl Vpu {
    /// The device over `io`: a shadow and two scanout buffers of the adopted size. Writes
    /// nothing to the hardware.
    pub fn new(
        io: Box<dyn Io + Send>,
        bases: Bases,
        adopted: Adopted,
        opts: options::Options,
        intid: u32,
        hw: bool,
    ) -> Result<Vpu, &'static str> {
        let format = match adopted.format {
            Format::Xrgb8888 => PixelFormat::Xrgb8888,
            Format::Argb8888 => PixelFormat::Argb8888,
        };
        let (w, h) = (adopted.width, adopted.height);
        let shadow =
            Framebuffer::new(w, h, format).ok_or("no memory for the shadow framebuffer")?;
        let mk = || -> Result<(Framebuffer, (u32, u32)), &'static str> {
            let f = Framebuffer::new(w, h, format).ok_or("no memory for the scanout buffers")?;
            let pa = f.phys_base().as_usize() as u64;
            if pa + f.size_bytes() as u64 > 1 << 32 {
                return Err("scanout buffer above 4 GiB");
            }
            let m = f.mode();
            let e = canvas::encode(&canvas::Entry::linear(pa, m.stride, m.height))
                .map_err(|_| "the scanout buffer does not fit a canvas entry")?;
            // Zeroed through the cache: written back before the VPU may read it.
            cpu::dcache_clean_inval_poc(f.as_ptr() as usize, f.size_bytes());
            Ok((f, e))
        };
        let (b0, e0) = mk()?;
        let (b1, e1) = mk()?;
        if hw && !copy_firmware(&adopted, &shadow) {
            warn!("vpu: cannot map U-Boot's framebuffer: the desktop starts from black");
        }
        let mode = shadow.mode();
        let release = if opts.late {
            Release::Following
        } else {
            Release::InBlank
        };
        let frame_ns = timing::frame_ns(adopted.refresh_mhz);
        Ok(Vpu {
            bases,
            indices: if opts.w0 {
                osd::flip_indices(adopted.canvas)
            } else {
                [adopted.canvas; 2]
            },
            adopted,
            opts,
            mode,
            intid,
            shadow: Arc::new(shadow),
            bufs: [b0, b1],
            entries: [e0, e1],
            st: SpinLock::new(State {
                io,
                flip: Flipper::new(w, h, release, frame_ns),
                stats: Stats::default(),
                irq_on: false,
                test: None,
                watchdog: None,
                lost_logged: false,
                period: timing::Period::new(frame_ns),
                video: video::VideoState::new(),
            }),
            presenting: Mutex::new(()),
            flipped: WaitQueue::new(),
            submitted: AtomicU64::new(0),
            presented: AtomicU64::new(0),
            observer: ObserverSlot::new(),
            hw,
            video_blend: AtomicU8::new(opts.blend.to_u8()),
        })
    }

    /// The writes made once at start, and their log lines.
    pub fn start(&self) {
        let s = {
            let mut st = self.st.lock();
            start(
                &mut *st.io,
                &self.bases,
                &self.adopted,
                &self.opts,
                self.indices,
                self.entries,
            )
        };
        if s.intctrl_cleared {
            info!("vpu: VENC_INTCTRL was {:#x}: cleared", self.adopted.intctrl);
        }
        match s.gate {
            Some(Ok(_)) => {
                info!("vpu: vertical-sync clock gate (HHI_GCLK_MPEG2 bit 25) switched on")
            }
            Some(Err(e)) => warn!("vpu: vertical-sync clock gate: {:?}", e),
            None => {}
        }
        match (s.coef22, self.adopted.matrix) {
            (Some(found), _) => info!(
                "vpu: OSD colour matrix: VPP_WRAP_OSD1_MATRIX_COEF22 {:#x} -> {:#x} (RGB709 to \
                 YUV709 limited, the coefficient U-Boot leaves out)",
                found,
                matrix::COEF22
            ),
            (None, _) if self.opts.keep_matrix => {
                info!("vpu: OSD colour matrix left as found (vpu=keepmatrix)")
            }
            (None, matrix::Plan::Full) => info!("vpu: OSD colour matrix already complete"),
            (None, _) => info!("vpu: OSD colour matrix not the one U-Boot writes: left as found"),
        }
        let fb = |i: usize| self.bufs[i].phys_base().as_usize();
        info!(
            "vpu: shadow at {:#x} (cacheable, clients draw here), scanout buffers at {:#x} and \
             {:#x} ({} KiB each); flip by {}; vertical-sync interrupt {} (edge), on only while a \
             flip is in flight; complete at {}",
            self.shadow.phys_base().as_usize(),
            fb(0),
            fb(1),
            self.bufs[0].size_bytes() / 1024,
            match s.canvases {
                Some(i) => format!("OSD canvas index (canvases {:#04x}/{:#04x})", i[0], i[1]),
                None => format!("rewriting canvas {:#04x}", self.adopted.canvas),
            },
            self.intid,
            if self.opts.late {
                "the sync after the write"
            } else {
                "the writing sync when it lands in the blanking"
            }
        );
    }

    /// Shows buffer `buf` (under the state lock).
    fn show(&self, io: &mut dyn Io, buf: usize) {
        if self.opts.w0 {
            io.write(
                self.bases.pa(regs::VIU_OSD1_BLK0_CFG_W0),
                osd::w0_with_canvas(self.adopted.w0, self.indices[buf]),
            );
        } else {
            canvas_write(io, &self.bases, self.adopted.canvas, self.entries[buf]);
        }
    }

    fn set_irq(&self, st: &mut State, on: bool) {
        if st.irq_on != on {
            let v = if on { regs::VENC_INTCTRL_VSYNC } else { 0 };
            st.io.write(self.bases.pa(regs::VENC_INTCTRL), v);
            st.irq_on = on;
            if on {
                st.stats.break_chain();
            }
        }
    }

    fn notify(&self) {
        self.flipped.wake_all();
        self.observer.notify();
    }

    /// The vertical-sync interrupt at `now` (ns).
    fn on_vsync(&self, now: u64) {
        let mut done = false;
        let mut note = None;
        {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            let _flag = st.io.read(self.bases.pa(regs::VENC_INTFLAG));
            let info = self.bases.pa(regs::ENCP_INFO_READ);
            let t = self.adopted.timing;
            let entry = timing::scan_pos(st.io.read(info)).line;
            let in_blank = t.in_vblank(entry);
            st.period.vsync(now);
            if let Some(run) = st.test.as_mut() {
                let next = run.shown.map_or(0, |s| s + 1);
                let mut after = None;
                if run.ready >= next {
                    self.show(&mut *st.io, BarTest::buffer(next));
                    after = Some(timing::scan_pos(st.io.read(info)).line);
                    run.shown = Some(next);
                    run.stats.flip(now);
                } else if run.shown.is_some() {
                    run.repeats += 1;
                }
                if !in_blank && run.late_n < LATE_LISTED {
                    run.late[run.late_n] = (run.shown.unwrap_or(0), entry);
                    run.late_n += 1;
                }
                run.stats.vsync(now, entry, in_blank, after, true);
                done = true;
            } else {
                let mut after = None;
                let io = &mut *st.io;
                let v = st.flip.vsync(now, in_blank, |buf| {
                    self.show(io, buf);
                    let line = timing::scan_pos(io.read(info)).line;
                    after = Some(line);
                    t.in_vblank(line)
                });
                // The video plane's change, in the same interrupt (after the flip's write).
                let (video_on, video_changed) = self.video_vsync(st, now, entry, in_blank);
                st.stats
                    .vsync(now, entry, in_blank, after, v.irq_on || video_on);
                if v.skipped {
                    st.stats.skipped += 1;
                }
                if v.held {
                    st.stats.held += 1;
                }
                if let Some(seq) = v.completed {
                    self.presented.store(seq, Ordering::Release);
                    st.stats.flip(now);
                    done = true;
                }
                done |= video_changed;
                if !v.irq_on && !video_on {
                    self.set_irq(st, false);
                }
                if !in_blank || v.held || v.skipped {
                    note = Some((entry, v));
                }
            }
        }
        if let Some((entry, v)) = note {
            debug!(
                "vpu: vertical sync at line {}{}{}{}",
                entry,
                if v.skipped {
                    ": outside the blanking, write deferred"
                } else if v.wrote.is_some() {
                    ": outside the blanking, written anyway"
                } else {
                    ": outside the blanking"
                },
                if v.held {
                    ", flip armed for more than two frames"
                } else {
                    ""
                },
                if v.completed.is_some() {
                    ", completed"
                } else {
                    ""
                }
            );
        }
        if done {
            self.notify();
        }
    }

    fn on_watchdog(&self, seq: u64) {
        let overdue = {
            let st = self.st.lock();
            st.flip.pending_seq() == Some(seq) && st.flip.overdue(time::now_ns())
        };
        if overdue {
            self.give_up();
        }
    }

    /// No interrupt came: complete what is in flight now and show every later present at once.
    fn give_up(&self) {
        let first = {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            if st.flip.is_idle() {
                return;
            }
            let l = st.flip.lost();
            if let Some(b) = l.write {
                self.show(&mut *st.io, b);
            }
            self.set_irq(st, false);
            if let Some(s) = l.completed {
                self.presented.store(s, Ordering::Release);
            }
            !core::mem::replace(&mut st.lost_logged, true)
        };
        if first {
            warn!(
                "vpu: no vertical-sync interrupt (INTID {}) within {} ms of a flip: presents are \
                 shown at once from now on (tearing possible)",
                self.intid,
                flip::LOST_NS / 1_000_000
            );
        }
        self.notify();
    }

    /// Waits (bounded) until no flip is in flight; gives up on the interrupt if it does not.
    fn wait_idle(&self) {
        if !self
            .flipped
            .wait_timeout(|| self.st.lock().flip.is_idle(), FLIP_WAIT)
        {
            self.give_up();
        }
    }

    fn report_if_due(&self) {
        let s = {
            let mut st = self.st.lock();
            if !st.stats.report_due() {
                return;
            }
            st.stats.reported = true;
            st.stats
        };
        info!(
            "vpu: after {} flips: vertical sync {} over {} frame intervals ({}..{} us), flips \
             {}; interrupt entered at lines {}..{}, writes ended at lines {}..{} (vertical \
             blanking {}); {} entered outside the blanking, {} writes deferred, {} flips held \
             over two frames",
            s.flips,
            mhz_text(s.vsync_mhz()),
            s.intervals,
            s.interval_min_ns / 1000,
            s.interval_max_ns / 1000,
            mhz_text(s.flip_mhz()),
            s.entry.min,
            s.entry.max,
            s.after.min,
            s.after.max,
            blanking_text(&self.adopted.timing),
            s.late,
            s.skipped,
            s.held
        );
    }

    /// Draws bench frame `f` into its buffer and writes it back to memory.
    fn draw_test_frame(&self, t: &BarTest, f: u64) {
        let b = &self.bufs[BarTest::buffer(f)];
        let h = self.mode.height;
        for fill in t.fills(f) {
            b.fill_rect(Rect::new(fill.x, 0, fill.w, h), fill.color);
            clean_rect(b, &flip::Rect::new(fill.x, 0, fill.w, h));
        }
    }

    /// `vpu=test`: five seconds of a flip at every vertical sync, the bench's pictures
    /// ([`vibe_vpu::bench`]), then back to the boot picture.
    fn bench_test(&self) {
        let t = BarTest::new(self.mode.width);
        self.draw_test_frame(&t, 0);
        self.draw_test_frame(&t, 1);
        info!(
            "vpu: bench test: a flip every frame for {} s, buffer 0 red, buffer 1 blue, a white \
             bar moving {} px per frame (a horizontal seam is a tear, a stutter a lost frame)",
            bench::DURATION_NS / 1_000_000_000,
            bench::STEP
        );
        {
            let mut st = self.st.lock();
            st.test = Some(TestRun {
                ready: 1,
                ..TestRun::default()
            });
            self.set_irq(&mut st, true);
        }
        let start = Instant::now();
        let mut prepared = 1u64;
        let mut stalled = false;
        loop {
            // Frame `prepared + 1` goes into the buffer frame `prepared - 1` was shown from,
            // which left the screen when `prepared` was written.
            let on_screen = || {
                self.st
                    .lock()
                    .test
                    .as_ref()
                    .is_some_and(|r| r.shown.is_some_and(|s| s >= prepared))
            };
            if !self.flipped.wait_timeout(on_screen, FLIP_WAIT) {
                stalled = true;
                break;
            }
            if start.elapsed() >= Duration::from_nanos(bench::DURATION_NS) {
                break;
            }
            let f = prepared + 1;
            self.draw_test_frame(&t, f);
            if let Some(r) = self.st.lock().test.as_mut() {
                r.ready = f;
            }
            prepared = f;
        }
        let run = {
            let mut st = self.st.lock();
            let run = st.test.take().unwrap_or_default();
            self.set_irq(&mut st, false);
            let shown = run
                .shown
                .map_or(Shown::Firmware, |s| Shown::Buf(BarTest::buffer(s)));
            st.flip.restart(shown);
            run
        };
        let s = &run.stats;
        let ms = start.elapsed().as_millis();
        info!(
            "vpu: bench test: {} flips in {} ms (flips {}, vertical sync {}), {} repeated \
             frames (picture not ready), {} interrupts entered outside the blanking; entry lines \
             {}..{}, writes ended at lines {}..{} (vertical blanking {})",
            s.flips,
            ms,
            mhz_text(s.flip_mhz()),
            mhz_text(s.vsync_mhz()),
            run.repeats,
            s.late,
            s.entry.min,
            s.entry.max,
            s.after.min,
            s.after.max,
            blanking_text(&self.adopted.timing)
        );
        for (frame, line) in &run.late[..run.late_n] {
            info!(
                "vpu: bench test: late interrupt at line {} (frame {} on screen after it)",
                line, frame
            );
        }
        if stalled {
            warn!(
                "vpu: bench test stopped: no vertical-sync interrupt within {} ms",
                flip::LOST_NS / 1_000_000
            );
            if run.shown.is_none() {
                // Never came at all: present without waiting from now on.
                let mut st = self.st.lock();
                st.flip.lost();
                st.lost_logged = true;
            }
        }
        // Back to the boot picture (the shadow).
        let _ = self.present(&[Rect::new(0, 0, self.mode.width, self.mode.height)]);
    }
}

impl DisplayDevice for Vpu {
    fn name(&self) -> &'static str {
        "meson-vpu"
    }

    fn has_hw_cursor(&self) -> bool {
        false
    }

    fn fixed_mode(&self) -> bool {
        true
    }

    fn direct_scanout(&self) -> bool {
        false
    }

    fn vsync_refresh_mhz(&self) -> Option<u32> {
        // Without the interrupt (given up on) presents complete at once: nothing to pace by.
        let st = self.st.lock();
        (self.hw && !st.flip.degraded()).then(|| st.period.mhz())
    }

    fn mode(&self) -> ModeInfo {
        self.mode
    }

    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.shadow.clone()
    }

    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        let _p = self.presenting.lock();
        let (w, h) = (self.mode.width, self.mode.height);
        let rects: Vec<flip::Rect> = damage
            .iter()
            .filter_map(|r| r.clip(w, h))
            .map(|r| flip::Rect::new(r.x, r.y, r.w, r.h))
            .collect();
        if rects.is_empty() {
            return Ok(self.submitted.load(Ordering::Acquire));
        }
        self.report_if_due();
        self.wait_idle();
        // Idle now: only a present arms a flip, and presents are serialised.
        let Some((back, missed)) = self.st.lock().flip.begin() else {
            return Ok(self.submitted.load(Ordering::Acquire));
        };
        // Nothing scans `back` (the other buffer, or U-Boot's, is on screen): write it.
        for r in missed.as_slice().iter().chain(rects.iter()) {
            copy_rect(&self.shadow, &self.bufs[back], r);
            clean_rect(&self.bufs[back], r);
        }
        let seq = self.submitted.fetch_add(1, Ordering::AcqRel) + 1;
        let now = time::now_ns();
        let (arm, old) = {
            let mut guard = self.st.lock();
            let st = &mut *guard;
            let arm = st.flip.arm(back, seq, &rects, now);
            match arm {
                Arm::AtVsync => self.set_irq(st, true),
                Arm::Now => {
                    self.show(&mut *st.io, back);
                    self.presented.store(seq, Ordering::Release);
                }
            }
            (arm, st.watchdog.take())
        };
        if let Some(id) = old {
            timer::cancel(id);
        }
        match arm {
            Arm::Now => self.notify(),
            Arm::AtVsync if self.hw => {
                let id = timer::add(
                    Instant::from_nanos(now) + FLIP_WAIT,
                    TimerAction::Call(watchdog, seq as usize),
                );
                self.st.lock().watchdog = Some(id);
            }
            Arm::AtVsync => {}
        }
        Ok(seq)
    }

    fn presented_seq(&self) -> u64 {
        self.presented.load(Ordering::Acquire)
    }

    fn wait_presented(&self) {
        let _p = self.presenting.lock();
        self.wait_idle();
    }

    fn set_cursor(&self, _image: &[u32], _hot_x: u32, _hot_y: u32) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }

    fn hide_cursor(&self) -> Result<(), DisplayError> {
        Ok(())
    }

    fn move_cursor(&self, _x: u32, _y: u32) -> Result<(), DisplayError> {
        Ok(())
    }

    fn set_mode(&self, _width: u32, _height: u32) -> Result<ModeInfo, DisplayError> {
        Err(DisplayError::Unsupported)
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        None
    }

    fn set_observer(&self, obs: Option<Observer>) {
        self.observer.set(obs);
    }

    fn has_video_plane(&self) -> bool {
        true
    }

    fn video_formats(&self) -> u32 {
        vibe_abi::display::video_format_bit(vibe_abi::display::VIDEO_NV12)
    }

    fn video_memory(&self) -> MemoryKind {
        MemoryKind::Contiguous
    }

    fn set_video(&self, pics: Vec<VideoPicture>) -> Result<usize, DisplayError> {
        self.video_set(pics)
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::boxed::Box;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    use vibe_fdt::Fdt;
    use vibe_fdt::tree::{Tree, cells, reg};
    use vibe_vpu::regs::{self, M5};
    use vibe_vpu::snapshot;

    use super::*;
    use crate::drivers::meson_clk::ClkError;
    use crate::drivers::meson_usb::testing::{Op, Recorder};
    use crate::sync::SpinLock;

    const PH_GIC: u32 = 1;
    const PH_CANVAS: u32 = 2;

    fn strs(list: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for s in list {
            v.extend_from_slice(s.as_bytes());
            v.push(0);
        }
        v
    }

    /// The display part of the BPI-M5's tree (Linux `meson-g12-common.dtsi`, U-Boot's
    /// simple-framebuffer node as the bench's); `edit` changes it.
    fn m5_tree(edit: impl FnOnce(&mut Tree)) -> Vec<u8> {
        let mut t = Tree::new();
        t.root.set_u32("interrupt-parent", PH_GIC);
        let soc = t.ensure("/soc");
        soc.set_str("compatible", "simple-bus");
        soc.set_u32("#address-cells", 2);
        soc.set_u32("#size-cells", 2);
        soc.set_prop("ranges", &[]);
        let gic = t.ensure("/soc/interrupt-controller@ffc01000");
        gic.set_str("compatible", "arm,gic-400");
        gic.set_u32("#interrupt-cells", 3);
        gic.set_prop("interrupt-controller", &[]);
        gic.set_u32("phandle", PH_GIC);
        let apb = t.ensure("/soc/bus@ff600000");
        apb.set_str("compatible", "simple-bus");
        apb.set_u32("#address-cells", 2);
        apb.set_u32("#size-cells", 2);
        let mut r = reg(2, 2, &[(0, 0)]);
        r.truncate(8);
        r.extend_from_slice(&reg(2, 2, &[(0xFF60_0000, 0x20_0000)]));
        apb.set_prop("ranges", &r);
        let dmc = t.ensure("/soc/bus@ff600000/bus@38000");
        dmc.set_str("compatible", "simple-bus");
        dmc.set_u32("#address-cells", 2);
        dmc.set_u32("#size-cells", 2);
        let mut r = reg(2, 2, &[(0, 0)]);
        r.truncate(8);
        r.extend_from_slice(&reg(2, 2, &[(0x3_8000, 0x400)]));
        dmc.set_prop("ranges", &r);
        let lut = dmc.child_or_insert("video-lut@48");
        lut.set_str("compatible", "amlogic,canvas");
        lut.set_prop("reg", &reg(2, 2, &[(0x48, 0x14)]));
        lut.set_u32("phandle", PH_CANVAS);
        let vpu = t.ensure("/soc/vpu@ff900000");
        vpu.set_str("compatible", "amlogic,meson-g12a-vpu");
        vpu.set_prop(
            "reg",
            &reg(2, 2, &[(0xFF90_0000, 0x10_0000), (0xFF63_C000, 0x1000)]),
        );
        vpu.set_prop("reg-names", &strs(&["vpu", "hhi"]));
        vpu.set_prop("interrupts", &cells(&[0, 3, 1]));
        vpu.set_u32("amlogic,canvas", PH_CANVAS);
        let ch = t.ensure("/chosen");
        ch.set_u32("#address-cells", 2);
        ch.set_u32("#size-cells", 2);
        ch.set_prop("ranges", &[]);
        let fb = ch.child_or_insert("framebuffer-hdmi");
        fb.set_prop(
            "compatible",
            &strs(&["amlogic,simple-framebuffer", "simple-framebuffer"]),
        );
        fb.set_str("amlogic,pipeline", "vpu-hdmi");
        fb.set_prop("reg", &reg(2, 2, &[(0x7FC6_C000, 0x39_4000)]));
        fb.set_u32("width", 1280);
        fb.set_u32("height", 720);
        fb.set_u32("stride", 5120);
        fb.set_str("format", "x8r8g8b8");
        fb.set_str("status", "okay");
        edit(&mut t);
        t.to_blob()
    }

    fn found(b: &[u8]) -> Result<Option<Found>, String> {
        find(&Fdt::new(b).unwrap())
    }

    crate::ktest!(
        fn meson_vpu_found_in_an_m5_tree() {
            let f = found(&m5_tree(|_| {})).unwrap().unwrap();
            assert_eq!(f.bases, M5);
            assert_eq!(
                (f.irq.intid, f.irq.trigger),
                (35, crate::dtb::Trigger::Edge)
            );
            assert_eq!(
                (
                    f.fb.base,
                    f.fb.mode.width,
                    f.fb.mode.height,
                    f.fb.mode.stride
                ),
                (0x7FC6_C000, 1280, 720, 5120)
            );
            // U-Boot's tree: no canvas node, the DMC block as the vpu's third reg.
            let b = m5_tree(|t| {
                t.node_mut("/soc/bus@ff600000/bus@38000")
                    .unwrap()
                    .remove_children("video-lut@48");
                let v = t.node_mut("/soc/vpu@ff900000").unwrap();
                v.remove_prop("amlogic,canvas");
                v.set_prop(
                    "reg",
                    &reg(
                        2,
                        2,
                        &[
                            (0xFF90_0000, 0x10_0000),
                            (0xFF63_C000, 0x1000),
                            (0xFF63_8000, 0x400),
                        ],
                    ),
                );
                v.set_prop("reg-names", &strs(&["vpu", "hhi", "dmc"]));
            });
            assert_eq!(found(&b).unwrap().unwrap().bases, M5);
            // No VPU, or a disabled one: not this machine (silent).
            let b = m5_tree(|t| {
                t.node_mut("/soc/vpu@ff900000")
                    .unwrap()
                    .set_str("status", "disabled");
            });
            assert!(found(&b).unwrap().is_none());
            // U-Boot's CVBS picture is not taken over.
            let b = m5_tree(|t| {
                t.node_mut("/chosen/framebuffer-hdmi")
                    .unwrap()
                    .set_str("amlogic,pipeline", "vpu-cvbs");
            });
            assert!(found(&b).unwrap_err().contains("vpu-cvbs"));
            // No canvas table at all, or no usable framebuffer node: an error, not a guess.
            let b = m5_tree(|t| {
                t.node_mut("/soc/vpu@ff900000")
                    .unwrap()
                    .remove_prop("amlogic,canvas");
                t.node_mut("/soc/bus@ff600000/bus@38000")
                    .unwrap()
                    .remove_children("video-lut@48");
            });
            assert!(found(&b).is_err());
            let b = m5_tree(|t| {
                t.node_mut("/chosen/framebuffer-hdmi")
                    .unwrap()
                    .set_str("status", "disabled");
            });
            assert!(found(&b).is_err());
        }
    );

    /// The bench's registers at their M5 addresses, plus the scan position at a blanking line.
    fn bench_recorder(s: &snapshot::Snapshot) -> Recorder {
        let mut mem: Vec<(u64, u32)> = s.values.iter().map(|&(r, v)| (M5.pa(r), v)).collect();
        mem.retain(|(pa, _)| *pa != M5.pa(regs::ENCP_INFO_READ));
        mem.push((M5.pa(regs::ENCP_INFO_READ), 746 << 16 | 100));
        Recorder::new(&mem)
    }

    fn bench_found() -> Found {
        found(&m5_tree(|_| {})).unwrap().unwrap()
    }

    crate::ktest!(
        fn meson_vpu_probe_writes_only_the_listed_registers() {
            let f = bench_found();
            let opts = |s: &str| options::parse(s).0;
            let entries = [(0x1111, 0x2222), (0x3333, 0x4444)];
            let run = |io: &mut Recorder, o: &options::Options| {
                let (s, a) = take_over(io, &f);
                assert!(io.ops.is_empty(), "the snapshot writes nothing");
                let a = a.unwrap();
                let idx = osd::flip_indices(a.canvas);
                let st = start(io, &M5, &a, o, idx, entries);
                (s, a, st)
            };
            // The bench: exactly one write, the missing matrix coefficient.
            let mut io = bench_recorder(&snapshot::bench());
            let (s, a, st) = run(&mut io, &opts(""));
            assert_eq!(s.get(regs::VIU_OSD1_BLK0_CFG_W0), 0x004E_8504);
            assert_eq!(
                (a.width, a.height, a.stride, a.fb_base, a.canvas),
                (1280, 720, 5120, 0x7FC6_C000, 0x4E)
            );
            assert_eq!(io.ops, [Op::W(0xFF90_F590, 0x1FD8)]);
            assert_eq!(st.coef22, Some(0));
            // vpu=keepmatrix: nothing at all.
            let mut io = bench_recorder(&snapshot::bench());
            run(&mut io, &opts("keepmatrix"));
            assert!(io.ops.is_empty());
            // Interrupt left on, its gate off: cleared and switched on first.
            let s = snapshot::bench()
                .with(regs::VENC_INTCTRL, 2)
                .with(regs::HHI_GCLK_MPEG2, 0xFDFF_FFFF);
            let mut io = bench_recorder(&s);
            run(&mut io, &opts(""));
            assert_eq!(
                io.ops,
                [
                    Op::W(0xFF90_6DB8, 0),
                    Op::Gate(0x148, 25),
                    Op::W(0xFF90_F590, 0x1FD8)
                ]
            );
            // vpu=w0: the two canvases of the buffers too (indices 0x40, 0x41), each
            // DATAL, DATAH, ADDR with the write bit.
            let mut io = bench_recorder(&snapshot::bench());
            let (_, _, st) = run(&mut io, &opts("w0"));
            assert_eq!(st.canvases, Some([0x40, 0x41]));
            assert_eq!(
                io.ops,
                [
                    Op::W(0xFF90_F590, 0x1FD8),
                    Op::W(0xFF63_8048, 0x1111),
                    Op::W(0xFF63_804C, 0x2222),
                    Op::W(0xFF63_8050, 0x240),
                    Op::W(0xFF63_8048, 0x3333),
                    Op::W(0xFF63_804C, 0x4444),
                    Op::W(0xFF63_8050, 0x241),
                ]
            );
            // A matrix already complete: nothing.
            let s = snapshot::bench().with(regs::VPP_WRAP_OSD1_MATRIX_COEF22, 0x1FD8);
            let mut io = bench_recorder(&s);
            run(&mut io, &opts(""));
            assert!(io.ops.is_empty());
        }
    );

    crate::ktest!(
        fn meson_vpu_refused_snapshot_writes_nothing() {
            let f = bench_found();
            let b = snapshot::bench;
            for (s, reg) in [
                (b().with(regs::ENCP_VIDEO_EN, 0), "ENCP_VIDEO_EN"),
                (b().with(regs::VIU_OSD1_CTRL_STAT, 0), "VIU_OSD1_CTRL_STAT"),
                (
                    b().with(regs::VIU_OSD1_BLK0_CFG_W0, 0x004E_8410),
                    "VIU_OSD1_BLK0_CFG_W0",
                ),
                (
                    b().with(regs::VIU_OSD1_BLK0_CFG_W1, 0x027F_0000),
                    "VIU_OSD1_BLK0_CFG_W1",
                ),
                (
                    b().with(regs::DMC_CAV_LUT_DATAL, 0x0FF8_0000),
                    "DMC_CAV_LUT_DATAL",
                ),
                (
                    b().with(regs::VPU_VIU_VENC_MUX_CTRL, 5),
                    "VPU_VIU_VENC_MUX_CTRL",
                ),
            ] {
                let mut io = bench_recorder(&s);
                let (_, a) = take_over(&mut io, &f);
                assert_eq!(a.unwrap_err().reg, reg);
                assert!(io.ops.is_empty(), "{}: wrote {:x?}", reg, io.ops);
            }
        }
    );

    /// A recorder shared between the device (which owns its `Io`) and the test.
    struct Shared(Arc<SpinLock<Recorder>>);

    impl Io for Shared {
        fn read(&mut self, pa: u64) -> u32 {
            self.0.lock().read(pa)
        }
        fn write(&mut self, pa: u64, v: u32) {
            self.0.lock().write(pa, v)
        }
        fn delay_us(&mut self, us: u32) {
            self.0.lock().delay_us(us)
        }
        fn gate(&mut self, g: Gate) -> Result<bool, ClkError> {
            self.0.lock().gate(g)
        }
        fn fault(&self) -> Option<u64> {
            None
        }
        fn verbose(&self) -> bool {
            false
        }
    }

    /// A device over the bench's hand-over, shrunk to 64x16 pixels (the canvas words and the
    /// sequence do not depend on the size).
    fn small_device(o: &str) -> (Vpu, Arc<SpinLock<Recorder>>) {
        let rec = Arc::new(SpinLock::new(bench_recorder(&snapshot::bench())));
        let mut a = snapshot::adopt(&snapshot::bench(), &snapshot::BENCH_NODE).unwrap();
        (a.width, a.height, a.stride) = (64, 16, 256);
        let v = Vpu::new(
            Box::new(Shared(rec.clone())),
            M5,
            a,
            options::parse(o).0,
            35,
            false,
        )
        .unwrap();
        (v, rec)
    }

    fn take_ops(rec: &SpinLock<Recorder>) -> Vec<Op> {
        core::mem::take(&mut rec.lock().ops)
    }

    /// The canvas words the fact sheet gives (A.4) for a linear 64x16 buffer at `pa`.
    fn canvas_ops(pa: u64, index: u32) -> [Op; 3] {
        let units = 256u32 >> 3;
        [
            Op::W(0xFF63_8048, (pa >> 3) as u32 | (units & 7) << 29),
            Op::W(0xFF63_804C, (units >> 3) | 16 << 9),
            Op::W(0xFF63_8050, 0x200 | index),
        ]
    }

    crate::ktest!(
        fn meson_vpu_flip_sequence() {
            let (v, rec) = small_device("late");
            let full = [Rect::new(0, 0, 64, 16)];
            let pa = |i: usize| v.bufs[i].phys_base().as_usize() as u64;
            v.shadow.put(3, 2, 0x00AB_CDEF);

            // Present 1: buffer 0 gets the whole shadow; the interrupt goes on.
            assert_eq!(v.present(&full), Ok(1));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            // SAFETY: the test owns the device; nothing else writes its buffers.
            let px = unsafe { v.bufs[0].pixels_mut()[2 * 64 + 3] };
            assert_eq!(px, 0x00AB_CDEF);
            // First sync: canvas 0x4E now points at buffer 0; not complete yet.
            v.on_vsync(1_000);
            assert_eq!(take_ops(&rec), canvas_ops(pa(0), 0x4E));
            assert_eq!(v.presented_seq(), 0);
            // Second sync: complete, interrupt off.
            v.on_vsync(17_000_000);
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 0)]);
            assert_eq!(v.presented_seq(), 1);
            // A sync nobody asked for (the edge already latched): nothing written.
            v.on_vsync(18_000_000);
            assert!(take_ops(&rec).is_empty());

            // Present 2 goes to buffer 1.
            assert_eq!(v.present(&[Rect::new(1, 1, 2, 2)]), Ok(2));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            v.on_vsync(40_000_000);
            assert_eq!(take_ops(&rec), canvas_ops(pa(1), 0x4E));
            v.on_vsync(57_000_000);
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 0)]);
            assert_eq!(v.presented_seq(), 2);

            // A lost interrupt: present 3 is written and completed when given up on...
            assert_eq!(v.present(&full), Ok(3));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            v.give_up();
            let mut want = Vec::from(canvas_ops(pa(0), 0x4E));
            want.push(Op::W(0xFF90_6DB8, 0));
            assert_eq!(take_ops(&rec), want);
            assert_eq!(v.presented_seq(), 3);
            // ...and present 4 is shown at once, without the interrupt.
            assert_eq!(v.present(&full), Ok(4));
            assert_eq!(take_ops(&rec), canvas_ops(pa(1), 0x4E));
            assert_eq!(v.presented_seq(), 4);
            // Nothing on screen to present: no new sequence number, no write.
            assert_eq!(v.present(&[Rect::new(64, 0, 5, 5)]), Ok(4));
            assert!(take_ops(&rec).is_empty());
        }
    );

    crate::ktest!(
        fn meson_vpu_flip_by_canvas_index_and_early_release() {
            let (v, rec) = small_device("w0,early");
            let full = [Rect::new(0, 0, 64, 16)];
            v.present(&full).unwrap();
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            // In the blanking (line 746 before and after the write): complete at once.
            v.on_vsync(1_000);
            assert_eq!(
                take_ops(&rec),
                [Op::W(0xFF90_686C, 0x0040_8504), Op::W(0xFF90_6DB8, 0)]
            );
            assert_eq!(v.presented_seq(), 1);
            v.present(&full).unwrap();
            take_ops(&rec);
            // Entered in the picture: the write waits for a sync in the blanking.
            rec.lock().write(0xFF90_9C74, 300 << 16);
            take_ops(&rec);
            v.on_vsync(20_000_000);
            assert!(take_ops(&rec).is_empty());
            rec.lock().write(0xFF90_9C74, 747 << 16);
            take_ops(&rec);
            v.on_vsync(37_000_000);
            assert_eq!(
                take_ops(&rec),
                [Op::W(0xFF90_686C, 0x0041_8504), Op::W(0xFF90_6DB8, 0)]
            );
            assert_eq!(v.presented_seq(), 2);
        }
    );

    /// An NV12 picture of 32x16 in (pretended) contiguous memory at `base`.
    fn nv12_picture(base: usize, dst: Rect) -> VideoPicture {
        use crate::drivers::display::{ContiguousMemory, PictureMemory};
        VideoPicture {
            buffer: PictureMemory::Contiguous(ContiguousMemory {
                base: crate::mm::PhysAddr::new(base),
                size: 0x1000,
                owner: Arc::new(()),
            }),
            format: vibe_abi::display::VIDEO_NV12,
            bt709: true,
            argb: false,
            sand: 0,
            above: false,
            alpha: 255,
            width: 32,
            height: 16,
            offsets: [0, 512, 0],
            pitches: [32, 32, 0],
            src: Rect::new(0, 0, 32, 16),
            dst,
        }
    }

    /// The recorder operations `w` makes (the library's list, independently turned into
    /// accesses).
    fn expected_ops(w: &[vibe_vpu::video::Write]) -> Vec<Op> {
        use vibe_vpu::video::Write;
        let mut out = Vec::new();
        for x in w {
            match *x {
                Write::Set(r, v) => out.push(Op::W(M5.pa(r), v)),
                Write::Canvas {
                    index,
                    datal,
                    datah,
                } => {
                    out.push(Op::W(0xFF63_8048, datal));
                    out.push(Op::W(0xFF63_804C, datah));
                    out.push(Op::W(0xFF63_8050, 0x200 | index as u32));
                }
            }
        }
        out
    }

    crate::ktest!(
        fn meson_vpu_video_plane_sequence() {
            use vibe_vpu::video;
            let (v, rec) = small_device("");
            assert!(v.has_video_plane());
            assert_eq!(v.video_memory(), MemoryKind::Contiguous);
            assert_eq!(v.video_formats(), 1 << vibe_abi::display::VIDEO_NV12);
            let full = Rect::new(0, 0, 64, 16);
            let found: Vec<(u64, u32)> = video::SAVED
                .iter()
                .chain(video::SAVED_MATRIX.iter())
                .map(|r| (M5.pa(*r), rec.lock().value(M5.pa(*r))))
                .collect();

            // Refused: another format, a destination off the screen, too large a scale.
            let mut i420 = nv12_picture(0x1000_0000, full);
            i420.format = vibe_abi::display::VIDEO_I420;
            assert_eq!(v.set_video(vec![i420]), Err(DisplayError::InvalidArgument));
            let off = nv12_picture(0x1000_0000, Rect::new(8, 0, 64, 16));
            assert_eq!(v.set_video(vec![off]), Err(DisplayError::InvalidArgument));
            let tiny = nv12_picture(0x1000_0000, Rect::new(0, 0, 4, 2));
            assert_eq!(v.set_video(vec![tiny]), Err(DisplayError::InvalidArgument));
            assert!(take_ops(&rec).is_empty(), "a refusal writes nothing");

            // Shown: the interrupt goes on; everything else waits for the vertical sync.
            assert_eq!(v.set_video(vec![nv12_picture(0x1000_0000, full)]), Ok(1));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            let saved = video::Saved::read(|r| rec.lock().value(M5.pa(r)));
            let screen = (64, 16);
            let pic = |base: u64| video::Picture {
                luma: base,
                luma_pitch: 32,
                chroma: base + 512,
                chroma_pitch: 32,
                width: 32,
                height: 16,
                crop: flip::Rect::new(0, 0, 32, 16),
                dst: flip::Rect::new(0, 0, 64, 16),
                colour: video::Colour::Bt709,
            };
            let p1 = video::plan(&pic(0x1000_0000), screen, video::Blend::DEFAULT).unwrap();
            let mut list = Vec::new();
            video::emit_setup(&p1, None, &saved, &mut |x| list.push(x));
            let mut want = expected_ops(&list);
            // In the blanking (line 746): done at once, the interrupt off again.
            want.push(Op::W(0xFF90_6DB8, 0));
            v.on_vsync(1_000);
            let ops = take_ops(&rec);
            assert_eq!(ops, want);
            assert_eq!(
                ops[ops.len() - 2],
                Op::W(M5.pa(regs::VD1_BLEND_SRC_CTRL), video::BLEND_SRC_VD1)
            );
            // OSD1 now takes its pixels' alpha (bit 14 of CTRL_STAT2 clear), stays on (bit 21
            // of CTRL_STAT, written from the value found: never read in the interrupt).
            assert_eq!(
                rec.lock().value(M5.pa(regs::VIU_OSD1_CTRL_STAT2)) & 1 << 14,
                0
            );
            assert_eq!(
                rec.lock().value(M5.pa(regs::VIU_OSD1_CTRL_STAT)),
                0x0530_0001
            );

            // A new picture with the same layout: the two canvas entries only.
            assert_eq!(v.set_video(vec![nv12_picture(0x2000_0000, full)]), Ok(1));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            v.on_vsync(17_000_000);
            let p2 = video::plan(&pic(0x2000_0000), screen, video::Blend::DEFAULT).unwrap();
            let mut want = expected_ops(&video::canvases(&p2));
            want.push(Op::W(0xFF90_6DB8, 0));
            assert_eq!(take_ops(&rec), want);

            // Several pictures: the topmost is shown, one is reported.
            let two = vec![
                nv12_picture(0x3000_0000, full),
                nv12_picture(0x4000_0000, full),
            ];
            assert_eq!(v.set_video(two), Ok(1));
            take_ops(&rec);
            v.on_vsync(34_000_000);
            let ops = take_ops(&rec);
            assert!(ops.contains(&Op::W(0xFF63_8048, (0x4000_0000u32 >> 3) | 4 << 29)));

            // Off: every register as found, the interrupt off afterwards.
            assert_eq!(v.set_video(Vec::new()), Ok(0));
            assert_eq!(take_ops(&rec), [Op::W(0xFF90_6DB8, 2)]);
            v.on_vsync(51_000_000);
            let ops = take_ops(&rec);
            assert_eq!(ops[0], Op::W(M5.pa(regs::VD1_BLEND_SRC_CTRL), 0));
            assert_eq!(*ops.last().unwrap(), Op::W(0xFF90_6DB8, 0));
            for (pa, value) in &found {
                assert_eq!(rec.lock().value(*pa), *value, "{:#x} not restored", pa);
            }
            // Off again: nothing at all.
            assert_eq!(v.set_video(Vec::new()), Ok(0));
            v.on_vsync(68_000_000);
            assert!(take_ops(&rec).is_empty());
        }
    );

    crate::ktest!(
        fn meson_vpu_video_without_the_interrupt() {
            let (v, rec) = small_device("");
            let full = Rect::new(0, 0, 64, 16);
            // The interrupt was given up on: a picture is written at once.
            v.present(&[full]).unwrap();
            v.give_up();
            take_ops(&rec);
            assert_eq!(v.set_video(vec![nv12_picture(0x1000_0000, full)]), Ok(1));
            let ops = take_ops(&rec);
            assert!(ops.contains(&Op::W(
                M5.pa(regs::VD1_BLEND_SRC_CTRL),
                vibe_vpu::video::BLEND_SRC_VD1
            )));
            assert!(!ops.contains(&Op::W(0xFF90_6DB8, 2)));
            assert_eq!(v.set_video(Vec::new()), Ok(0));
            let ops = take_ops(&rec);
            assert_eq!(ops[0], Op::W(M5.pa(regs::VD1_BLEND_SRC_CTRL), 0));
        }
    );
}
