//! The power button (`powerbutton=PIN` or `powerbutton=PIN,high` on the kernel command line): a
//! push button on a header pin that powers the machine off cleanly, as `poweroff` does (every
//! filesystem made durable first). By default the button connects the pin to ground and the
//! pin's pull-up keeps it high; `,high` is for one to 3.3 V (pull-down). A press counts once
//! the pin has stayed pressed for [`HOLD`]: bounces and brushes do nothing.
//!
//! GPIO 3 (header pin 5, next to a ground on pin 6) is the usual choice: on a Pi 3 a halted
//! board also starts again when GPIO 3 is pulled low, so one button switches it off and on.
//! While the button owns its pin, that pin is not available to programs (GPIO 3 is I2C bus 1's
//! SDA: no I2C then, and no clock chip).

use vibe_rt::abi::{WaitItem, signals};
use vibe_rt::gpio::{Edges, Pin, Pull};
use vibe_rt::handle::wait_item;
use vibe_rt::println;
use vibe_rt::time::{Duration, Instant};

/// How long a press must last.
pub const HOLD: Duration = Duration::from_millis(100);

pub struct Button {
    pin: Pin,
    active_high: bool,
    /// When the pin went to its pressed level (and has stayed there since, as far as seen).
    pressed_at: Option<Instant>,
}

/// `PIN` or `PIN,high` / `PIN,low`.
pub fn parse(spec: &str) -> Option<(u32, bool)> {
    let (pin, level) = spec.split_once(',').unwrap_or((spec, "low"));
    let pin = pin.trim().parse().ok().filter(|&p| (2..=27).contains(&p))?;
    let high = match level.trim() {
        "low" => false,
        "high" => true,
        _ => return None,
    };
    Some((pin, high))
}

impl Button {
    /// The button described by the command line's `powerbutton=` value, if any and usable.
    pub fn open(spec: Option<&str>) -> Option<Button> {
        let spec = spec?;
        let Some((n, active_high)) = parse(spec) else {
            println!("init: powerbutton={}: expected a GPIO number 2..27, optionally ,high", spec);
            return None;
        };
        let pull = if active_high { Pull::Down } else { Pull::Up };
        let pin = match Pin::input(n, pull) {
            Ok(p) => p,
            Err(e) => {
                println!("init: power button on GPIO {}: {}", n, vibe_rt::gpio::error_text(e));
                return None;
            }
        };
        if let Err(e) = pin.watch(Edges::BOTH) {
            println!("init: power button on GPIO {}: edges: {}", n, vibe_rt::gpio::error_text(e));
            return None;
        }
        println!(
            "init: power button on GPIO {} (to {}): hold it {} ms to power off",
            n,
            if active_high { "3.3 V" } else { "ground" },
            HOLD.as_millis()
        );
        Some(Button { pin, active_high, pressed_at: None })
    }

    pub fn wait_item(&self) -> WaitItem {
        wait_item(&self.pin, signals::READABLE)
    }

    /// When the loop must look again (a press being timed).
    pub fn deadline(&self) -> Option<Instant> {
        self.pressed_at.map(|t| t + HOLD)
    }

    /// After a wake-up (edge or deadline): whether to power off now.
    pub fn service(&mut self, now: Instant) -> bool {
        let Ok(e) = self.pin.events() else { return false };
        let pressed = e.level.is_high() == self.active_high;
        match (pressed, self.pressed_at) {
            (false, _) => self.pressed_at = None,
            (true, None) => self.pressed_at = Some(e.last.unwrap_or(now).min(now)),
            (true, Some(_)) => {}
        }
        // Edges since the press began mean it bounced or was released and pressed again:
        // timing restarts from the last of them.
        if pressed && e.count > 0 {
            self.pressed_at = Some(e.last.unwrap_or(now).min(now));
        }
        matches!(self.pressed_at, Some(t) if now >= t + HOLD)
    }
}
