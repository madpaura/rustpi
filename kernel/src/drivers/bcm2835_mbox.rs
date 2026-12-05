//! VideoCore mailbox of the BCM2835/6/7 (Raspberry Pi): the ARM asks the GPU firmware for things
//! (a framebuffer, clocks, the board serial...) through the "property" channel (8).
//!
//! A request is a buffer of `u32` words in RAM, 16-byte aligned, handed to the GPU by its *bus*
//! address (the `/soc` `dma-ranges`: 0xc000_0000 + PA on the Pi 3, the alias that bypasses the
//! GPU's L2). The GPU does not snoop the ARM caches, so the buffer is cleaned and invalidated to
//! the point of coherency before the request and invalidated again after the reply.
//!
//! Replies are interrupt driven (mailbox 0 "I have data", armctrl basic IRQ 1): the handler
//! pops the reply, which lowers the level-triggered line, and wakes the waiter. One request at a
//! time ([`property`] holds a sleeping lock); thread context only.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use crate::arch::cpu;
use crate::drivers::virtio::dma::DmaBuf;
use crate::dtb::{self, Fdt};
use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, Mutex, Once};
use crate::{info, irq, mm, warn};

/// Mailbox 0 (GPU -> ARM) read, status and configuration; mailbox 1 (ARM -> GPU) write, status.
const MBOX0_READ: usize = 0x00;
const MBOX0_STATUS: usize = 0x18;
const MBOX0_CONFIG: usize = 0x1c;
const MBOX1_WRITE: usize = 0x20;
const MBOX1_STATUS: usize = 0x38;
const STATUS_FULL: u32 = 1 << 31;
const STATUS_EMPTY: u32 = 1 << 30;
/// MBOX0_CONFIG: interrupt when mailbox 0 has data.
const CONFIG_DATA_IRQ: u32 = 1 << 0;
const CHANNEL_PROPERTY: u32 = 8;

const REQUEST: u32 = 0;
const RESPONSE_OK: u32 = 0x8000_0000;
/// Largest request, in words (one page would do; this bounds the copy).
pub const MAX_WORDS: usize = 256;
/// The firmware answers in microseconds; a missing answer is a broken mailbox, not a slow one.
const TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MboxError {
    /// No mailbox in the device tree (not a Raspberry Pi), or it could not be set up.
    Absent,
    /// The request does not fit [`MAX_WORDS`] or is malformed.
    BadRequest,
    /// Mailbox 1 full: the GPU is not taking requests.
    Busy,
    Timeout,
    /// The firmware answered with an error (or not for our buffer).
    Firmware(u32),
}

struct Mailbox {
    regs: MmioRegion,
    buf: DmaBuf,
    /// Bus address of `buf` as the GPU sees it.
    bus: u32,
    lock: Mutex<()>,
    reply: AtomicU32,
    done: Event,
}

static MBOX: Once<Mailbox> = Once::new();

/// Maps the mailbox, if the device tree has one, and enables its reply interrupt. Thread context
/// (late init, before the display stage).
pub fn init(fdt: &Fdt) -> bool {
    let Some(node) = fdt.find_compatible("brcm,bcm2835-mbox").next() else {
        return false;
    };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("mbox: node without a translatable reg");
        return false;
    };
    let Some(spec) = dtb::irq_spec(fdt, &node, 0) else {
        warn!("mbox: node without an interrupt");
        return false;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x40) else {
        warn!("mbox: cannot map {:#x}", pa);
        return false;
    };
    let Some(buf) = DmaBuf::new(MAX_WORDS * 4) else {
        warn!("mbox: no memory for the request buffer");
        return false;
    };
    let buf_pa = buf.pa(0).as_usize() as u64;
    let Some(bus) = bus_address(fdt, &node, buf_pa).and_then(|b| u32::try_from(b).ok()) else {
        warn!(
            "mbox: request buffer {:#x} has no 32-bit bus address",
            buf_pa
        );
        return false;
    };
    // Stale replies (firmware leftovers) would be taken for ours. The FIFO holds 8 words: a
    // mailbox that never reads empty is broken, not busy.
    for _ in 0..16 {
        if regs.read32(MBOX0_STATUS) & STATUS_EMPTY != 0 {
            break;
        }
        regs.read32(MBOX0_READ);
    }
    let m = match MBOX.set(Mailbox {
        regs,
        buf,
        bus,
        lock: Mutex::new(()),
        reply: AtomicU32::new(0),
        done: Event::new(),
    }) {
        Ok(m) => m,
        Err(_) => return true,
    };
    if irq::register_spec(spec, on_irq, m as *const Mailbox as usize).is_err() {
        warn!("mbox: interrupt {} already taken", spec.intid);
        return false;
    }
    m.regs.write32(MBOX0_CONFIG, CONFIG_DATA_IRQ);
    info!(
        "mbox: VideoCore mailbox at {:#x}, buffer at bus {:#x}",
        pa, bus
    );
    true
}

pub fn available() -> bool {
    MBOX.get().is_some()
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the `&'static Mailbox` registered in `init`.
    let m = unsafe { &*(ctx as *const Mailbox) };
    // Pop everything (it lowers the line); only replies on our channel count. Bounded like the
    // drain in `init`.
    for _ in 0..16 {
        if m.regs.read32(MBOX0_STATUS) & STATUS_EMPTY != 0 {
            break;
        }
        let v = m.regs.read32(MBOX0_READ);
        if v & 0xf == CHANNEL_PROPERTY {
            m.reply.store(v, Ordering::Release);
            m.done.set();
        }
    }
}

/// Sends the property request in `msg` (whole message: `msg[0]` = size in bytes, `msg[1]` = 0,
/// tags, end tag 0) and replaces it with the firmware's answer. Sleeps; thread context only.
pub fn property(msg: &mut [u32]) -> Result<(), MboxError> {
    let m = MBOX.get().ok_or(MboxError::Absent)?;
    if msg.len() < 3 || msg.len() > MAX_WORDS || msg[0] as usize != msg.len() * 4 {
        return Err(MboxError::BadRequest);
    }
    let _g = m.lock.lock();
    for (i, w) in msg.iter().enumerate() {
        m.buf.write(i * 4, *w);
    }
    // The GPU reads RAM directly: our words must be there, and no dirty line may be written
    // back over its answer later.
    cpu::dcache_clean_inval_poc(m.buf.va(0), msg.len() * 4);
    if m.regs.read32(MBOX1_STATUS) & STATUS_FULL != 0 {
        return Err(MboxError::Busy);
    }
    m.done.reset();
    m.regs
        .write32(MBOX1_WRITE, (m.bus & !0xf) | CHANNEL_PROPERTY);
    if !m.done.wait_timeout(TIMEOUT) {
        return Err(MboxError::Timeout);
    }
    let reply = m.reply.load(Ordering::Acquire);
    if reply & !0xf != m.bus & !0xf {
        return Err(MboxError::Firmware(reply));
    }
    cpu::dcache_clean_inval_poc(m.buf.va(0), msg.len() * 4);
    for (i, w) in msg.iter_mut().enumerate() {
        *w = m.buf.read(i * 4);
    }
    if msg[1] != RESPONSE_OK {
        return Err(MboxError::Firmware(msg[1]));
    }
    Ok(())
}

/// Builds a property message from `(tag, value words)` pairs; each tag's buffer is as long as
/// its value words. Returns the number of words used in `out`.
pub fn build(out: &mut [u32], tags: &[(u32, &[u32])]) -> Result<usize, MboxError> {
    let mut n = 2;
    let mut push = |v: u32, n: &mut usize| -> Result<(), MboxError> {
        *out.get_mut(*n).ok_or(MboxError::BadRequest)? = v;
        *n += 1;
        Ok(())
    };
    for &(tag, vals) in tags {
        push(tag, &mut n)?;
        push((vals.len() * 4) as u32, &mut n)?;
        push(REQUEST, &mut n)?;
        for &v in vals {
            push(v, &mut n)?;
        }
    }
    push(0, &mut n)?;
    *out.get_mut(0).ok_or(MboxError::BadRequest)? = (n * 4) as u32;
    *out.get_mut(1).ok_or(MboxError::BadRequest)? = REQUEST;
    Ok(n)
}

/// The value words of `tag` in a reply built by [`build`] (`None` if absent or not answered).
pub fn find(msg: &[u32], tag: u32) -> Option<&[u32]> {
    let mut i = 2;
    while i + 3 <= msg.len() && msg[i] != 0 {
        let len = msg[i + 1] as usize / 4;
        let end = i.checked_add(3)?.checked_add(len)?;
        if end > msg.len() {
            return None;
        }
        if msg[i] == tag {
            return (msg[i + 2] & RESPONSE_OK != 0).then(|| &msg[i + 3..end]);
        }
        i = end;
    }
    None
}

/// The GPU's view of physical address `pa`: the parent bus's `dma-ranges` (child = bus address,
/// parent = CPU physical address), else the Pi's 0xc000_0000 alias.
fn bus_address(fdt: &Fdt, node: &dtb::Node, pa: u64) -> Option<u64> {
    let bus = fdt.parent_of(node)?;
    let Some(ranges) = bus.prop("dma-ranges") else {
        return Some(0xc000_0000 + pa);
    };
    let (cac, csc) = bus.child_cells();
    let pac = fdt.parent_of(&bus).map_or(2, |p| p.child_cells().0);
    let (cac, pac, csc) = (cac as usize, pac as usize, csc as usize);
    let stride = 4 * (cac + pac + csc);
    if stride == 0 || cac > 2 || pac > 2 || csc > 2 {
        return None;
    }
    let cells = |off: usize, n: usize| -> Option<u64> {
        (0..n).try_fold(0u64, |acc, i| {
            let b = ranges.get(off + 4 * i..off + 4 * i + 4)?;
            Some(acc << 32 | u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64)
        })
    };
    let mut off = 0;
    while off + stride <= ranges.len() {
        let child = cells(off, cac)?;
        let parent = cells(off + 4 * cac, pac)?;
        let size = cells(off + 4 * (cac + pac), csc)?;
        if pa >= parent && pa - parent < size {
            return child.checked_add(pa - parent);
        }
        off += stride;
    }
    None
}

/// The CPU physical address of bus address `bus` (inverse of [`bus_address`]).
pub fn cpu_address(bus: u32) -> u64 {
    // The Pi 3's aliases (0x0, 0x4, 0x8, 0xc in the top two bits) all name the same RAM.
    (bus & 0x3fff_ffff) as u64
}
