//! The Amlogic G12A/SM1 hardware video decoder (VDEC_1, H.264) as found on the Banana Pi
//! BPI-M5 and BPI-M2 Pro (S905X3): everything the kernel's driver needs that can be decided
//! without the hardware (pure library, no syscalls, host-tested).
//!
//! The facts are `docs/bpi-m5-display-video.md` Part B (section numbers below are that
//! document's) and its "The decoder on the board" section, which records what the board did.
//!
//! * [`regs`]: the registers by block (DOS, parser, AO power, HHI clock) and byte offset.
//! * [`firmware`]: the firmware file's shape (36 864 bytes: the processor image, the extension).
//! * [`canvas`], [`layout`]: canvas entries and indices, buffer sizes and the picture geometry (B.4).
//! * [`stream`], [`annexb`]: packet framing for the parser, free space, stream offsets and
//!   timestamps; NAL units and access units of an Annex B stream.
//! * [`protocol`], [`pictures`]: the firmware's commands and who holds each output picture.
//! * [`io`]: the [`io::Io`] trait the session runs on (registers, canvases, memory, time, interrupts).
//! * [`session`]: one session as a non-blocking state machine (start, feed, commands, recycle,
//!   drain, stop); [`driver`]: the blocking API over it that a kernel object wraps.
//! * [`synth`]: H.264 streams made from scratch whose pictures are known exactly; [`hash`]: the
//!   picture hash; [`check`]: the decode check the board's `vdec=test` runs.
//! * [`sim`] (feature `sim`): a simulated decoder, with an independent reader of the
//!   generator's syntax, that the host tests and the kernel's self-tests run the session on.
//!
//! Everything is total on hardware input: any register value decodes to something or to an
//! error, nothing panics on what the firmware reports.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod annexb;
pub mod bits;
pub mod canvas;
pub mod check;
pub mod driver;
pub mod firmware;
pub mod hash;
pub mod io;
pub mod layout;
pub mod pictures;
pub mod protocol;
pub mod regs;
pub mod session;
pub mod stream;
pub mod synth;

#[cfg(any(test, feature = "sim"))]
pub mod sim;

#[cfg(test)]
mod tests;
