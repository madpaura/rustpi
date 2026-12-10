//! The Amlogic G12A/SM1 video processing unit (VPU) as found on the Banana Pi BPI-M5 and
//! BPI-M2 Pro (S905X3): everything the kernel's display driver needs that touches no hardware
//! (pure library, no syscalls, host-tested).
//!
//! The facts are `docs/bpi-m5-display-video.md` Part A (section numbers below are that
//! document's) and its "Measured on a BPI-M2 Pro" table, which is the fixture of the tests.
//!
//! * [`regs`]: the registers the driver reads or writes, by block (VPU, HHI, the DMC's canvas
//!   table) and byte offset, with the bench board's block addresses ([`regs::M5`]).
//! * [`canvas`]: the canvas table entry (A.4): encoding and decoding of DATAL/DATAH, the
//!   register sequence of one entry write.
//! * [`osd`]: the OSD1 words (A.5): BLK0_CFG_W0's fields, the window words, CTRL_STAT.
//! * [`timing`]: the ENCP timing registers (A.3 step 4) and the scan position in
//!   `ENCP_INFO_READ` (measured), vertical blanking, a nominal refresh rate for standard timings.
//! * [`matrix`]: the OSD's RGB to YUV matrix and what to do about the coefficient U-Boot leaves 0.
//! * [`snapshot`]: the hand-over registers read in one pass, and [`snapshot::adopt`]: the
//!   running picture as a mode, or a refusal naming the register and value that did not fit.
//! * [`flip`]: the page-flip state machine (shadow, two scanout buffers, damage a buffer missed,
//!   armed / latching / done, a lost interrupt) and the vertical-sync statistics.
//! * [`bench`]: the picture sequence of the bench self-test (two colours and a moving bar).
//! * [`video`]: the video plane VD1 (A.11): one NV12 picture scaled under OSD1 (canvases,
//!   scaler, register lists in Linux's order, the registers saved and restored), and the
//!   pictures and stages of its bench self-test ([`video::bench`]).
//! * [`options`]: the `vpu=` boot option.
//!
//! Everything is total: any register value decodes to something, nothing panics on hardware
//! input, nothing allocates (usable in interrupt context).
#![no_std]
#![forbid(unsafe_code)]

pub mod bench;
pub mod canvas;
pub mod flip;
pub mod matrix;
pub mod options;
pub mod osd;
pub mod regs;
pub mod snapshot;
pub mod timing;
pub mod video;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod video_tests;
