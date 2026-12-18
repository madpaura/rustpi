//! Sound output on the Raspberry Pi: the VideoCore firmware's audio service (`AUDS` over
//! VCHIQ, the one Linux's `bcm2835-audio` driver uses), to HDMI or the headphone jack; or a
//! Bluetooth headset or speaker ([`Dest::Bluetooth`], [`crate::btaudio`]) when one is connected,
//! or the remote desktop client ([`Dest::Remote`], [`crate::remoteaudio`]) when one with sound
//! is logged in (else the firmware's automatic choice).
//!
//! Protocol (version 2): 20-byte messages — a type, then its fields. `OPEN`, `CONTROL` (volume,
//! destination; answered by `RESULT`), `CONFIG` (channels, rate, bits; answered), `START`; then
//! per block of samples a `WRITE` (its byte count) followed by the samples themselves as plain
//! messages of at most 4000 bytes. The firmware answers `COMPLETE` with the bytes it has played,
//! which paces the writer: at most [`QUEUE_BYTES`] are in flight.

use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::handle::Handle;
use crate::time::{Duration, Instant};
use crate::vc::{Service, fourcc};

const MSG_RESULT: u32 = 0;
const MSG_COMPLETE: u32 = 1;
const MSG_CONFIG: u32 = 2;
const MSG_CONTROL: u32 = 3;
const MSG_OPEN: u32 = 4;
const MSG_CLOSE: u32 = 5;
const MSG_START: u32 = 6;
const MSG_STOP: u32 = 7;
const MSG_WRITE: u32 = 8;
const COOKIE1: u32 = fourcc(*b"BCMA");
const COOKIE2: u32 = fourcc(*b"DATA");
/// Sample bytes per data message (the firmware's packet limit).
const PACKET: usize = 4000;
/// Bytes handed to the firmware and not yet played: about 180 ms of 44.1 kHz stereo.
pub const QUEUE_BYTES: usize = 8 * PACKET;
/// `COMPLETE`'s byte count, without its flag bits.
const COUNT_MASK: u32 = 0x3fff_ffff;
/// Volume: attenuation in 1/256 dB; this much and more is silence.
const MUTE: u32 = 26214;

/// Where the sound goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dest {
    /// The firmware chooses (HDMI if the monitor takes sound).
    Auto = 0,
    Headphones = 1,
    Hdmi = 2,
    /// The connected Bluetooth headset or speaker (A2DP).
    Bluetooth = 3,
    /// The remote desktop client's speakers (RDP).
    Remote = 4,
}

impl Dest {
    /// From the desktop setting (`vibe_proto::Settings::sound_output`: 0 automatic,
    /// 1 headphones, 2 HDMI, 3 Bluetooth, 4 remote desktop; anything else is automatic).
    pub fn from_setting(v: u8) -> Dest {
        match v {
            1 => Dest::Headphones,
            2 => Dest::Hdmi,
            3 => Dest::Bluetooth,
            4 => Dest::Remote,
            _ => Dest::Auto,
        }
    }
}

/// [`Output::set_volume`]'s attenuation for a volume in percent (the desktop setting): the
/// loudness follows the cube of the percentage (as PulseAudio's sliders do), `60 log10(p/100)` dB:
/// 50 % is -18 dB, 10 % -60 dB; 0 % is silent.
pub fn volume_centi_db(percent: u8) -> i32 {
    if percent == 0 {
        return SILENT_CENTI_DB;
    }
    if percent >= 100 {
        return 0;
    }
    // log10 through ln: x = m 2^e, m in [1, 2); ln m = 2 atanh((m-1)/(m+1)), |z| <= 1/3.
    let x = percent as f64 / 100.0;
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let m = f64::from_bits((bits & !(0x7ff << 52)) | (1023 << 52));
    let z = (m - 1.0) / (m + 1.0);
    let (z2, mut term, mut sum) = (z * z, z, 0.0f64);
    for k in 0..12 {
        sum += term / (2 * k + 1) as f64;
        term *= z2;
    }
    let ln = e as f64 * core::f64::consts::LN_2 + 2.0 * sum;
    let db = 60.0 * ln / core::f64::consts::LN_10;
    ((db * 100.0) as i32).max(SILENT_CENTI_DB)
}

/// The attenuation (hundredths of a dB) at and below which the output is silent.
pub const SILENT_CENTI_DB: i32 = -10240;

/// An open sound output: 16-bit signed samples, interleaved.
pub struct Output {
    inner: Backend,
}

enum Backend {
    Firmware(Auds),
    // Boxed: the encoder's state is large, and an output is made once per stream.
    Bluetooth(alloc::boxed::Box<crate::btaudio::BtOut>),
    Remote(crate::remoteaudio::RemoteOut),
}

/// The firmware's audio service.
struct Auds {
    /// The screen's HDMI port on a board with two (see [`Output::wire`]).
    hdmi_port: Option<u32>,
    svc: Service,
    channels: u32,
    rate: u32,
    /// Bytes written and not yet reported played.
    queued: usize,
    /// Bytes reported played since opening.
    played: u64,
    /// When the firmware last reported progress (or the queue last became non-empty).
    progress_at: Instant,
    /// Reports carrying the firmware's "ran out of samples" flag while playing.
    underruns: u32,
    /// Between `START` and `STOP` (a stopped output's reports carry that flag too).
    running: bool,
}

fn msg(kind: u32, fields: &[u32]) -> [u8; 20] {
    let mut m = [0u8; 20];
    m[..4].copy_from_slice(&kind.to_le_bytes());
    for (i, f) in fields.iter().enumerate().take(4) {
        m[4 + i * 4..8 + i * 4].copy_from_slice(&f.to_le_bytes());
    }
    m
}

fn word(m: &[u8], i: usize) -> u32 {
    m.get(i * 4..i * 4 + 4)
        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The HDMI port the screen is on, when the board has two (the Pi 4; the kernel's hardware
/// report, `display.hdmi_port`).
fn hdmi_port() -> Option<u32> {
    crate::sysinfo::hardware()
        .ok()?
        .iter()
        .find(|(k, _)| k == "display.hdmi_port")
        .and_then(|(_, v)| v.parse().ok())
}

impl Output {
    /// Opens the output with `resource` (it needs `rights::MEDIA`) for `channels` channels
    /// (1 or 2) at `rate` Hz. [`Dest::Bluetooth`] uses the connected headset or speaker,
    /// [`Dest::Remote`] the remote desktop client; else (none, or busy) the firmware's
    /// automatic choice.
    pub fn open(resource: &Handle, rate: u32, channels: u32, dest: Dest) -> Result<Output> {
        if dest == Dest::Bluetooth {
            match crate::btaudio::BtOut::open(resource, rate, channels) {
                Ok(b) => {
                    return Ok(Output {
                        inner: Backend::Bluetooth(alloc::boxed::Box::new(b)),
                    });
                }
                Err(e) => crate::println!("audio: no Bluetooth output ({:?}): the firmware's", e),
            }
        }
        if dest == Dest::Remote {
            match crate::remoteaudio::RemoteOut::open(rate, channels) {
                Ok(r) => {
                    return Ok(Output {
                        inner: Backend::Remote(r),
                    });
                }
                Err(e) => {
                    crate::println!("audio: no remote desktop output ({:?}): the firmware's", e)
                }
            }
        }
        let dest = if matches!(dest, Dest::Bluetooth | Dest::Remote) {
            Dest::Auto
        } else {
            dest
        };
        Ok(Output {
            inner: Backend::Firmware(Auds::open(resource, rate, channels, dest)?),
        })
    }

    /// Whether the sound goes to a Bluetooth device.
    pub fn is_bluetooth(&self) -> bool {
        matches!(self.inner, Backend::Bluetooth(_))
    }

    /// Whether the sound goes to the remote desktop client.
    pub fn is_remote(&self) -> bool {
        matches!(self.inner, Backend::Remote(_))
    }

    pub fn rate(&self) -> u32 {
        match &self.inner {
            Backend::Firmware(a) => a.rate,
            Backend::Bluetooth(b) => b.rate(),
            Backend::Remote(r) => r.rate(),
        }
    }

    pub fn channels(&self) -> u32 {
        match &self.inner {
            Backend::Firmware(a) => a.channels,
            Backend::Bluetooth(b) => b.channels(),
            Backend::Remote(r) => r.channels(),
        }
    }

    /// Takes the firmware's reports without waiting.
    pub fn poll(&mut self) {
        if let Backend::Firmware(a) = &mut self.inner {
            a.poll();
        }
    }

    /// Frames (one sample per channel) that can be written now without waiting.
    pub fn room(&mut self) -> usize {
        match &mut self.inner {
            Backend::Firmware(a) => a.room(),
            Backend::Bluetooth(b) => b.room(),
            Backend::Remote(r) => r.room(),
        }
    }

    /// Writes as many whole frames of `samples` as there is room for; returns the samples
    /// written (a multiple of the channel count).
    pub fn write(&mut self, samples: &[i16]) -> Result<usize> {
        match &mut self.inner {
            Backend::Firmware(a) => a.write(samples),
            Backend::Bluetooth(b) => b.write(samples),
            Backend::Remote(r) => r.write(samples),
        }
    }

    /// Waits until there is room for at least one block, or `deadline`.
    pub fn wait(&mut self, deadline: Instant) -> Result<()> {
        match &mut self.inner {
            Backend::Firmware(a) => a.wait(deadline),
            Backend::Bluetooth(b) => b.wait(deadline),
            Backend::Remote(r) => r.wait(deadline),
        }
    }

    /// How long samples have been waiting with no progress (zero when nothing waits): a
    /// playing output moves every few milliseconds; a long silence means it stopped (the
    /// caller restarts it).
    pub fn stalled(&mut self) -> Duration {
        match &mut self.inner {
            Backend::Firmware(a) => a.stalled(),
            Backend::Bluetooth(b) => b.stalled(),
            Backend::Remote(_) => Duration::ZERO,
        }
    }

    /// Times the output ran out of samples while playing.
    pub fn underruns(&mut self) -> u32 {
        match &mut self.inner {
            Backend::Firmware(a) => a.underruns,
            Backend::Bluetooth(b) => b.underruns(),
            Backend::Remote(r) => r.underruns(),
        }
    }

    /// Frames written but not played yet (what is still to be heard).
    pub fn latency_frames(&mut self) -> usize {
        match &mut self.inner {
            Backend::Firmware(a) => a.latency_frames(),
            Backend::Bluetooth(b) => b.latency_frames(),
            Backend::Remote(r) => r.latency_frames(),
        }
    }

    /// Frames played since the output was opened (the audio clock).
    pub fn played_frames(&mut self) -> u64 {
        match &mut self.inner {
            Backend::Firmware(a) => a.played_frames(),
            Backend::Bluetooth(b) => b.played_frames(),
            Backend::Remote(r) => r.played_frames(),
        }
    }

    /// Volume as attenuation in hundredths of a dB (0 = full; [`SILENT_CENTI_DB`] and below =
    /// silent), and the destination (the firmware's; a Bluetooth output stays where it is).
    pub fn set_volume(&mut self, centi_db: i32, dest: Dest) -> Result<()> {
        match &mut self.inner {
            Backend::Firmware(a) => {
                let dest = if matches!(dest, Dest::Bluetooth | Dest::Remote) {
                    Dest::Auto
                } else {
                    dest
                };
                a.set_volume(centi_db, dest)
            }
            Backend::Bluetooth(b) => {
                b.set_volume(centi_db);
                Ok(())
            }
            Backend::Remote(r) => {
                r.set_volume(centi_db);
                Ok(())
            }
        }
    }

    /// Stops at once: what was queued and not played is dropped (`played_frames` says where
    /// it stopped). [`Output::start`] plays again.
    pub fn stop(&mut self) -> Result<()> {
        match &mut self.inner {
            Backend::Firmware(a) => a.stop(),
            Backend::Bluetooth(b) => b.stop(),
            Backend::Remote(r) => r.stop(),
        }
    }

    /// Plays again after [`Output::stop`].
    pub fn start(&mut self) -> Result<()> {
        match &mut self.inner {
            Backend::Firmware(a) => a.start(),
            Backend::Bluetooth(b) => b.start(),
            Backend::Remote(r) => r.start(),
        }
    }
}

impl Auds {
    /// The firmware's destination number for `dest`. On a board with two HDMI ports it numbers
    /// them 2 (HDMI0) and 3 (HDMI1), as Raspberry Pi's Linux driver does: HDMI is the screen's
    /// port, and so is automatic (the firmware's own choice does not follow a monitor on
    /// HDMI1: silence).
    fn wire(&self, dest: Dest) -> u32 {
        match (dest, self.hdmi_port) {
            (Dest::Hdmi | Dest::Auto, Some(port)) => 2 + port.min(1),
            (d, _) => d as u32,
        }
    }

    fn open(resource: &Handle, rate: u32, channels: u32, dest: Dest) -> Result<Auds> {
        if !(1..=2).contains(&channels) || !(8000..=192_000).contains(&rate) {
            return Err(Error::INVALID);
        }
        let svc = Service::open(resource, fourcc(*b"AUDS"), 2, 2)?;
        let mut o = Auds {
            hdmi_port: hdmi_port(),
            svc,
            channels,
            rate,
            queued: 0,
            played: 0,
            progress_at: Instant::now(),
            underruns: 0,
            running: true,
        };
        o.svc.send(&msg(MSG_OPEN, &[]))?;
        o.call(&msg(MSG_CONTROL, &[0, o.wire(dest)]))?;
        o.call(&msg(MSG_CONFIG, &[channels, rate, 16]))?;
        o.svc.send(&msg(MSG_START, &[]))?;
        Ok(o)
    }

    /// Sends a request and waits for its `RESULT` (`COMPLETE`s met on the way are counted).
    fn call(&mut self, m: &[u8]) -> Result<()> {
        self.svc.send(m)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let r = self.svc.recv(Some(deadline))?;
            match word(&r, 0) {
                MSG_RESULT => {
                    return if word(&r, 1) == 0 {
                        Ok(())
                    } else {
                        Err(Error::IO)
                    };
                }
                MSG_COMPLETE => self.completed(&r),
                _ => {}
            }
        }
    }

    fn completed(&mut self, m: &[u8]) {
        if word(m, 2) == COOKIE1 && word(m, 3) == COOKIE2 {
            // Bit 30 marks a report made when the firmware ran out of samples (seen on a Pi 3);
            // the bytes played are below it.
            let n = (word(m, 1) & COUNT_MASK) as usize;
            if word(m, 1) & !COUNT_MASK != 0 && self.running && self.queued > 0 {
                self.underruns += 1;
            }
            if n > 0 {
                self.progress_at = Instant::now();
            }
            self.queued = self.queued.saturating_sub(n);
            self.played += n as u64;
        }
    }

    /// Takes the firmware's reports without waiting.
    pub fn poll(&mut self) {
        while let Ok(m) = self.svc.try_recv() {
            if word(&m, 0) == MSG_COMPLETE {
                self.completed(&m);
            }
        }
    }

    /// Frames (one sample per channel) that can be written now without waiting.
    pub fn room(&mut self) -> usize {
        self.poll();
        QUEUE_BYTES.saturating_sub(self.queued) / (2 * self.channels as usize)
    }

    /// Writes as many whole frames of `samples` as there is room for, in blocks the firmware
    /// takes; returns the samples written (a multiple of the channel count).
    pub fn write(&mut self, samples: &[i16]) -> Result<usize> {
        let frame = self.channels as usize;
        let mut done = 0;
        let mut bytes = Vec::with_capacity(PACKET);
        loop {
            let room = self.room() * frame;
            let n = room.min(samples.len() - done).min(PACKET / 2) / frame * frame;
            if n == 0 {
                return Ok(done);
            }
            bytes.clear();
            for s in &samples[done..done + n] {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            // count, cookies, silence 0 and max packet 4000 (two 16-bit halves).
            let m = msg(
                MSG_WRITE,
                &[bytes.len() as u32, COOKIE1, COOKIE2, (PACKET as u32) << 16],
            );
            self.svc.send(&m)?;
            self.svc.send(&bytes)?;
            if self.queued == 0 {
                self.progress_at = Instant::now();
            }
            self.queued += bytes.len();
            done += n;
        }
    }

    /// Waits until there is room for at least one block, or `deadline`.
    pub fn wait(&mut self, deadline: Instant) -> Result<()> {
        while self.room() * 2 * (self.channels as usize) < PACKET {
            let m = self.svc.recv(Some(deadline))?;
            if word(&m, 0) == MSG_COMPLETE {
                self.completed(&m);
            }
        }
        Ok(())
    }

    /// How long samples have been waiting with no progress reported by the firmware (zero
    /// when nothing waits). A playing output reports every few milliseconds; a long silence
    /// means the firmware stopped playing (the caller restarts it).
    pub fn stalled(&mut self) -> Duration {
        self.poll();
        if self.queued == 0 {
            Duration::ZERO
        } else {
            self.progress_at.elapsed()
        }
    }


    /// Frames written but not played yet (what is still to be heard).
    pub fn latency_frames(&mut self) -> usize {
        self.poll();
        self.queued / (2 * self.channels as usize)
    }

    /// Frames played since the output was opened (the audio clock).
    pub fn played_frames(&mut self) -> u64 {
        self.poll();
        self.played / (2 * self.channels as u64)
    }

    /// Volume as attenuation in hundredths of a dB (0 = full; [`SILENT_CENTI_DB`] and below =
    /// silent), and the destination.
    pub fn set_volume(&mut self, centi_db: i32, dest: Dest) -> Result<()> {
        let att = ((-centi_db.min(0)) as u32).saturating_mul(256) / 100;
        self.call(&msg(MSG_CONTROL, &[att.min(MUTE), self.wire(dest)]))
    }

    /// Stops at once: what was queued and not played is dropped (`played_frames` says where
    /// it stopped). [`Output::start`] plays again.
    pub fn stop(&mut self) -> Result<()> {
        self.running = false;
        self.svc.send(&msg(MSG_STOP, &[0]))?;
        self.poll();
        self.queued = 0;
        Ok(())
    }

    /// Plays again after [`Output::stop`].
    pub fn start(&mut self) -> Result<()> {
        self.progress_at = Instant::now();
        self.running = true;
        self.svc.send(&msg(MSG_START, &[]))
    }
}

impl Drop for Auds {
    fn drop(&mut self) {
        let _ = self.svc.send(&msg(MSG_STOP, &[0]));
        let _ = self.call(&msg(MSG_CLOSE, &[]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curve() {
        assert_eq!(volume_centi_db(100), 0);
        assert_eq!(volume_centi_db(0), SILENT_CENTI_DB);
        // 60 log10(p / 100) dB.
        for (p, want) in [
            (50u8, -1806),
            (10, -6000),
            (25, -3612),
            (90, -274),
            (1, -10240),
        ] {
            let got = volume_centi_db(p);
            assert!((got - want).abs() <= 1, "{p} %: {got} vs {want}");
        }
        for p in 1..100u8 {
            assert!(volume_centi_db(p) <= volume_centi_db(p + 1));
        }
    }
}
