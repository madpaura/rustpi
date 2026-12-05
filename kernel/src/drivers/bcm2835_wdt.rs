//! BCM2835 power-management watchdog: machine reset and power off on the Raspberry Pi, which
//! has no PSCI. The firmware treats boot partition 63 as "halt", so setting it before a watchdog
//! reset turns the reset into a power off. On QEMU `raspi3b` with `-no-reboot` either one ends
//! the run.
//!
//! The registers are mapped at boot ([`init`], from `kmain`), never at panic time.

use crate::dtb::Fdt;
use crate::mm::mmio::MmioRegion;
use crate::sync::Once;
use crate::{mm, warn};

const PM_RSTC: usize = 0x1c;
const PM_RSTS: usize = 0x20;
const PM_WDOG: usize = 0x24;
const PASSWORD: u32 = 0x5a00_0000;
const RSTC_WRCFG_CLR: u32 = 0xffff_ffcf;
const RSTC_WRCFG_FULL_RESET: u32 = 0x20;
/// All of RSTS bits for "boot partition 63" (halt), as Linux's `bcm2835_power_off`.
const RSTS_HALT: u32 = 0x555;
/// Watchdog timeout in ticks of 16 us: shortest practical delay.
const WDOG_TICKS: u32 = 10;

static REGS: Once<MmioRegion> = Once::new();

/// New `PM_RSTS` value that selects the halt partition.
pub const fn rsts_halt(rsts: u32) -> u32 {
    PASSWORD | (rsts | RSTS_HALT)
}

/// New `PM_RSTC` value that arms a full reset on watchdog expiry.
pub const fn rstc_full_reset(rstc: u32) -> u32 {
    PASSWORD | (rstc & RSTC_WRCFG_CLR) | RSTC_WRCFG_FULL_RESET
}

/// Finds and maps the watchdog. Returns whether one is present.
pub fn init(fdt: &Fdt) -> bool {
    let node = fdt
        .find_compatible("brcm,bcm2835-pm-wdt")
        .next()
        .or_else(|| fdt.find_compatible("brcm,bcm2835-pm").next());
    let Some(node) = node else { return false };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("wdt: PM node without a translatable reg");
        return false;
    };
    match mm::ioremap(pa as usize, 0x1000) {
        Ok(r) => {
            let _ = REGS.set(r);
            true
        }
        Err(_) => {
            warn!("wdt: cannot map PM at {:#x}", pa);
            false
        }
    }
}

pub fn available() -> bool {
    REGS.get().is_some()
}

fn reset_now(r: &MmioRegion) {
    r.write32(PM_WDOG, PASSWORD | WDOG_TICKS);
    r.write32(PM_RSTC, rstc_full_reset(r.read32(PM_RSTC)));
}

/// Resets the machine. Returns only if the watchdog is not mapped; otherwise waits (in `wfi`)
/// for the reset to hit.
pub fn reset() {
    let Some(r) = REGS.get() else { return };
    reset_now(r);
    crate::arch::cpu::halt()
}

/// Powers the machine off (halt partition + reset). Returns only without a mapped watchdog.
pub fn power_off() {
    let Some(r) = REGS.get() else { return };
    r.write32(PM_RSTS, rsts_halt(r.read32(PM_RSTS)));
    reset_now(r);
    crate::arch::cpu::halt()
}
