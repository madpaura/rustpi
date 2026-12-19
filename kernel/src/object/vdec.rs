//! Hardware video decoding sessions (`VDEC_OPEN`, `vibe_abi::vdec` has the model): the Amlogic
//! boards' H.264 decoder (`drivers::meson_vdec`) behind a handle.
//!
//! A session is a kernel thread of its own that alone talks to the decoder ([`Backend`]), and a
//! queue each way shared with the syscalls ([`Shared`], under one mutex): packets in, events
//! out, releases and controls as requests. The thread sleeps until an interrupt of the decoder
//! or a request ([`Inner::kick`]); it wakes on a timer only while the decoder needs one (a
//! packet in the parser, a drain judged by quiet time, a full stream ring, which has no "room
//! again" interrupt). The syscalls never touch the hardware and never wait for it.
//!
//! Buffer lifetime: each picture buffer is a reference-counted block of the media pool
//! (`mm::media::Block`); the session holds one reference, every VMO made over it another (its
//! handles, mappings and the display showing it keep the VMO). The pool gets the memory back
//! only when the last one is gone, so a buffer still mapped or on screen is never handed to the
//! next session. Dropping the last handle (or the process dying) stops the thread, which powers
//! the decoder down.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use vibe_abi::{DisplayRect, VdecBuffer, VdecEvent, obj, signals, vdec};
use vibe_vdec::driver::Next;
use vibe_vdec::layout::Geometry;
use vibe_vdec::session::Error as VError;

use super::vmo::{PageSource, Vmo};
use super::{Error, KResult, KernelObject, SignalState, new_koid};
use crate::mm::{MapFlags, PhysAddr, media};
use crate::sync::{Mutex, WaitQueue};
use crate::time::Instant;
use crate::{info, warn};

/// Why the decoder stopped: a syscall error code and a `vdec::REASON_*`.
pub type Fail = (Error, u32);

/// The decoder as the session's thread drives it. Every call returns at once (timeouts of
/// zero), except [`Backend::wait`] and [`Backend::flush`].
pub trait Backend: Send {
    /// One packet; `Ok(false)`: no room now.
    fn feed(&mut self, data: &[u8], timestamp: u64) -> Result<bool, VError>;
    fn next(&mut self) -> Result<Next, VError>;
    fn release(&mut self, index: u8) -> Result<(), VError>;
    /// Sends the end of the stream; `Ok(false)`: no room now.
    fn drain(&mut self) -> Result<bool, VError>;
    /// Stops and starts the decoder again keeping the picture buffers.
    fn flush(&mut self) -> Result<(), Fail>;
    /// The stream's geometry and its picture buffers by index, once known.
    fn buffers(&self) -> Option<(Geometry, Vec<Arc<dyn PageSource>>)>;
    fn needs_timer(&self) -> bool;
    /// Sleeps until something for the decoder happened, `kick` is set, or `timeout`.
    fn wait(&mut self, kick: &AtomicBool, timeout: Option<Duration>);
    /// Picture `index` is about to be read by the CPU through a cacheable mapping.
    fn cpu_read(&mut self, index: u8);
    /// Wakes [`Backend::wait`] (from any thread).
    fn waker(&self) -> fn();
    /// Powers the decoder down; returns (packets, pictures) for the log.
    fn close(self: alloc::boxed::Box<Self>) -> (u64, u64);
}

/// A decoder error as the session reports it.
pub fn fail_of(e: VError) -> Fail {
    match e {
        VError::Memory(_) | VError::WorkspaceLow(_) => (Error::NO_MEMORY, vdec::REASON_MEMORY),
        VError::BadWidth(_) | VError::BadHeight(_) | VError::Geometry(_) => {
            (Error::UNSUPPORTED, vdec::REASON_SIZE)
        }
        VError::Fatal | VError::TooManyFrames(_) => (Error::IO, vdec::REASON_STREAM),
        VError::ParserTimeout(..) => (Error::TIMED_OUT, vdec::REASON_TIMEOUT),
        VError::ResolutionChange => (Error::BAD_STATE, vdec::REASON_RESOLUTION),
        VError::PacketTooLarge(_) | VError::EmptyPacket => (Error::INVALID, vdec::REASON_OTHER),
        _ => (Error::IO, vdec::REASON_OTHER),
    }
}

struct Packet {
    data: Vec<u8>,
    timestamp: u64,
}

/// One buffer set: the blocks and how a picture lies in them.
struct Set {
    serial: u32,
    geometry: Geometry,
    blocks: Vec<Arc<dyn PageSource>>,
    /// The VMOs handed out for each buffer (to know whether one is mapped).
    vmos: Vec<Vec<Weak<Vmo>>>,
}

impl Set {
    fn layout(&self) -> VdecBuffer {
        let g = self.geometry;
        VdecBuffer {
            format: vdec::FORMAT_NV12,
            size: g.picture_size(),
            offsets: [0, g.luma_size()],
            pitches: [g.pitch(), g.pitch()],
            width: g.width(),
            height: g.height(),
            coded_width: g.mb_w * 16,
            coded_height: g.mb_h * 16,
            luma_rows: g.luma_lines(),
            chroma_rows: g.chroma_lines(),
        }
    }

    fn same(&self, g: &Geometry, blocks: &[Arc<dyn PageSource>]) -> bool {
        self.geometry == *g
            && self.blocks.len() == blocks.len()
            && self
                .blocks
                .iter()
                .zip(blocks)
                .all(|(a, b)| Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ())
    }

    fn mapped(&self, index: usize) -> bool {
        self.vmos.get(index).is_some_and(|v| {
            v.iter()
                .filter_map(Weak::upgrade)
                .any(|vmo| vmo.mappings() > 0)
        })
    }
}

/// What the syscalls and the thread share.
struct Shared {
    input: VecDeque<Packet>,
    input_bytes: usize,
    events: VecDeque<VdecEvent>,
    /// Buffer index -> the ticket of the picture the client holds there.
    held: Vec<Option<u32>>,
    releases: Vec<u8>,
    next_ticket: u32,
    /// `CONTROL_DRAIN` asked for, its packet handed to the decoder, `EVENT_END` sent.
    drain: bool,
    drain_sent: bool,
    ended: bool,
    flush: bool,
    /// Counts flushes asked for: what the thread took from the queue or the decoder before
    /// one is dropped, not queued again.
    epoch: u32,
    closing: bool,
    failed: Option<Fail>,
    set: Option<Set>,
    sets: u32,
}

impl Shared {
    fn accepting(&self) -> bool {
        !self.drain && self.failed.is_none() && !self.closing
    }

    fn room(&self) -> bool {
        self.input.len() < vdec::INPUT_PACKETS && self.input_bytes < vdec::INPUT_BYTES
    }

    fn push_error(&mut self, f: Fail, size: (u32, u32)) {
        self.failed = Some(f);
        self.events.push_back(VdecEvent {
            kind: vdec::EVENT_ERROR,
            error: f.0.0 as i32,
            reason: f.1,
            width: size.0,
            height: size.1,
            ..VdecEvent::default()
        });
    }
}

struct Inner {
    signals: SignalState,
    state: Mutex<Shared>,
    /// A request came: the thread looks at [`Shared`] again.
    kick: AtomicBool,
    waker: fn(),
}

impl Inner {
    fn kick(&self) {
        self.kick.store(true, Ordering::Release);
        (self.waker)();
    }

    /// `READABLE` while an event waits, `WRITABLE` while a packet would be taken.
    fn refresh(&self, s: &Shared) {
        let mut set = 0;
        if !s.events.is_empty() {
            set |= signals::READABLE;
        }
        if s.accepting() && s.room() {
            set |= signals::WRITABLE;
        }
        self.signals
            .update(signals::READABLE | signals::WRITABLE, set);
    }
}

/// The handle's object. Dropping it (the last handle) ends the session.
pub struct VideoDecoder {
    koid: u64,
    inner: Arc<Inner>,
}

/// Sessions whose handle is gone but whose thread has not powered the decoder down yet.
static CLOSING: AtomicU32 = AtomicU32::new(0);
static CLOSED: WaitQueue = WaitQueue::new();

/// How long `VDEC_OPEN` waits for a session that is closing.
const CLOSE_WAIT: Duration = Duration::from_secs(1);
/// The thread's timer while the decoder needs one (the driver's own slice).
const SLICE: Duration = Duration::from_millis(10);

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        CLOSING.fetch_add(1, Ordering::AcqRel);
        let mut s = self.inner.state.lock();
        s.closing = true;
        self.inner.refresh(&s);
        drop(s);
        self.inner.kick();
    }
}

impl KernelObject for VideoDecoder {
    fn obj_type(&self) -> u32 {
        obj::VIDEO_DECODER
    }

    fn koid(&self) -> u64 {
        self.koid
    }

    fn signals(&self) -> Option<&SignalState> {
        Some(&self.inner.signals)
    }
}

/// Opens a session on this machine's decoder. `UNSUPPORTED` without one, `BUSY` while
/// another session is open (one closing is waited for, up to a second).
pub fn open() -> KResult<Arc<VideoDecoder>> {
    let mut waited = false;
    loop {
        match crate::drivers::meson_vdec::open() {
            Ok(s) => return start(alloc::boxed::Box::new(s)),
            Err(crate::drivers::meson_vdec::OpenError::Busy)
                if !waited && CLOSING.load(Ordering::Acquire) > 0 =>
            {
                waited = true;
                CLOSED.wait_timeout(|| CLOSING.load(Ordering::Acquire) == 0, CLOSE_WAIT);
            }
            Err(e) => return Err(open_error(e)),
        }
    }
}

fn open_error(e: crate::drivers::meson_vdec::OpenError) -> Error {
    use crate::drivers::meson_vdec::OpenError;
    match e {
        OpenError::NoDevice => Error::UNSUPPORTED,
        OpenError::Busy => Error::BUSY,
        OpenError::Firmware(why) => {
            warn!("vdec: cannot open a session: {}", why);
            Error::IO
        }
        OpenError::Decoder(e) => {
            warn!("vdec: cannot open a session: {:?}", e);
            fail_of(e).0
        }
    }
}

/// The session's object over `backend` (opened), with its thread running.
pub fn start(backend: alloc::boxed::Box<dyn Backend>) -> KResult<Arc<VideoDecoder>> {
    let inner = Arc::new(Inner {
        signals: SignalState::new(0),
        state: Mutex::new(Shared {
            input: VecDeque::new(),
            input_bytes: 0,
            events: VecDeque::new(),
            held: Vec::new(),
            releases: Vec::new(),
            next_ticket: 1,
            drain: false,
            drain_sent: false,
            ended: false,
            flush: false,
            epoch: 0,
            closing: false,
            failed: None,
            set: None,
            sets: 0,
        }),
        kick: AtomicBool::new(false),
        waker: backend.waker(),
    });
    inner.refresh(&inner.state.lock());
    let i2 = inner.clone();
    // The backend moves into the thread through this slot (a spawn that fails gives it back).
    let slot = Arc::new(Mutex::new(Some(backend)));
    let s2 = slot.clone();
    let r = crate::sched::spawn("vdec", move || {
        if let Some(b) = s2.lock().take() {
            run(i2, b);
        }
    });
    if r.is_err() {
        if let Some(b) = slot.lock().take() {
            b.close();
        }
        return Err(Error::NO_MEMORY);
    }
    info!("vdec: session opened");
    Ok(Arc::new(VideoDecoder {
        koid: new_koid(),
        inner,
    }))
}

/// Timestamps of the packets the decoder took, with when (for the pictures' latency).
struct Fed(VecDeque<(u64, u64)>);

impl Fed {
    fn push(&mut self, ts: u64) {
        if self.0.len() == 64 {
            self.0.pop_front();
        }
        self.0.push_back((ts, Instant::now().as_nanos()));
    }

    fn latency_us(&self, ts: u64) -> u32 {
        self.0.iter().rev().find(|e| e.0 == ts).map_or(0, |e| {
            ((Instant::now().as_nanos().saturating_sub(e.1)) / 1000).min(u32::MAX as u64) as u32
        })
    }
}

/// The session's thread: requests in, decoder events out, until the handle is gone.
fn run(inner: Arc<Inner>, mut be: alloc::boxed::Box<dyn Backend>) {
    let mut fed = Fed(VecDeque::new());
    loop {
        inner.kick.store(false, Ordering::Release);
        let (closing, flush, releases, failed, epoch) = {
            let mut s = inner.state.lock();
            (
                s.closing,
                core::mem::take(&mut s.flush),
                core::mem::take(&mut s.releases),
                s.failed.is_some(),
                s.epoch,
            )
        };
        if closing {
            break;
        }
        if flush {
            // `control` reset the shared state when the flush was asked for (what came since
            // belongs to the new start): only the decoder is left to restart.
            let r = be.flush();
            fed.0.clear();
            if let Err(f) = r {
                let mut s = inner.state.lock();
                s.push_error(f, (0, 0));
                inner.refresh(&s);
            }
            continue;
        }
        if failed {
            be.wait(&inner.kick, None);
            continue;
        }
        let mut problem = None;
        for i in releases {
            if let Err(e) = be.release(i) {
                problem = Some(e);
            }
        }
        // Pictures out.
        while problem.is_none() {
            match be.next() {
                Ok(Next::Picture(p)) => {
                    let mut s = inner.state.lock();
                    if s.epoch != epoch {
                        // A flush came: the decoder restarts, this picture goes with it.
                        break;
                    }
                    if let Some((g, blocks)) = be.buffers()
                        && !s.set.as_ref().is_some_and(|set| set.same(&g, &blocks))
                    {
                        s.sets += 1;
                        let count = blocks.len();
                        s.set = Some(Set {
                            serial: s.sets,
                            geometry: g,
                            vmos: (0..count).map(|_| Vec::new()).collect(),
                            blocks,
                        });
                        s.held.clear();
                        s.held.resize(count, None);
                        let serial = s.sets;
                        s.events.push_back(VdecEvent {
                            kind: vdec::EVENT_FORMAT,
                            set: serial,
                            count: count as u32,
                            width: g.width(),
                            height: g.height(),
                            crop: DisplayRect::new(0, 0, g.width(), g.height()),
                            ..VdecEvent::default()
                        });
                    }
                    let Some(set) = s.set.as_ref() else {
                        drop(s);
                        let _ = be.release(p.index);
                        continue;
                    };
                    let serial = set.serial;
                    let mapped = set.mapped(p.index as usize);
                    let ticket = s.next_ticket;
                    s.next_ticket = s.next_ticket.wrapping_add(1).max(1);
                    if let Some(h) = s.held.get_mut(p.index as usize) {
                        *h = Some(ticket);
                    }
                    let ts = p.timestamp.unwrap_or(u64::MAX);
                    s.events.push_back(VdecEvent {
                        kind: vdec::EVENT_PICTURE,
                        set: serial,
                        index: p.index as u32,
                        flags: if p.error { vdec::PICTURE_ERROR } else { 0 },
                        ticket,
                        timestamp: ts,
                        width: p.width,
                        height: p.height,
                        crop: DisplayRect::new(0, 0, p.width, p.height),
                        latency_us: fed.latency_us(ts),
                        ..VdecEvent::default()
                    });
                    drop(s);
                    if mapped {
                        be.cpu_read(p.index);
                    }
                    let s = inner.state.lock();
                    inner.refresh(&s);
                }
                Ok(Next::End) => {
                    let mut s = inner.state.lock();
                    if s.drain_sent && !s.ended {
                        s.ended = true;
                        s.events.push_back(VdecEvent {
                            kind: vdec::EVENT_END,
                            ..VdecEvent::default()
                        });
                        inner.refresh(&s);
                    }
                    break;
                }
                Ok(Next::Pending) => break,
                Err(e) => problem = Some(e),
            }
        }
        // Packets in.
        let mut full = false;
        while problem.is_none() {
            let pkt = {
                let mut s = inner.state.lock();
                if s.epoch != epoch {
                    break;
                }
                let Some(pkt) = s.input.pop_front() else {
                    break;
                };
                s.input_bytes = s.input_bytes.saturating_sub(pkt.data.len());
                pkt
            };
            match be.feed(&pkt.data, pkt.timestamp) {
                Ok(true) => {
                    fed.push(pkt.timestamp);
                    let s = inner.state.lock();
                    inner.refresh(&s);
                }
                Ok(false) => {
                    let mut s = inner.state.lock();
                    if s.epoch == epoch {
                        s.input_bytes += pkt.data.len();
                        s.input.push_front(pkt);
                    }
                    full = true;
                    break;
                }
                Err(e) => problem = Some(e),
            }
        }
        let drain = {
            let s = inner.state.lock();
            s.drain && !s.drain_sent && s.input.is_empty()
        };
        if problem.is_none() && drain && !full {
            match be.drain() {
                Ok(true) => inner.state.lock().drain_sent = true,
                Ok(false) => full = true,
                Err(e) => problem = Some(e),
            }
        }
        if let Some(e) = problem {
            let f = fail_of(e);
            warn!("vdec: the session stopped: {:?}", e);
            let size = match e {
                VError::BadWidth(w) => (w, 0),
                VError::BadHeight(h) => (0, h),
                _ => (0, 0),
            };
            let mut s = inner.state.lock();
            if s.epoch != epoch {
                // A flush asked for meanwhile restarts the decoder anyway.
                continue;
            }
            s.push_error(f, size);
            s.input.clear();
            s.input_bytes = 0;
            inner.refresh(&s);
            continue;
        }
        let timeout = (full || be.needs_timer()).then_some(SLICE);
        be.wait(&inner.kick, timeout);
    }
    // The session's references to the buffers go first; VMOs keep theirs.
    {
        let mut s = inner.state.lock();
        s.set = None;
        s.input.clear();
        s.events.clear();
    }
    let (packets, pictures) = be.close();
    info!(
        "vdec: session closed ({} packets, {} pictures): decoder powered down",
        packets, pictures
    );
    CLOSING.fetch_sub(1, Ordering::AcqRel);
    CLOSED.wake_all();
}

impl VideoDecoder {
    /// `VDEC_FEED`.
    pub fn feed(&self, data: Vec<u8>, timestamp: u64) -> KResult<()> {
        if data.is_empty() || timestamp == u64::MAX {
            return Err(Error::INVALID);
        }
        let mut s = self.inner.state.lock();
        if !s.accepting() {
            return Err(Error::BAD_STATE);
        }
        if !s.room() {
            return Err(Error::SHOULD_WAIT);
        }
        s.input_bytes += data.len();
        s.input.push_back(Packet { data, timestamp });
        self.inner.refresh(&s);
        drop(s);
        self.inner.kick();
        Ok(())
    }

    /// `VDEC_NEXT`.
    pub fn next(&self) -> KResult<VdecEvent> {
        let mut s = self.inner.state.lock();
        let e = s.events.pop_front().ok_or(Error::SHOULD_WAIT)?;
        self.inner.refresh(&s);
        Ok(e)
    }

    /// `VDEC_RELEASE`.
    pub fn release(&self, index: u32, ticket: u32) -> KResult<()> {
        let mut s = self.inner.state.lock();
        let i = index as usize;
        if i >= s.held.len() {
            return Err(if s.set.is_some() {
                Error::INVALID
            } else {
                Error::BAD_STATE
            });
        }
        if s.held[i] != Some(ticket) {
            return Err(Error::BAD_STATE);
        }
        s.held[i] = None;
        s.releases.push(index as u8);
        drop(s);
        self.inner.kick();
        Ok(())
    }

    /// `VDEC_BUFFER`: a VMO over buffer `index` of `set`, and its layout.
    pub fn buffer(&self, set: u32, index: u32) -> KResult<(Arc<Vmo>, VdecBuffer)> {
        let mut s = self.inner.state.lock();
        let cur = s.set.as_mut().ok_or(Error::NOT_FOUND)?;
        if cur.serial != set {
            return Err(Error::NOT_FOUND);
        }
        let src = cur
            .blocks
            .get(index as usize)
            .ok_or(Error::NOT_FOUND)?
            .clone();
        let layout = cur.layout();
        let vmo = Vmo::new_source(src, layout.size as usize, MapFlags::READ);
        let v = &mut cur.vmos[index as usize];
        v.retain(|w| w.strong_count() > 0);
        v.push(Arc::downgrade(&vmo));
        Ok((vmo, layout))
    }

    /// `VDEC_CONTROL`.
    pub fn control(&self, op: u64) -> KResult<()> {
        let mut s = self.inner.state.lock();
        match op {
            vdec::CONTROL_DRAIN => {
                if s.failed.is_some() {
                    return Err(Error::BAD_STATE);
                }
                s.drain = true;
            }
            vdec::CONTROL_FLUSH => {
                s.flush = true;
                s.epoch = s.epoch.wrapping_add(1);
                // What was queued and decoded is dropped now: a client waiting for `READABLE`
                // after the flush sees only what comes from the new start.
                s.input.clear();
                s.input_bytes = 0;
                // A set announced but not read yet stays announced (the flush keeps the set).
                s.events.retain(|e| e.kind == vdec::EVENT_FORMAT);
                s.held.iter_mut().for_each(|h| *h = None);
                s.releases.clear();
                s.drain = false;
                s.drain_sent = false;
                s.ended = false;
                s.failed = None;
            }
            _ => return Err(Error::INVALID),
        }
        self.inner.refresh(&s);
        drop(s);
        self.inner.kick();
        Ok(())
    }
}

// ---- the Amlogic decoder ---------------------------------------------------------------------

impl PageSource for media::Block {
    fn page(&self, idx: usize) -> PhysAddr {
        media::Block::page(self, idx)
    }
}

impl Backend for crate::drivers::meson_vdec::Session {
    fn feed(&mut self, data: &[u8], timestamp: u64) -> Result<bool, VError> {
        crate::drivers::meson_vdec::Session::feed(self, data, timestamp, Duration::ZERO)
    }

    fn next(&mut self) -> Result<Next, VError> {
        self.next_picture(Duration::ZERO)
    }

    fn release(&mut self, index: u8) -> Result<(), VError> {
        crate::drivers::meson_vdec::Session::release(self, index)
    }

    fn drain(&mut self) -> Result<bool, VError> {
        crate::drivers::meson_vdec::Session::drain(self, Duration::ZERO)
    }

    fn flush(&mut self) -> Result<(), Fail> {
        let t = Instant::now();
        let r = self.restart().map_err(|e| match e {
            crate::drivers::meson_vdec::OpenError::Decoder(e) => fail_of(e),
            _ => (Error::IO, vdec::REASON_OTHER),
        });
        crate::debug!("vdec: flush: restarted in {} us", t.elapsed().as_micros());
        r
    }

    fn buffers(&self) -> Option<(Geometry, Vec<Arc<dyn PageSource>>)> {
        let (g, blocks) = self.pictures()?;
        Some((
            g,
            blocks
                .into_iter()
                .map(|b| b as Arc<dyn PageSource>)
                .collect(),
        ))
    }

    fn needs_timer(&self) -> bool {
        crate::drivers::meson_vdec::Session::needs_timer(self)
    }

    fn wait(&mut self, kick: &AtomicBool, timeout: Option<Duration>) {
        crate::drivers::meson_vdec::Session::wait(self, kick, timeout)
    }

    fn cpu_read(&mut self, index: u8) {
        self.invalidate_picture(index)
    }

    fn waker(&self) -> fn() {
        crate::drivers::meson_vdec::wake
    }

    fn close(self: alloc::boxed::Box<Self>) -> (u64, u64) {
        let st = crate::drivers::meson_vdec::Session::close(*self);
        (st.packets, st.pictures)
    }
}

#[cfg(feature = "selftest")]
#[path = "vdec_tests.rs"]
mod tests;
