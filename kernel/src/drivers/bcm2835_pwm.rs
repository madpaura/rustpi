//! BCM2835 PWM (`brcm,bcm2835-pwm` at 0x7e20c000): two channels, 0 on GPIO 18 and 1 on GPIO 19
//! (alternate function 5), for `object::bus` (`PWM_*`). Each runs in mark-space mode: high for
//! `DAT` clocks of every `RNG`. The PWM clock comes from the clock manager (`brcm,bcm2835-cprman`):
//! the 19.2 MHz crystal halved, 9.6 MHz (104 ns steps, periods up to 447 s). On the Pi 4
//! (`brcm,bcm2711-cprman`) the crystal is 54 MHz: divided by 5, 10.8 MHz (93 ns steps, up to
//! 397 s); an integer divider keeps the clock free of the fractional divider's jitter.
//!
//! The firmware drives the headphone jack with the same block and clock, so a channel is
//! refused while a VideoCore audio service is open, and the other way round
//! (`object::vc_service::audio_open`).

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use crate::dtb;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};

const CTL: usize = 0x00;
const RNG1: usize = 0x10;
const DAT1: usize = 0x14;
/// Channel 2's registers sit 0x10 after channel 1's; its CTL bits 8 above.
const CH_STRIDE: usize = 0x10;

const CTL_PWEN: u32 = 1 << 0;
const CTL_MSEN: u32 = 1 << 7;

/// Clock manager: PWM clock control and divider.
const CM_PWMCTL: usize = 0xa0;
const CM_PWMDIV: usize = 0xa4;
const CM_PASSWD: u32 = 0x5a << 24;
const CM_SRC_OSC: u32 = 1;
const CM_ENAB: u32 = 1 << 4;
const CM_BUSY: u32 = 1 << 7;
pub struct Pwm {
    regs: MmioRegion,
    cm: MmioRegion,
    lock: SpinLock<()>,
    /// The crystal's divider and the PWM clock it gives.
    divi: u32,
    hz: u64,
}

static PWM: Once<Option<Pwm>> = Once::new();
/// Channels a program has open (bit per channel).
static OPEN: AtomicU32 = AtomicU32::new(0);

pub fn get() -> Option<&'static Pwm> {
    if let Some(p) = PWM.get() {
        return p.as_ref();
    }
    let fdt = dtb::get();
    // `status` deliberately not checked: the firmware's tree has the PWM "disabled" unless an
    // overlay enables it (Linux's pin choice); opening a channel takes its pin. Pi-only
    // compatibles.
    let map = |compat: &str, len: usize| {
        let n = fdt.find_compatible(compat).next()?;
        let (pa, _) = fdt.translate_reg(&n).next()?;
        mm::ioremap(pa as usize, len).ok()
    };
    // The crystal: 19.2 MHz on the BCM2835/7, 54 MHz on the BCM2711.
    let cm = map("brcm,bcm2835-cprman", 0x100)
        .map(|cm| (cm, 2, 9_600_000))
        .or_else(|| map("brcm,bcm2711-cprman", 0x100).map(|cm| (cm, 5, 10_800_000)));
    let p = match (map("brcm,bcm2835-pwm", 0x28), cm) {
        (Some(regs), Some((cm, divi, hz))) => Some(Pwm {
            regs,
            cm,
            lock: SpinLock::new(()),
            divi,
            hz,
        }),
        _ => None,
    };
    PWM.set(p).unwrap_or_else(|_| PWM.get().expect("set")).as_ref()
}

/// Is any channel open?
pub fn in_use() -> bool {
    OPEN.load(Ordering::Acquire) != 0
}

/// Takes channel `ch` (0 or 1): false if it is open already.
pub fn take(ch: u32) -> bool {
    OPEN.fetch_or(1 << ch, Ordering::AcqRel) & (1 << ch) == 0
}

pub fn give_back(ch: u32) {
    if let Some(p) = get() {
        p.set(ch, 0, 0);
    }
    OPEN.fetch_and(!(1 << ch), Ordering::AcqRel);
}

impl Pwm {
    /// Clocks of the PWM clock in `ns` nanoseconds.
    pub fn ticks(&self, ns: u64) -> u64 {
        ns * self.hz / 1_000_000_000
    }

    /// Starts the 9.6 MHz (Pi 4: 10.8 MHz) PWM clock (the firmware's audio may have left it at another rate).
    pub fn start_clock(&self) {
        let _g = self.lock.lock();
        let cm = &self.cm;
        if cm.read32(CM_PWMCTL) & (CM_ENAB | 0xf) == (CM_ENAB | CM_SRC_OSC) && cm.read32(CM_PWMDIV) >> 12 == self.divi {
            return;
        }
        cm.write32(CM_PWMCTL, CM_PASSWD | (cm.read32(CM_PWMCTL) & !CM_ENAB & 0xff));
        // The clock stops within a few of its own cycles.
        let t = crate::time::Instant::now();
        while cm.read32(CM_PWMCTL) & CM_BUSY != 0 && t.elapsed() < Duration::from_micros(200) {
            core::hint::spin_loop();
        }
        cm.write32(CM_PWMDIV, CM_PASSWD | self.divi << 12);
        cm.write32(CM_PWMCTL, CM_PASSWD | CM_SRC_OSC);
        cm.write32(CM_PWMCTL, CM_PASSWD | CM_SRC_OSC | CM_ENAB);
    }

    /// Channel `ch` high for `duty` of every `period` clocks (`period == 0`: off, the pin low).
    pub fn set(&self, ch: u32, period: u32, duty: u32) {
        let _g = self.lock.lock();
        let r = &self.regs;
        let off = ch as usize * CH_STRIDE;
        let shift = ch * 8;
        let ctl = r.read32(CTL) & !((CTL_PWEN | CTL_MSEN | 0x7e) << shift);
        if period == 0 {
            r.write32(CTL, ctl);
            r.write32(DAT1 + off, 0);
            return;
        }
        r.write32(RNG1 + off, period);
        r.write32(DAT1 + off, duty.min(period));
        r.write32(CTL, ctl | (CTL_PWEN | CTL_MSEN) << shift);
    }
}
