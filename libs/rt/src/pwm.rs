//! Hardware PWM on the Raspberry Pi's header (`vibe_abi::sys::PWM_*`): channel 0 on GPIO 18
//! (header pin 12), channel 1 on GPIO 19 (header pin 35). The waveform comes from the PWM
//! controller, not the CPU: exact and jitter-free, in steps of 104 ns.
//!
//! ```ignore
//! use vibe_rt::pwm::Pwm;
//! let led = Pwm::open(0)?;
//! led.set_frequency(1000, 25)?;          // 1 kHz, 25 % duty: a dimmed LED
//! let servo = Pwm::open(1)?;
//! servo.set_servo_us(1500)?;             // 50 Hz, 1.5 ms pulse: a servo centred
//! ```
//!
//! The same hardware makes the headphone jack's sound, so a channel cannot be opened while a
//! program plays sound (`BUSY`), nor sound played while a channel is open.

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;

pub use vibe_abi::bus::{PWM_MAX_PERIOD_NS, PWM_MIN_PERIOD_NS, PWM_TICK_NS};

/// One PWM channel, owned until dropped (it then stops, its pin a GPIO input again).
pub struct Pwm {
    h: Handle,
    ch: u32,
}

impl Pwm {
    /// Opens channel 0 (GPIO 18) or 1 (GPIO 19), stopped. Errors: `UNSUPPORTED`, `INVALID`,
    /// `BUSY` (open elsewhere, sound playing, or a GPIO handle has the pin).
    pub fn open(channel: u32) -> Result<Pwm> {
        let h = sys::pwm_open(channel)?;
        // SAFETY: a fresh handle owned by us.
        Ok(Pwm { h: unsafe { Handle::from_raw(h as u32) }, ch: channel })
    }

    pub fn channel(&self) -> u32 {
        self.ch
    }

    /// The pin's GPIO number.
    pub fn pin(&self) -> u32 {
        18 + self.ch
    }

    /// High for `duty_ns` of every `period_ns` (in steps of 104 ns).
    pub fn set(&self, period_ns: u64, duty_ns: u64) -> Result<()> {
        sys::pwm_set(self.h.raw(), period_ns, duty_ns).map(|_| ())
    }

    /// `hz` with the pin high `duty_percent` of the time (0..=100).
    pub fn set_frequency(&self, hz: u32, duty_percent: u32) -> Result<()> {
        if hz == 0 || duty_percent > 100 {
            return Err(Error::INVALID);
        }
        let period = 1_000_000_000u64 / hz as u64;
        self.set(period, period * duty_percent as u64 / 100)
    }

    /// A hobby servo's pulse: 50 Hz, high for `pulse_us` (about 1000 to 2000 µs).
    pub fn set_servo_us(&self, pulse_us: u32) -> Result<()> {
        self.set(20_000_000, pulse_us as u64 * 1000)
    }

    /// Stops the output (the pin low).
    pub fn stop(&self) -> Result<()> {
        sys::pwm_set(self.h.raw(), 0, 0).map(|_| ())
    }
}

impl AsHandle for Pwm {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}
