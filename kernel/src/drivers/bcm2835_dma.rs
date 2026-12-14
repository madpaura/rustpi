//! The BCM2835 DMA controller (`brcm,bcm2835-dma`): 15 channels at 0x100 apart, each fed a
//! chain of 32-byte control blocks in RAM (transfer info, source, destination, length, stride,
//! next block). Drivers claim a channel ([`claim`]) and run one control block at a time on it
//! ([`Channel::run`]): the channel's interrupt ends the wait, so nothing polls.
//!
//! Which channels are ours is the firmware's business: `brcm,dma-channel-mask` in the device
//! tree lists the ones the VideoCore leaves to the ARM. Channels 0..=6 are full channels; 7..=14
//! are "lite" ones (half the bandwidth, no 2D, 64 KiB at most) and only used when nothing else
//! is left.
//!
//! Addresses are *bus* addresses: peripherals at 0x7e00_0000 (the device tree's `reg` values,
//! before translation) and RAM through the `/soc` `dma-ranges` alias (0xc000_0000 + PA on the
//! Pi 3, which bypasses the VideoCore's L2). The ARM's data cache is not coherent with the
//! controller: a buffer the controller reads is cleaned first, one it writes is cleaned and
//! invalidated before and invalidated after ([`crate::arch::cpu::dcache_clean_inval_poc`]).

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use crate::drivers::virtio::dma::DmaBuf;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, Once};
use crate::{dtb, info, irq, mm, warn};

// Per-channel registers.
const CS: usize = 0x00;
const CONBLK_AD: usize = 0x04;
const DEBUG: usize = 0x20;

const CS_ACTIVE: u32 = 1 << 0;
const CS_END: u32 = 1 << 1;
const CS_INT: u32 = 1 << 2;
const CS_ERROR: u32 = 1 << 8;
const CS_PRIORITY_SHIFT: u32 = 16;
const CS_PANIC_PRIORITY_SHIFT: u32 = 20;
const CS_WAIT_FOR_OUTSTANDING_WRITES: u32 = 1 << 28;
const CS_ABORT: u32 = 1 << 30;
const CS_RESET: u32 = 1 << 31;
/// DEBUG: read error, FIFO error, last AXI read not set (write 1 to clear).
const DEBUG_ERRORS: u32 = 0x7;

/// Transfer information (a control block's first word).
pub mod ti {
    /// Interrupt when this block is done.
    pub const INTEN: u32 = 1 << 0;
    /// Wait for each write's response (the data is in place when the block ends).
    pub const WAIT_RESP: u32 = 1 << 3;
    pub const DEST_INC: u32 = 1 << 4;
    /// The destination's DREQ paces the transfer (a peripheral's FIFO taking data).
    pub const DEST_DREQ: u32 = 1 << 6;
    pub const SRC_INC: u32 = 1 << 8;
    /// The source's DREQ paces the transfer (a peripheral's FIFO giving data).
    pub const SRC_DREQ: u32 = 1 << 10;
    /// The peripheral whose DREQ is used (`PERMAP`).
    pub const fn permap(dreq: u32) -> u32 {
        (dreq & 0x1f) << 16
    }
    /// Bursts of `n` + 1 words (0: single words).
    pub const fn burst(n: u32) -> u32 {
        (n & 0xf) << 12
    }
}

/// One transfer: a control block.
#[derive(Clone, Copy, Debug)]
pub struct Transfer {
    /// [`ti`] bits (`INTEN` is added).
    pub ti: u32,
    /// Bus addresses.
    pub src: u32,
    pub dst: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaError {
    /// Not done in time (a peripheral that stopped asking): the channel was reset.
    Timeout,
    /// The controller reported an error (`DEBUG` bits): the channel was reset.
    Bus(u32),
}

/// A claimed channel: one transfer at a time (its owner serialises).
pub struct Channel {
    regs: MmioRegion,
    pub number: u32,
    /// The control block (32-byte aligned: a page of its own).
    cb: DmaBuf,
    done: Event,
    /// RAM's bus address is `pa + bus_offset`.
    bus_offset: u64,
    lite: bool,
}

struct Controller {
    base_pa: u64,
    /// Channels the firmware leaves us, minus those claimed.
    free: AtomicU32,
    bus_offset: u64,
}

static CTRL: Once<Option<Controller>> = Once::new();

fn controller() -> Option<&'static Controller> {
    CTRL.call_once(|| {
        let fdt = dtb::get();
        let node = fdt.find_compatible("brcm,bcm2835-dma").next()?;
        let (pa, _) = fdt.translate_reg(&node).next()?;
        let mask = node.prop_u32("brcm,dma-channel-mask").unwrap_or(0) & 0x7fff;
        let bus_offset = dtb::dma_address(fdt, &node, 0).unwrap_or(0xc000_0000);
        info!(
            "dma: controller at {:#x}, channels {:#06x} free for the ARM",
            pa, mask
        );
        Some(Controller {
            base_pa: pa,
            free: AtomicU32::new(mask),
            bus_offset,
        })
    })
    .as_ref()
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a leaked, never freed `Channel` (see `claim`).
    let c = unsafe { &*(ctx as *const Channel) };
    let cs = c.regs.read32(CS);
    if cs & CS_INT != 0 {
        // Write-1-to-clear; ACTIVE stays 0 (the block is done).
        c.regs.write32(CS, CS_INT | CS_END);
        c.done.set();
    }
}

/// Claims a free channel for good (drivers keep theirs), its interrupt installed: a full
/// channel when one is left. `None`: no controller, or nothing left.
pub fn claim(who: &str) -> Option<&'static Channel> {
    let ctl = controller()?;
    let fdt = dtb::get();
    let node = fdt.find_compatible("brcm,bcm2835-dma").next()?;
    loop {
        let free = ctl.free.load(Ordering::Acquire);
        // Full channels first (0..=6), the lowest number; then lite ones.
        let n = (0..7u32)
            .chain(7..15)
            .find(|&n| free & (1 << n) != 0)?;
        if ctl
            .free
            .compare_exchange(free, free & !(1 << n), Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        let regs = mm::ioremap((ctl.base_pa + n as u64 * 0x100) as usize, 0x100).ok()?;
        let cb = DmaBuf::new(32)?;
        let ch: &'static Channel = crate::drivers::virtio::leak(Channel {
            regs,
            number: n,
            cb,
            done: Event::new(),
            bus_offset: ctl.bus_offset,
            lite: n >= 7,
        });
        ch.regs.write32(CS, CS_RESET);
        ch.regs.write32(DEBUG, DEBUG_ERRORS);
        // The channel's interrupt: entry `n` of the node's list (11..=14 share one line).
        let spec = dtb::irq_spec(fdt, &node, n as usize)?;
        if irq::register_spec(spec, on_irq, ch as *const Channel as usize).is_err() {
            warn!("dma: channel {}'s interrupt {} is taken", n, spec.intid);
            return None;
        }
        info!(
            "dma: channel {}{} for {}",
            n,
            if ch.lite { " (lite)" } else { "" },
            who
        );
        return Some(ch);
    }
}

impl Channel {
    /// The bus address of RAM at physical address `pa`.
    pub fn bus(&self, pa: u64) -> u32 {
        (pa + self.bus_offset) as u32
    }

    /// The largest transfer one block may do.
    pub fn max_len(&self) -> usize {
        if self.lite { 0xffff } else { 0x3fff_ffff }
    }

    /// Runs `t` and waits (sleeping) for its interrupt, up to `timeout`. The caller has done
    /// the cache maintenance of the RAM it names. On an error or a timeout the channel is
    /// reset (whatever was moved stays moved).
    pub fn run(&self, t: Transfer, timeout: Duration) -> Result<(), DmaError> {
        if t.len as usize > self.max_len() {
            return Err(DmaError::Bus(0));
        }
        let cb = &self.cb;
        cb.write::<u32>(0, t.ti | ti::INTEN);
        cb.write::<u32>(4, t.src);
        cb.write::<u32>(8, t.dst);
        cb.write::<u32>(12, t.len);
        cb.write::<u32>(16, 0); // stride
        cb.write::<u32>(20, 0); // next: none
        cb.write::<u32>(24, 0);
        cb.write::<u32>(28, 0);
        crate::arch::cpu::dcache_clean_poc(cb.va(0), 32);
        self.done.reset();
        self.regs.write32(CONBLK_AD, self.bus(cb.pa(0).as_u64()));
        self.regs.write32(
            CS,
            CS_ACTIVE
                | CS_WAIT_FOR_OUTSTANDING_WRITES
                | (8 << CS_PRIORITY_SHIFT)
                | (8 << CS_PANIC_PRIORITY_SHIFT),
        );
        let ended = self.done.wait_timeout(timeout);
        let cs = self.regs.read32(CS);
        // CS.ERROR says whether DEBUG holds an error (Linux's test too: QEMU's DEBUG keeps
        // whatever was written to it, the chip's clears on write).
        if ended && cs & CS_ERROR == 0 {
            return Ok(());
        }
        let dbg = self.regs.read32(DEBUG) & DEBUG_ERRORS;
        // Stop it: abort the block, then reset the channel.
        self.regs.write32(CS, CS_ABORT);
        self.regs.write32(CS, CS_RESET);
        self.regs.write32(DEBUG, DEBUG_ERRORS);
        if !ended && cs & CS_ACTIVE != 0 {
            Err(DmaError::Timeout)
        } else {
            Err(DmaError::Bus(dbg | (cs & CS_ERROR)))
        }
    }
}
