//! Raspberry Pi ARM clock, through the VideoCore firmware ([`super::bcm2835_mbox`]).
//!
//! The firmware starts the ARM cores at its low ("idle") frequency — 600 MHz on a Pi 3 — and
//! leaves raising it to the operating system (Linux's cpufreq driver). Nothing else here does
//! it, so [`init`] asks for the maximum the firmware allows (1.2 GHz on a Pi 3 Model B). The
//! firmware still protects the chip: it lowers the clock itself when the SoC gets too hot or
//! the supply voltage drops. `armclk=keep` on the command line leaves the clock alone.
//!
//! Not done: lowering the clock when idle (cores sleep in `wfi` anyway; a governor would save
//! a little more power).

use super::bcm2835_mbox::{self as mbox, MboxError};
use crate::{bootargs, info, warn};

const TAG_GET_CLOCK_RATE: u32 = 0x0003_0002;
const TAG_GET_MAX_CLOCK_RATE: u32 = 0x0003_0004;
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
        Err(e) => warn!(
            "clock: cannot raise the ARM clock to {} MHz: {:?}",
            mhz(max),
            e
        ),
    }
}
