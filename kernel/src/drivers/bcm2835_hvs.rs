//! The Raspberry Pi 3's display hardware, driven directly: tear-free page flips and a hardware
//! cursor on the HVS (Hardware Video Scaler, the VideoCore's display compositor).
//!
//! The firmware sets the HDMI mode and allocates the framebuffer ([`super::bcm2835_fb`]) with
//! room for two screens: two buffers (the second from a page-aligned row). It shows the top one with a one-plane display list on
//! one HVS channel (channel 1, HDMI, through PixelValve 2). This driver takes over that channel's
//! list pointer:
//!
//! * **Present** copies the damage from the cacheable shadow clients draw into (as the plain
//!   firmware framebuffer does) to the buffer not on screen — plus whatever that buffer missed
//!   while the other one was shown — then points the HVS at a display list showing it. The HVS
//!   latches a new list pointer only at the start of a frame: no tearing.
//! * **Completion**: PixelValve 2's vertical-front-porch interrupt (the firmware leaves its
//!   interrupts off) reads which list the HVS is using; once it is one showing the new buffer the
//!   present is done and the old buffer is free. The interrupt is enabled only while a flip
//!   waits: an idle screen takes no wake-ups. A present waits (bounded) for the previous flip.
//! * **Cursor**: a second plane on top, 64x64 premultiplied ARGB with per-pixel alpha, from RAM
//!   (two images, so a new shape never shows half-written). A move writes a new list at once
//!   (IRQ-safe, no wait); the HVS takes it at the next frame.
//!
//! * **Modes**: the [`edid`] table's standard 60 Hz modes that the monitor names and the HDMI
//!   link's pixel clock allows (162 MHz on a Pi 3 by default: up to 1920x1080 / 1920x1200),
//!   offered through `DISPLAY_MODES`. A switch asks the firmware for the timing (the tag
//!   Linux's firmware-KMS driver uses), checks it on PixelValve 2, takes a new pair of buffers
//!   and the firmware's new list, and is undone if any step fails. No EDID: a fixed mode.
//!
//! Display lists: three slots in HVS list memory far from the firmware's (which sits near word
//! 0x664); each update fills a slot that is neither the one the HVS is using nor the one already
//! asked for, then points the channel at it. The plane words are the firmware's own, copied
//! (format, pixel order, alpha mode known to be right), with only the pointer changed; the
//! cursor plane is a copy with per-pixel premultiplied alpha. Anything unexpected in the
//! firmware's list (another format, size or pointer) and the driver stays out of the way: the
//! plain firmware framebuffer is used. `hvs=off` does the same.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use super::display::{
    self, CURSOR_SIZE, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect,
};
use super::edid::{self, Timing};
use super::observer::{Observer, ObserverSlot};
use crate::arch::cpu;
use crate::dtb;
use crate::irq;
use crate::mm::frame::PhysPages;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Mutex, Once, SpinLock, WaitQueue};
use crate::{bootargs, info, warn};

/// Byte offset of display list memory in the HVS window, and its size in words.
const DLIST_START: usize = 0x2000;
const DLIST_WORDS: u32 = 4096;
/// Per channel: the list to use from the next frame, and the list in use.
const DISPLIST: [usize; 3] = [0x20, 0x24, 0x28];
const DISPLACT: [usize; 3] = [0x30, 0x34, 0x38];
/// Per channel control: enable bit, width (23:12), height (11:0).
const fn dispctrl(chan: usize) -> usize {
    0x40 + 0x10 * chan
}
const DISPCTRL_ENABLE: u32 = 1 << 31;

/// Our three lists: word offsets in list memory, room for two planes and the end word each.
const SLOT_BASE: u32 = 0xe00;
const SLOT_WORDS: u32 = 16;
const SLOTS: usize = 3;

/// Plane control word 0 and position word 2 fields.
const CTL0_END: u32 = 1 << 31;
const CTL0_VALID: u32 = 1 << 30;
const CTL0_SIZE_SHIFT: u32 = 24;
const CTL0_UNITY: u32 = 1 << 4;
const CTL0_FORMAT_MASK: u32 = 0xf;
const FORMAT_RGBA8888: u32 = 7;
const POS2_ALPHA_MODE_MASK: u32 = 3 << 30;
const POS2_ALPHA_PREMULT: u32 = 1 << 29;
/// Words the HVS writes while it works (contexts): initial value as Linux's vc4 writes it.
const CONTEXT: u32 = 0xc0c0_c0c0;
/// An unscaled plane: control, position 0, position 2, context, pointer, context, pitch.
const PLANE_WORDS: usize = 7;

/// PixelValve interrupt enable/status, and the vertical front porch start.
const PV_INTEN: usize = 0x24;
const PV_INTSTAT: usize = 0x28;
const PV_INT_VFP_START: u32 = 1 << 7;
/// PixelValve active width and height (low 16 bits): what the firmware programmed.
const PV_HORZB: usize = 0x10;
const PV_VERTB: usize = 0x18;

/// How long a present waits for the previous flip (several frames: a missed interrupt is
/// noticed, not fatal).
const FLIP_WAIT: Duration = Duration::from_millis(100);
/// Damage rectangles a buffer remembers before they are merged into one.
const MAX_MISSED: usize = 16;

const CURSOR_BYTES: usize = (CURSOR_SIZE * CURSOR_SIZE * 4) as usize;

static HVS: Once<&'static Hvs> = Once::new();

/// What the screen shows and what is in flight. Under a spinlock taken in IRQ context too.
struct State {
    /// The HVS channel, the firmware's plane words (pointer and contexts replaced when used),
    /// the buffers' bus addresses and the mode: they change with the mode.
    chan: usize,
    plane: [u32; PLANE_WORDS],
    bus: [u32; 2],
    mode: ModeInfo,
    /// A mode switch is under way: lists are left alone (the firmware owns the channel).
    switching: bool,
    /// The buffer the HVS uses now.
    front: usize,
    /// A flip asked for and not yet taken by the HVS: buffer and present sequence number.
    pending: Option<(usize, u64)>,
    /// Damage each buffer has not received yet (shown on the other buffer since).
    missed: [Vec<Rect>; 2],
    /// The buffer each list slot shows.
    slot_buf: [usize; SLOTS],
    cursor: Cursor,
    /// The firmware's list pointer was found replaced (logged once).
    lost: bool,
    /// The firmware's own list is on the channel (start-up, a mode switch): the next list we
    /// write replaces it, which is no surprise.
    adopting: bool,
}

#[derive(Clone, Copy)]
struct Cursor {
    visible: bool,
    /// Hotspot position on screen, and the hotspot in the image.
    x: i32,
    y: i32,
    hot_x: i32,
    hot_y: i32,
    /// The image in use (of two).
    img: usize,
}

pub struct Hvs {
    hvs: MmioRegion,
    pv: MmioRegion,
    /// What clients draw into (cacheable RAM); replaced by a mode switch (the old one stays
    /// valid while mapped).
    shadow: SpinLock<Arc<Framebuffer>>,
    /// The two scanout buffers (firmware memory, write-combining). Held by a present (one copy
    /// and one flip at a time) and by a mode switch.
    scanout: Mutex<[Framebuffer; 2]>,
    /// The modes [`DisplayDevice::set_mode`] takes (what the monitor and the link support), and
    /// the one on screen (`None`: the firmware's boot mode is not in the table).
    modes: Vec<Timing>,
    timing: SpinLock<Option<Timing>>,
    cursor_img: [PhysPages; 2],
    cursor_bus: [u32; 2],
    st: SpinLock<State>,
    flipped: WaitQueue,
    submitted: AtomicU64,
    presented: AtomicU64,
    observer: ObserverSlot,
}

/// A full barrier for device writes: a list must be complete in HVS memory before the channel
/// is pointed at it.
fn dsb_sy() {
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Takes over the display from the firmware framebuffer at physical `base` / bus address `bus`
/// holding two `mode`-sized buffers one above the other. Returns whether it did (else the
/// caller uses the plain firmware framebuffer).
pub fn register(base: u64, bus: u32, mode: ModeInfo) -> bool {
    if bootargs::value("hvs") == Some("off") {
        info!("hvs: off (hvs=off): plain firmware framebuffer");
        return false;
    }
    match Hvs::new(base, bus, mode) {
        Ok(h) => {
            let h: &'static Hvs = crate::drivers::virtio::leak(h);
            let _ = HVS.set(h);
            display::register(h)
        }
        Err(why) => {
            info!("hvs: not used ({}): plain firmware framebuffer", why);
            false
        }
    }
}

/// The channel the firmware shows our buffer on: enabled, our size, a list whose one plane is
/// the plain unscaled RGBA plane at `bus`. The firmware switches to a new buffer a frame or so
/// after allocating it (the boot screen's, or the old mode's, until then): look for a while.
fn find_firmware_list(
    hvs: &MmioRegion,
    bus: u32,
    mode: ModeInfo,
) -> Result<(usize, u32, [u32; PLANE_WORDS]), &'static str> {
    let size = (mode.width << 12) | mode.height;
    let mut last = (0, [0u32; PLANE_WORDS]);
    for _ in 0..50 {
        for (c, &list) in DISPLIST.iter().enumerate() {
            let ctrl = hvs.read32(dispctrl(c));
            if ctrl & DISPCTRL_ENABLE == 0 || ctrl & 0x00ff_ffff != size {
                continue;
            }
            let at = hvs.read32(list);
            if let Some(plane) = firmware_plane(hvs, at, bus, mode) {
                return Ok((c, at, plane));
            }
            if at + PLANE_WORDS as u32 <= DLIST_WORDS {
                let mut p = [0u32; PLANE_WORDS];
                for (i, w) in p.iter_mut().enumerate() {
                    *w = hvs.read32(DLIST_START + (at as usize + i) * 4);
                }
                last = (at, p);
            }
        }
        crate::sched::sleep(Duration::from_millis(20));
    }
    warn!(
        "hvs: after 1 s the firmware's list (at {:#x}) is still not one plane of our buffer: \
         {:x?}",
        last.0, last.1
    );
    Err("unexpected firmware display list")
}

/// The two halves of the firmware buffer at `base`, mapped.
fn map_buffers(base: u64, mode: ModeInfo) -> Result<[Framebuffer; 2], DisplayError> {
    let half = super::bcm2835_fb::second_offset(&mode);
    // Mappings of firmware memory are kept when a buffer is dropped (address space only: a
    // mode switch costs two screens' worth of the kernel's large mapping area).
    Ok([
        Framebuffer::firmware(base, mode, false)?,
        Framebuffer::firmware(base + half, mode, false)?,
    ])
}

impl Hvs {
    fn new(base: u64, bus: u32, mode: ModeInfo) -> Result<Hvs, &'static str> {
        let fdt = dtb::get();
        let hvs_node = fdt
            .find_compatible("brcm,bcm2835-hvs")
            .next()
            .ok_or("no HVS in the device tree")?;
        let pv_node = fdt
            .find_compatible("brcm,bcm2835-pixelvalve2")
            .next()
            .ok_or("no PixelValve 2 in the device tree")?;
        let (hvs_pa, _) = fdt
            .translate_reg(&hvs_node)
            .next()
            .ok_or("HVS without reg")?;
        let (pv_pa, _) = fdt
            .translate_reg(&pv_node)
            .next()
            .ok_or("PixelValve without reg")?;
        let pv_irq = dtb::irq_spec(fdt, &pv_node, 0).ok_or("PixelValve without interrupt")?;
        let hvs = crate::mm::ioremap(hvs_pa as usize, DLIST_START + DLIST_WORDS as usize * 4)
            .map_err(|_| "cannot map the HVS")?;
        let pv = crate::mm::ioremap(pv_pa as usize, 0x100).map_err(|_| "cannot map PixelValve")?;
        let (chan, at, plane) = find_firmware_list(&hvs, bus, mode)?;

        let shadow = Framebuffer::new(mode.width, mode.height, mode.format)
            .ok_or("no memory for the shadow framebuffer")?;
        let scanout = map_buffers(base, mode).map_err(|_| "cannot map the buffers")?;
        let pages = CURSOR_BYTES.div_ceil(crate::mm::PAGE_SIZE);
        let cursor_img = [
            PhysPages::zeroed(pages).ok_or("no memory for the cursor")?,
            PhysPages::zeroed(pages).ok_or("no memory for the cursor")?,
        ];
        let dma = |pa: u64| -> Result<u32, &'static str> {
            dtb::dma_address(fdt, &hvs_node, pa)
                .and_then(|b| u32::try_from(b).ok())
                .ok_or("no bus address for the cursor")
        };
        let cursor_bus = [
            dma(cursor_img[0].pa().as_usize() as u64)?,
            dma(cursor_img[1].pa().as_usize() as u64)?,
        ];
        for c in &cursor_img {
            cpu::dcache_clean_poc(c.as_mut_ptr() as usize, CURSOR_BYTES);
        }

        // What the monitor and the link take: the table's modes the EDID names, within the
        // firmware's pixel clock limit, plus the boot mode (the monitor shows it).
        let blocks = super::bcm2835_fb::edid_blocks();
        let max_khz = super::bcm2835_fb::max_pixel_clock_khz();
        let boot = edid::STANDARD
            .iter()
            .find(|t| (t.width as u32, t.height as u32) == (mode.width, mode.height))
            .copied();
        let mut modes = edid::parse(&blocks)
            .map(|s| edid::modes(&s, max_khz))
            .unwrap_or_default();
        if let Some(b) = boot
            && !modes.contains(&b)
            && !modes.is_empty()
        {
            modes.push(b);
            modes.sort_by_key(|t| (t.width as u32 * t.height as u32, t.width));
        }

        let half = super::bcm2835_fb::second_offset(&mode) as u32;
        let h = Hvs {
            hvs,
            pv,
            shadow: SpinLock::new(Arc::new(shadow)),
            scanout: Mutex::new(scanout),
            modes,
            timing: SpinLock::new(boot),
            cursor_img,
            cursor_bus,
            st: SpinLock::new(State {
                chan,
                plane,
                bus: [bus, bus.wrapping_add(half)],
                mode,
                switching: false,
                front: 0,
                pending: None,
                missed: [Vec::new(), Vec::new()],
                slot_buf: [0; SLOTS],
                cursor: Cursor {
                    visible: false,
                    x: 0,
                    y: 0,
                    hot_x: 0,
                    hot_y: 0,
                    img: 0,
                },
                lost: false,
                adopting: true,
            }),
            flipped: WaitQueue::new(),
            submitted: AtomicU64::new(0),
            presented: AtomicU64::new(0),
            observer: ObserverSlot::new(),
        };
        // Buffer 0 holds what is on screen now (the firmware's single buffer): buffer 1 starts
        // with all of it to receive.
        h.st.lock().missed[1].push(Rect::new(0, 0, mode.width, mode.height));
        h.pv.write32(PV_INTEN, 0);
        h.pv.write32(PV_INTSTAT, 0xffff_ffff);
        if irq::register_spec(pv_irq, vblank_irq, 0).is_err() {
            return Err("PixelValve interrupt taken");
        }
        // Our own list for the same picture, so everything from now on is ours.
        {
            let mut st = h.st.lock();
            h.write_list(&mut st, 0);
        }
        let names: Vec<alloc::string::String> = h
            .modes
            .iter()
            .map(|t| alloc::format!("{}x{}", t.width, t.height))
            .collect();
        info!(
            "hvs: channel {} ({}x{}), two buffers at bus {:#x}/{:#x}, hardware cursor, vblank \
             interrupt {} (firmware list was at {:#x})",
            chan,
            mode.width,
            mode.height,
            bus,
            bus.wrapping_add(half),
            pv_irq.intid,
            at
        );
        info!(
            "hvs: modes (link up to {} MHz{}): {}",
            max_khz / 1000,
            if blocks.is_empty() { ", no EDID" } else { "" },
            if names.is_empty() {
                alloc::string::String::from("none: the boot mode is kept")
            } else {
                names.join(" ")
            }
        );
        crate::hwinfo::set("display.engine", "HVS (page flips, hardware cursor)");
        Ok(h)
    }

    fn slot_offset(slot: usize) -> u32 {
        SLOT_BASE + slot as u32 * SLOT_WORDS
    }

    /// Writes a list showing buffer `buf` (and the cursor) into a free slot and points the
    /// channel at it. Under the state lock. Nothing during a mode switch.
    fn write_list(&self, st: &mut State, buf: usize) {
        if st.switching {
            return;
        }
        let chan = st.chan;
        let active = self.hvs.read32(DISPLACT[chan]);
        let asked = self.hvs.read32(DISPLIST[chan]);
        let ours = (0..SLOTS).any(|s| Self::slot_offset(s) == asked);
        let Some(slot) =
            (0..SLOTS).find(|&s| Self::slot_offset(s) != active && Self::slot_offset(s) != asked)
        else {
            return; // cannot happen with three slots and two in use
        };
        let mut w = [0u32; SLOT_WORDS as usize];
        let mut n = 0;
        let mut push = |v: u32| {
            w[n] = v;
            n += 1;
        };
        let p = st.plane;
        push(p[0]);
        push(p[1]);
        push(p[2]);
        push(CONTEXT);
        push(st.bus[buf]);
        push(CONTEXT);
        push(p[6]);
        if let Some(c) = cursor_plane(&st.cursor, st.mode.width, st.mode.height) {
            push(p[0]);
            push((0xff << 24) | (c.y << 12) | c.x);
            // Per-pixel alpha, premultiplied (the system's pixel format).
            push(
                (p[2] & !(POS2_ALPHA_MODE_MASK | 0x0fff_0fff))
                    | POS2_ALPHA_PREMULT
                    | (c.h << 16)
                    | c.w,
            );
            push(CONTEXT);
            push(
                self.cursor_bus[st.cursor.img].wrapping_add((c.src_y * CURSOR_SIZE + c.src_x) * 4),
            );
            push(CONTEXT);
            push(CURSOR_SIZE * 4);
        }
        push(CTL0_END);
        let off = Self::slot_offset(slot);
        for (i, v) in w[..n].iter().enumerate() {
            self.hvs.write32(DLIST_START + (off as usize + i) * 4, *v);
        }
        dsb_sy();
        st.slot_buf[slot] = buf;
        self.hvs.write32(DISPLIST[chan], off);
        let adopting = core::mem::replace(&mut st.adopting, false);
        if !ours && !adopting && !st.lost && asked != 0 {
            st.lost = true;
            warn!(
                "hvs: the channel's list pointer was changed by someone else ({:#x})",
                asked
            );
        }
    }

    /// The buffer the newest list shows (the pending flip's, else the front).
    fn newest(st: &State) -> usize {
        st.pending.map_or(st.front, |p| p.0)
    }

    /// Vertical blanking: completes the pending flip once the HVS uses a list showing it.
    fn vblank(&self) {
        let stat = self.pv.read32(PV_INTSTAT);
        self.pv.write32(PV_INTSTAT, stat);
        if self.check_flip() {
            self.flipped.wake_all();
            self.observer.notify();
        }
    }

    /// Whether a pending flip completed now (the HVS's list shows its buffer).
    fn check_flip(&self) -> bool {
        let mut st = self.st.lock();
        let Some((buf, seq)) = st.pending else {
            self.pv.write32(PV_INTEN, 0);
            return false;
        };
        let active = self.hvs.read32(DISPLACT[st.chan]);
        let Some(slot) = (0..SLOTS).find(|&s| Self::slot_offset(s) == active) else {
            return false;
        };
        if st.slot_buf[slot] != buf {
            return false;
        }
        st.front = buf;
        st.pending = None;
        self.presented.store(seq, Ordering::Release);
        self.pv.write32(PV_INTEN, 0);
        true
    }

    /// Waits for the pending flip, bounded; a flip the interrupt did not report is checked
    /// directly, and one the HVS never took is given up (its buffer is then the front: what is
    /// on screen may lag a frame, nothing is overwritten while shown).
    fn wait_flip(&self) {
        let done = || self.st.lock().pending.is_none();
        if self.flipped.wait_timeout(done, FLIP_WAIT) {
            return;
        }
        if self.check_flip() {
            static NOTED: core::sync::atomic::AtomicBool =
                core::sync::atomic::AtomicBool::new(false);
            if !NOTED.swap(true, Ordering::Relaxed) {
                warn!("hvs: a flip completed without its vblank interrupt");
            }
            self.observer.notify();
            return;
        }
        let mut st = self.st.lock();
        if let Some((buf, seq)) = st.pending.take() {
            warn!(
                "hvs: flip to buffer {} not taken in {} ms (list in use {:#x}, asked {:#x})",
                buf,
                FLIP_WAIT.as_millis(),
                self.hvs.read32(DISPLACT[st.chan]),
                self.hvs.read32(DISPLIST[st.chan])
            );
            st.front = buf;
            self.presented.store(seq, Ordering::Release);
        }
        drop(st);
        self.observer.notify();
    }

    /// Drives the display with `t`: the HDMI timing, a new pair of buffers of its size, our
    /// lists on the channel showing it. Called with the scanout lock held and no flip pending;
    /// the state says `switching`. An error says whether the old buffers were already given back
    /// to the firmware (then nothing may be copied into them any more).
    fn switch(
        &self,
        t: &Timing,
        scanout: &mut [Framebuffer; 2],
    ) -> Result<ModeInfo, (DisplayError, bool)> {
        let (w, h) = (t.width as u32, t.height as u32);
        // The shadow first: the one step that can fail for lack of RAM, before the screen
        // changes.
        let fresh =
            Framebuffer::new(w, h, PixelFormat::Xrgb8888).ok_or((DisplayError::NoMemory, false))?;
        super::bcm2835_fb::set_timing(t).map_err(|_| (DisplayError::Device, false))?;
        super::bcm2835_fb::release_buffer();
        let (base, bus, mode) =
            super::bcm2835_fb::allocate(w, h, 2).map_err(|_| (DisplayError::NoMemory, true))?;
        let (chan, _, plane) =
            find_firmware_list(&self.hvs, bus, mode).map_err(|_| (DisplayError::Device, true))?;
        // The firmware's timing on the display hardware (it answers without a status).
        let pv_h = self.pv.read32(PV_HORZB) & 0xffff;
        let pv_v = self.pv.read32(PV_VERTB) & 0xffff;
        if (pv_h, pv_v) != (w, h) {
            warn!(
                "hvs: asked for {}x{}, the display runs {}x{}: the firmware refused the timing",
                w, h, pv_h, pv_v
            );
            return Err((DisplayError::Device, true));
        }
        *scanout = map_buffers(base, mode).map_err(|e| (e, true))?;
        *self.shadow.lock() = Arc::new(fresh);
        *self.timing.lock() = Some(*t);
        let mut st = self.st.lock();
        st.chan = chan;
        st.plane = plane;
        st.bus = [
            bus,
            bus.wrapping_add(super::bcm2835_fb::second_offset(&mode) as u32),
        ];
        st.mode = mode;
        st.front = 0;
        st.pending = None;
        // The new shadow is zeroed and both buffers are shown whole by the first present.
        st.missed = [
            alloc::vec![Rect::new(0, 0, w, h)],
            alloc::vec![Rect::new(0, 0, w, h)],
        ];
        st.switching = false;
        st.adopting = true;
        self.write_list(&mut st, 0);
        Ok(mode)
    }
}

/// The firmware's list at word `at` when it is one unscaled RGBA plane showing `bus` in `mode`:
/// its words.
fn firmware_plane(
    hvs: &MmioRegion,
    at: u32,
    bus: u32,
    mode: ModeInfo,
) -> Option<[u32; PLANE_WORDS]> {
    if at + PLANE_WORDS as u32 + 1 > DLIST_WORDS || at + 8 > SLOT_BASE {
        return None;
    }
    let word = |i: u32| hvs.read32(DLIST_START + (at + i) as usize * 4);
    let mut plane = [0u32; PLANE_WORDS];
    for (i, w) in plane.iter_mut().enumerate() {
        *w = word(i as u32);
    }
    let ctl = plane[0];
    let ok = ctl & CTL0_VALID != 0
        && ctl & CTL0_END == 0
        && (ctl >> CTL0_SIZE_SHIFT) & 0x3f == PLANE_WORDS as u32
        && ctl & CTL0_UNITY != 0
        && ctl & CTL0_FORMAT_MASK == FORMAT_RGBA8888
        && plane[1] & 0x00ff_ffff == 0
        && plane[2] & 0x0fff_0fff == (mode.height << 16) | mode.width
        && plane[4] == bus
        && plane[6] & 0xffff == mode.stride
        && word(PLANE_WORDS as u32) & CTL0_END != 0;
    ok.then_some(plane)
}

fn vblank_irq(_intid: u32, _ctx: usize) {
    if let Some(h) = HVS.get() {
        h.vblank();
    }
}

/// The visible part of the cursor: screen position, source offset in the image, size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorPlane {
    x: u32,
    y: u32,
    src_x: u32,
    src_y: u32,
    w: u32,
    h: u32,
}

/// Clips the cursor image to the screen (`None`: hidden or nothing visible). The HVS takes no
/// negative positions: a cursor past the left or top edge starts further into its image.
fn cursor_plane(c: &Cursor, width: u32, height: u32) -> Option<CursorPlane> {
    if !c.visible {
        return None;
    }
    let size = CURSOR_SIZE as i32;
    let axis = |pos: i32, hot: i32, limit: u32| -> Option<(u32, u32, u32)> {
        let start = pos - hot;
        let skip = (-start).max(0);
        let first = start.max(0);
        let end = (start + size).min(limit as i32);
        // Planes narrower than two pixels are left out (the HVS dislikes them).
        (end - first >= 2 && skip < size).then(|| (first as u32, skip as u32, (end - first) as u32))
    };
    let (x, src_x, w) = axis(c.x, c.hot_x, width)?;
    let (y, src_y, h) = axis(c.y, c.hot_y, height)?;
    Some(CursorPlane {
        x,
        y,
        src_x,
        src_y,
        w,
        h,
    })
}

/// Adds `r` to a buffer's missed damage, merging everything into one rectangle past
/// [`MAX_MISSED`].
fn remember(list: &mut Vec<Rect>, r: Rect) {
    if list.len() >= MAX_MISSED {
        let all = list.iter().fold(r, |a, b| a.union(b));
        list.clear();
        list.push(all);
    } else {
        list.push(r);
    }
}

/// Copies rectangle `r` from `src` to `dst` (same mode), row by row: sequential writes, which
/// is what write-combining memory is good at.
fn copy_rect(src: &Framebuffer, dst: &Framebuffer, r: Rect) {
    let m = src.mode();
    let stride = m.stride as usize;
    let (s, d) = (src.as_ptr() as *const u8, dst.as_ptr() as *mut u8);
    for y in r.y..r.bottom() {
        let o = y as usize * stride + r.x as usize * 4;
        // SAFETY: `r` is clipped to the mode both framebuffers share, so both rows lie inside
        // their mappings; they are different memory, so no overlap.
        unsafe { core::ptr::copy_nonoverlapping(s.add(o), d.add(o), r.w as usize * 4) };
    }
}

impl DisplayDevice for Hvs {
    fn name(&self) -> &'static str {
        "bcm2835-hvs"
    }

    fn fixed_mode(&self) -> bool {
        // Without a list (no EDID, or nothing in the table the monitor names), keep the
        // firmware's mode.
        self.modes.is_empty()
    }

    fn mode(&self) -> ModeInfo {
        self.st.lock().mode
    }

    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.shadow.lock().clone()
    }

    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        let scanout = self.scanout.lock();
        let m = self.st.lock().mode;
        let rects: Vec<Rect> = damage
            .iter()
            .filter_map(|r| r.clip(m.width, m.height))
            .collect();
        if rects.is_empty() {
            return Ok(self.submitted.load(Ordering::Acquire));
        }
        let shadow = self.shadow.lock().clone();
        // A client still drawing into the previous mode's shadow: nothing of it is shown. Nor
        // anything once a failed switch left no buffers of ours.
        if shadow.mode() != m || self.st.lock().switching {
            return Ok(self.submitted.load(Ordering::Acquire));
        }
        self.wait_flip();
        let (back, missed) = {
            let mut st = self.st.lock();
            let back = 1 - st.front;
            (back, core::mem::take(&mut st.missed[back]))
        };
        // Nothing shows `back` now (no flip pending, the front is the other one): it can be
        // written while the HVS reads the front.
        for r in missed.iter().chain(rects.iter()) {
            copy_rect(&shadow, &scanout[back], *r);
        }
        let seq = self.submitted.fetch_add(1, Ordering::AcqRel) + 1;
        let mut st = self.st.lock();
        let front = st.front;
        for r in &rects {
            remember(&mut st.missed[front], *r);
        }
        st.pending = Some((back, seq));
        self.write_list(&mut st, back);
        self.pv.write32(PV_INTSTAT, PV_INT_VFP_START);
        self.pv.write32(PV_INTEN, PV_INT_VFP_START);
        Ok(seq)
    }

    fn presented_seq(&self) -> u64 {
        self.presented.load(Ordering::Acquire)
    }

    fn wait_presented(&self) {
        let _g = self.scanout.lock();
        self.wait_flip();
    }

    fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<(), DisplayError> {
        let n = (CURSOR_SIZE * CURSOR_SIZE) as usize;
        if image.len() < n || hot_x >= CURSOR_SIZE || hot_y >= CURSOR_SIZE {
            return Err(DisplayError::InvalidArgument);
        }
        // Into the image not in use, then switch: the HVS never reads a half-written shape.
        let next = 1 - self.st.lock().cursor.img;
        let dst = self.cursor_img[next].as_mut_ptr() as *mut u32;
        // SAFETY: the image pages hold `CURSOR_BYTES` (`n` pixels), owned by this driver; the
        // HVS reads only the other image until the list below switches.
        unsafe { core::ptr::copy_nonoverlapping(image.as_ptr(), dst, n) };
        cpu::dcache_clean_poc(dst as usize, CURSOR_BYTES);
        let mut st = self.st.lock();
        st.cursor.img = next;
        st.cursor.hot_x = hot_x as i32;
        st.cursor.hot_y = hot_y as i32;
        st.cursor.visible = true;
        let buf = Self::newest(&st);
        self.write_list(&mut st, buf);
        Ok(())
    }

    fn hide_cursor(&self) -> Result<(), DisplayError> {
        let mut st = self.st.lock();
        if st.cursor.visible {
            st.cursor.visible = false;
            let buf = Self::newest(&st);
            self.write_list(&mut st, buf);
        }
        Ok(())
    }

    fn move_cursor(&self, x: u32, y: u32) -> Result<(), DisplayError> {
        let mut st = self.st.lock();
        let (x, y) = (x.min(i32::MAX as u32) as i32, y.min(i32::MAX as u32) as i32);
        if (st.cursor.x, st.cursor.y) == (x, y) {
            return Ok(());
        }
        st.cursor.x = x;
        st.cursor.y = y;
        if st.cursor.visible {
            let buf = Self::newest(&st);
            self.write_list(&mut st, buf);
        }
        Ok(())
    }

    fn modes(&self) -> Vec<vibe_abi::DisplayMode> {
        self.modes
            .iter()
            .map(|t| vibe_abi::DisplayMode {
                width: t.width as u32,
                height: t.height as u32,
                refresh_mhz: t.refresh_mhz(),
                _reserved: 0,
            })
            .collect()
    }

    /// Changes the HDMI mode (the firmware reprograms the link), with a new pair of buffers of
    /// that size; the screen is black for a moment while the monitor follows. A mode that does
    /// not take is undone: back to the previous one.
    fn set_mode(&self, width: u32, height: u32) -> Result<ModeInfo, DisplayError> {
        let t = *self
            .modes
            .iter()
            .find(|t| (t.width as u32, t.height as u32) == (width, height))
            .ok_or(DisplayError::InvalidArgument)?;
        let mut scanout = self.scanout.lock();
        let cur = self.st.lock().mode;
        if (cur.width, cur.height) == (width, height) {
            return Ok(cur);
        }
        self.wait_flip();
        self.pv.write32(PV_INTEN, 0);
        self.st.lock().switching = true;
        match self.switch(&t, &mut scanout) {
            Ok(m) => {
                info!(
                    "hvs: mode {}x{} at {}.{:03} Hz ({} kHz)",
                    m.width,
                    m.height,
                    t.refresh_mhz() / 1000,
                    t.refresh_mhz() % 1000,
                    t.clock_khz
                );
                display::update_screen_size(m);
                Ok(m)
            }
            Err((e, released)) => {
                warn!("hvs: switching to {}x{} failed: {:?}", width, height, e);
                let back = *self.timing.lock();
                let usable = if !released {
                    // Nothing changed but perhaps the timing: put the old one back.
                    if let Some(b) = back {
                        let _ = super::bcm2835_fb::set_timing(&b);
                    }
                    true
                } else {
                    match back.map(|b| (b, self.switch(&b, &mut scanout))) {
                        Some((_, Ok(_))) => true,
                        Some((b, Err((e2, _)))) => {
                            warn!(
                                "hvs: and going back to {}x{} failed too: {:?}",
                                b.width, b.height, e2
                            );
                            false
                        }
                        None => false,
                    }
                };
                let mut st = self.st.lock();
                if usable {
                    st.switching = false;
                    let buf = Self::newest(&st);
                    self.write_list(&mut st, buf);
                } else {
                    // The old buffers are the firmware's again: nothing is copied any more
                    // (`switching` stays), the firmware's own picture stays on screen.
                    warn!("hvs: display stopped: restart to get it back");
                }
                Err(e)
            }
        }
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        None
    }

    fn set_observer(&self, obs: Option<Observer>) {
        self.observer.set(obs);
    }
}

crate::ktest!(
    fn hvs_cursor_clipping() {
        let c = |x, y, hx, hy| Cursor {
            visible: true,
            x,
            y,
            hot_x: hx,
            hot_y: hy,
            img: 0,
        };
        let p = |x, y, src_x, src_y, w, h| {
            Some(CursorPlane {
                x,
                y,
                src_x,
                src_y,
                w,
                h,
            })
        };
        // Inside: the whole image, placed by its hotspot.
        assert_eq!(
            cursor_plane(&c(100, 50, 4, 2), 1920, 1080),
            p(96, 48, 0, 0, 64, 64)
        );
        // Past the left and top edges: starts further into the image.
        assert_eq!(
            cursor_plane(&c(0, 0, 10, 20), 1920, 1080),
            p(0, 0, 10, 20, 54, 44)
        );
        // At the right and bottom edges: cut.
        assert_eq!(
            cursor_plane(&c(1900, 1070, 0, 0), 1920, 1080),
            p(1900, 1070, 0, 0, 20, 10)
        );
        // Less than two pixels left visible, hidden, or off screen: no plane.
        assert_eq!(cursor_plane(&c(1919, 10, 0, 0), 1920, 1080), None);
        assert_eq!(cursor_plane(&c(-70, 10, 0, 0), 1920, 1080), None);
        let mut hidden = c(10, 10, 0, 0);
        hidden.visible = false;
        assert_eq!(cursor_plane(&hidden, 1920, 1080), None);
    }
);

crate::ktest!(
    fn hvs_missed_damage_merges() {
        let mut v = Vec::new();
        for i in 0..MAX_MISSED as u32 {
            remember(&mut v, Rect::new(i * 10, 0, 5, 5));
        }
        assert_eq!(v.len(), MAX_MISSED);
        remember(&mut v, Rect::new(500, 500, 10, 10));
        assert_eq!(v, [Rect::new(0, 0, 510, 510)]);
    }
);
