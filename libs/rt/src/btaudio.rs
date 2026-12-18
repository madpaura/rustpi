//! Sound to a Bluetooth headset or speaker (A2DP): the kernel's Bluetooth audio output
//! (`sys::BT_AUDIO_*`) fed with SBC frames this side encodes ([`vibe_sbc`]).
//!
//! [`BtOut`] takes 16-bit PCM at any rate and channel count, converts it to the stream's
//! (linear interpolation, channels duplicated or mixed), applies the volume, encodes whole
//! frames and queues them in the kernel, which sends them at the stream's own pace. The play
//! position comes from the kernel (sent, less what is ahead of the clock and the device's
//! delay). Used by [`crate::audio::Output`] for [`crate::audio::Dest::Bluetooth`].

use alloc::vec::Vec;

use vibe_abi::{BtAudioInfo, bt_audio as abi, signals};
use vibe_sbc::{Allocation, Config, Encoder, Mode};

use crate::error::{Error, Result};
use crate::handle::Handle;
use crate::sys;
use crate::time::{Duration, Instant};

/// The Bluetooth audio output's state (`bt_audio::STATE_*`), without opening it for writing:
/// `None` without Bluetooth or when another program has it open.
pub fn state(resource: &Handle) -> Option<BtAudioInfo> {
    let h = sys::bt_audio_open(resource.raw()).ok()?;
    // SAFETY: a new handle nothing else owns.
    let h = unsafe { Handle::from_raw(h as u32) };
    let mut i = BtAudioInfo::default();
    sys::bt_audio_info(h.raw(), &mut i).ok()?;
    Some(i)
}

/// The encoder's configuration for a stream.
fn config(i: &BtAudioInfo) -> Option<Config> {
    let rate = vibe_sbc::RATES.iter().position(|&r| r == i.rate)? as u8;
    let c = Config {
        rate,
        blocks: i.blocks,
        mode: [Mode::Mono, Mode::DualChannel, Mode::Stereo, Mode::JointStereo]
            [i.mode as usize & 3],
        allocation: if i.allocation != 0 {
            Allocation::Snr
        } else {
            Allocation::Loudness
        },
        subbands: i.subbands,
        bitpool: i.bitpool,
        msbc: false,
    };
    (c.valid() && c.frame_len() == i.frame_len as usize).then_some(c)
}

/// `10^(centi_db / 2000)`: the volume as a gain.
pub(crate) fn gain(centi_db: i32) -> f32 {
    if centi_db <= crate::audio::SILENT_CENTI_DB {
        return 0.0;
    }
    // 2^x with x = centi_db / 2000 * log2(10): integer part by shifting, the rest by series.
    let x = centi_db.min(0) as f64 / 2000.0 * core::f64::consts::LOG2_10;
    let n = x as i64 - if x < 0.0 && x != (x as i64) as f64 { 1 } else { 0 };
    let f = (x - n as f64) * core::f64::consts::LN_2;
    let (mut term, mut sum) = (1.0f64, 1.0f64);
    for k in 1..16 {
        term *= f / k as f64;
        sum += term;
    }
    let p = if n >= 0 {
        (1u64 << n.min(62)) as f64
    } else {
        1.0 / (1u64 << (-n).min(62)) as f64
    };
    (sum * p) as f32
}

/// Linear-interpolation sample-rate converter for interleaved frames.
struct Resampler {
    /// Source frames advanced per output frame, in 32.32 fixed point.
    step: u64,
    phase: u64,
    prev: [f32; 2],
    same: bool,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: ((from as u64) << 32) / to.max(1) as u64,
            phase: 0,
            prev: [0.0; 2],
            same: from == to,
        }
    }

    /// One source frame in; the output frames it completes to `out`.
    fn push(&mut self, f: [f32; 2], out: &mut impl FnMut([f32; 2])) {
        if self.same {
            return out(f);
        }
        while self.phase < 1 << 32 {
            let t = (self.phase as f64 / (1u64 << 32) as f64) as f32;
            out([
                self.prev[0] + (f[0] - self.prev[0]) * t,
                self.prev[1] + (f[1] - self.prev[1]) * t,
            ]);
            self.phase += self.step;
        }
        self.phase -= 1 << 32;
        self.prev = f;
    }
}

/// An open Bluetooth audio output.
pub struct BtOut {
    h: Handle,
    info: BtAudioInfo,
    enc: Encoder,
    cfg: Config,
    /// The caller's samples: rate and channels.
    rate: u32,
    channels: u32,
    rs: Resampler,
    gain: f32,
    /// Stream samples waiting for a whole frame (interleaved, the stream's channels).
    pcm: Vec<i16>,
    /// Encoded frames not yet taken by the kernel.
    frames: Vec<u8>,
    /// The kernel's play position when the stream started (positions count from it).
    played_base: u64,
    progress_at: Instant,
    last_played: u64,
    running: bool,
}

impl BtOut {
    /// Opens the Bluetooth audio output for `channels` channels at `rate` Hz. `NET_DOWN`
    /// without Bluetooth, `BAD_STATE` when no stream is configured (no device connected),
    /// `BUSY` when another program has it.
    pub fn open(resource: &Handle, rate: u32, channels: u32) -> Result<BtOut> {
        if !(1..=2).contains(&channels) || !(8000..=192_000).contains(&rate) {
            return Err(Error::INVALID);
        }
        let h = sys::bt_audio_open(resource.raw())?;
        // SAFETY: a new handle nothing else owns.
        let h = unsafe { Handle::from_raw(h as u32) };
        let mut info = BtAudioInfo::default();
        sys::bt_audio_info(h.raw(), &mut info)?;
        if info.state < abi::STATE_READY && info.state != abi::STATE_CONNECTING {
            return Err(Error::BAD_STATE);
        }
        let cfg = config(&info).ok_or(Error::BAD_STATE)?;
        let enc = Encoder::new(cfg).ok_or(Error::BAD_STATE)?;
        sys::bt_audio_control(h.raw(), abi::PLAY)?;
        Ok(BtOut {
            rs: Resampler::new(rate, info.rate),
            played_base: info.played,
            last_played: info.played,
            h,
            info,
            enc,
            cfg,
            rate,
            channels,
            gain: 1.0,
            pcm: Vec::new(),
            frames: Vec::new(),
            progress_at: Instant::now(),
            running: true,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// The stream's state and numbers (refreshed).
    pub fn info(&mut self) -> &BtAudioInfo {
        self.refresh();
        &self.info
    }

    /// Re-reads the kernel's state; a new configuration takes a new encoder (what was
    /// pending is dropped).
    fn refresh(&mut self) {
        let mut i = BtAudioInfo::default();
        if sys::bt_audio_info(self.h.raw(), &mut i).is_err() {
            return;
        }
        if i.generation != self.info.generation
            && let Some(c) = config(&i)
            && let Some(e) = Encoder::new(c)
        {
            self.cfg = c;
            self.enc = e;
            self.rs = Resampler::new(self.rate, i.rate);
            self.pcm.clear();
            self.frames.clear();
            self.played_base = 0;
            self.last_played = 0;
        }
        if i.played != self.last_played {
            self.last_played = i.played;
            self.progress_at = Instant::now();
        }
        self.info = i;
    }

    /// Hands encoded frames to the kernel (as many as its queue takes).
    fn flush_frames(&mut self) -> Result<()> {
        if self.frames.is_empty() {
            return Ok(());
        }
        match sys::bt_audio_write(self.h.raw(), self.info.generation, &self.frames) {
            Ok(n) => {
                self.frames.drain(..n as usize);
                Ok(())
            }
            Err(Error::BAD_STATE) => {
                self.refresh();
                if self.info.state == abi::STATE_NONE {
                    return Err(Error::PEER_CLOSED);
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn per_frame(&self) -> usize {
        self.cfg.samples()
    }

    /// Caller frames that can be written now without waiting.
    pub fn room(&mut self) -> usize {
        let _ = self.flush_frames();
        self.refresh();
        let free = (self.info.capacity as usize)
            .saturating_sub(self.info.queued as usize + self.frames.len());
        let sbc_frames = free / self.cfg.frame_len().max(1);
        let stream = (sbc_frames * self.per_frame()).saturating_sub(self.pcm.len() / self.cfg.channels());
        (stream as u64 * self.rate as u64 / self.info.rate.max(1) as u64) as usize
    }

    /// Writes as many whole caller frames of `samples` as there is room for; returns the
    /// samples taken (a multiple of the channel count).
    pub fn write(&mut self, samples: &[i16]) -> Result<usize> {
        let ch = self.channels as usize;
        let take = self.room().min(samples.len() / ch) * ch;
        let out_ch = self.cfg.channels();
        let g = self.gain;
        let mut pcm = core::mem::take(&mut self.pcm);
        for f in samples[..take].chunks_exact(ch) {
            let (l, r) = if ch == 1 {
                (f[0] as f32, f[0] as f32)
            } else {
                (f[0] as f32, f[1] as f32)
            };
            self.rs.push([l * g, r * g], &mut |o: [f32; 2]| {
                let q = vibe_sbc::to_i16;
                if out_ch == 1 {
                    pcm.push(q((o[0] + o[1]) / 2.0));
                } else {
                    pcm.push(q(o[0]));
                    pcm.push(q(o[1]));
                }
            });
        }
        let per = self.per_frame() * out_ch;
        let mut f = [0u8; vibe_sbc::MAX_FRAME];
        let whole = pcm.len() / per * per;
        for chunk in pcm[..whole].chunks_exact(per) {
            let n = self.enc.encode(chunk, &mut f);
            self.frames.extend_from_slice(&f[..n]);
        }
        pcm.drain(..whole);
        self.pcm = pcm;
        self.flush_frames()?;
        if self.running {
            let _ = sys::bt_audio_control(self.h.raw(), abi::PLAY);
        }
        Ok(take)
    }

    /// Waits until there is room (or the stream changed), or `deadline`.
    pub fn wait(&mut self, deadline: Instant) -> Result<()> {
        if self.room() > 0 {
            return Ok(());
        }
        match self.h.wait(signals::WRITABLE | signals::SIGNALED, Some(deadline)) {
            Ok(_) => {
                let _ = self.flush_frames();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// How long frames have waited with the play position not moving (zero when nothing
    /// waits).
    pub fn stalled(&mut self) -> Duration {
        self.refresh();
        if self.info.queued == 0 || self.info.state != abi::STATE_STREAMING {
            Duration::ZERO
        } else {
            self.progress_at.elapsed()
        }
    }

    pub fn underruns(&mut self) -> u32 {
        self.refresh();
        self.info.underruns
    }

    fn to_caller(&self, stream_samples: u64) -> u64 {
        stream_samples * self.rate as u64 / self.info.rate.max(1) as u64
    }

    /// Caller frames written but not heard yet.
    pub fn latency_frames(&mut self) -> usize {
        self.refresh();
        let fl = self.cfg.frame_len().max(1) as u64;
        let queued = (self.info.queued as u64 + self.frames.len() as u64) / fl
            * self.per_frame() as u64
            + (self.pcm.len() / self.cfg.channels()) as u64;
        let delay = self.info.delay_us as u64 * self.info.rate as u64 / 1_000_000;
        self.to_caller(queued + delay) as usize
    }

    /// Caller frames heard since the output was opened (the audio clock).
    pub fn played_frames(&mut self) -> u64 {
        self.refresh();
        self.to_caller(self.info.played.saturating_sub(self.played_base))
    }

    /// Volume as attenuation in hundredths of a dB (applied to the samples before encoding).
    pub fn set_volume(&mut self, centi_db: i32) {
        self.gain = gain(centi_db);
    }

    /// Stops at once: queued frames are dropped.
    pub fn stop(&mut self) -> Result<()> {
        self.running = false;
        self.pcm.clear();
        self.frames.clear();
        sys::bt_audio_control(self.h.raw(), abi::FLUSH)?;
        sys::bt_audio_control(self.h.raw(), abi::PAUSE).map(|_| ())
    }

    /// Plays again after [`BtOut::stop`].
    pub fn start(&mut self) -> Result<()> {
        self.running = true;
        self.progress_at = Instant::now();
        sys::bt_audio_control(self.h.raw(), abi::PLAY).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_gain() {
        assert!((gain(0) - 1.0).abs() < 1e-6);
        assert!((gain(-2000) - 0.1).abs() < 1e-6);
        assert!((gain(-602) - 0.5).abs() < 1e-3);
        assert_eq!(gain(crate::audio::SILENT_CENTI_DB), 0.0);
    }

    #[test]
    fn resampling_keeps_a_tone() {
        // 48 kHz to 44.1 kHz: as many output frames as the ratio says, the values in range.
        let mut r = Resampler::new(48_000, 44_100);
        let mut out = Vec::new();
        for i in 0..48_000 {
            // A triangle wave between -1000 and 1000.
            let v = ((i % 400) as f32 - 200.0).abs() * 10.0 - 1000.0;
            r.push([v, -v], &mut |o| out.push(o));
        }
        assert!((out.len() as i32 - 44_100).abs() <= 2, "{}", out.len());
        assert!(out.iter().all(|o| o[0].abs() <= 1000.5 && (o[0] + o[1]).abs() < 1e-3));
        // Same rate: passed through.
        let mut r = Resampler::new(44_100, 44_100);
        let mut n = 0;
        r.push([1.0, 2.0], &mut |o| {
            assert_eq!(o, [1.0, 2.0]);
            n += 1
        });
        assert_eq!(n, 1);
    }
}
