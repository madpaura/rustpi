//! GPIO pin objects (`GPIO_OPEN`): one of the header's pins, owned by its handle. Edges the
//! owner watches are counted by `drivers::bcm2835_gpio`'s interrupt, which asserts `READABLE`
//! here; dropping the last handle gives the pin back (mode and level kept, edges off).

use alloc::sync::Arc;

use vibe_abi::obj;

use super::{KernelObject, SignalState, new_koid};
use crate::drivers::bcm2835_gpio as gpio;

pub struct GpioPin {
    koid: u64,
    signals: SignalState,
    pub pin: u32,
}

impl GpioPin {
    /// The object for `pin`, which the caller has taken (`bcm2835_gpio::take`).
    pub fn new(pin: u32) -> Arc<Self> {
        let o = Arc::new(Self {
            koid: new_koid(),
            signals: SignalState::new(0),
            pin,
        });
        gpio::set_watcher(pin, Some(&o.signals));
        o
    }

    /// Clears `READABLE` before the edges are read, so one arriving meanwhile sets it again.
    pub fn clear_readable(&self) {
        self.signals.update(vibe_abi::signals::READABLE, 0);
    }
}

impl Drop for GpioPin {
    fn drop(&mut self) {
        // Removes the watcher under the interrupt's lock first: the interrupt never sees a
        // freed signal state.
        gpio::release(self.pin);
    }
}

impl KernelObject for GpioPin {
    fn obj_type(&self) -> u32 {
        obj::GPIO_PIN
    }

    fn koid(&self) -> u64 {
        self.koid
    }

    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
