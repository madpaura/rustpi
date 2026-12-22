//! The Bluetooth microphone: what the `BT_MIC_*` system calls and the host thread share.
//!
//! A program opens it ([`BtMic`], one handle at a time); while the handle is open the host
//! thread (`host::hfp`) keeps a voice link to the headset and what the headset sends lands in a
//! bounded queue (the oldest bytes go when the program is late). Closing the handle closes the
//! link: the microphone is never on without a program holding it.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use vibe_abi::{BtAddr, BtMicInfo, bt_mic as abi, obj, signals};
use vibe_bt::hfp::Codec;

use crate::object::{KernelObject, SignalState, new_koid};
use crate::sync::SpinLock;

struct Inner {
    /// The open handle (signals go there); a live one means the microphone is wanted.
    handle: Weak<BtMic>,
    info: BtMicInfo,
    /// The headset whose link serves (or tries to serve) the open handle.
    owner: Option<BtAddr>,
    queue: VecDeque<u8>,
}

static MIC: SpinLock<Inner> = SpinLock::new(Inner {
    handle: Weak::new(),
    info: BtMicInfo::NONE,
    owner: None,
    queue: VecDeque::new(),
});

/// Runs `f` on the shared state, then updates the open handle's signals (`changed`: the state
/// did).
fn with<R>(changed: bool, f: impl FnOnce(&mut Inner) -> R) -> R {
    let (r, handle, ready) = {
        let mut m = MIC.lock();
        let r = f(&mut m);
        (r, m.handle.upgrade(), m.queue.len() >= abi::READABLE_BYTES)
    };
    if let Some(h) = handle {
        let set =
            if changed { signals::SIGNALED } else { 0 } | if ready { signals::READABLE } else { 0 };
        let clear = if ready { 0 } else { signals::READABLE };
        h.signals.update(clear, set);
    }
    r
}

/// Whether a program holds the microphone open.
pub fn wanted() -> bool {
    MIC.lock().handle.strong_count() > 0
}

/// Makes `device` the headset that serves the open handle; false if another does.
pub fn claim(device: BtAddr) -> bool {
    with(false, |m| *m.owner.get_or_insert(device) == device)
}

/// `device` no longer serves it; `state`: what is left (`STATE_*`).
pub fn release(device: BtAddr, state: u32) {
    with(true, |m| {
        if m.owner == Some(device) || m.owner.is_none() {
            m.owner = None;
            m.info.state = state;
            m.info.device = device;
        }
    });
}

/// The voice link's progress (`STATE_*`).
pub fn set_state(state: u32) {
    with(true, |m| m.info.state = state);
}

/// The voice link is up with `codec`: a new stream.
pub fn opened(device: BtAddr, codec: Codec) {
    with(true, |m| {
        m.queue.clear();
        m.info = BtMicInfo {
            state: abi::STATE_OPEN,
            generation: m.info.generation.wrapping_add(1).max(1),
            device,
            codec: codec as u32,
            rate: match codec {
                Codec::Cvsd => 8000,
                Codec::Msbc => 16_000,
            },
            ..BtMicInfo::NONE
        };
    });
}

/// A voice packet from the headset; `good`: the controller found nothing wrong with it.
pub fn push(data: &[u8], good: bool) {
    with(false, |m| {
        m.info.packets = m.info.packets.wrapping_add(1);
        m.info.bad = m.info.bad.wrapping_add(!good as u32);
        if m.queue.try_reserve(data.len()).is_err() {
            m.info.dropped = m.info.dropped.saturating_add(data.len() as u32);
            return;
        }
        m.queue.extend(data);
        let over = m.queue.len().saturating_sub(abi::QUEUE_BYTES);
        // Whole samples go, so 16-bit PCM stays aligned.
        let over = over.next_multiple_of(2).min(m.queue.len());
        m.queue.drain(..over);
        m.info.dropped = m.info.dropped.saturating_add(over as u32);
    });
}

pub fn info() -> BtMicInfo {
    let m = MIC.lock();
    BtMicInfo {
        queued: m.queue.len() as u32,
        ..m.info
    }
}

/// Takes up to `max` bytes of stream `generation`.
pub fn read(generation: u32, max: usize) -> Result<Vec<u8>, crate::object::Error> {
    use crate::object::Error;
    let mut out = Vec::new();
    out.try_reserve_exact(max.min(abi::QUEUE_BYTES))
        .map_err(|_| Error::NO_MEMORY)?;
    with(false, |m| {
        if generation != m.info.generation {
            return Err(Error::BAD_STATE);
        }
        let n = m.queue.len().min(max).min(abi::QUEUE_BYTES) & !1;
        if n == 0 {
            // What came before the link ended is read first.
            return Err(if m.info.state == abi::STATE_OPEN {
                Error::SHOULD_WAIT
            } else {
                Error::BAD_STATE
            });
        }
        out.extend(m.queue.drain(..n));
        Ok(())
    })?;
    Ok(out)
}

/// The object behind a `BT_MIC_OPEN` handle.
pub struct BtMic {
    koid: u64,
    signals: SignalState,
}

impl BtMic {
    /// The handle's object; `None` while another is open.
    pub fn open() -> Option<Arc<BtMic>> {
        let o = Arc::new(BtMic {
            koid: new_koid(),
            signals: SignalState::new(signals::SIGNALED),
        });
        {
            let mut m = MIC.lock();
            if m.handle.strong_count() > 0 {
                return None;
            }
            m.handle = Arc::downgrade(&o);
            m.queue.clear();
            if m.info.state == abi::STATE_FAILED {
                // A new try.
                m.info.state = abi::STATE_READY;
            }
        }
        super::kick();
        Some(o)
    }

    pub fn clear_signaled(&self) {
        self.signals.update(signals::SIGNALED, 0);
    }
}

impl Drop for BtMic {
    fn drop(&mut self) {
        // The host thread sees that nobody wants it any more and closes the link.
        super::kick();
    }
}

impl KernelObject for BtMic {
    fn obj_type(&self) -> u32 {
        obj::BT_MIC
    }

    fn koid(&self) -> u64 {
        self.koid
    }

    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
