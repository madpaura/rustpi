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
/// Most requests are answered in microseconds, but powering a domain with "wait" (the USB
/// controller on a Pi 3) took more than 500 ms on real hardware.
const TIMEOUT: Duration = Duration::from_secs(3);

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
    let Some(bus) = dtb::dma_address(fdt, &node, buf_pa).and_then(|b| u32::try_from(b).ok()) else {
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

/// Powers firmware power domain `device` on or off and waits for it (tag 0x28001). Returns
/// whether the domain is on afterwards. Thread context.
pub fn set_power(device: u32, on: bool) -> Result<bool, MboxError> {
    const TAG_SET_POWER_STATE: u32 = 0x0002_8001;
    // State bit 0: on; bit 1: wait until stable. Answer bit 1: no such device.
    let mut msg = [0u32; 16];
    let n = build(&mut msg, &[(TAG_SET_POWER_STATE, &[device, on as u32 | 2])])?;
    let msg = &mut msg[..n];
    property(msg)?;
    let v = find(msg, TAG_SET_POWER_STATE).ok_or(MboxError::Firmware(TAG_SET_POWER_STATE))?;
    Ok(v.get(1).is_some_and(|s| s & 2 == 0 && (s & 1 == 1) == on))
}

/// The board's Ethernet MAC address (tag 0x10003), as the firmware knows it: the LAN9514 of a
/// Pi 3 has no EEPROM of its own.
pub fn board_mac() -> Option<[u8; 6]> {
    const TAG_GET_BOARD_MAC: u32 = 0x0001_0003;
    let mut msg = [0u32; 16];
    let n = build(&mut msg, &[(TAG_GET_BOARD_MAC, &[0, 0])]).ok()?;
    let msg = &mut msg[..n];
    property(msg).ok()?;
    let v = find(msg, TAG_GET_BOARD_MAC)?;
    let b: [u8; 8] = [v.first()?.to_le_bytes(), v.get(1)?.to_le_bytes()]
        .concat()
        .try_into()
        .ok()?;
    let mac = [b[0], b[1], b[2], b[3], b[4], b[5]];
    (mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}

/// The value words of `tag` in a reply, whether or not the firmware set the tag's response bit
/// (it does not for the GPIO expander's tags: Linux ignores the bit and so must we).
pub fn find_any(msg: &[u32], tag: u32) -> Option<&[u32]> {
    let mut i = 2;
    while i + 3 <= msg.len() && msg[i] != 0 {
        let end = i.checked_add(3)?.checked_add(msg[i + 1] as usize / 4)?;
        if end > msg.len() {
            return None;
        }
        if msg[i] == tag {
            return Some(&msg[i + 3..end]);
        }
        i = end;
    }
    None
}

/// The board's serial number (tag 0x10004).
pub fn board_serial() -> Option<u64> {
    const TAG_GET_BOARD_SERIAL: u32 = 0x0001_0004;
    let mut msg = [0u32; 16];
    let n = build(&mut msg, &[(TAG_GET_BOARD_SERIAL, &[0, 0])]).ok()?;
    let msg = &mut msg[..n];
    property(msg).ok()?;
    let v = find(msg, TAG_GET_BOARD_SERIAL)?;
    Some(*v.first()? as u64 | (*v.get(1)? as u64) << 32)
}

/// Sets line `pin` of the firmware's GPIO expander (Pi 3: 0 = BT_ON, 1 = WL_ON; numbered from 128
/// in the firmware's interface). Thread context.
pub fn set_expander_gpio(pin: u32, high: bool) -> Result<(), MboxError> {
    const TAG_SET_GPIO_STATE: u32 = 0x0003_8041;
    let mut msg = [0u32; 16];
    let n = build(&mut msg, &[(TAG_SET_GPIO_STATE, &[128 + pin, high as u32])])?;
    let msg = &mut msg[..n];
    property(msg)?;
    let v = find_any(msg, TAG_SET_GPIO_STATE).ok_or(MboxError::Firmware(TAG_SET_GPIO_STATE))?;
    // The answer's first word is 0 on success.
    match v.first() {
        Some(0) | None => Ok(()),
        Some(&e) => Err(MboxError::Firmware(e)),
    }
}

/// Reads line `pin` of the firmware's GPIO expander: whether it is high. Thread context.
pub fn expander_gpio(pin: u32) -> Result<bool, MboxError> {
    const TAG_GET_GPIO_STATE: u32 = 0x0003_0041;
    let mut msg = [0u32; 16];
    let n = build(&mut msg, &[(TAG_GET_GPIO_STATE, &[128 + pin, 0])])?;
    let msg = &mut msg[..n];
    property(msg)?;
    let v = find_any(msg, TAG_GET_GPIO_STATE).ok_or(MboxError::Firmware(TAG_GET_GPIO_STATE))?;
    // Answer: a status word where the line's number was (0 on success, as Linux reads it),
    // then the line's state.
    match v {
        [0, s, ..] => Ok(*s != 0),
        [e, ..] => Err(MboxError::Firmware(*e)),
        [] => Err(MboxError::Firmware(TAG_GET_GPIO_STATE)),
    }
}

/// The CPU physical address of bus address `bus` (inverse of [`bus_address`]).
pub fn cpu_address(bus: u32) -> u64 {
    // The Pi 3's aliases (0x0, 0x4, 0x8, 0xc in the top two bits) all name the same RAM.
    (bus & 0x3fff_ffff) as u64
}
