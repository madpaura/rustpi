//! BCM2836/7 interrupt controllers of the Raspberry Pi 2/3: the per-core "local" controller
//! (`brcm,bcm2836-l1-intc`: core timers, mailboxes, routing of the GPU interrupt) and the
//! peripheral controller (`brcm,bcm2836-armctrl-ic`), chained into local source 8.
//!
//! Flat interrupt numbers (so the handler table in `irq` is shared with the GIC):
//! * `0..=15`: IPIs, bits of each core's local mailbox 0 (one IRQ enable for all of them);
//! * `16 + n`: local source `n` (0-3 core timers, 4-7 mailboxes, 8 GPU, 9 PMU, 11 local timer);
//! * `32 + 32 * bank + irq`: armctrl (bank 0 basic, 1 = GPU 0-31, 2 = GPU 32-63).
//!
//! Everything is level triggered, device interrupts all go to core 0.

use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};

use super::cpu;
use crate::dtb::{Fdt, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::percpu;

const L_GPU_ROUTING: usize = 0x0c;
const L_TIMER_IRQ_CTL: usize = 0x40;
const L_MAILBOX_IRQ_CTL: usize = 0x50;
const L_IRQ_SOURCE: usize = 0x60;
const L_MAILBOX_SET: usize = 0x80;
const L_MAILBOX_CLR: usize = 0xc0;

const A_BASIC_PENDING: usize = 0x00;
const A_PENDING1: usize = 0x04;
const A_PENDING2: usize = 0x08;
const A_ENABLE1: usize = 0x10;
const A_ENABLE2: usize = 0x14;
const A_ENABLE_BASIC: usize = 0x18;
const A_DISABLE1: usize = 0x1c;
const A_DISABLE2: usize = 0x20;
const A_DISABLE_BASIC: usize = 0x24;

const SRC_MAILBOX0: u32 = 1 << 4;
const SRC_GPU: u32 = 1 << 8;
const IPI_MASK: u32 = 0xffff;
const LOCAL_BASE: u32 = 16;
const ARMCTRL_BASE: u32 = 32;

pub struct Bcm2836 {
    local: MmioRegion,
    armctrl: MmioRegion,
    /// Enabled armctrl lines per bank (basic uses bits 0-7), to ignore stale pending bits.
    enabled: [AtomicU32; 3],
}

/// Core number of the calling CPU.
fn this_core() -> usize {
    (cpu::mpidr() & 0xff) as usize
}

fn dsb_sy() {
    // SAFETY: a barrier has no memory-safety effect.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

impl Bcm2836 {
    /// Maps both controllers; `l1` is the `brcm,bcm2836-l1-intc` node.
    pub fn from_dtb(fdt: &Fdt, l1: &Node) -> Result<Self, &'static str> {
        let (lpa, llen) = fdt
            .translate_reg(l1)
            .next()
            .ok_or("BCM2836: local controller has no reg")?;
        let ic = fdt
            .find_compatible("brcm,bcm2836-armctrl-ic")
            .next()
            .ok_or("BCM2836: no armctrl node")?;
        let (apa, alen) = fdt
            .translate_reg(&ic)
            .next()
            .ok_or("BCM2836: armctrl has no reg")?;
        let local = mm::ioremap(lpa as usize, (llen as usize).max(0x100))
            .map_err(|_| "BCM2836: ioremap local controller")?;
        let armctrl = mm::ioremap(apa as usize, (alen as usize).max(0x28))
            .map_err(|_| "BCM2836: ioremap armctrl")?;
        Ok(Self {
            local,
            armctrl,
            enabled: [const { AtomicU32::new(0) }; 3],
        })
    }

    pub fn num_irqs(&self) -> u32 {
        ARMCTRL_BASE + 96
    }

    pub fn init_distributor(&self) {
        // Device interrupts all go to core 0.
        self.local.write32(L_GPU_ROUTING, 0);
        self.armctrl.write32(A_DISABLE1, !0);
        self.armctrl.write32(A_DISABLE2, !0);
        self.armctrl.write32(A_DISABLE_BASIC, !0);
    }

    /// Per-core setup: IPI mailbox IRQ on, nothing pending.
    pub fn init_cpu(&self) {
        let core = this_core();
        self.local.write32(L_MAILBOX_CLR + 16 * core, !0);
        self.local.write32(L_MAILBOX_IRQ_CTL + 4 * core, 1);
    }

    /// Acknowledges one pending interrupt of the calling core, `None` if there is none.
    pub fn ack(&self) -> Option<u32> {
        let core = this_core();
        let timers = self.local.read32(L_TIMER_IRQ_CTL + 4 * core) & 0xf;
        let src = self.local.read32(L_IRQ_SOURCE + 4 * core);
        // Mask by what is enabled so a stale source bit cannot spin the dispatch loop.
        let src = src & (timers | SRC_MAILBOX0 | SRC_GPU);
        if src & SRC_MAILBOX0 != 0 {
            let mb = self.local.read32(L_MAILBOX_CLR + 16 * core);
            if mb & IPI_MASK != 0 {
                let n = (mb & IPI_MASK).trailing_zeros();
                // Cleared before the handler runs: an IPI sent meanwhile is not lost.
                self.local.write32(L_MAILBOX_CLR + 16 * core, 1 << n);
                return Some(n);
            }
            // Foreign bits (firmware leftovers): drop them.
            self.local.write32(L_MAILBOX_CLR + 16 * core, mb);
        }
        if src & 0xf != 0 {
            return Some(LOCAL_BASE + (src & 0xf).trailing_zeros());
        }
        if src & SRC_GPU != 0 {
            return self.ack_armctrl();
        }
        None
    }

    fn ack_armctrl(&self) -> Option<u32> {
        // Basic pending bits 10-20 shortcut GPU IRQs and bits 8/9 do not reflect them: read the
        // GPU banks directly.
        let basic = self.armctrl.read32(A_BASIC_PENDING) & 0xff;
        let banks = [
            basic & self.enabled[0].load(Ordering::Relaxed),
            self.armctrl.read32(A_PENDING1) & self.enabled[1].load(Ordering::Relaxed),
            self.armctrl.read32(A_PENDING2) & self.enabled[2].load(Ordering::Relaxed),
        ];
        banks
            .iter()
            .enumerate()
            .find(|(_, p)| **p != 0)
            .map(|(b, p)| ARMCTRL_BASE + 32 * b as u32 + p.trailing_zeros())
    }

    fn armctrl_line(intid: u32) -> Option<(usize, u32)> {
        let n = intid.checked_sub(ARMCTRL_BASE)?;
        let bank = (n / 32) as usize;
        (bank < 3).then_some((bank, n % 32))
    }

    /// Enables `intid`; IPIs and local sources are per core (the calling one).
    pub fn enable(&self, intid: u32) {
        let core = this_core();
        match intid {
            0..=15 => self.local.write32(L_MAILBOX_IRQ_CTL + 4 * core, 1),
            16..=19 => {
                let off = L_TIMER_IRQ_CTL + 4 * core;
                self.local
                    .write32(off, self.local.read32(off) | 1 << (intid - LOCAL_BASE));
            }
            _ => {
                if let Some((bank, bit)) = Self::armctrl_line(intid) {
                    self.enabled[bank].fetch_or(1 << bit, Ordering::Relaxed);
                    let reg = [A_ENABLE_BASIC, A_ENABLE1, A_ENABLE2][bank];
                    self.armctrl.write32(reg, 1 << bit);
                }
            }
        }
    }

    pub fn disable(&self, intid: u32) {
        let core = this_core();
        match intid {
            // The IPI mailbox stays on: it is shared by all IPIs.
            0..=15 => {}
            16..=19 => {
                let off = L_TIMER_IRQ_CTL + 4 * core;
                self.local
                    .write32(off, self.local.read32(off) & !(1 << (intid - LOCAL_BASE)));
            }
            _ => {
                if let Some((bank, bit)) = Self::armctrl_line(intid) {
                    self.enabled[bank].fetch_and(!(1 << bit), Ordering::Relaxed);
                    let reg = [A_DISABLE_BASIC, A_DISABLE1, A_DISABLE2][bank];
                    self.armctrl.write32(reg, 1 << bit);
                }
            }
        }
    }

    /// Sends IPI `n` (0-15) to kernel CPU `cpu`.
    pub fn send_sgi(&self, n: u32, cpu: usize) {
        let core = (percpu::get(cpu).mpidr() & 0xff) as usize;
        // Make the data the IPI handler will look at visible before the mailbox write.
        dsb_sy();
        self.local.write32(L_MAILBOX_SET + 16 * core, 1 << n);
    }
}
