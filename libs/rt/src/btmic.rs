//! A Bluetooth headset's microphone (`sys::BT_MIC_*`): [`Mic`] turns it on, decodes what the
//! headset sends to 16-bit mono samples, and turns it off when dropped. Music on the headset
//! waits meanwhile (Bluetooth has a headset do one or the other). Needs a resource with
//! `MEDIA` (the launcher's `media` capability).

use alloc::vec::Vec;

pub use vibe_abi::BtMicInfo;
use vibe_abi::{bt_mic as abi, signals};
use vibe_sbc::msbc;

use crate::error::{Error, Result};
use crate::handle::Handle;
use crate::sys;
use crate::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// No headset with a microphone is connected (one that connects is used).
    NoHeadset,
    /// The headset is being asked, or its music is being stopped.
    Opening,
    /// Speech arrives, this many samples a second (8000 or 16000).
    On(u32),
    /// It could not be turned on: open the microphone again to retry.
    Failed,
}

pub struct Mic {
    h: Handle,
    info: BtMicInfo,
    /// The stream [`Mic::read`] is in.
    generation: u32,
    wide: msbc::Reader,
    raw: Vec<u8>,
}

impl Mic {
    /// Asks for the headset's microphone. `BUSY`: another program has it; `NET_DOWN`: no
    /// Bluetooth on this machine.
    pub fn open(resource: &Handle) -> Result<Mic> {
        let h = sys::bt_mic_open(resource.raw())?;
        // SAFETY: a new handle nothing else owns.
        let h = unsafe { Handle::from_raw(h as u32) };
        let raw = alloc::vec![0; 4096];
        let mut m = Mic {
            h,
            info: BtMicInfo::NONE,
            generation: 0,
            wide: msbc::Reader::new(),
            raw,
        };
        m.state()?;
        // A stream that ended before is not ours.
        m.generation = m.info.generation;
        if m.info.state == abi::STATE_OPEN {
            m.generation = 0;
        }
        Ok(m)
    }

    pub fn state(&mut self) -> Result<State> {
        sys::bt_mic_info(self.h.raw(), &mut self.info)?;
        Ok(match self.info.state {
            abi::STATE_NONE => State::NoHeadset,
            abi::STATE_OPEN => State::On(self.info.rate),
            abi::STATE_FAILED => State::Failed,
            _ => State::Opening,
        })
    }

    /// The state's details as of the last [`Mic::state`].
    pub fn info(&self) -> &BtMicInfo {
        &self.info
    }

    /// Speech frames lost on the air (wideband only).
    pub fn lost(&self) -> u32 {
        self.wide.lost
    }

    /// Appends the speech that arrived to `out`: the samples added, 0 if none is there now.
    /// The rate is [`State::On`]'s.
    pub fn read(&mut self, out: &mut Vec<i16>) -> Result<usize> {
        let before = out.len();
        // At most what the kernel holds, however fast it comes.
        for _ in 0..abi::QUEUE_BYTES / 4096 + 1 {
            let n = match sys::bt_mic_read(self.h.raw(), self.generation, &mut self.raw) {
                Ok(n) => n as usize,
                Err(Error::SHOULD_WAIT) => break,
                Err(Error::BAD_STATE) => {
                    if self.state()? == State::On(self.info.rate)
                        && self.info.generation != self.generation
                    {
                        self.generation = self.info.generation;
                        self.wide = msbc::Reader::new();
                        continue;
                    }
                    break;
                }
                Err(e) => return Err(e),
            };
            let b = &self.raw[..n];
            if self.info.codec == abi::CODEC_MSBC {
                self.wide.push(b, |s| out.extend_from_slice(s));
            } else {
                out.extend(b.as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s)));
            }
        }
        Ok(out.len() - before)
    }

    /// Waits until speech arrived or the state changed (`TIMED_OUT` at `deadline`).
    pub fn wait(&self, deadline: Instant) -> Result<()> {
        self.h
            .wait(signals::READABLE | signals::SIGNALED, Some(deadline))
            .map(|_| ())
    }

    /// The handle, for a wait set: `READABLE`, `SIGNALED` (then call [`Mic::state`]).
    pub fn handle(&self) -> &Handle {
        &self.h
    }
}
