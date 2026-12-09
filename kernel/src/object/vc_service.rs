//! VideoCore service objects (`VC_OPEN`): an open VCHIQ service (`drivers::vchiq`), its message
//! queue as `READABLE`, its closing as `PEER_CLOSED`. Dropping the last handle closes it.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_abi::{obj, signals};

use super::{KernelObject, SignalState, new_koid};
use crate::drivers::vchiq::{self, Service};

pub struct VcService {
    koid: u64,
    signals: SignalState,
    pub svc: Arc<Service>,
    /// The audio service (`AUDS`): counted in `AUDIO_OPEN` while alive.
    audio: bool,
}

/// The VideoCore audio service's four-character code (`AUDS`).
pub const AUDIO_FOURCC: u32 = u32::from_be_bytes(*b"AUDS");
/// Audio services open (and being opened): the PWM block is the firmware's meanwhile.
static AUDIO_OPEN: AtomicU32 = AtomicU32::new(0);

/// An audio service is about to be opened (count it before checking for PWM users).
pub fn audio_opening() {
    AUDIO_OPEN.fetch_add(1, Ordering::AcqRel);
}

/// An audio service closed (or its opening failed).
pub fn audio_closed() {
    AUDIO_OPEN.fetch_sub(1, Ordering::AcqRel);
}

/// Is an audio service open (so the PWM block is the firmware's)?
pub fn audio_open() -> bool {
    AUDIO_OPEN.load(Ordering::Acquire) != 0
}

/// The service's arrival callback: `ctx` is the object (alive while the callback is installed:
/// `Drop` removes it first).
fn changed(ctx: usize) {
    // SAFETY: see above; the callback runs under the service's notify lock, which `Drop` takes
    // to remove it, so the object outlives every call.
    let o = unsafe { &*(ctx as *const VcService) };
    o.refresh();
}

impl VcService {
    /// `audio`: the caller counted it with [`audio_opening`]; dropping uncounts it.
    pub fn new(svc: Arc<Service>, audio: bool) -> Arc<Self> {
        let o = Arc::new(Self {
            koid: new_koid(),
            signals: SignalState::new(0),
            svc,
            audio,
        });
        o.svc.set_notify(Some((changed, Arc::as_ptr(&o) as usize)));
        o.refresh();
        o
    }

    /// Recomputes `READABLE` / `PEER_CLOSED` from the service.
    pub fn refresh(&self) {
        let mut set = 0;
        if self.svc.readable.is_set() {
            set |= signals::READABLE;
        }
        if self.svc.is_closed() {
            set |= signals::PEER_CLOSED;
        }
        self.signals
            .update(signals::READABLE | signals::PEER_CLOSED, set);
    }
}

impl Drop for VcService {
    fn drop(&mut self) {
        self.svc.set_notify(None);
        if let Some(v) = vchiq::get() {
            v.close(&self.svc);
        }
        if self.audio {
            audio_closed();
        }
    }
}

impl KernelObject for VcService {
    fn obj_type(&self) -> u32 {
        obj::VC_SERVICE
    }

    fn koid(&self) -> u64 {
        self.koid
    }

    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
