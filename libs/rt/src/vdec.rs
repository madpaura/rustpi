//! The hardware video decoder (`vibe_abi::sys::VDEC_*`; the model is `vibe_abi::vdec`): the
//! Amlogic S905X3 boards' H.264 decoder as a session handle. Feed access units with their
//! timestamps, take events (a buffer set, pictures, the end), release pictures by ticket, get
//! each buffer of a set once as a read-only VMO. Every call returns at once: wait on the handle
//! (`READABLE`: an event; `WRITABLE`: room for a packet) with the program's other handles.
//!
//! ```ignore
//! let dec = vdec::Decoder::open(&resource)?;     // UNSUPPORTED: no decoder on this machine
//! dec.feed(&access_unit, pts)?;                    // SHOULD_WAIT: wait for WRITABLE
//! match dec.next()? {
//!     vdec::Event::Format(f) => { for i in 0..f.count { let (vmo, layout) = dec.buffer(f.set, i)?; } }
//!     vdec::Event::Picture(p) => { /* show buffer p.index ... */ dec.release(&p)?; }
//!     vdec::Event::End => {}
//!     vdec::Event::Error(e) => {}
//! }
//! ```

use vibe_abi::{DisplayRect, VdecBuffer, VdecEvent, signals, vdec};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::Instant;
use crate::vmo::Vmo;

pub use vibe_abi::VdecBuffer as BufferLayout;

/// A new buffer set (`EVENT_FORMAT`): get its buffers with [`Decoder::buffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub set: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
}

/// A decoded picture (`EVENT_PICTURE`): buffer `index` of `set`, the client's until released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub set: u32,
    pub index: u32,
    pub ticket: u32,
    /// The timestamp fed with its packet (`None`: none matched).
    pub timestamp: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub crop: DisplayRect,
    /// The decoder flagged errors in it.
    pub damaged: bool,
    /// Microseconds from its packet reaching the decoder to the picture coming out.
    pub latency_us: u32,
}

/// Why a session stopped (`EVENT_ERROR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: Error,
    /// `vibe_abi::vdec::REASON_*`.
    pub reason: u32,
    /// The size the decoder refused, when that is the reason (0 if unknown).
    pub width: u32,
    pub height: u32,
}

impl Failure {
    /// What a person reads (a sentence).
    pub fn text(&self) -> &'static str {
        match self.reason {
            vdec::REASON_MEMORY => {
                "Not enough memory is set aside for video to play this one (the boot option vdec=mem:N sets it)"
            }
            vdec::REASON_SIZE => "The hardware decoder does not take this picture size",
            vdec::REASON_STREAM => "The hardware decoder could not decode this video",
            vdec::REASON_TIMEOUT => "The hardware decoder stopped answering",
            vdec::REASON_RESOLUTION => "The picture size changes in this video",
            _ => "The hardware decoder failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Format(Format),
    Picture(Picture),
    /// Every picture is out after [`Decoder::drain`].
    End,
    Error(Failure),
}

impl Event {
    fn from_raw(e: &VdecEvent) -> Option<Event> {
        Some(match e.kind {
            vdec::EVENT_FORMAT => Event::Format(Format {
                set: e.set,
                count: e.count,
                width: e.width,
                height: e.height,
            }),
            vdec::EVENT_PICTURE => Event::Picture(Picture {
                set: e.set,
                index: e.index,
                ticket: e.ticket,
                timestamp: (e.timestamp != u64::MAX).then_some(e.timestamp),
                width: e.width,
                height: e.height,
                crop: e.crop,
                damaged: e.flags & vdec::PICTURE_ERROR != 0,
                latency_us: e.latency_us,
            }),
            vdec::EVENT_END => Event::End,
            vdec::EVENT_ERROR => Event::Error(Failure {
                error: Error(e.error as i64),
                reason: e.reason,
                width: e.width,
                height: e.height,
            }),
            _ => return None,
        })
    }
}

/// A decoding session; closed (and the decoder powered down) when dropped.
#[derive(Debug)]
pub struct Decoder(Handle);

impl Decoder {
    /// Opens an H.264 session with `resource` (it needs `rights::MEDIA`). `UNSUPPORTED`: this
    /// machine has no hardware decoder; `BUSY`: another session is open.
    pub fn open(resource: &Handle) -> Result<Decoder> {
        let h = sys::vdec_open(resource.raw(), vdec::CODEC_H264)?;
        // SAFETY: a fresh handle owned by us.
        Ok(Decoder(unsafe { Handle::from_raw(h as u32) }))
    }

    /// Queues one packet (an access unit, Annex B) with `timestamp` (not `u64::MAX`).
    /// `SHOULD_WAIT`: the queue is full (wait for `WRITABLE`).
    pub fn feed(&self, data: &[u8], timestamp: u64) -> Result<()> {
        sys::vdec_feed(self.0.raw(), data, timestamp).map(|_| ())
    }

    /// The next event; `SHOULD_WAIT` if none (wait for `READABLE`).
    pub fn next(&self) -> Result<Event> {
        let mut e = VdecEvent::default();
        sys::vdec_next(self.0.raw(), &mut e)?;
        Event::from_raw(&e).ok_or(Error::INVALID)
    }

    /// Gives a picture back to the decoder. `BAD_STATE`: it was taken back already (a flush,
    /// a new set): harmless.
    pub fn release(&self, p: &Picture) -> Result<()> {
        self.release_ticket(p.index, p.ticket)
    }

    /// [`Decoder::release`] by buffer index and ticket.
    pub fn release_ticket(&self, index: u32, ticket: u32) -> Result<()> {
        sys::vdec_release(self.0.raw(), index, ticket).map(|_| ())
    }

    /// Buffer `index` of buffer set `set` as a read-only VMO, and where the picture lies in it.
    pub fn buffer(&self, set: u32, index: u32) -> Result<(Vmo, BufferLayout)> {
        let mut l = VdecBuffer::default();
        let h = sys::vdec_buffer(self.0.raw(), set, index, &mut l)?;
        // SAFETY: a fresh handle owned by us.
        Ok((Vmo::from_handle(unsafe { Handle::from_raw(h as u32) }), l))
    }

    /// The end of the stream: the rest comes out, then [`Event::End`].
    pub fn drain(&self) -> Result<()> {
        sys::vdec_control(self.0.raw(), vdec::CONTROL_DRAIN).map(|_| ())
    }

    /// A seek: drops everything queued, decoded or held and restarts the decoder with the same
    /// buffers. The decoder may then write any buffer, the one on screen included. Feed again
    /// from a key frame.
    pub fn flush(&self) -> Result<()> {
        sys::vdec_control(self.0.raw(), vdec::CONTROL_FLUSH).map(|_| ())
    }

    /// Waits until an event is ready (`READABLE`), there is room for input (`WRITABLE`) or
    /// `deadline`; the signals seen.
    pub fn wait(&self, signals: u32, deadline: Option<Instant>) -> Result<u32> {
        self.0.wait(signals, deadline)
    }
}

impl AsHandle for Decoder {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// The signals a decoder asserts.
pub const READABLE: u32 = signals::READABLE;
pub const WRITABLE: u32 = signals::WRITABLE;
