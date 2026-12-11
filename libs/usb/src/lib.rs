//! USB protocol pieces for the host stack (pure library, no syscalls, host-tested).
//!
//! The kernel's controller driver moves bytes; this crate knows what the bytes mean: control
//! requests ([`setup`]), standard and hub descriptors ([`desc`]), HID report descriptors and
//! reports decoded into Linux evdev events ([`hid`]), USB serial adapters ([`serial`]), the
//! LAN7800 Ethernet chip's bulk framing ([`lan78xx`]), and the controller-independent half of an
//! xHCI driver: register, TRB and context layouts, the arithmetic and ring bookkeeping ([`xhci`]).
//!
//! Everything here is total: hostile or truncated input gives `Err`/`None`/ignored, never a panic,
//! and nothing allocates, so it is safe to call from interrupt context.
#![no_std]
#![forbid(unsafe_code)]

pub mod desc;
pub mod hid;
pub mod lan78xx;
pub mod serial;
pub mod setup;
pub mod xhci;

pub use setup::{desc_type, port_feature};

#[cfg(test)]
mod tests;
