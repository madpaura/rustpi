//! The decoder as a kernel object will use it: open, feed with back-pressure, take pictures,
//! release them, drain, close. Every call that waits has a timeout; the waiting is
//! [`Io::wait_irq`] (the decoder's two interrupts), never a loop on a register.

use crate::io::Io;
use crate::session::{Config, Error, Feed, Kept, Picture, Session};
use crate::synth;

/// What [`Decoder::next`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Picture(Picture),
    /// Drained: every picture of the stream has been handed out.
    End,
    /// Nothing within the timeout.
    Pending,
}

/// Longest single wait: a full ring has no interrupt of its own for "space again", so a feed
/// waiting for room looks at the level again after this long without an interrupt.
const SLICE_US: u64 = 10_000;

/// The drain's packet: end of sequence and end of stream (NAL types 10, 11), then a complete
/// 16x16 sequence ([`synth::eos_stream`]): what makes the firmware give out what it holds.
pub fn eos_packet() -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec![0, 0, 0, 1, 0x0A, 0, 0, 0, 1, 0x0B];
    v.extend_from_slice(&synth::eos_stream());
    v
}

/// The timestamp the end-of-stream packet is fed with (callers' timestamps must differ).
pub const EOS_STAMP: u64 = crate::session::EOS_STAMP;

pub struct Decoder {
    s: Session,
    eos: alloc::vec::Vec<u8>,
}

impl Decoder {
    /// Powers the decoder up with `firmware` (the whole `g12a_h264.bin`).
    pub fn open(io: &mut dyn Io, firmware: &[u8], cfg: Config) -> Result<Decoder, Error> {
        Self::open_with(io, firmware, cfg, None)
    }

    /// [`Self::open`] offering the picture buffers of an earlier session of the same stream
    /// ([`Self::stop_keeping`]): a flush that keeps what the client has mapped.
    pub fn open_with(
        io: &mut dyn Io,
        firmware: &[u8],
        cfg: Config,
        kept: Option<Kept>,
    ) -> Result<Decoder, Error> {
        Ok(Decoder {
            s: Session::start_with(io, firmware, cfg, kept)?,
            eos: eos_packet(),
        })
    }

    /// Powers the decoder down like [`Self::close`] but keeps the picture buffers for
    /// [`Self::open_with`] (pictures the client holds are forgotten: they are its to keep).
    pub fn stop_keeping(mut self, io: &mut dyn Io) -> (crate::session::Stats, Option<Kept>) {
        let k = self.s.stop_keeping(io);
        (self.s.stats, k)
    }

    pub fn session(&self) -> &Session {
        &self.s
    }

    /// Handles what came within `timeout_us`.
    fn pump(&mut self, io: &mut dyn Io, timeout_us: u64) -> Result<(), Error> {
        let irqs = io.wait_irq(timeout_us);
        if irqs.parser {
            self.s.on_parser(io);
        }
        if irqs.mailbox > 0 {
            self.s.on_mailbox(io)?;
        }
        self.s.check_timeouts(io);
        match self.s.error() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Feeds one packet (whole NAL units). `Ok(false)`: not taken within `timeout_us` (the
    /// ring is full or the parser busy: take and release pictures, then feed again).
    pub fn feed(
        &mut self,
        io: &mut dyn Io,
        data: &[u8],
        timestamp: u64,
        timeout_us: u64,
    ) -> Result<bool, Error> {
        let deadline = io.now_us().saturating_add(timeout_us);
        loop {
            match self.s.feed(io, data, timestamp)? {
                Feed::Queued(_) => return Ok(true),
                Feed::Busy | Feed::Full => {
                    let now = io.now_us();
                    if now >= deadline {
                        return Ok(false);
                    }
                    self.pump(io, (deadline - now).min(SLICE_US))?;
                }
            }
        }
    }

    /// The next picture, waiting up to `timeout_us`.
    pub fn next(&mut self, io: &mut dyn Io, timeout_us: u64) -> Result<Next, Error> {
        let deadline = io.now_us().saturating_add(timeout_us);
        // What came while the caller was busy first (a picture's check can take longer than the
        // drain's quiet time: judged before this, the drain ended with events still pending).
        self.pump(io, 0)?;
        loop {
            if let Some(p) = self.s.take() {
                if self.s.draining() && p.timestamp == Some(EOS_STAMP) {
                    // The end-of-stream sequence's own picture (a stream of its size: no
                    // SRC_CHANGE announced the end). Everything before it is out.
                    self.s.release(io, p.index)?;
                    self.s.set_ended();
                    return Ok(Next::End);
                }
                return Ok(Next::Picture(p));
            }
            if let Some(e) = self.s.error() {
                return Err(e);
            }
            if self.s.ended() {
                return Ok(Next::End);
            }
            let now = io.now_us();
            if self.s.draining() && !self.s.in_flight() {
                let quiet_until = self.s.last_event_us() + self.cfg_quiet();
                if now >= quiet_until {
                    self.s.set_ended();
                    return Ok(Next::End);
                }
                if now >= deadline {
                    return Ok(Next::Pending);
                }
                self.pump(io, (quiet_until - now).min(deadline - now))?;
                continue;
            }
            if now >= deadline {
                return Ok(Next::Pending);
            }
            self.pump(io, deadline - now)?;
        }
    }

    fn cfg_quiet(&self) -> u64 {
        self.s.config().quiet_us
    }

    /// Gives a picture back.
    pub fn release(&mut self, io: &mut dyn Io, index: u8) -> Result<(), Error> {
        self.s.release(io, index)
    }

    /// Ends the stream: feeds the end-of-stream sequence ([`synth::eos_stream`]) so the firmware
    /// gives out what it holds; [`Self::next`] then returns the rest and [`Next::End`].
    /// `Ok(false)`: not taken within `timeout_us` (as [`Self::feed`]).
    pub fn drain(&mut self, io: &mut dyn Io, timeout_us: u64) -> Result<bool, Error> {
        let eos = core::mem::take(&mut self.eos);
        let r = self.feed(io, &eos, EOS_STAMP, timeout_us);
        self.eos = eos;
        if r == Ok(true) {
            self.s.start_drain(io);
        }
        r
    }

    /// Powers the decoder down and frees everything (pictures the client still holds too:
    /// their memory goes back to the pool).
    pub fn close(mut self, io: &mut dyn Io) -> crate::session::Stats {
        self.s.stop(io);
        self.s.stats
    }

    /// Register values for a report (while the decoder is powered).
    pub fn dump(&self, io: &mut dyn Io, out: &mut alloc::vec::Vec<(crate::regs::Reg, u32)>) {
        self.s.dump(io, out)
    }
}
