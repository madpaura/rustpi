//! Bluetooth HCI for the host stack (pure library, no syscalls, host-tested).
//!
//! The kernel's UART driver moves bytes; this crate knows what they mean: the H4 framing of HCI
//! packets on a UART ([`h4`]), commands ([`cmd`]), events ([`event`]: command completion, LE
//! advertising reports, classic inquiry results, and the advertising/EIR data inside them),
//! device addresses ([`BdAddr`]) and Broadcom's `.hcd` firmware patch files ([`hcd`]).
//!
//! On a connection: L2CAP framing ([`l2cap`]), the attribute protocol ([`att`]), HID over GATT
//! discovery ([`gatt`]) and legacy pairing ([`smp`]). Classic (BR/EDR) links: paging, Secure
//! Simple Pairing, encryption and voice links ([`classic`]), L2CAP channels ([`chan`]) and
//! service discovery ([`sdp`]); the A2DP stream protocol ([`avdtp`]); serial channels
//! ([`rfcomm`]) and the hands-free profile on them ([`hfp`]: a headset's microphone).
//!
//! Everything here is total: hostile or truncated input gives `Err`/`None`/ignored, never a panic.
//! [`gatt`], [`chan`], [`sdp`], [`avdtp`], [`rfcomm`] and [`hfp`] allocate; the rest is safe in interrupt context.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod att;
pub mod avdtp;
pub mod chan;
pub mod classic;
pub mod cmd;
pub mod event;
pub mod gatt;
pub mod h4;
pub mod hcd;
pub mod hfp;
pub mod l2cap;
pub mod rfcomm;
pub mod sdp;
pub mod smp;

use core::fmt;

/// A device address. Stored as on the wire (least significant byte first); shown most
/// significant first, as `AA:BB:CC:DD:EE:FF`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BdAddr(pub [u8; 6]);

impl BdAddr {
    /// From the 6 wire bytes at the start of `b`.
    pub fn from_wire(b: &[u8]) -> Option<Self> {
        Some(BdAddr(b.get(..6)?.try_into().ok()?))
    }
}

impl fmt::Display for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            b[5], b[4], b[3], b[2], b[1], b[0]
        )
    }
}

/// Little-endian u16 at `at`.
pub(crate) fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Bluetooth core specification version from an HCI/LMP version number.
pub fn version_name(v: u8) -> &'static str {
    match v {
        0 => "1.0b",
        1 => "1.1",
        2 => "1.2",
        3 => "2.0",
        4 => "2.1",
        5 => "3.0",
        6 => "4.0",
        7 => "4.1",
        8 => "4.2",
        9 => "5.0",
        10 => "5.1",
        11 => "5.2",
        12 => "5.3",
        13 => "5.4",
        _ => "?",
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod classic_tests;
#[cfg(test)]
mod avdtp_tests;
