//! SD and MMC/eMMC protocol (pure library: no syscalls, no allocation, host-tested).
//!
//! The kernel's controller drivers move commands and bytes; this crate decides which commands
//! to send and what the answers mean:
//!
//! * [`cmd`]: commands, response kinds, requests (command + data + stop), errors, and the
//!   [`Host`] trait a controller implements;
//! * [`card`]: the card's registers (OCR, R1 card status, CID, CSD, SCR, EXT_CSD) decoded;
//! * [`init`]: the SD initialisation sequence and the eMMC one, written once against [`Host`];
//! * [`io`]: block reads and writes (single and multiple, with the stop command and the busy
//!   wait), recovery after an error, and the read self-check a driver passes before it writes;
//! * [`mbr`]: the MBR scan for vibeOS data partitions (type 0xDA) and the first-boot grow;
//! * [`meson`]: the Amlogic `meson-gx-mmc` (v3) register words (CLOCK, CFG, CMD_CFG, STATUS,
//!   responses), checked against the numbers of `docs/bpi-m5-net-mmc.md` Part B.
//!
//! Protocol facts come from the SD Physical Layer Simplified Specification and the JEDEC eMMC
//! standard as their public summaries state them. Everything is total: a hostile or broken
//! card gives an `Err`, never a panic.
#![no_std]
#![forbid(unsafe_code)]

pub mod card;
pub mod cmd;
pub mod init;
pub mod io;
pub mod mbr;
pub mod meson;

pub use card::{Cid, ExtCsd, Scr};
pub use cmd::{Buf, Command, Data, Error, Host, Request, Resp};
pub use init::{Card, Config, InitError, Kind, Step};
pub use io::IoError;

/// The block size every transfer here uses (SDHC/SDXC and sector-addressed eMMC fix it; byte
/// addressed cards are set to it with CMD16).
pub const BLOCK: usize = 512;

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
