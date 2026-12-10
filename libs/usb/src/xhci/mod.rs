//! The pure half of an xHCI host controller driver (eXtensible Host Controller Interface
//! specification, revision 1.2, Intel, May 2019; section numbers below refer to it).
//!
//! Nothing here touches memory or registers: the kernel reads and writes the words, this module
//! says what they mean and what to write. Every function works on plain integers, `[u32; 4]`
//! TRBs and `u32` slices, so it is host-tested against values derived by hand from the
//! specification's bit tables.
//!
//! - [`regs`]: capability (5.3), operational (5.4), runtime (5.5) and doorbell (5.6) registers.
//! - [`port`]: PORTSC (5.4.8) and how to write it without acknowledging or disabling by accident;
//!   port speed IDs (7.2.2.1.1, Table 7-13) and link states.
//! - [`extcap`]: the extended capability list (7), USB Legacy Support (7.1) and Supported
//!   Protocol (7.2).
//! - [`trb`]: TRB encodings (6.4): transfer TRBs (6.4.1, 6.4.4), command TRBs (6.4.3).
//! - [`event`]: event TRB decoding (6.4.2) and completion codes (6.4.5) with what to do about them.
//! - [`context`]: input control, slot and endpoint contexts (6.2) for 32- and 64-byte contexts.
//! - [`calc`]: route strings (8.9), the endpoint interval (6.2.3.6), Max ESIT Payload (6.2.3.8),
//!   average TRB length (4.14.1.1), TD Size (4.11.2.4), 64 KiB TRB splitting (6.4.1, 4.11.7.1),
//!   and whole TDs built from those.
//! - [`ring`]: producer (command/transfer ring, 4.9.2, 4.9.3) and consumer (event ring, 4.9.4)
//!   bookkeeping over indices and a cycle bit.
//!
//! What stays in the kernel: MMIO access and its ordering (barriers before the cycle-bit write and
//! before ringing a doorbell), DMA memory and its physical addresses, waiting for the controller
//! (USBSTS.HCH/CNR, PORTSC.PR, command completions), interrupts, and the device state machine.

pub mod calc;
pub mod context;
pub mod event;
pub mod extcap;
pub mod port;
pub mod regs;
pub mod ring;
pub mod trb;

pub use context::ContextSize;
pub use event::{Action, CompletionCode, Event};
pub use port::{PortSc, PortSpeed, SpeedClass};
pub use trb::Trb;

#[cfg(test)]
mod tests;
