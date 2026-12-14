//! VideoCore services (the Raspberry Pi's GPU firmware, `vibe_abi::sys::VC_*`): open one by its
//! four-character code, exchange messages, move bulk data in and out of VMOs. The protocols on
//! top (MMAL, audio) are userspace libraries.

use alloc::vec::Vec;

use vibe_abi::{signals, vc};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::Instant;
use crate::vmo::Vmo;

/// A four-character code as VCHIQ packs it (first character in the top byte).
pub const fn fourcc(c: [u8; 4]) -> u32 {
    (c[0] as u32) << 24 | (c[1] as u32) << 16 | (c[2] as u32) << 8 | c[3] as u32
}

/// An open service.
pub struct Service(Handle);

impl Service {
    /// Opens `fourcc` with `resource` (it needs `rights::MEDIA`).
    pub fn open(resource: &Handle, fourcc: u32, version: u16, version_min: u16) -> Result<Self> {
        let h = sys::vc_open(resource.raw(), fourcc, version, version_min)?;
        // SAFETY: a fresh handle owned by us.
        Ok(Service(unsafe { Handle::from_raw(h as u32) }))
    }

    pub fn send(&self, msg: &[u8]) -> Result<()> {
        sys::vc_send(self.0.raw(), msg).map(|_| ())
    }

    /// The oldest message, without waiting (`SHOULD_WAIT` if none).
    pub fn try_recv(&self) -> Result<Vec<u8>> {
        let mut buf = alloc::vec![0u8; vc::MSG_MAX];
        let n = sys::vc_recv(self.0.raw(), &mut buf)? as usize;
        buf.truncate(n);
        Ok(buf)
    }

    /// The oldest message, waiting until `deadline` (`TIMED_OUT`), or `PEER_CLOSED`.
    pub fn recv(&self, deadline: Option<Instant>) -> Result<Vec<u8>> {
        loop {
            match self.try_recv() {
                Err(Error::SHOULD_WAIT) => {}
                r => return r,
            }
            let s = self
                .0
                .wait(signals::READABLE | signals::PEER_CLOSED, deadline)?;
            if s & signals::READABLE == 0 && s & signals::PEER_CLOSED != 0 {
                return Err(Error::PEER_CLOSED);
            }
        }
    }

    /// Sends `len` bytes of `vmo` at `offset` to the firmware (as the protocol announced).
    pub fn bulk_transmit(&self, vmo: &Vmo, offset: usize, len: usize) -> Result<usize> {
        sys::vc_bulk(
            self.0.raw(),
            vc::BULK_TRANSMIT,
            vmo.as_handle().raw(),
            offset as u64,
            len as u64,
        )
        .map(|n| n as usize)
    }

    /// Receives up to `len` bytes into `vmo` at `offset`; returns how many came.
    pub fn bulk_receive(&self, vmo: &Vmo, offset: usize, len: usize) -> Result<usize> {
        sys::vc_bulk(
            self.0.raw(),
            vc::BULK_RECEIVE,
            vmo.as_handle().raw(),
            offset as u64,
            len as u64,
        )
        .map(|n| n as usize)
    }
}

/// Memory the VideoCore can use (`VC_BUFFER`): a VMO (mapped non-cacheable) and its handle on
/// the firmware's side (what MMAL zero-copy buffers name), for `size` bytes and up.
pub fn buffer(resource: &Handle, size: usize) -> Result<(Vmo, u32)> {
    let mut vc_handle = 0u32;
    let h = sys::vc_buffer(resource.raw(), size, &mut vc_handle)?;
    // SAFETY: a fresh handle owned by us.
    let vmo = Vmo::from_handle(unsafe { Handle::from_raw(h as u32) });
    Ok((vmo, vc_handle))
}

impl AsHandle for Service {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// The rights the launcher's `media` capability grants.
pub const MEDIA_RIGHTS: u32 = vibe_abi::rights::BASIC | vibe_abi::rights::MEDIA;

/// For a launcher that starts one program (the terminal): takes the startup resource carrying
/// exactly [`MEDIA_RIGHTS`] to move it into that program. Any other resource is left alone.
pub fn take_media_for_launch() -> Option<Handle> {
    use crate::start;
    let i = (0..start::startup_handle_count().min(32)).find(|&i| {
        start::startup_handle_type(i) == Some(vibe_abi::obj::RESOURCE) && start::startup_handle_rights(i) == Some(MEDIA_RIGHTS)
    })?;
    start::take_startup_handle(i)
}
