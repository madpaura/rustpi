//! The Raspberry Pi 3's display hardware, driven directly: tear-free page flips and a hardware
//! cursor on the HVS (Hardware Video Scaler, the VideoCore's display compositor).
//!
//! The firmware sets the HDMI mode and runs one HVS channel for it (channel 1, HDMI, through
//! PixelValve 2); this driver takes over that channel's list pointer and shows two buffers of
//! its own in RAM (no framebuffer in the GPU's memory, which the video decoder needs):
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
//! * **Video planes** (`DISPLAY_VIDEO`): up to four scaled YUV 4:2:0 pictures (from
//!   [`super::vcsm`] buffers the decoder wrote) under the screen plane, which then blends with
//!   its own premultiplied alpha: the compositor leaves transparent holes where they show. Each
//!   takes line memory (48 K words in all, handed out from the top plane down; the ones that do
//!   not fit are left out); one Mitchell-Netravali filter kernel sits in list memory.
//!
//! * **Second screen** (Pi 4): a monitor on HDMI 1 is the firmware's display 1. The firmware is
//!   asked to drive it (a framebuffer of its size, `SET_DISPLAY_NUM`, kept: the port goes dark
//!   without one) and a second instance takes over that channel and PixelValve as the first
//!   does, with its own small list slots, its EDID and timing as display 1, and no video planes
//!   (`hdmi1=off` leaves it alone). Experimental: written from the firmware interface, not yet
//!   seen on a board.
//!
//! Display lists: three slots per screen in HVS list memory far from the firmware's (which sits
//! near word 0x664); each update fills a slot that is neither the one the HVS is using nor the
//! one already asked for, then points the channel at it. The screen plane's words are those the firmware
//! uses for its own framebuffer on this board (format, pixel order, alpha); the cursor plane is
//! a copy with per-pixel premultiplied alpha. No enabled channel of the screen's size and the
//! driver stays out of the way: a plain firmware framebuffer is used. `hvs=off` does the same.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::display::{
    self, CURSOR_SIZE, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect,
    VideoPicture,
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

/// Our three lists: word offsets in list memory (well above the firmware's, near 0x664), and
/// their size: the screen, the cursor and the end (17 words) and about 340 words of planes (a
/// scaled video takes up to 32, an animating window's strip about 10).
const SLOT_BASE: u32 = 0xb00;
const SLOT_WORDS: u32 = 360;
const SLOTS: usize = 3;
/// The second screen's three lists, after the filter kernel: the screen, the cursor and the
/// end, with room to spare (no video planes there). They end below word 4096.
const SLOT_BASE_2: u32 = 0xf48;
const SLOT_WORDS_2: u32 = 56;

/// Plane control word 0 and position word 2 fields.
const CTL0_END: u32 = 1 << 31;
const CTL0_VALID: u32 = 1 << 30;
const CTL0_SIZE_SHIFT: u32 = 24;
const CTL0_UNITY: u32 = 1 << 4;
const CTL0_FORMAT_MASK: u32 = 0xf;
const FORMAT_RGBA8888: u32 = 7;
/// Pixel order and RGBA expansion as the firmware sets them for our `0xAARRGGBB` pixels (B, G,
/// R, A bytes): read from its own plane on this board.
const CTL0_ORDER_RGBA: u32 = 0x7800;
/// Position word 2: alpha from the plane (opaque), not the pixels.
const POS2_ALPHA_FIXED: u32 = 1 << 30;
const POS2_ALPHA_MODE_MASK: u32 = 3 << 30;
const POS2_ALPHA_PREMULT: u32 = 1 << 29;
/// Words the HVS writes while it works (contexts): initial value as Linux's vc4 writes it.
const CONTEXT: u32 = 0xc0c0_c0c0;
/// Where the scaling filter kernel sits in list memory (after the three slots).
const FILTER_AT: u32 = SLOT_BASE + SLOTS as u32 * SLOT_WORDS;
/// The channel's background register (fill colour and enable): the video plane does not
/// cover the screen and the screen plane above it is no longer opaque.
const fn dispbkgnd(chan: usize) -> usize {
    0x44 + chan * 0x10
}
const DISPBKGND_FILL: u32 = 1 << 24;
/// The HVS's status register: a channel's output ran dry (it could not fetch a line in time;
/// the screen drops out while that lasts). Write 1 to clear.
const DISPSTAT: usize = 0x04;
const fn dispstat_euflow(chan: usize) -> u32 {
    1 << (9 + chan * 8)
}
/// An unscaled plane: control, position 0, position 2, context, pointer, context, pitch.
const PLANE_WORDS: usize = 7;

/// The BCM2711's HVS5 (Raspberry Pi 4): list memory further up, the channel's width in bits
/// 28:16, and planes of 8 words (control 0, position 0, control 2 with the alpha, source size,
/// context, pointer, pointer context, pitch); unity and pixel order elsewhere in control 0. The
/// values are those the Pi 4's firmware writes for its own framebuffer (read over JTAG).
mod gen5 {
    pub const DLIST_START: usize = 0x4000;
    pub const PLANE_WORDS: u32 = 8;
    pub const CTL0_UNITY: u32 = 1 << 15;
    /// Pixel order and alpha/RGB expansion for our `0xAARRGGBB` pixels.
    pub const CTL0_ORDER_RGBA: u32 = 0x5800;
    pub const CTL2_ALPHA_FIXED: u32 = 1 << 30;
    pub const CTL2_ALPHA_PREMULT: u32 = 1 << 29;
    /// The plane's own alpha (12 bits at 15:4), opaque.
    pub const CTL2_ALPHA_OPAQUE: u32 = 0xfff << 4;
}

/// Room for the biggest screen plane (the HVS5's).
const SCREEN_WORDS_MAX: usize = 8;

/// The Pi 4's second HDMI port: HDMI 1.4's 340 MHz (4K at 30 Hz, never 60).
const HDMI1_MAX_KHZ: u32 = 340_000;
/// PixelValve control: enabled.
const PV_CONTROL: usize = 0x00;
const PV_CONTROL_EN: u32 = 1 << 0;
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

/// The instance per firmware display (0: the screen; 1: the Pi 4's second HDMI port).
static HVS: [Once<&'static Hvs>; 2] = [Once::new(), Once::new()];
/// The HVS channel each instance drives (`usize::MAX`: none), so a size search never takes
/// the other screen's channel.
static CLAIMED: [AtomicUsize; 2] = [AtomicUsize::new(usize::MAX), AtomicUsize::new(usize::MAX)];

/// What the screen shows and what is in flight. Under a spinlock taken in IRQ context too.
struct State {
    /// The HVS channel, the firmware's plane words (pointer and contexts replaced when used),
    /// the buffers' bus addresses and the mode: they change with the mode.
    chan: usize,
    plane: [u32; SCREEN_WORDS_MAX],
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
    /// Planes were left out of a full display list (logged once).
    overflow_logged: bool,
    /// The firmware's own list is on the channel (start-up, a mode switch): the next list we
    /// write replaces it, which is no surprise.
    adopting: bool,
    /// The video planes (bottom to top) with their line memory offsets, and the list before
    /// (its memory may still be read until the HVS takes the newer list).
    video: Vec<(VideoPicture, u32)>,
    video_prev: Vec<(VideoPicture, u32)>,
    /// The most video planes shown: lowered when the HVS underflows with them, back to the
    /// maximum once fewer are asked for.
    video_cap: usize,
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
    /// The firmware's display number (EDID, timing), the HDMI port, and this instance's list
    /// slots in list memory.
    display: u32,
    port: u8,
    slot_base: u32,
    slot_words: u32,
    hvs: MmioRegion,
    /// The Pi 4's HVS5 (plane layout, list memory, channel size), and where its list memory
    /// starts.
    hvs5: bool,
    dlist: usize,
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

/// Takes over the display at `mode` (the screen's size: what the firmware's HDMI channel runs)
/// with buffers of our own in RAM. Returns whether it did (else the caller asks the firmware for
/// a framebuffer and shows it plainly).
pub fn register(mode: ModeInfo) -> bool {
    if bootargs::value("hvs") == Some("off") {
        info!("hvs: off (hvs=off): plain firmware framebuffer");
        return false;
    }
    match Hvs::new(0, mode) {
        Ok(h) => {
            let h: &'static Hvs = crate::drivers::virtio::leak(h);
            let _ = HVS[0].set(h);
            display::register(h)
        }
        Err(why) => {
            info!("hvs: not used ({}): plain firmware framebuffer", why);
            false
        }
    }
}

/// The Pi 4's second HDMI port, after [`register`] took the first: when the firmware sees a
/// second display, it is asked to drive it and a second instance takes that channel over,
/// registered as another display. Nothing happens on the Pi 3 (one port), with one monitor,
/// or with `hdmi1=off`.
pub fn register_second() {
    let Some(first) = HVS[0].get() else {
        return;
    };
    if !first.hvs5 {
        return;
    }
    if bootargs::value("hdmi1") == Some("off") {
        info!("hvs: second HDMI port left alone (hdmi1=off)");
        return;
    }
    let n = super::bcm2835_fb::display_count();
    if n < 2 {
        return;
    }
    let Some((w, h)) = super::bcm2835_fb::display_size(1) else {
        info!("hvs: the firmware reports {} displays, display 1 has no size", n);
        return;
    };
    let mode = ModeInfo {
        width: w,
        height: h,
        stride: w * 4,
        format: PixelFormat::Xrgb8888,
    };
    // The firmware may already run it (its boot screen); else it is asked to.
    let hvs5 = first.hvs5;
    if find_channel(&first.hvs, w, h, hvs5, CLAIMED[0].load(Ordering::Relaxed), 5).is_none()
        && !super::bcm2835_fb::wake_display(1, w, h)
    {
        warn!("hvs: display 1 ({}x{}): the firmware would not drive it", w, h);
        return;
    }
    match Hvs::new(1, mode) {
        Ok(h) => {
            let h: &'static Hvs = crate::drivers::virtio::leak(h);
            let _ = HVS[1].set(h);
            if !display::register_extra(h) {
                warn!("hvs: display 1: no room for another display");
            }
        }
        Err(why) => warn!("hvs: display 1 ({}x{}) not used: {}", w, h, why),
    }
}

/// The enabled HVS channel showing `w x h`, other than `avoid` (the other screen's), checked
/// `tries` times 20 ms apart (the firmware may take a moment after a timing change).
fn find_channel(
    hvs: &MmioRegion,
    w: u32,
    h: u32,
    hvs5: bool,
    avoid: usize,
    tries: u32,
) -> Option<usize> {
    let (size, mask) = if hvs5 {
        ((w << 16) | h, 0x1fff_0fff)
    } else {
        ((w << 12) | h, 0x00ff_ffff)
    };
    for _ in 0..tries {
        if let Some(c) = (0..3).filter(|&c| c != avoid).find(|&c| {
            let ctrl = hvs.read32(dispctrl(c));
            ctrl & DISPCTRL_ENABLE != 0 && ctrl & mask == size
        }) {
            return Some(c);
        }
        crate::sched::sleep(Duration::from_millis(20));
    }
    None
}

/// The plane words of an opaque, unscaled RGBA8888 plane of `mode` at the top left (the layout
/// the firmware uses for its own framebuffer on this board: pixel order and alpha as there).
fn screen_plane(mode: ModeInfo, hvs5: bool) -> [u32; SCREEN_WORDS_MAX] {
    if hvs5 {
        return [
            CTL0_VALID
                | gen5::PLANE_WORDS << CTL0_SIZE_SHIFT
                | gen5::CTL0_UNITY
                | gen5::CTL0_ORDER_RGBA
                | FORMAT_RGBA8888,
            0,
            gen5::CTL2_ALPHA_FIXED | gen5::CTL2_ALPHA_OPAQUE,
            (mode.height << 16) | mode.width,
            CONTEXT,
            0,
            CONTEXT,
            mode.stride,
        ];
    }
    [
        CTL0_VALID
            | (PLANE_WORDS as u32) << CTL0_SIZE_SHIFT
            | CTL0_ORDER_RGBA
            | CTL0_UNITY
            | FORMAT_RGBA8888,
        0xff << 24,
        POS2_ALPHA_FIXED | (mode.height << 16) | mode.width,
        CONTEXT,
        0,
        CONTEXT,
        mode.stride,
        0,
    ]
}

/// Whether PixelValve `pv` runs `w x h`. The BCM2711's HDMI PixelValves move two pixels a
/// clock: their active width is half the screen's.
fn pv_shows(pv: &MmioRegion, w: u32, h: u32, hvs5: bool) -> bool {
    let (pw, ph) = (pv.read32(PV_HORZB) & 0xffff, pv.read32(PV_VERTB) & 0xffff);
    ph == h && (pw == w || (hvs5 && pw * 2 == w))
}

/// The HVS node: the Pi 2/3's (`brcm,bcm2835-hvs`) or the Pi 4's HVS5 (`brcm,bcm2711-hvs`).
fn hvs_node<'a>(fdt: &'a vibe_fdt::Fdt<'a>) -> Option<dtb::Node<'a>> {
    fdt.find_compatible("brcm,bcm2835-hvs")
        .next()
        .or_else(|| fdt.find_compatible("brcm,bcm2711-hvs").next())
}

/// The PixelValve that runs the screen, its interrupt and its HDMI port: the Pi 3's
/// PixelValve 2 (HDMI); on the Pi 4 the enabled one of PixelValve 2 (HDMI0) and 4 (HDMI1)
/// whose active size is the screen's, other than the port `skip` (the first screen's, when
/// looking for the second).
fn find_pixelvalve(
    fdt: &vibe_fdt::Fdt<'_>,
    hvs5: bool,
    w: u32,
    h: u32,
    skip: Option<u8>,
) -> Result<(MmioRegion, dtb::IrqSpec, u8), &'static str> {
    let names: &[&str] = if hvs5 {
        &["brcm,bcm2711-pixelvalve2", "brcm,bcm2711-pixelvalve4"]
    } else {
        &["brcm,bcm2835-pixelvalve2"]
    };
    for name in names {
        let port = u8::from(hvs5 && name.ends_with('4'));
        if skip == Some(port) {
            continue;
        }
        let Some(node) = fdt.find_compatible(name).next() else {
            continue;
        };
        let (Some((pa, _)), Some(irq)) = (
            fdt.translate_reg(&node).next(),
            dtb::irq_spec(fdt, &node, 0),
        ) else {
            continue;
        };
        let pv = crate::mm::ioremap(pa as usize, 0x100).map_err(|_| "cannot map PixelValve")?;
        if !hvs5 || (pv.read32(PV_CONTROL) & PV_CONTROL_EN != 0 && pv_shows(&pv, w, h, hvs5)) {
            if hvs5 && skip.is_none() {
                // Which HDMI port the screen is on: where the sound goes (`vibe_rt::audio`).
                crate::hwinfo::set("display.hdmi_port", if port == 1 { "1" } else { "0" });
            }
            return Ok((pv, irq, port));
        }
    }
    Err("no PixelValve running the screen")
}

/// The bus address the HVS reads RAM at `pa` through.
fn bus_of(pa: u64) -> Option<u32> {
    let fdt = dtb::get();
    let node = hvs_node(fdt)?;
    dtb::dma_address(fdt, &node, pa).and_then(|b| u32::try_from(b).ok())
}

/// Two scanout buffers of `mode` in RAM (zeroed and written back to memory) and their bus
/// addresses.
fn ram_buffers(mode: ModeInfo) -> Option<([Framebuffer; 2], [u32; 2])> {
    let a = Framebuffer::new_dma(mode.width, mode.height, mode.format)?;
    let b = Framebuffer::new_dma(mode.width, mode.height, mode.format)?;
    let buses = [
        bus_of(a.phys_base().as_usize() as u64)?,
        bus_of(b.phys_base().as_usize() as u64)?,
    ];
    for f in [&a, &b] {
        cpu::dcache_clean_inval_poc(f.as_ptr() as usize, f.size_bytes());
    }
    Some(([a, b], buses))
}

impl Hvs {
    /// Takes over firmware display `display`'s channel (0: the screen; 1: the second HDMI
    /// port, after display 0's instance exists) at `mode`.
    fn new(display: u32, mode: ModeInfo) -> Result<Hvs, &'static str> {
        let second = display != 0;
        let other = CLAIMED[usize::from(!second)].load(Ordering::Relaxed);
        let skip = if second { HVS[0].get().map(|h| h.port) } else { None };
        let fdt = dtb::get();
        // `status` deliberately not checked: the firmware's tree says "disabled" for the HVS
        // and PixelValve 2 (they are Linux's vc4 driver's to take; the firmware drives the
        // display without it). Only a Pi's tree has these compatibles.
        let hvs_node = hvs_node(fdt).ok_or("no HVS in the device tree")?;
        let hvs5 = hvs_node.is_compatible("brcm,bcm2711-hvs");
        let dlist = if hvs5 { gen5::DLIST_START } else { DLIST_START };
        let (hvs_pa, _) = fdt
            .translate_reg(&hvs_node)
            .next()
            .ok_or("HVS without reg")?;
        let hvs = crate::mm::ioremap(hvs_pa as usize, dlist + DLIST_WORDS as usize * 4)
            .map_err(|_| "cannot map the HVS")?;
        let (pv, pv_irq, port) = find_pixelvalve(fdt, hvs5, mode.width, mode.height, skip)?;
        let chan = find_channel(&hvs, mode.width, mode.height, hvs5, other, 50)
            .ok_or("no enabled HVS channel of the screen's size")?;
        let plane = screen_plane(mode, hvs5);

        let shadow = Framebuffer::new(mode.width, mode.height, mode.format)
            .ok_or("no memory for the shadow framebuffer")?;
        let (scanout, bus) = ram_buffers(mode).ok_or("no memory for the scanout buffers")?;
        let pages = CURSOR_BYTES.div_ceil(crate::mm::PAGE_SIZE);
        let cursor_img = [
            PhysPages::zeroed_dma(pages).ok_or("no memory for the cursor")?,
            PhysPages::zeroed_dma(pages).ok_or("no memory for the cursor")?,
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
        let blocks = super::bcm2835_fb::edid_blocks_of(display);
        // The Pi 4's second port is HDMI 1.4 (340 MHz: 4K at 30 Hz at most) whatever the
        // firmware reports for the first.
        let max_khz = match super::bcm2835_fb::max_pixel_clock_khz() {
            k if hvs5 && port == 1 => k.min(HDMI1_MAX_KHZ),
            k => k,
        };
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

        let (slot_base, slot_words) = if second {
            (SLOT_BASE_2, SLOT_WORDS_2)
        } else {
            (SLOT_BASE, SLOT_WORDS)
        };
        let h = Hvs {
            display,
            port,
            slot_base,
            slot_words,
            hvs,
            hvs5,
            dlist,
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
                bus,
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
                overflow_logged: false,
                adopting: true,
                video: Vec::new(),
                video_prev: Vec::new(),
                video_cap: vibe_abi::display::VIDEO_PLANES_MAX,
            }),
            flipped: WaitQueue::new(),
            submitted: AtomicU64::new(0),
            presented: AtomicU64::new(0),
            observer: ObserverSlot::new(),
        };
        // Both buffers start black, as the shadow: nothing to catch up on.
        h.pv.write32(PV_INTEN, 0);
        h.pv.write32(PV_INTSTAT, 0xffff_ffff);
        // Shared on the Pi 4 (PixelValves 1 and 4 have one line); the handler reads its own.
        if irq::register_shared(pv_irq, vblank_irq, display as usize).is_err() {
            return Err("PixelValve interrupt taken");
        }
        if !second {
            for (i, w) in video::filter_kernel().iter().enumerate() {
                h.hvs.write32(dlist + (FILTER_AT as usize + i) * 4, *w);
            }
        }
        CLAIMED[display as usize].store(chan, Ordering::Relaxed);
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
            "hvs: display {} on HDMI {}: channel {} ({}x{}), two buffers in RAM at bus \
             {:#x}/{:#x}, hardware cursor, vblank interrupt {}",
            display, port, chan, mode.width, mode.height, bus[0], bus[1], pv_irq.intid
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
        if second {
            crate::hwinfo::set("display.second", "HDMI 1 (experimental)");
            return Ok(h);
        }
        crate::hwinfo::set(
            "display.engine",
            if hvs5 {
                "HVS5 (page flips, hardware cursor)"
            } else {
                "HVS (page flips, hardware cursor)"
            },
        );
        Ok(h)
    }

    fn slot_offset(&self, slot: usize) -> u32 {
        self.slot_base + slot as u32 * self.slot_words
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
        let ours = (0..SLOTS).any(|s| self.slot_offset(s) == asked);
        let Some(slot) =
            (0..SLOTS).find(|&s| self.slot_offset(s) != active && self.slot_offset(s) != asked)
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
        // Planes under the screen bottom to top, each with its line memory (the list keeps
        // room for the screen, the cursor and the end: planes that would not fit are left out).
        let room = self.slot_words as usize - 2 * SCREEN_WORDS_MAX - 1;
        let video = st.video.iter().any(|(p, _)| !p.above);
        let mut used = 0;
        let mut dropped = 0;
        for (pic, lbm) in st.video.iter().filter(|(p, _)| !p.above) {
            let words = video::plane(pic, FILTER_AT, *lbm, self.hvs5);
            if used + words.len() > room {
                dropped += 1;
                continue;
            }
            used += words.len();
            for v in words.iter() {
                push(*v);
            }
        }
        // Planes over it (windows animating) are pushed after the screen.
        if self.hvs5 {
            for (i, v) in p.iter().enumerate() {
                push(match i {
                    // Over video planes the screen blends with its own (premultiplied)
                    // alpha: the pipeline's alpha mode.
                    2 if video => gen5::CTL2_ALPHA_PREMULT | gen5::CTL2_ALPHA_OPAQUE,
                    5 => st.bus[buf],
                    _ => *v,
                });
            }
        } else {
            push(p[0]);
            push(p[1]);
            // Over video planes the screen blends with its own (premultiplied) alpha.
            push(if video {
                (p[2] & !POS2_ALPHA_MODE_MASK) | POS2_ALPHA_PREMULT
            } else {
                p[2]
            });
            push(CONTEXT);
            push(st.bus[buf]);
            push(CONTEXT);
            push(p[6]);
        }
        for (pic, lbm) in st.video.iter().filter(|(p, _)| p.above) {
            let words = video::plane(pic, FILTER_AT, *lbm, self.hvs5);
            if used + words.len() > room {
                dropped += 1;
                continue;
            }
            used += words.len();
            for v in words.iter() {
                push(*v);
            }
        }
        if dropped > 0 && !st.overflow_logged {
            st.overflow_logged = true;
            warn!("hvs: {} planes left out: the display list is full", dropped);
        }
        if let Some(c) = cursor_plane(&st.cursor, st.mode.width, st.mode.height)
            && self.hvs5
        {
            // Per-pixel alpha, premultiplied (the pipeline's alpha: mode 0), the plane opaque.
            push(p[0]);
            push((c.y << 16) | c.x);
            push(gen5::CTL2_ALPHA_PREMULT | gen5::CTL2_ALPHA_OPAQUE);
            push((c.h << 16) | c.w);
            push(CONTEXT);
            push(
                self.cursor_bus[st.cursor.img].wrapping_add((c.src_y * CURSOR_SIZE + c.src_x) * 4),
            );
            push(CONTEXT);
            push(CURSOR_SIZE * 4);
        } else if let Some(c) = cursor_plane(&st.cursor, st.mode.width, st.mode.height) {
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
        let off = self.slot_offset(slot);
        for (i, v) in w[..n].iter().enumerate() {
            self.hvs.write32(self.dlist + (off as usize + i) * 4, *v);
        }
        dsb_sy();
        st.slot_buf[slot] = buf;
        // Under video planes the background is filled black (the screen plane above is no
        // longer opaque). The HVS5's firmware fills it already: kept as it is without video.
        let bk = self.hvs.read32(dispbkgnd(chan));
        let fill = if video {
            (bk | DISPBKGND_FILL) & !0x00ff_ffff
        } else if self.hvs5 {
            bk
        } else {
            bk & !DISPBKGND_FILL
        };
        if fill != bk {
            self.hvs.write32(dispbkgnd(chan), fill);
        }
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
        let Some(slot) = (0..SLOTS).find(|&s| self.slot_offset(s) == active) else {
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
    /// the state says `switching`. On an error the old buffers are still ours and valid.
    fn switch(&self, t: &Timing, scanout: &mut [Framebuffer; 2]) -> Result<ModeInfo, DisplayError> {
        let (w, h) = (t.width as u32, t.height as u32);
        let mode = ModeInfo {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Xrgb8888,
        };
        // Memory first, before the screen changes.
        let fresh = Framebuffer::new(w, h, mode.format).ok_or(DisplayError::NoMemory)?;
        let (bufs, bus) = ram_buffers(mode).ok_or(DisplayError::NoMemory)?;
        super::bcm2835_fb::set_timing(t, self.display).map_err(|_| DisplayError::Device)?;
        let chan = find_channel(&self.hvs, w, h, self.hvs5, self.other_channel(), 50)
            .ok_or(DisplayError::Device)?;
        // The firmware's timing on the display hardware (it answers without a status).
        if !pv_shows(&self.pv, w, h, self.hvs5) {
            let pv_h = self.pv.read32(PV_HORZB) & 0xffff;
            let pv_v = self.pv.read32(PV_VERTB) & 0xffff;
            warn!(
                "hvs: asked for {}x{}, the display runs {}x{}: the firmware refused the timing",
                w, h, pv_h, pv_v
            );
            return Err(DisplayError::Device);
        }
        *scanout = bufs;
        *self.shadow.lock() = Arc::new(fresh);
        *self.timing.lock() = Some(*t);
        CLAIMED[self.display as usize].store(chan, Ordering::Relaxed);
        let mut st = self.st.lock();
        st.chan = chan;
        st.plane = screen_plane(mode, self.hvs5);
        st.bus = bus;
        st.mode = mode;
        st.front = 0;
        st.pending = None;
        st.missed = [Vec::new(), Vec::new()];
        st.switching = false;
        st.adopting = true;
        // The video plane's place belonged to the old mode: the compositor sets it again.
        let gone = (
            core::mem::take(&mut st.video),
            core::mem::take(&mut st.video_prev),
        );
        self.write_list(&mut st, 0);
        drop(st);
        drop(gone);
        Ok(mode)
    }

    /// The channel the other screen's instance drives (`usize::MAX`: none).
    fn other_channel(&self) -> usize {
        CLAIMED[usize::from(self.display == 0)].load(Ordering::Relaxed)
    }

    /// Back to the mode on screen before a failed switch (its buffers are untouched).
    fn restore(&self) -> bool {
        let Some(t) = *self.timing.lock() else {
            return false;
        };
        if super::bcm2835_fb::set_timing(&t, self.display).is_err() {
            return false;
        }
        let (w, h) = (t.width as u32, t.height as u32);
        let Some(chan) = find_channel(&self.hvs, w, h, self.hvs5, self.other_channel(), 50) else {
            return false;
        };
        CLAIMED[self.display as usize].store(chan, Ordering::Relaxed);
        let mut st = self.st.lock();
        st.chan = chan;
        st.switching = false;
        st.adopting = true;
        let buf = Self::newest(&st);
        self.write_list(&mut st, buf);
        true
    }
}

/// The HVS's video plane: a scaled 3-plane YUV 4:2:0 picture (the layout Linux's vc4 driver
/// uses on this HVS generation).
mod video {
    use super::{CONTEXT, CTL0_ORDER_RGBA, CTL0_SIZE_SHIFT, CTL0_UNITY, CTL0_VALID, FORMAT_RGBA8888, POS2_ALPHA_PREMULT};
    use crate::drivers::display::VideoPicture;

    const FORMAT_YUV420_3PLANE: u32 = 8;
    /// SAND pictures: 8-bit (two planes, 128-byte columns: the "H264" format), 10-bit (P030).
    const FORMAT_SAND8: u32 = 12;
    const FORMAT_SAND10: u32 = 17;
    /// Control 0's tiling field (bits 21:20): 128-byte columns.
    const CTL0_TILING_128B: u32 = 2 << 20;
    /// RGBA expansion by rounding, pixel order X-Y-Cb-Cr.
    const CTL0_EXPAND_ROUND: u32 = 3 << 11;
    const SCL0_SHIFT: u32 = 5;
    const SCL1_SHIFT: u32 = 8;
    const POS2_ALPHA_FIXED: u32 = 1 << 30;
    const PPF_AGC: u32 = 1 << 30;
    const PHASE_BITS: u32 = 6;
    /// Words in the line buffer memory (48 K on this generation).
    pub const LBM_WORDS: u32 = 48 * 1024;
    pub const MAX_WORDS: usize = 32;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Scaling {
        None,
        Tpz,
        Ppf,
    }

    /// `src` in 16.16 fixed point, `dst` in pixels.
    pub fn scaling(src: u32, dst: u32) -> Scaling {
        if dst == src >> 16 {
            Scaling::None
        } else if src <= 1 << 16 || 3 * dst < 2 * (src >> 16) {
            Scaling::Tpz
        } else {
            Scaling::Ppf
        }
    }

    fn scl_field(x: Scaling, y: Scaling) -> u32 {
        use Scaling::*;
        match (x, y) {
            (Ppf, Ppf) => 0,
            (Tpz, Ppf) => 1,
            (Ppf, Tpz) => 2,
            (Tpz, Tpz) => 3,
            (Ppf, None) => 4,
            (None, Ppf) => 5,
            (None, Tpz) => 6,
            (Tpz, None) => 7,
            (None, None) => 0,
        }
    }

    /// Per channel (0 luma, 1 chroma): source size in 16.16 and scaling both ways.
    struct Channel {
        src_w: u32,
        src_h: u32,
        x: Scaling,
        y: Scaling,
    }

    fn channels(p: &VideoPicture) -> [Channel; 2] {
        let (sw, sh) = (p.src.w << 16, p.src.h << 16);
        let (dw, dh) = (p.dst.w, p.dst.h);
        let luma = Channel {
            src_w: sw,
            src_h: sh,
            x: scaling(sw, dw),
            y: scaling(sh, dh),
        };
        let force = |s: Scaling| if s == Scaling::None { Scaling::Ppf } else { s };
        let chroma = Channel {
            src_w: sw / 2,
            src_h: sh / 2,
            x: force(scaling(sw / 2, dw)),
            y: force(scaling(sh / 2, dh)),
        };
        [luma, chroma]
    }

    /// An ARGB plane's one channel.
    fn argb_channel(p: &VideoPicture) -> Channel {
        let (sw, sh) = (p.src.w << 16, p.src.h << 16);
        Channel {
            src_w: sw,
            src_h: sh,
            x: scaling(sw, p.dst.w),
            y: scaling(sh, p.dst.h),
        }
    }

    /// An ARGB plane's line memory (0: no vertical scaling): a line of what the horizontal
    /// scaler reads, 8 words a pixel with trapezoidal vertical scaling, else 16 (Linux).
    fn argb_lbm(p: &VideoPicture, c: &Channel, hvs5: bool) -> u32 {
        if c.y == Scaling::None {
            return 0;
        }
        let per_line = if c.x == Scaling::Tpz { p.dst.w } else { p.src.w };
        let mult = if c.y == Scaling::Tpz { 8 } else { 16 };
        lbm_round(per_line * mult, hvs5)
    }

    /// Line memory words for `bytes` of a line: in 64-byte steps, 2 pixels a word, allocations
    /// of 32 words (the Pi 3's HVS); in 128-byte steps, 4 pixels a word, allocations of 64
    /// words on the HVS5 (Linux's `vc4_lbm_size`).
    fn lbm_round(bytes: u32, hvs5: bool) -> u32 {
        if hvs5 {
            (bytes.div_ceil(128) * 128 / 4).div_ceil(64) * 64
        } else {
            (bytes.div_ceil(64) * 64 / 2).div_ceil(32) * 32
        }
    }

    /// The HVS5's plane head (Linux's `vc4_plane_mode_set`, generation 5): control 0 (unity in
    /// bit 15, alpha and RGB expansion), position 0 (no alpha), control 2 (the alpha mode and
    /// a 12-bit plane alpha), the scaled size unless unity, the source size, the context.
    #[allow(clippy::too_many_arguments)]
    fn head5(
        w: &mut heapless_words::Words,
        p: &VideoPicture,
        format: u32,
        order: u32,
        unity: bool,
        scl: (u32, u32),
        ctl2: u32,
    ) {
        w.push(
            CTL0_VALID
                | order << 13
                | format
                | if unity { super::gen5::CTL0_UNITY } else { 0 }
                | scl.0 << SCL0_SHIFT
                | scl.1 << SCL1_SHIFT
                | CTL0_ALPHA_EXPAND5
                | CTL0_RGB_EXPAND5,
        );
        w.push(p.dst.y << 16 | p.dst.x);
        w.push(ctl2);
        if !unity {
            w.push(p.dst.h << 16 | p.dst.w);
        }
        w.push(p.src.h << 16 | p.src.w);
        w.push(CONTEXT);
    }

    const CTL0_ALPHA_EXPAND5: u32 = 1 << 12;
    const CTL0_RGB_EXPAND5: u32 = 1 << 11;
    /// HVS5 pixel orders: ARGB for our `0xAARRGGBB` words, X-Y-Cb-Cr for YUV.
    const ORDER5_ARGB: u32 = 2;
    const ORDER5_XYCBCR: u32 = 0;
    /// A 12-bit HVS5 plane alpha from an 8-bit one, in control 2 (bits 15:4).
    fn alpha12(a: u8) -> u32 {
        ((a as u32 * 257) >> 4) << 4
    }

    /// Mixes the plane's own alpha with the pixels' (`POS2`; the HVS5's control 2).
    const POS2_ALPHA_MIX: u32 = 1 << 28;
    const CTL2_ALPHA_MIX5: u32 = 1 << 28;

    /// An ARGB plane's words (premultiplied pixels, per-pixel alpha times `p.alpha`).
    fn argb_plane(p: &VideoPicture, filter: u32, lbm: u32, hvs5: bool) -> heapless_words::Words {
        let c = argb_channel(p);
        let unity = c.x == Scaling::None && c.y == Scaling::None;
        let scl = scl_field(c.x, c.y);
        let mut w = heapless_words::Words::new();
        if hvs5 {
            // Per-pixel premultiplied alpha (pipeline mode), times the plane's when it is
            // not opaque.
            let mix = if p.alpha < 255 { CTL2_ALPHA_MIX5 } else { 0 };
            let ctl2 = super::gen5::CTL2_ALPHA_PREMULT | mix | alpha12(p.alpha);
            head5(&mut w, p, FORMAT_RGBA8888, ORDER5_ARGB, unity, (scl, scl), ctl2);
        } else {
            w.push(
                CTL0_VALID
                    | FORMAT_RGBA8888
                    | CTL0_ORDER_RGBA
                    | if unity { CTL0_UNITY } else { 0 }
                    | scl << SCL0_SHIFT
                    | scl << SCL1_SHIFT,
            );
            w.push((p.alpha as u32) << 24 | p.dst.y << 12 | p.dst.x);
            if !unity {
                w.push(p.dst.h << 16 | p.dst.w);
            }
            let mix = if p.alpha < 255 { POS2_ALPHA_MIX } else { 0 };
            w.push(POS2_ALPHA_PREMULT | mix | p.src.h << 16 | p.src.w);
            w.push(CONTEXT);
        }
        // Firmware memory, as `set_video` checked.
        let bus = p.buffer.vc().map_or(0, |b| b.bus);
        w.push(bus.wrapping_add(p.offsets[0] + p.src.y * p.pitches[0] + p.src.x * 4));
        w.push(CONTEXT);
        w.push(p.pitches[0] & 0xffff);
        if argb_lbm(p, &c, hvs5) > 0 {
            w.push(lbm);
        }
        if c.x == Scaling::Ppf {
            w.push(ppf(c.src_w, p.dst.w, false));
        }
        if c.y == Scaling::Ppf {
            w.push(ppf(c.src_h, p.dst.h, false));
            w.push(CONTEXT);
        }
        if c.x == Scaling::Tpz {
            for v in tpz(c.src_w, p.dst.w) {
                w.push(v);
            }
        }
        if c.y == Scaling::Tpz {
            for v in tpz(c.src_h, p.dst.h) {
                w.push(v);
            }
            w.push(CONTEXT);
        }
        if c.x == Scaling::Ppf || c.y == Scaling::Ppf {
            for _ in 0..4 {
                w.push(filter & 0x3fff);
            }
        }
        let n = w.len() as u32;
        w.set(0, w.get(0) | n << CTL0_SIZE_SHIFT);
        w
    }

    /// Line buffer words the plane needs (0: no vertical scaling).
    fn lbm_words(p: &VideoPicture, c: &[Channel; 2], hvs5: bool) -> u32 {
        if c[0].y == Scaling::None && c[1].y == Scaling::None {
            return 0;
        }
        let per_line = if c[0].x == Scaling::Tpz {
            p.dst.w
        } else {
            p.src.w
        };
        lbm_round(per_line * 16, hvs5)
    }

    /// The HVS5's budget: bytes its planes may read in one output line's time (besides the
    /// screen and the cursor). A plane reads its whole source while it draws its output lines,
    /// so a small window over a big picture is the expensive case. Measured on the bench Pi 4
    /// at 1920x1080 60 Hz, 1080p YUV videos in windows: two at about 2:1 (11.8 KB a line)
    /// played steadily; three at 2:1 (17.7 KB) or two at 3.5..4:1 (21 KB) made HDMI drop out
    /// over and over. (Linux does no load tracking for this generation.)
    pub const HVS5_LINE_BYTES: u64 = 12_500;

    /// [`HVS5_LINE_BYTES`] for another mode: the calibration's total rate (the video planes'
    /// 12.5 KB plus the 1920-pixel screen line, 1125 lines a frame, 60 frames a second) shared
    /// out over the mode's lines, less what its own screen plane reads per line. Larger modes
    /// leave less for video (at 4K30 about 4.8 KB: one picture at 1:1); a mode whose screen
    /// alone uses it all leaves nothing, and the compositor draws every video itself. Not yet
    /// calibrated above 1080p on the board (the firmware may run the HVS faster for 4K60).
    /// `others` is what other screens' planes read a second (the second HDMI port's screen):
    /// taken off the total first.
    pub fn hvs5_line_budget(width: u32, vtotal: u32, hz: u32, others: u64) -> u64 {
        const RATE: u64 = (HVS5_LINE_BYTES + 1920 * 4) * 1125 * 60;
        let lines = (vtotal as u64 * hz as u64).max(1);
        (RATE.saturating_sub(others) / lines).saturating_sub(width as u64 * 4)
    }

    /// What a plane reads per output line: a source line's bytes (YUV 4:2:0: 1.5 a pixel;
    /// ARGB: 4) times the source lines per output line. Counted as if every plane shared the
    /// same lines (windows side by side do).
    pub fn line_bytes(p: &VideoPicture) -> u64 {
        // Bytes per pixel, doubled (10-bit SAND: 4 bytes per 3 samples).
        let bpp2 = if p.argb {
            8
        } else if p.sand == 10 {
            4
        } else {
            3
        };
        p.src.w as u64 * bpp2 * p.src.h as u64 / (2 * p.dst.h.max(1) as u64)
    }

    /// Memory bus bytes per second the planes may read: 1.5 GiB/s (2 GiB/s is the hardware's
    /// limit; the rest is left to the other users of memory). Linux's vc4 driver's figure.
    pub const MEMBUS_MAX: u64 = 3 << 29;
    /// HVS clock cycles per second (it runs at 250 MHz; a margin kept, as Linux does).
    pub const HVS_CYCLES_MAX: u64 = 240_000_000;

    /// What the screen plane (unscaled RGBA, 4 pixels a cycle) and the cursor cost per frame:
    /// bytes read, HVS cycles.
    pub fn screen_load(width: u32, height: u32) -> (u64, u64) {
        let px = width as u64 * height as u64;
        let cursor = (super::CURSOR_SIZE * super::CURSOR_SIZE) as u64;
        ((px + cursor) * 4, (px + cursor) / 4)
    }

    /// What a video plane costs per frame (Linux's estimate): every source plane read once
    /// per output line it feeds, scaled down vertically by the rounded-up factor; the scaler
    /// does 2 pixels a cycle, per plane.
    pub fn load(p: &VideoPicture) -> (u64, u64) {
        let dst_h = p.dst.h.max(1) as u64;
        if p.argb {
            // One 4-byte plane, read once per output line it feeds; a pixel a cycle.
            let (w, h) = (p.src.w as u64, p.src.h as u64);
            return (w * h * 4 * h.div_ceil(dst_h), p.dst.w as u64 * p.dst.h as u64);
        }
        let mut bus = 0;
        for (w, h) in [
            (p.src.w, p.src.h),
            (p.src.w / 2, p.src.h / 2),
            (p.src.w / 2, p.src.h / 2),
        ] {
            let (w, h) = (w as u64, h as u64);
            bus += w * h * h.div_ceil(dst_h);
        }
        if p.sand == 10 {
            bus = bus * 4 / 3;
        }
        let cycles = 3 * p.dst.w as u64 * p.dst.h as u64 / 2;
        (bus, cycles)
    }

    /// The line memory `p` needs (words).
    pub fn lbm_need(p: &VideoPicture, hvs5: bool) -> u32 {
        if p.argb {
            return argb_lbm(p, &argb_channel(p), hvs5);
        }
        lbm_words(p, &channels(p), hvs5)
    }

    fn ppf(src: u32, dst: u32, chroma: bool) -> u32 {
        let mut scale = src / dst;
        let offset: i32 = if chroma {
            -(1 << PHASE_BITS >> 2)
        } else {
            scale &= !1;
            -(1 << PHASE_BITS >> 1)
        };
        let offset2 = (src as i64 - dst as i64 * scale as i64) >> (16 - PHASE_BITS);
        let phase = (offset as i64 + (offset2 >> 1)).min((1 << PHASE_BITS) - 1) as u32 & 0x7f;
        PPF_AGC | (scale & 0x1_ffff) << 8 | phase
    }

    fn tpz(src: u32, dst: u32) -> [u32; 2] {
        let (scale, recip) = if (dst << 16) < src {
            let s = src / dst;
            (s, u32::MAX / s)
        } else {
            ((1 << 16) + 1, (1 << 16) - 1)
        };
        [(scale & 0x1f_ffff) << 8, recip & 0xffff]
    }

    /// The list words of the plane; `filter` is the kernel's word offset in list memory.
    pub fn plane(p: &VideoPicture, filter: u32, lbm: u32, hvs5: bool) -> heapless_words::Words {
        if p.argb {
            return argb_plane(p, filter, lbm, hvs5);
        }
        let c = channels(p);
        let unity = c[0].x == Scaling::None && c[0].y == Scaling::None;
        let mut w = heapless_words::Words::new();
        let scl = (scl_field(c[1].x, c[1].y), scl_field(c[0].x, c[0].y));
        let planes = if p.sand != 0 { 2 } else { 3 };
        if hvs5 {
            // Opaque: the fixed alpha mode with the plane's alpha at its maximum.
            let ctl2 = super::gen5::CTL2_ALPHA_FIXED | super::gen5::CTL2_ALPHA_OPAQUE;
            let format = match p.sand {
                8 => FORMAT_SAND8 | CTL0_TILING_128B,
                10 => FORMAT_SAND10 | CTL0_TILING_128B,
                _ => FORMAT_YUV420_3PLANE,
            };
            head5(&mut w, p, format, ORDER5_XYCBCR, unity, scl, ctl2);
        } else {
            w.push(
                CTL0_VALID
                    | CTL0_EXPAND_ROUND
                    | FORMAT_YUV420_3PLANE
                    | if unity { CTL0_UNITY } else { 0 }
                    | scl.0 << SCL0_SHIFT
                    | scl.1 << SCL1_SHIFT,
            );
            w.push(0xff << 24 | p.dst.y << 12 | p.dst.x);
            if !unity {
                w.push(p.dst.h << 16 | p.dst.w);
            }
            w.push(POS2_ALPHA_FIXED | p.src.h << 16 | p.src.w);
            w.push(CONTEXT);
        }
        // `set_video` takes firmware buffers only (checked there).
        let bus = p.buffer.vc().map_or(0, |b| b.bus);
        if p.sand != 0 {
            // The first pixel shown (Linux's vc4): its column, its row, its place in the row
            // (10-bit: the 128-bit word holding it, then which of its 12 samples).
            let (sx, sy) = (p.src.x, p.src.y);
            let (per_col, x_off) = if p.sand == 10 {
                (96, (sx % 96) / 12 * 16 + (sx % 96) % 12)
            } else {
                (128, sx % 128)
            };
            let col = (sx / per_col) * p.pitches[0] * 128;
            w.push(bus.wrapping_add(p.offsets[0] + col + sy * 128 + x_off));
            let c_x = if p.sand == 10 { x_off } else { x_off & !1 };
            w.push(bus.wrapping_add(p.offsets[1] + col + sy / 2 * 128 + c_x));
        } else {
            for i in 0..3 {
                let (x, y) = if i == 0 {
                    (p.src.x, p.src.y)
                } else {
                    (p.src.x / 2, p.src.y / 2)
                };
                w.push(bus.wrapping_add(p.offsets[i] + y * p.pitches[i] + x));
            }
        }
        for _ in 0..planes {
            w.push(CONTEXT);
        }
        // SAND: both pitch words are the column height.
        for pitch in &p.pitches[..planes] {
            w.push(pitch & 0xffff);
        }
        // Limited-range YCbCr to RGB (the matrices Linux's vc4 driver programs).
        if p.bt709 {
            w.push(0x00f0_0000);
            w.push(0xf277_84a8);
            w.push(0x0007_2e1d);
        } else {
            w.push(0x00f0_0000);
            w.push(0xe733_04a8);
            w.push(0x0006_6604);
        }
        if lbm_words(p, &c, hvs5) > 0 {
            w.push(lbm);
        }
        let mut any_ppf = false;
        for ch in [1, 0] {
            let k = &c[ch];
            let chroma = ch == 1;
            if k.x == Scaling::Ppf {
                w.push(ppf(k.src_w, p.dst.w, chroma));
            }
            if k.y == Scaling::Ppf {
                w.push(ppf(k.src_h, p.dst.h, chroma));
                w.push(CONTEXT);
            }
            if k.x == Scaling::Tpz {
                for v in tpz(k.src_w, p.dst.w) {
                    w.push(v);
                }
            }
            if k.y == Scaling::Tpz {
                for v in tpz(k.src_h, p.dst.h) {
                    w.push(v);
                }
                w.push(CONTEXT);
            }
            any_ppf |= k.x == Scaling::Ppf || k.y == Scaling::Ppf;
        }
        if any_ppf {
            for _ in 0..4 {
                w.push(filter & 0x3fff);
            }
        }
        let n = w.len() as u32;
        w.set(0, w.get(0) | n << CTL0_SIZE_SHIFT);
        w
    }

    /// The Mitchell-Netravali (B = C = 1/3) kernel as the HVS reads it: coefficients 0..16
    /// up, then mirrored.
    pub fn filter_kernel() -> [u32; 11] {
        const C: [i32; 16] = [
            0, -2, -6, -8, -10, -8, -3, 2, 18, 50, 82, 119, 155, 187, 213, 227,
        ];
        let word = |a: i32, b: i32, c: i32| {
            (a as u32 & 0x1ff) | (b as u32 & 0x1ff) << 9 | (c as u32 & 0x1ff) << 18
        };
        let half = [
            word(C[0], C[1], C[2]),
            word(C[3], C[4], C[5]),
            word(C[6], C[7], C[8]),
            word(C[9], C[10], C[11]),
            word(C[12], C[13], C[14]),
            word(C[15], C[15], 0),
        ];
        let mut k = [0u32; 11];
        for (i, v) in k.iter_mut().enumerate() {
            *v = if i < 6 { half[i] } else { half[10 - i] };
        }
        k
    }

    /// A fixed-capacity word list (no allocation under the state lock).
    pub mod heapless_words {
        pub struct Words {
            w: [u32; super::MAX_WORDS],
            n: usize,
        }

        impl Words {
            pub fn new() -> Self {
                Words {
                    w: [0; super::MAX_WORDS],
                    n: 0,
                }
            }
            pub fn push(&mut self, v: u32) {
                if self.n < self.w.len() {
                    self.w[self.n] = v;
                    self.n += 1;
                }
            }
            pub fn len(&self) -> usize {
                self.n
            }
            pub fn get(&self, i: usize) -> u32 {
                self.w[i]
            }
            pub fn set(&mut self, i: usize, v: u32) {
                self.w[i] = v;
            }
            pub fn iter(&self) -> core::slice::Iter<'_, u32> {
                self.w[..self.n].iter()
            }
        }
    }
}

fn vblank_irq(_intid: u32, ctx: usize) {
    if let Some(h) = HVS.get(ctx).and_then(|o| o.get()) {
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

/// Writes rectangle `r` of `fb` back to memory (the HVS does not see the CPU's caches).
fn clean_rect(fb: &Framebuffer, r: Rect) {
    let stride = fb.mode().stride as usize;
    let base = fb.as_ptr() as usize;
    if r.x == 0 && r.w * 4 == stride as u32 {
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

/// Copies rectangle `r` from `src` to `dst` (same mode), row by row.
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
        if self.hvs5 {
            "bcm2711-hvs"
        } else {
            "bcm2835-hvs"
        }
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
            clean_rect(&scanout[back], *r);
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
                if self.display == 0 {
                    display::update_screen_size(m);
                }
                Ok(m)
            }
            Err(e) => {
                warn!("hvs: switching to {}x{} failed: {:?}", width, height, e);
                if !self.restore() {
                    // The old buffers stay ours; whatever the firmware now shows, presents go on
                    // into them.
                    warn!("hvs: going back to the previous mode failed too");
                    let mut st = self.st.lock();
                    st.switching = false;
                }
                Err(e)
            }
        }
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        None
    }

    fn has_video_plane(&self) -> bool {
        // The second screen's lists have no room for them, and the line memory is the first's.
        self.display == 0
    }

    fn video_formats(&self) -> u32 {
        use vibe_abi::display::{
            VIDEO_ARGB, VIDEO_I420, VIDEO_SAND8, VIDEO_SAND10, video_format_bit,
        };
        let sand = if self.hvs5 {
            video_format_bit(VIDEO_SAND8) | video_format_bit(VIDEO_SAND10)
        } else {
            0
        };
        video_format_bit(VIDEO_I420) | video_format_bit(VIDEO_ARGB) | sand
    }

    fn video_memory(&self) -> super::display::MemoryKind {
        super::display::MemoryKind::Vc
    }

    fn set_video(&self, mut pics: Vec<VideoPicture>) -> Result<usize, DisplayError> {
        if self.display != 0 {
            return Err(DisplayError::Unsupported);
        }
        if pics.len() > vibe_abi::display::VIDEO_PLANES_MAX {
            return Err(DisplayError::InvalidArgument);
        }
        // The HVS reads from firmware memory only (the syscall layer checks this too).
        if pics.iter().any(|p| p.buffer.vc().is_none()) {
            return Err(DisplayError::WrongMemory);
        }
        // I420, ARGB and, on the HVS5 only, the SAND pictures of the Pi 4's HEVC block.
        if pics.iter().any(|p| {
            if p.sand != 0 {
                !self.hvs5
            } else {
                !p.argb && p.format != vibe_abi::display::VIDEO_I420
            }
        }) {
            return Err(DisplayError::InvalidArgument);
        }
        // Under the screen, then over it (each group in the caller's order): the top of the
        // list (over the screen) gets line memory first.
        pics.sort_by_key(|p| p.above);
        // From the top down, each plane takes line memory and a share of what the HVS and the
        // memory bus can do per second; a plane that does not fit is left out (over budget,
        // the HVS cannot fetch the screen in time and the picture drops out altogether).
        let (hz, vtotal) = self.timing.lock().map_or((60, 0), |t| {
            ((t.refresh_mhz() / 1000).max(1) as u64, t.vtotal())
        });
        // The HVS could not keep up with the planes on screen: show one fewer from now on.
        let (mode, cap) = {
            let mut st = self.st.lock();
            let flag = dispstat_euflow(st.chan);
            if self.hvs.read32(DISPSTAT) & flag != 0 {
                self.hvs.write32(DISPSTAT, flag);
                let shown = st.video.len();
                if shown > 0 && st.video_cap >= shown {
                    st.video_cap = shown - 1;
                    warn!(
                        "hvs: underflow with {} video planes: showing at most {}",
                        shown, st.video_cap
                    );
                }
            } else if pics.len() < st.video.len() {
                st.video_cap = vibe_abi::display::VIDEO_PLANES_MAX;
            }
            (st.mode, st.video_cap)
        };
        let (mut bus, mut cycles) = video::screen_load(mode.width, mode.height);
        // No timing known (a fixed firmware mode): the calibration's own figure.
        // The second screen's scanout comes out of the same HVS: its screen line, every line.
        let others = HVS[1].get().map_or(0, |h| {
            let m = h.st.lock().mode;
            let (t_hz, t_vtotal) = h.timing.lock().map_or((60, m.height as u64 * 1125 / 1080), |t| {
                ((t.refresh_mhz() / 1000).max(1) as u64, t.vtotal() as u64)
            });
            m.width as u64 * 4 * t_vtotal * t_hz
        });
        let line_budget = if vtotal == 0 {
            video::HVS5_LINE_BYTES.saturating_sub(others / (1125 * 60))
        } else {
            video::hvs5_line_budget(mode.width, vtotal, hz as u32, others)
        };
        let mut placed = Vec::with_capacity(pics.len());
        let mut used = 0;
        let mut line_bytes = 0;
        for p in pics.into_iter().rev() {
            if placed.len() >= cap {
                break;
            }
            let need = video::lbm_need(&p, self.hvs5);
            let (b, c) = video::load(&p);
            // The HVS5 (Pi 4) by what its planes read per output line, calibrated on the board;
            // the Pi 3's HVS by Linux's per-second estimate.
            let fits = if self.hvs5 {
                line_bytes + video::line_bytes(&p) <= line_budget
            } else {
                (bus + b) * hz <= video::MEMBUS_MAX && (cycles + c) * hz <= video::HVS_CYCLES_MAX
            };
            if used + need > video::LBM_WORDS || !fits {
                // The rest stay off too: the ones left out are always the lowest, which the
                // compositor relies on (it draws them itself).
                break;
            }
            line_bytes += video::line_bytes(&p);
            placed.push((p, used));
            used += need;
            bus += b;
            cycles += c;
        }
        placed.reverse();
        let shown = placed.len();
        let old = {
            let mut st = self.st.lock();
            let m = st.mode;
            if placed
                .iter()
                .any(|(p, _)| p.dst.right() > m.width || p.dst.bottom() > m.height)
            {
                return Err(DisplayError::InvalidArgument);
            }
            let prev = core::mem::replace(&mut st.video, placed);
            let gone = core::mem::replace(&mut st.video_prev, prev);
            let buf = Self::newest(&st);
            self.write_list(&mut st, buf);
            gone
        };
        // Outside the lock: giving memory back to the firmware sends a message.
        drop(old);
        Ok(shown)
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
    fn hvs5_line_budget_by_mode() {
        // The calibration's own mode gives the calibrated figure.
        assert_eq!(video::hvs5_line_budget(1920, 1125, 60, 0), video::HVS5_LINE_BYTES);
        // Bigger modes leave less for video; 4K60's screen takes all of it.
        assert_eq!(video::hvs5_line_budget(2560, 1481, 60, 0), 5_089);
        assert_eq!(video::hvs5_line_budget(3840, 2250, 30, 0), 4_820);
        assert_eq!(video::hvs5_line_budget(3840, 2250, 60, 0), 0);
        // Smaller ones leave more.
        assert!(video::hvs5_line_budget(1280, 750, 60, 0) > video::HVS5_LINE_BYTES);
        // A second 1080p60 screen takes its line every line: 7680 bytes less per line here.
        let second = 1920 * 4 * 1125 * 60;
        assert_eq!(video::hvs5_line_budget(1920, 1125, 60, second), video::HVS5_LINE_BYTES - 7680);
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
