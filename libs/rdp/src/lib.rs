//! RDP, the Remote Desktop Protocol, server side (MS-RDPBCGR; bitmap compression from
//! MS-RDPEGDI), as a pure library: bytes in, bytes and events out, no I/O. The server program
//! (`/bin/rdpd`) runs TLS around it and feeds it the desktop.
//!
//! | module | what |
//! |---|---|
//! | [`session`] | one client's session: connection sequence, capabilities, input, updates |
//! | [`connect`] | X.224 negotiation (TLS only), MCS/GCC, Client Info, licensing |
//! | [`share`] | Demand/Confirm Active, finalisation, slow-path PDUs |
//! | [`input`] | fast- and slow-path input, scancodes to evdev codes |
//! | [`update`] | fast-path bitmap and pointer updates |
//! | [`planar`] | RDP 6.0 planar bitmap compression (lossless) |
//! | [`wire`] | readers, writers, TPKT/X.224 and fast-path framing |
//! | [`clip`] | the clipboard channel (`cliprdr`), text both ways |
//! | [`sound`] | the audio output channel (`rdpsnd`), PCM to the client |
//! | [`rdpdr`] | the device redirection channel, its handshake only (sound needs it) |
//! | [`conf`] | `/data/etc/rdpd.conf` and the password's PBKDF2 hash |
//!
//! Security: TLS only (`PROTOCOL_SSL`); standard RDP security (RC4) is never offered and a
//! client that insists on NLA (CredSSP) is refused. The user's password arrives in the
//! Client Info PDU, inside TLS; checking it is the server program's job. Every parser is
//! total: malformed input ends the session with an error, never a panic.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod clip;
pub mod conf;
pub mod connect;
pub mod input;
pub mod planar;
pub mod rdpdr;
pub mod session;
pub mod share;
pub mod sound;
pub mod update;
pub mod wire;

pub use session::{Event, Session};

#[cfg(test)]
mod tests;
