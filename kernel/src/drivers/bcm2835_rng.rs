//! BCM2835 hardware random number generator (Raspberry Pi), registered as the kernel entropy
//! source like virtio-rng.
//!
//! The generator has no usable interrupt here (it is masked), so when the FIFO is empty `fill`
//! sleeps ~1 ms in the scheduler and retries, never spinning. The total wait is bounded by
//! [`MAX_WAIT_MS`]; past that `fill` returns the bytes it has (possibly 0), and the CSPRNG
//! treats a short read as a failed (re)seed.
//!
//! `fill` sleeps, so it may only be called from thread context. Its only caller, `random.rs`,
//! seeds under a sleeping mutex from syscalls and kernel threads (documented there). As a guard,
//! `fill` returns 0 immediately if called with IRQs masked or before the scheduler runs.

use core::time::Duration;

use crate::drivers::entropy::{self, EntropySource};
use crate::dtb::Fdt;
use crate::mm::mmio::MmioRegion;
use crate::{info, mm, warn};

const CTRL: usize = 0x0;
const STATUS: usize = 0x4;
const DATA: usize = 0x8;
const INT_MASK: usize = 0x10;
const WARMUP_BITS: u32 = 0x40000;
/// Upper bound on sleeping for a refill of the FIFO inside one `fill` call.
pub const MAX_WAIT_MS: u32 = 1000;

struct Bcm2835Rng {
    regs: MmioRegion,
}

/// Maps and starts the RNG, registering it as an entropy source. Returns whether one was found.
/// Call from thread context (the `rng` late-init stage).
pub fn init(fdt: &Fdt) -> bool {
    let Some(node) = fdt.find_compatible("brcm,bcm2835-rng").next() else {
        return false;
    };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("bcm2835-rng: node without a translatable reg");
        return false;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x1000) else {
        warn!("bcm2835-rng: cannot map {:#x}", pa);
        return false;
    };
    regs.write32(INT_MASK, regs.read32(INT_MASK) | 1);
    regs.write32(STATUS, WARMUP_BITS);
    regs.write32(CTRL, 1);
    let d: &'static Bcm2835Rng =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(Bcm2835Rng { regs }));
    entropy::register(d);
    info!("bcm2835-rng: entropy source ready");
    true
}

impl EntropySource for Bcm2835Rng {
    fn fill(&self, out: &mut [u8]) -> usize {
        if !crate::sched::is_started() || !crate::arch::cpu::irqs_enabled() {
            return 0;
        }
        let mut done = 0;
        let mut waited = 0;
        while done < out.len() {
            let avail = (self.regs.read32(STATUS) >> 24) as usize;
            if avail == 0 {
                if waited >= MAX_WAIT_MS {
                    break;
                }
                crate::sched::sleep(Duration::from_millis(1));
                waited += 1;
                continue;
            }
            for _ in 0..avail {
                let w = self.regs.read32(DATA).to_le_bytes();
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
