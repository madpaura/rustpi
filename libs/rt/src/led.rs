//! The board's ACT (green) and PWR (red) LEDs (`vibe_abi::sys::LED`): off, on, disk activity, a
//! heartbeat, or as the firmware left them. No right needed.

pub use vibe_abi::led::{ACT, MODE_DISK, MODE_HEARTBEAT, MODE_KEEP, MODE_OFF, MODE_ON, PWR};

use crate::error::Result;
use crate::sys;

/// Sets LED `which` (`ACT`, `PWR`) to `mode` (`MODE_*`); returns the mode it had. `NOT_FOUND`:
/// no such LED on this machine.
pub fn set(which: u32, mode: u8) -> Result<u8> {
    sys::led(which, mode as u32).map(|m| m as u8)
}

/// LED `which`'s mode.
pub fn get(which: u32) -> Result<u8> {
    sys::led(which, vibe_abi::led::QUERY).map(|m| m as u8)
}

/// A mode's name (`off`, `on`, `disk`, `heartbeat`, `keep`) and back.
pub fn mode_name(mode: u8) -> &'static str {
    match mode {
        MODE_OFF => "off",
        MODE_ON => "on",
        MODE_DISK => "disk",
        MODE_HEARTBEAT => "heartbeat",
        _ => "keep",
    }
}

pub fn parse_mode(s: &str) -> Option<u8> {
    Some(match s {
        "off" => MODE_OFF,
        "on" => MODE_ON,
        "disk" => MODE_DISK,
        "heartbeat" => MODE_HEARTBEAT,
        "keep" => MODE_KEEP,
        _ => return None,
    })
}
