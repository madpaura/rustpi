//! The Bluetooth audio output: what the `BT_AUDIO_*` system calls and the host thread share.
//!
//! A program opens it ([`BtAudio`], one handle at a time), reads the stream's SBC configuration
//! and writes whole frames into a bounded queue; the host thread (`host::a2dp`) takes them at
//! the stream's rate and sends them to the headset as media packets. `WRITABLE` says there is
//! room for half the queue, `SIGNALED` that the state or configuration changed.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};

use vibe_abi::{BtAddr, BtAudioInfo, bt_audio as abi, obj, signals};
use vibe_bt::avdtp::SbcCaps;

use crate::object::{KernelObject, SignalState, new_koid};
use crate::sync::SpinLock;
use crate::time::Instant;

/// Estimated playback delay of a device that does not report one.
const DEFAULT_DELAY_US: u32 = 150_000;

pub struct Inner {
    /// The open handle (signals go there).
    handle: Weak<BtAudio>,
    pub state: u32,
    pub generation: u32,
    pub device: BtAddr,
    pub config: Option<SbcCaps>,
    pub frame_len: usize,
    /// Whole frames, oldest first.
    pub queue: VecDeque<u8>,
    /// The program asked to play (else to pause).
    pub play: bool,
    /// Samples (per channel) sent since the configuration, and the moment the first of them
    /// was due: the stream's clock.
    pub sent: u64,
    pub anchor: Option<Instant>,
    pub delay_us: u32,
    pub underruns: u32,
}

static AUDIO: SpinLock<Inner> = SpinLock::new(Inner {
    handle: Weak::new(),
    state: abi::STATE_NONE,
    generation: 0,
    device: BtAddr {
        addr: [0; 6],
        addr_type: 0,
        _pad: 0,
    },
    config: None,
    frame_len: 0,
    queue: VecDeque::new(),
    play: false,
    sent: 0,
    anchor: None,
    delay_us: DEFAULT_DELAY_US,
    underruns: 0,
});

/// Runs `f` on the shared state, then brings the open handle's signals up to date (`changed`:
/// the state or configuration changed).
pub fn with<R>(changed: bool, f: impl FnOnce(&mut Inner) -> R) -> R {
    let (r, handle, room) = {
        let mut a = AUDIO.lock();
        let r = f(&mut a);
        let room = a.queue.len() <= abi::QUEUE_BYTES as usize / 2;
        (r, a.handle.upgrade(), room)
    };
    if let Some(h) = handle {
        let set = if changed { signals::SIGNALED } else { 0 }
            | if room { signals::WRITABLE } else { 0 };
        let clear = if room { 0 } else { signals::WRITABLE };
        h.signals.update(clear, set);
    }
    r
}

/// A stream was configured on `device`: frames of this configuration from now on.
pub fn configured(device: BtAddr, c: SbcCaps) {
    with(true, |a| {
        a.device = device;
        a.config = Some(c);
        a.frame_len = c.frame_len();
        a.generation = a.generation.wrapping_add(1).max(1);
        a.queue.clear();
        a.sent = 0;
        a.anchor = None;
        a.delay_us = DEFAULT_DELAY_US;
        a.state = abi::STATE_CONNECTING;
    });
}

/// The state changed (`STATE_*`).
pub fn set_state(state: u32) {
    with(true, |a| {
        if a.state != state {
            a.state = state;
            if state == abi::STATE_NONE {
                a.config = None;
                a.queue.clear();
                a.anchor = None;
            }
        }
    });
}

/// The device reported its playback delay (1/10 ms).
pub fn delay_reported(tenths_ms: u16) {
    with(true, |a| a.delay_us = tenths_ms as u32 * 100);
}

/// The stream's info for `BT_AUDIO_INFO`.
pub fn info() -> BtAudioInfo {
    let a = AUDIO.lock();
    let mut i = BtAudioInfo {
        state: a.state,
        generation: a.generation,
        device: a.device,
        frame_len: a.frame_len as u32,
        queued: a.queue.len() as u32,
        capacity: abi::QUEUE_BYTES,
        delay_us: a.delay_us,
        underruns: a.underruns,
        ..BtAudioInfo::default()
    };
    if let Some(c) = a.config {
        let (rate, ch, blocks, subbands, snr, bitpool) = c.numbers();
        i.rate = rate;
        i.channels = ch;
        i.blocks = blocks;
        i.subbands = subbands;
        i.allocation = snr as u8;
        i.mode = c.mode_code();
        i.bitpool = bitpool;
        // Played: what the clock says is due by now (never more than sent), less the delay.
        let due = a.anchor.map_or(0, |t| {
            let ns = Instant::now().saturating_duration_since(t).as_nanos() as u64;
            ns.saturating_mul(rate as u64) / 1_000_000_000
        });
        let behind = a.delay_us as u64 * rate as u64 / 1_000_000;
        i.played = due.min(a.sent).saturating_sub(behind);
    }
    i
}

/// Queues whole frames of configuration `generation`: the bytes taken.
pub fn write(generation: u32, frames: &[u8]) -> Result<usize, crate::object::Error> {
    use crate::object::Error;
    let n = with(false, |a| {
        if a.config.is_none() || generation != a.generation || a.frame_len == 0 {
            return Err(Error::BAD_STATE);
        }
        if !frames.len().is_multiple_of(a.frame_len) {
            return Err(Error::INVALID);
        }
        let room = (abi::QUEUE_BYTES as usize).saturating_sub(a.queue.len());
        let n = room / a.frame_len * a.frame_len;
        let n = n.min(frames.len());
        a.queue.extend(&frames[..n]);
        Ok(n)
    })?;
    super::kick();
    Ok(n)
}

/// `PLAY`, `PAUSE`, `FLUSH`.
pub fn control(op: u32) -> Result<(), crate::object::Error> {
    match op {
        abi::PLAY => with(false, |a| a.play = true),
        abi::PAUSE => with(false, |a| a.play = false),
        abi::FLUSH => with(false, |a| a.queue.clear()),
        _ => return Err(crate::object::Error::INVALID),
    }
    super::kick();
    Ok(())
}

/// The object behind a `BT_AUDIO_OPEN` handle.
pub struct BtAudio {
    koid: u64,
    signals: SignalState,
}

impl BtAudio {
    /// The handle's object; `None` while another is open.
    pub fn open() -> Option<Arc<BtAudio>> {
        let mut a = AUDIO.lock();
        if a.handle.strong_count() > 0 {
            return None;
        }
        let o = Arc::new(BtAudio {
            koid: new_koid(),
            signals: SignalState::new(signals::SIGNALED | signals::WRITABLE),
        });
        a.handle = Arc::downgrade(&o);
        a.play = false;
        a.queue.clear();
        Some(o)
    }

    pub fn clear_signaled(&self) {
        self.signals.update(signals::SIGNALED, 0);
    }
}

impl Drop for BtAudio {
    fn drop(&mut self) {
        // The program went: nothing more to play.
        let _ = control(abi::PAUSE);
        let _ = control(abi::FLUSH);
    }
}

impl KernelObject for BtAudio {
    fn obj_type(&self) -> u32 {
        obj::BT_AUDIO
    }

    fn koid(&self) -> u64 {
        self.koid
    }

    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
