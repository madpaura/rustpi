//! cctv: live view of IP cameras (the launcher's "CCTV"; it needs the `media` and `secrets`
//! capabilities). Personal app, not for upstream.
//!
//! Cameras are listed in `/data/etc/cctv.conf`, their passwords in the secret store. Each
//! stream runs on its own thread ([`stream`]): RTSP over TCP, RTP into H.264 access units (the
//! library), the VideoCore's decoder into buffers the display shows on a video plane. The
//! decoder is the Video app's, shared by path.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod app;
#[cfg(target_os = "none")]
#[path = "../../video/src/decoder.rs"]
#[allow(dead_code)]
mod decoder;
#[cfg(target_os = "none")]
mod finder;
#[cfg(target_os = "none")]
#[path = "../../video/src/gpumem.rs"]
mod gpumem;
#[cfg(target_os = "none")]
mod panel;
#[cfg(target_os = "none")]
mod ptz;
#[cfg(target_os = "none")]
mod stream;

#[cfg(target_os = "none")]
vibe_rt::entry!(main);

#[cfg(target_os = "none")]
fn main() -> i32 {
    app::run()
}

/// Host builds (`cargo test -p cctv`) only exercise the library.
#[cfg(not(target_os = "none"))]
fn main() {}
