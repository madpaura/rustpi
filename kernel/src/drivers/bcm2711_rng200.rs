//! BCM2711 hardware random number generator (Raspberry Pi 4, `brcm,bcm2711-rng200`: Broadcom's
//! RNG200), registered as the kernel entropy source like the Pi 3's `bcm2835_rng`.
//!
//! Start-up discards the first 256 Kibit the generator makes (the "less random" ones), and the
//! generator runs its own NIST health tests: a master-fail lockout stops it, `fill` then
//! restarts it and returns what it had (a short read: the CSPRNG treats it as a failed seed,
//! never as weak bytes). When the FIFO is empty `fill` sleeps ~1 ms and retries, bounded by
//! [`MAX_WAIT_MS`]; thread context only, as `bcm2835_rng::fill`.

use core::time::Duration;

use crate::drivers::entropy::{self, EntropySource};
use crate::dtb::Fdt;
use crate::mm::mmio::MmioRegion;
use crate::{info, mm, warn};

const CTRL: usize = 0x00;
const CTRL_RBGEN_MASK: u32 = 0x1fff;
const CTRL_DIV_SHIFT: u32 = 13;
const RNG_SOFT_RESET: usize = 0x04;
const RBG_SOFT_RESET: usize = 0x08;
const TOTAL_BIT_COUNT_THRESHOLD: usize = 0x10;
const INT_STATUS: usize = 0x18;
const INT_MASTER_FAIL_LOCKOUT: u32 = 1 << 31;
const FIFO_DATA: usize = 0x20;
const FIFO_COUNT: usize = 0x24;
const FIFO_COUNT_MASK: u32 = 0xff;
const FIFO_THRESHOLD_SHIFT: u32 = 8;

/// Bits made and thrown away after a (re)start.
const WARMUP_BITS: u32 = 0x40000;
/// Upper bound on sleeping for a refill of the FIFO inside one `fill` call.
pub const MAX_WAIT_MS: u32 = 1000;

struct Rng200 {
    regs: MmioRegion,
}

impl Rng200 {
    /// Stops, resets and restarts the generator (sample clock divided by 4: 1 MHz).
    fn restart(&self) {
        let r = &self.regs;
        r.write32(CTRL, r.read32(CTRL) & !CTRL_RBGEN_MASK);
        r.write32(INT_STATUS, u32::MAX);
        r.write32(RNG_SOFT_RESET, r.read32(RNG_SOFT_RESET) | 1);
        r.write32(RBG_SOFT_RESET, r.read32(RBG_SOFT_RESET) | 1);
        r.write32(RNG_SOFT_RESET, r.read32(RNG_SOFT_RESET) & !1);
        r.write32(RBG_SOFT_RESET, r.read32(RBG_SOFT_RESET) & !1);
        r.write32(TOTAL_BIT_COUNT_THRESHOLD, WARMUP_BITS);
        r.write32(FIFO_COUNT, 2 << FIFO_THRESHOLD_SHIFT);
        r.write32(CTRL, 3 << CTRL_DIV_SHIFT | CTRL_RBGEN_MASK);
    }
}

/// Maps and starts the generator, registering it as an entropy source. Returns whether one was
/// found. Call from thread context (the `rng` late-init stage).
pub fn init(fdt: &Fdt) -> bool {
    let Some(node) = fdt.find_available("brcm,bcm2711-rng200").next() else {
        return false;
    };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("rng200: node without a translatable reg");
        return false;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x1000) else {
        warn!("rng200: cannot map {:#x}", pa);
        return false;
    };
    let d: &'static Rng200 = alloc::boxed::Box::leak(alloc::boxed::Box::new(Rng200 { regs }));
    d.restart();
    entropy::register(d);
    info!("rng200: entropy source ready (BCM2711 RNG200 at {:#x})", pa);
    true
}

impl EntropySource for Rng200 {
    fn fill(&self, out: &mut [u8]) -> usize {
        if !crate::sched::is_started() || !crate::arch::cpu::irqs_enabled() {
            return 0;
        }
        let mut done = 0;
        let mut waited = 0;
        while done < out.len() {
            if self.regs.read32(INT_STATUS) & INT_MASTER_FAIL_LOCKOUT != 0 {
                warn!("rng200: health test lockout: generator restarted");
                self.restart();
                break;
            }
            let avail = (self.regs.read32(FIFO_COUNT) & FIFO_COUNT_MASK) as usize;
            if avail == 0 {
                if waited >= MAX_WAIT_MS {
                    break;
                }
                crate::sched::sleep(Duration::from_millis(1));
                waited += 1;
                continue;
            }
            for _ in 0..avail {
                let w = self.regs.read32(FIFO_DATA).to_le_bytes();
                let n = (out.len() - done).min(4);
                out[done..done + n].copy_from_slice(&w[..n]);
                done += n;
                if done == out.len() {
                    break;
                }
            }
        }
        done
    }
}
