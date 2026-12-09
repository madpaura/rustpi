//! GPIO: the Raspberry Pi's header pins for programs (`vibe_abi::sys::GPIO_*`).
//!
//! A [`Pin`] owns one of the 40-pin header's GPIO pins (BCM numbers 2..=27) until it is
//! dropped; the pins the system uses itself (SD card, WiFi, Bluetooth, a JTAG card's) are never
//! handed out. No right is needed. A dropped pin keeps its mode and level (an LED stays lit) but
//! stops watching edges.
//!
//! ```ignore
//! use vibe_rt::gpio::{Edges, Level, Pin, Pull};
//! let led = Pin::output(17, Level::Low)?;
//! led.set_high()?;
//! let button = Pin::input(27, Pull::Up)?;
//! button.watch(Edges::FALLING)?;
//! loop {
//!     let ev = button.wait(None)?;          // sleeps until the button is pressed
//!     led.toggle()?;
//!     let _ = ev.count;
//! }
//! ```
//!
//! Waiting costs nothing: the controller's interrupt counts each edge and wakes the waiter. A
//! [`Pin`] is a handle like any other ([`AsHandle`]), so it can join `handle::wait_many` or an
//! app's event loop with `READABLE`.

use vibe_abi::{gpio as abi, signals};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::{Duration, Instant};

pub use vibe_abi::gpio::{FIRST, LAST};

/// A pin's level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Low,
    High,
}

impl Level {
    pub fn is_high(self) -> bool {
        self == Level::High
    }
}

impl From<bool> for Level {
    fn from(high: bool) -> Level {
        if high { Level::High } else { Level::Low }
    }
}

impl core::ops::Not for Level {
    type Output = Level;
    fn not(self) -> Level {
        Level::from(!self.is_high())
    }
}

/// The pull resistor of an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull {
    None,
    Down,
    Up,
}

impl Pull {
    fn raw(self) -> u64 {
        match self {
            Pull::None => abi::PULL_NONE,
            Pull::Down => abi::PULL_DOWN,
            Pull::Up => abi::PULL_UP,
        }
    }
}

/// Which edges [`Pin::watch`] detects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edges(u64);

impl Edges {
    pub const NONE: Edges = Edges(0);
    /// Low to high.
    pub const RISING: Edges = Edges(abi::EDGE_RISING);
    /// High to low (a button to ground with a pull-up, pressed).
    pub const FALLING: Edges = Edges(abi::EDGE_FALLING);
    pub const BOTH: Edges = Edges(abi::EDGE_RISING | abi::EDGE_FALLING);
}

/// What happened since the last [`Pin::events`] / [`Pin::wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Events {
    /// Edges seen (0: none).
    pub count: u32,
    /// The level now.
    pub level: Level,
    /// When the last edge happened (`None`: never).
    pub last: Option<Instant>,
}

/// A pin's state as anyone can see it ([`info`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// The controller's 3-bit function: 0 input, 1 output, other values an alternate function.
    pub function: u8,
    pub level: Level,
    /// The system keeps it (not a header pin, or used by a driver or the firmware).
    pub reserved: bool,
    /// A program has it open.
    pub owned: bool,
}

impl Info {
    /// "input", "output" or "alt0".."alt5".
    pub fn function_name(&self) -> &'static str {
        match self.function {
            0 => "input",
            1 => "output",
            4 => "alt0",
            5 => "alt1",
            6 => "alt2",
            7 => "alt3",
            3 => "alt4",
            _ => "alt5",
        }
    }
}

/// Is there a GPIO controller (a Raspberry Pi)?
pub fn available() -> bool {
    sys::gpio_info(FIRST).is_ok()
}

/// Pin `pin`'s state, without taking it (any pin `0..54`).
pub fn info(pin: u32) -> Result<Info> {
    let f = sys::gpio_info(pin)?;
    Ok(Info {
        function: (f & abi::INFO_FUNCTION) as u8,
        level: Level::from(f & abi::INFO_LEVEL != 0),
        reserved: f & abi::INFO_RESERVED != 0,
        owned: f & abi::INFO_OWNED != 0,
    })
}

/// One header pin, owned until dropped.
pub struct Pin {
    h: Handle,
    n: u32,
}

impl Pin {
    /// Takes pin `n` as it is (its mode unchanged). Errors: `UNSUPPORTED` (not a Raspberry Pi),
    /// `INVALID`, `ACCESS` (not a header pin, or the system's), `BUSY` (another program's).
    pub fn open(n: u32) -> Result<Pin> {
        let h = sys::gpio_open(n)?;
        // SAFETY: a fresh handle owned by us.
        Ok(Pin { h: unsafe { Handle::from_raw(h as u32) }, n })
    }

    /// Takes pin `n` as an input with `pull`.
    pub fn input(n: u32, pull: Pull) -> Result<Pin> {
        let p = Pin::open(n)?;
        p.set_input(pull)?;
        Ok(p)
    }

    /// Takes pin `n` as an output starting at `level` (set before it starts driving: no glitch).
    pub fn output(n: u32, level: Level) -> Result<Pin> {
        let p = Pin::open(n)?;
        p.set_output(level)?;
        Ok(p)
    }

    /// The BCM pin number.
    pub fn number(&self) -> u32 {
        self.n
    }

    pub fn set_input(&self, pull: Pull) -> Result<()> {
        sys::gpio_config(self.h.raw(), abi::MODE_INPUT, pull.raw()).map(|_| ())
    }

    pub fn set_output(&self, level: Level) -> Result<()> {
        self.write(level)?;
        sys::gpio_config(self.h.raw(), abi::MODE_OUTPUT, abi::PULL_NONE).map(|_| ())
    }

    /// The level on the pin (an output reads what it drives).
    pub fn read(&self) -> Result<Level> {
        Ok(Level::from(sys::gpio_read(self.h.raw())? == 1))
    }

    pub fn is_high(&self) -> Result<bool> {
        Ok(self.read()?.is_high())
    }

    /// Sets the level the pin drives (as an output).
    pub fn write(&self, level: Level) -> Result<()> {
        sys::gpio_write(self.h.raw(), level.is_high() as u64).map(|_| ())
    }

    pub fn set_high(&self) -> Result<()> {
        self.write(Level::High)
    }

    pub fn set_low(&self) -> Result<()> {
        self.write(Level::Low)
    }

    /// Drives the opposite of what the pin reads now; returns the new level.
    pub fn toggle(&self) -> Result<Level> {
        let l = !self.read()?;
        self.write(l)?;
        Ok(l)
    }

    /// Starts (or stops, with [`Edges::NONE`]) detecting edges: each counts and makes the pin
    /// `READABLE`. Forgets edges seen before. Errors: `UNSUPPORTED` (edges not wired up).
    pub fn watch(&self, edges: Edges) -> Result<()> {
        sys::gpio_watch(self.h.raw(), edges.0).map(|_| ())
    }

    /// The edges since the last call, without waiting.
    pub fn events(&self) -> Result<Events> {
        let mut e = abi::GpioEvents::default();
        sys::gpio_events(self.h.raw(), &mut e)?;
        Ok(Events {
            count: e.count,
            level: Level::from(e.level == 1),
            last: (e.last_ns != 0).then(|| Instant::from_nanos(e.last_ns)),
        })
    }

    /// Sleeps until a watched edge happens (or until `deadline`: `TIMED_OUT`), then returns
    /// them. Edges since the last call return at once.
    pub fn wait(&self, deadline: Option<Instant>) -> Result<Events> {
        loop {
            let e = self.events()?;
            if e.count > 0 {
                return Ok(e);
            }
            self.h.wait(signals::READABLE, deadline)?;
        }
    }

    /// Like [`Pin::wait`], ignoring edges within `debounce` of the first one (a mechanical
    /// switch bounces for a few milliseconds): one press is one event.
    pub fn wait_debounced(&self, deadline: Option<Instant>, debounce: Duration) -> Result<Events> {
        let first = self.wait(deadline)?;
        crate::time::sleep(debounce);
        let rest = self.events()?;
        Ok(Events { count: first.count.max(1), level: rest.level, last: rest.last.or(first.last) })
    }
}

impl AsHandle for Pin {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}

impl core::fmt::Debug for Pin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Pin({})", self.n)
    }
}

/// A short explanation of a GPIO error, for messages.
pub fn error_text(e: Error) -> &'static str {
    match e {
        Error::UNSUPPORTED => "no GPIO here (not a Raspberry Pi)",
        Error::ACCESS => "the system uses this pin (or it is not a header pin)",
        Error::BUSY => "another program has this pin",
        Error::INVALID => "no such pin",
        Error::TIMED_OUT => "timed out",
        _ => "error",
    }
}
