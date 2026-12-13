//! The Raspberry Pi 4's H.265 decoder block (`HEVC_OPEN`, `HEVC_DECODE`; the contract is
//! `vibe_abi::hevc`'s). What to put in a job is built elsewhere (`vibe-hevc-rpi`, GPL); this is
//! the handle and the call.

use crate::error::Result;
use crate::handle::{AsHandle, Handle};
use crate::sys;
use vibe_abi::hevc::{Cmd, Job};

pub struct Decoder(Handle);

impl Decoder {
    /// Takes the block (one program at a time). `resource` must carry `MEDIA`.
    pub fn open(resource: &Handle) -> Result<Decoder> {
        let h = sys::hevc_open(resource.raw())?;
        // SAFETY: a fresh handle owned by us.
        Ok(Decoder(unsafe { Handle::from_raw(h as u32) }))
    }

    /// Decodes one picture; `job.cmds`/`cmd_count` are set from `cmds`. Blocks until done.
    pub fn decode(&self, job: &Job, cmds: &[Cmd]) -> Result<()> {
        let mut j = *job;
        j.cmds = cmds.as_ptr() as u64;
        j.cmd_count = cmds.len() as u32;
        sys::hevc_decode(self.0.raw(), &j).map(|_| ())
    }
}

impl AsHandle for Decoder {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}
