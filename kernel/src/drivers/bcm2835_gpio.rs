//! BCM2835 GPIO pin functions (`brcm,bcm2835-gpio`): which peripheral drives a pin. Only what
//! drivers need: routing the SD card's pins to the SDHOST controller (and, later, the WiFi
//! chip's to the Arasan SDHCI).

use crate::dtb;
use crate::mm::mmio::MmioRegion;
use crate::sync::Once;
use crate::{mm, warn};

/// GPFSEL0..5: three bits per pin, ten pins per register.
const GPFSEL0: usize = 0x00;
const PINS: u32 = 54;

/// Pin functions (the 3-bit codes are not in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Function {
    Input = 0b000,
    Output = 0b001,
    Alt0 = 0b100,
    Alt1 = 0b101,
    Alt2 = 0b110,
    Alt3 = 0b111,
    Alt4 = 0b011,
    Alt5 = 0b010,
}

static GPIO: Once<MmioRegion> = Once::new();

fn regs() -> Option<&'static MmioRegion> {
    if let Some(r) = GPIO.get() {
        return Some(r);
    }
    let fdt = dtb::get();
    let node = fdt.find_compatible("brcm,bcm2835-gpio").next()?;
    let (pa, _) = fdt.translate_reg(&node).next()?;
    let r = match mm::ioremap(pa as usize, 0x100) {
        Ok(r) => r,
        Err(_) => {
            warn!("gpio: cannot map {:#x}", pa);
            return None;
        }
    };
    Some(GPIO.set(r).unwrap_or_else(|_| GPIO.get().expect("set")))
}

/// Sets the function of each pin in `pins`. Returns false without a GPIO controller (not a
/// Raspberry Pi) or for a pin out of range. Thread context; callers are serialised by init.
pub fn set_function(pins: core::ops::RangeInclusive<u32>, f: Function) -> bool {
    let Some(r) = regs() else { return false };
    for pin in pins {
        if pin >= PINS {
            return false;
        }
        let off = GPFSEL0 + (pin / 10) as usize * 4;
        let shift = (pin % 10) * 3;
        let v = r.read32(off) & !(0b111 << shift);
        r.write32(off, v | (f as u32) << shift);
    }
    true
}

/// GPPUD / GPPUDCLK0..1: the pull-up/down sequence (set the control, clock it into the pins,
/// release).
const GPPUD: usize = 0x94;
const GPPUDCLK0: usize = 0x98;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Pull {
    None = 0,
    Down = 1,
    Up = 2,
}

/// Sets the pull resistor of each pin in `pins` (BCM2835 sequence: control, wait 150 cycles,
/// clock the pins, wait, release). Thread context.
pub fn set_pull(pins: core::ops::RangeInclusive<u32>, pull: Pull) -> bool {
    let Some(r) = regs() else { return false };
    let wait = || {
        // 150 cycles of the GPIO clock: a few microseconds is plenty.
        let t = crate::time::Instant::now();
        while t.elapsed() < core::time::Duration::from_micros(5) {
            core::hint::spin_loop();
        }
    };
    let (mut lo, mut hi) = (0u32, 0u32);
    for p in pins {
        if p >= PINS {
            return false;
        }
        if p < 32 {
            lo |= 1 << p;
        } else {
            hi |= 1 << (p - 32);
        }
    }
    r.write32(GPPUD, pull as u32);
    wait();
    r.write32(GPPUDCLK0, lo);
    r.write32(GPPUDCLK0 + 4, hi);
    wait();
    r.write32(GPPUD, 0);
    r.write32(GPPUDCLK0, 0);
    r.write32(GPPUDCLK0 + 4, 0);
    true
}
