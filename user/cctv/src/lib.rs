//! The CCTV app's protocol half, independent of the kernel: MD5 and HTTP Digest login
//! ([`md5`], [`auth`]), base64 ([`base64`]), RTSP messages and the client's steps ([`rtsp`]),
//! session descriptions ([`sdp`]), RTP and H.264 unpacking into access units ([`rtp`]), the
//! picture size from an SPS ([`sps`]), ONVIF WS-Discovery ([`discovery`]), the camera list
//! ([`config`]) and its passphrase-sealed backups ([`backup`]), ONVIF pan/tilt ([`onvif`], with
//! [`sha1`] for its login), G.711 sound ([`g711`]) and the window's settings ([`prefs`]). `no_std` + `alloc`, pure (no
//! syscalls): the app feeds it bytes; `cargo test -p cctv` runs it on the host.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod auth;
pub mod backup;
pub mod base64;
pub mod config;
pub mod discovery;
pub mod g711;
pub mod md5;
pub mod onvif;
pub mod prefs;
pub mod rtp;
pub mod rtsp;
pub mod sdp;
pub mod sha1;
pub mod sps;

#[cfg(test)]
mod tests;
