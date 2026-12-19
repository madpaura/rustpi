//! The Video app's pure half, tested on the host with `cargo test -p video`: what the Amlogic
//! boards' hardware decoder can play ([`check`]), NV12 pictures turned into the I420 layout the
//! window draws without a video plane ([`nv12`]), and the playback statistics a measurement run
//! logs ([`stats`]). `no_std` + `alloc`, no syscalls.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod check;
pub mod nv12;
pub mod stats;

#[cfg(test)]
mod tests;
