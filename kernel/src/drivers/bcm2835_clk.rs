//! Raspberry Pi ARM clock, through the VideoCore firmware ([`super::bcm2835_mbox`]).
//!
//! The firmware starts the ARM cores at its low ("idle") frequency — 600 MHz on a Pi 3 — and
//! leaves raising it to the operating system (Linux's cpufreq driver). Nothing else here does
//! it, so [`init`] asks for the maximum the firmware allows (1.2 GHz on a Pi 3 Model B). The
//! firmware still protects the chip: it lowers the clock itself when the SoC gets too hot or
//! the supply voltage drops. `armclk=keep` on the command line leaves the clock alone.
//!
//! An on-demand governor then follows the load ([`governor`]): after a second with every core
//! nearly idle it lowers the clock to the firmware's minimum (600 MHz), and the first CPU that
//! leaves idle with work, or a program entering the kernel (a system call or fault from EL0), raises
//! it again (the idle loop and the EL0 entry wake the governor through [`work_started`]). An idle system makes no wake-ups for it. `armclk=max` keeps the maximum,
//! `armclk=keep` leaves the clock alone.

use super::bcm2835_mbox::{self as mbox, MboxError};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use crate::{bootargs, info, warn};

const TAG_GET_CLOCK_RATE: u32 = 0x0003_0002;
const TAG_GET_MAX_CLOCK_RATE: u32 = 0x0003_0004;
const TAG_GET_MIN_CLOCK_RATE: u32 = 0x0003_0007;
const TAG_SET_CLOCK_RATE: u32 = 0x0003_8002;
const TAG_GET_CLOCK_RATE_MEASURED: u32 = 0x0003_0047;
const CLOCK_ARM: u32 = 3;
/// The VPU ("core") clock: peripherals such as the SD host divide it.
const CLOCK_CORE: u32 = 4;

/// The core clock in Hz, if the firmware says.
pub fn core_clock_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_CLOCK_RATE, CLOCK_CORE)
        .ok()
        .filter(|&hz| hz > 0)
}

/// The core (VPU) clock as the firmware measures it now, in Hz. With `dtoverlay=disable-bt` the
/// Pi 3's core runs at up to 400 MHz while the nominal rate reads 250: the I2C and SPI dividers
/// must use what is really ticking.
pub fn core_clock_measured_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_CLOCK_RATE_MEASURED, CLOCK_CORE)
        .ok()
        .filter(|&hz| hz > 0)
        .or_else(core_clock_hz)
}

/// The highest the core clock goes (it follows ARM turbo: 400 MHz with `disable-bt`): a
/// divider computed from it never runs a bus above its target, whatever the governor does.
pub fn core_clock_max_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_MAX_CLOCK_RATE, CLOCK_CORE)
        .ok()
        .filter(|&hz| hz > 0)
        .or_else(core_clock_hz)
}

/// The UART clock in Hz (the PL011's reference, from which it divides the baud rate), if the
/// firmware says.
pub fn uart_clock_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_CLOCK_RATE, 2).ok().filter(|&hz| hz > 0)
}

/// The EMMC clock in Hz (the Arasan SDHCI's base clock), if the firmware says.
pub fn emmc_clock_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_CLOCK_RATE, 1).ok().filter(|&hz| hz > 0)
}

/// The BCM2711's EMMC2 clock (the Pi 4's SD card controller's base clock), from the firmware.
pub fn emmc2_clock_hz() -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    get_clock(TAG_GET_CLOCK_RATE, 12).ok().filter(|&hz| hz > 0)
}

const TAG_SET_CLOCK_STATE: u32 = 0x0003_8001;

/// Turns firmware clock `clock` on at its maximum rate (a block's clock while a program uses
/// it: the HEVC decoder's). The rate set, if the firmware says.
pub fn set_max(clock: u32) -> Option<u32> {
    if !mbox::available() {
        return None;
    }
    let max = get_clock(TAG_GET_MAX_CLOCK_RATE, clock).ok()?;
    set_state_rate(clock, true, max)
}

/// Lowers firmware clock `clock` to its minimum and turns it off.
pub fn set_min(clock: u32) {
    if !mbox::available() {
        return;
    }
    let min = get_clock(TAG_GET_MIN_CLOCK_RATE, clock).unwrap_or(0);
    let _ = set_state_rate(clock, false, min);
}

fn set_state_rate(clock: u32, on: bool, rate: u32) -> Option<u32> {
    let mut msg = [0u32; 24];
    // State word: bit 0 on. The rate's third word 1: no turbo (no voltage change for it).
    let tags: &[(u32, &[u32])] = if on {
        &[
            (TAG_SET_CLOCK_STATE, &[clock, 1]),
            (TAG_SET_CLOCK_RATE, &[clock, rate, 1]),
        ]
    } else {
        &[
            (TAG_SET_CLOCK_RATE, &[clock, rate, 1]),
            (TAG_SET_CLOCK_STATE, &[clock, 0]),
        ]
    };
    let n = mbox::build(&mut msg, tags).ok()?;
    let msg = &mut msg[..n];
    mbox::property(msg).ok()?;
    mbox::find(msg, TAG_SET_CLOCK_RATE).and_then(|v| v.get(1).copied())
}

fn get(tag: u32) -> Result<u32, MboxError> {
    get_clock(tag, CLOCK_ARM)
}

fn get_clock(tag: u32, clock: u32) -> Result<u32, MboxError> {
    let mut msg = [0u32; 16];
    let n = mbox::build(&mut msg, &[(tag, &[clock, 0])])?;
    let msg = &mut msg[..n];
    mbox::property(msg)?;
    mbox::find(msg, tag)
        .and_then(|v| v.get(1).copied())
        .ok_or(MboxError::Firmware(tag))
}

fn set(rate: u32) -> Result<u32, MboxError> {
    let mut msg = [0u32; 16];
    // Third word 0: let the firmware raise the voltage ("turbo") the rate needs.
    let n = mbox::build(&mut msg, &[(TAG_SET_CLOCK_RATE, &[CLOCK_ARM, rate, 0])])?;
    let msg = &mut msg[..n];
    mbox::property(msg)?;
    mbox::find(msg, TAG_SET_CLOCK_RATE)
        .and_then(|v| v.get(1).copied())
        .ok_or(MboxError::Firmware(TAG_SET_CLOCK_RATE))
}

/// Raises the ARM clock to the firmware's maximum (late init, after the mailbox). Thread context.
pub fn init() {
    if !mbox::available() || bootargs::value("armclk") == Some("keep") {
        return;
    }
    let mhz = |hz: u32| hz / 1_000_000;
    let (cur, max) = match (get(TAG_GET_CLOCK_RATE), get(TAG_GET_MAX_CLOCK_RATE)) {
        (Ok(c), Ok(m)) => (c, m),
        (Err(e), _) | (_, Err(e)) => {
            warn!("clock: cannot read the ARM clock: {:?}", e);
            return;
        }
    };
    if max <= cur {
        info!("clock: ARM at {} MHz (its maximum)", mhz(cur));
        return;
    }
    match set(max) {
        Ok(now) => {
            let measured = get(TAG_GET_CLOCK_RATE_MEASURED).map(mhz).unwrap_or(0);
            info!(
                "clock: ARM {} -> {} MHz (maximum {}, measured {} MHz)",
                mhz(cur),
                mhz(now),
                mhz(max),
                measured
            );
        }
        Err(e) => {
            warn!("clock: cannot raise the ARM clock to {} MHz: {:?}", mhz(max), e);
            return;
        }
    }
    if bootargs::value("armclk") == Some("max") {
        return;
    }
    let min = get(TAG_GET_MIN_CLOCK_RATE).unwrap_or(0);
    if min == 0 || min >= max {
        return;
    }
    let _ = RATES.set((min, max));
    match crate::sched::spawn("cpufreq", governor) {
        Ok(_) => info!("clock: on demand, {} .. {} MHz", mhz(min), mhz(max)),
        Err(_) => warn!("clock: cannot start the governor"),
    }
}

// ---- the on-demand governor ---------------------------------------------------------------------

/// (minimum, maximum) ARM clock in Hz, once the governor runs.
static RATES: crate::sync::Once<(u32, u32)> = crate::sync::Once::new();
/// The clock is at the minimum: a CPU leaving idle with work should wake the governor.
static LOW: AtomicBool = AtomicBool::new(false);
static WAKE: crate::sync::Event = crate::sync::Event::new();
/// Clock changes, for `hwinfo` and tests.
static SWITCHES: AtomicU64 = AtomicU64::new(0);
/// Holders of the maximum clock (an open mini UART: its baud rate follows the core clock,
/// which follows the ARM clock's turbo state).
static HOLD: AtomicU32 = AtomicU32::new(0);

/// Keeps the ARM clock (and so the core clock) at its maximum until [`release_max`]. Raises it
/// now if the governor had lowered it. Thread context.
pub fn hold_max() {
    HOLD.fetch_add(1, Ordering::AcqRel);
    if let Some(&(_, max)) = RATES.get()
        && LOW.swap(false, Ordering::AcqRel)
    {
        let _ = set(max);
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        // The governor wakes, finds the clock high, and sets it again (harmless).
        WAKE.set();
    }
}

pub fn release_max() {
    HOLD.fetch_sub(1, Ordering::AcqRel);
}

/// Called by the idle loop when its CPU found work: wakes the governor if the clock is low.
/// One load when the clock is high (the usual busy case); IRQs masked, so no allocation.
#[inline]
pub fn work_started() {
    if LOW.load(Ordering::Relaxed) && LOW.swap(false, Ordering::AcqRel) {
        WAKE.set();
    }
}

/// How often the governor looks at the load while the clock is high, and how long the cores
/// must stay nearly idle (busy below `LOW_BUSY_PERCENT`) before it lowers the clock.
const SAMPLE: Duration = Duration::from_millis(200);
const QUIET_SAMPLES: u32 = 5;
const LOW_BUSY_PERCENT: u64 = 10;

/// The ARM clock now (Hz) and the changes so far, if the governor runs.
pub fn governor_state() -> Option<(u32, u64)> {
    RATES.get()?;
    get(TAG_GET_CLOCK_RATE).ok().map(|hz| (hz, SWITCHES.load(Ordering::Relaxed)))
}

fn idle_ns() -> u64 {
    crate::percpu::online_cpus().map(|c| crate::sched::cpu_stats(c.id()).idle_ns).sum()
}

fn governor() {
    let Some(&(min, max)) = RATES.get() else { return };
    let mut quiet = 0u32;
    loop {
        crate::sched::sleep(SAMPLE);
        let cpus = crate::percpu::online_cpus().count().max(1) as u64;
        let (i0, t0) = (idle_ns(), crate::time::now_ns());
        crate::sched::sleep(SAMPLE);
        let (i1, t1) = (idle_ns(), crate::time::now_ns());
        let span = t1.saturating_sub(t0).max(1) * cpus;
        let busy = 100u64.saturating_sub(i1.saturating_sub(i0) * 100 / span);
        quiet = if busy < LOW_BUSY_PERCENT && HOLD.load(Ordering::Acquire) == 0 { quiet + 1 } else { 0 };
        if quiet < QUIET_SAMPLES {
            continue;
        }
        // Nearly idle for a while: down, then sleep until a CPU finds work. The flag goes up
        // after the reset, so work arriving in between still wakes us.
        if HOLD.load(Ordering::Acquire) != 0 || set(min).is_err() {
            continue;
        }
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        WAKE.reset();
        LOW.store(true, Ordering::Release);
        // A holder that came between the check and the store: back up at once.
        if HOLD.load(Ordering::Acquire) != 0 && LOW.swap(false, Ordering::AcqRel) {
            let _ = set(max);
            SWITCHES.fetch_add(1, Ordering::Relaxed);
            quiet = 0;
            continue;
        }
        WAKE.wait();
        WAKE.reset();
        if set(max).is_ok() {
            SWITCHES.fetch_add(1, Ordering::Relaxed);
        }
        quiet = 0;
    }
}
