//! Sound to the remote desktop client (RDP): the app's side of [`crate::audio::Dest::Remote`].
//!
//! The compositor hands an app a connector channel to the remote desktop server (`/bin/rdpd`)
//! when it asks (`vibe_proto::Request::RemoteAudio`, done by `vibe_app` when the sound setting
//! is the remote desktop): [`set_connector`]. Each [`RemoteOut`] is a stream opened through
//! it. The server sends what it gets to the client at once, so this side paces itself by its
//! own clock: at most [`AHEAD`] ahead of real time; the play position is that clock (it stops
//! while nothing is queued). The client's own buffering adds its delay on top.

use alloc::vec::Vec;

use vibe_abi::signals;

use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::AsHandle;
use crate::sync::{Condvar, Mutex};
use crate::time::{Duration, Instant};

/// How far ahead of real time a stream is written.
pub const AHEAD: Duration = Duration::from_millis(150);
/// How long the server has to accept a stream.
const OPEN_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long an output waits for the connector (the app asks for it when the setting changes,
/// as its sound thread reopens the output).
const CONNECTOR_WAIT: Duration = Duration::from_millis(500);

/// Sound streams from an app to the server. On the connector the app sends
/// [`wire::open`] with a new channel's end (one per stream); the server answers on that
/// stream channel with [`wire::READY`] when a client with sound is logged in, else closes
/// it (the app plays elsewhere). Then the app sends [`wire::pcm`] messages (16-bit
/// interleaved samples, little-endian, at the stream's rate, paced by the app at real time)
/// and [`wire::STOP`] (drop what is queued: a seek or a pause). Closing the stream ends it;
/// the server closing it means the client went.
pub mod wire {
    use alloc::vec::Vec;

    /// Server -> app: the stream plays.
    pub const READY: u8 = 1;
    /// App -> server: drop what is queued.
    pub const STOP: u8 = 3;
    /// Sample bytes in one [`pcm`] message.
    pub const MAX_PCM: usize = 16 * 1024;

    const OPEN: u8 = 0x10;
    const PCM: u8 = 2;

    /// What the app says on a stream.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FromApp<'a> {
        /// Samples (an even number of bytes, at most [`MAX_PCM`]).
        Pcm(&'a [u8]),
        Stop,
    }

    /// Connector message opening a stream (its channel end travels with it).
    pub fn open(rate: u32, channels: u8) -> Vec<u8> {
        let mut v = alloc::vec![OPEN];
        v.extend_from_slice(&rate.to_le_bytes());
        v.push(channels);
        v
    }

    /// A stream's format from its connector message: (rate, channels), checked.
    pub fn parse_open(b: &[u8]) -> Option<(u32, u8)> {
        if b.len() != 6 || b[0] != OPEN {
            return None;
        }
        let rate = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
        ((8000..=192_000).contains(&rate) && (1..=2).contains(&b[5])).then_some((rate, b[5]))
    }

    /// A samples message.
    pub fn pcm(samples: &[i16]) -> Vec<u8> {
        let mut v = Vec::with_capacity(1 + samples.len() * 2);
        v.push(PCM);
        for s in samples {
            v.extend_from_slice(&s.to_le_bytes());
        }
        v
    }

    /// A stream message from the app.
    pub fn parse(b: &[u8]) -> Option<FromApp<'_>> {
        match *b.first()? {
            PCM if b.len() % 2 == 1 && b.len() - 1 <= MAX_PCM => Some(FromApp::Pcm(&b[1..])),
            STOP if b.len() == 1 => Some(FromApp::Stop),
            _ => None,
        }
    }
}

static CONNECTOR: Mutex<Option<Channel>> = Mutex::new(None);
static CONNECTOR_SET: Condvar = Condvar::new();

/// Keeps the connector the compositor gave (replacing an older one).
pub fn set_connector(ch: Channel) {
    *CONNECTOR.lock() = Some(ch);
    CONNECTOR_SET.notify_all();
}

/// Whether a connector is held and the server still has its end.
pub fn connected() -> bool {
    let mut c = CONNECTOR.lock();
    let open = c.as_ref().is_some_and(|ch| {
        ch.as_handle()
            .signals()
            .is_ok_and(|s| s & signals::PEER_CLOSED == 0)
    });
    if !open {
        *c = None;
    }
    open
}

/// A stream to the remote desktop client: 16-bit interleaved samples.
pub struct RemoteOut {
    ch: Channel,
    rate: u32,
    channels: u32,
    gain: f32,
    /// Frames sent.
    written: u64,
    /// The play clock while frames are queued: `.1` frames had played at `.0`.
    clock: Option<(Instant, u64)>,
    underruns: u32,
    msg: Vec<i16>,
}

impl RemoteOut {
    /// Opens a stream through the connector; fails when there is none or the server has no
    /// client with sound.
    pub fn open(rate: u32, channels: u32) -> Result<RemoteOut> {
        if !(1..=2).contains(&channels) || !(8000..=192_000).contains(&rate) {
            return Err(Error::INVALID);
        }
        let (mine, theirs) = Channel::create()?;
        {
            let mut c = CONNECTOR.lock();
            let until = Instant::now() + CONNECTOR_WAIT;
            while c.is_none() {
                let (g, timed_out) = CONNECTOR_SET.wait_deadline(c, Some(until));
                c = g;
                if timed_out {
                    break;
                }
            }
            let Some(conn) = c.as_ref() else {
                return Err(Error::NOT_FOUND);
            };
            let mut hs = alloc::vec![theirs.into_handle()];
            if let Err(e) = conn.write(&wire::open(rate, channels as u8), &mut hs) {
                if e == Error::PEER_CLOSED {
                    *c = None;
                }
                return Err(e);
            }
        }
        let (mut buf, mut hs) = (Vec::new(), Vec::new());
        mine.recv(&mut buf, &mut hs, Some(Instant::now() + OPEN_TIMEOUT))?;
        if buf != [wire::READY] {
            return Err(Error::UNSUPPORTED);
        }
        Ok(RemoteOut {
            ch: mine,
            rate,
            channels,
            gain: 1.0,
            written: 0,
            clock: None,
            underruns: 0,
            msg: Vec::new(),
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    fn ahead_frames(&self) -> u64 {
        self.rate as u64 * AHEAD.as_millis() as u64 / 1000
    }

    /// Frames heard by now; the clock stops (an underrun) when it reaches what was written.
    pub fn played_frames(&mut self) -> u64 {
        let Some((t0, f0)) = self.clock else {
            return self.written;
        };
        let elapsed = t0.elapsed();
        let p = f0 + (elapsed.as_micros() as u64 * self.rate as u64 / 1_000_000);
        if p >= self.written {
            self.clock = None;
            self.underruns += 1;
            return self.written;
        }
        p
    }

    pub fn latency_frames(&mut self) -> usize {
        (self.written - self.played_frames()) as usize
    }

    pub fn room(&mut self) -> usize {
        self.ahead_frames().saturating_sub(self.latency_frames() as u64) as usize
    }

    /// Sends as many whole frames as there is room for; returns the samples taken.
    pub fn write(&mut self, samples: &[i16]) -> Result<usize> {
        let ch = self.channels as usize;
        let frames = self.room().min(samples.len() / ch);
        if frames == 0 {
            return Ok(0);
        }
        let per_msg = wire::MAX_PCM / 2 / ch;
        let mut done = 0;
        while done < frames {
            let n = per_msg.min(frames - done);
            self.msg.clear();
            self.msg.extend(
                samples[done * ch..(done + n) * ch]
                    .iter()
                    .map(|&s| (s as f32 * self.gain) as i16),
            );
            match self.ch.write(&wire::pcm(&self.msg), &mut Vec::new()) {
                Ok(()) => {}
                // The server is behind: what was sent counts, the rest waits.
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => return Err(e),
            }
            if self.clock.is_none() {
                self.clock = Some((Instant::now(), self.written));
            }
            self.written += n as u64;
            done += n;
        }
        Ok(done * ch)
    }

    /// Waits until there is room (the clock moves on), the server goes, or `deadline`.
    pub fn wait(&mut self, deadline: Instant) -> Result<()> {
        if self.room() > 0 {
            return Ok(());
        }
        // Room for 10 ms of frames comes after 10 ms.
        let t = (Instant::now() + Duration::from_millis(10)).min(deadline);
        match self.ch.as_handle().wait(signals::PEER_CLOSED, Some(t)) {
            Ok(_) => Err(Error::PEER_CLOSED),
            Err(Error::TIMED_OUT) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn underruns(&self) -> u32 {
        self.underruns
    }

    pub fn set_volume(&mut self, centi_db: i32) {
        self.gain = crate::btaudio::gain(centi_db);
    }

    /// Drops what is queued (here and at the server).
    pub fn stop(&mut self) -> Result<()> {
        self.written = self.played_frames();
        self.clock = None;
        match self.ch.write(&[wire::STOP], &mut Vec::new()) {
            Ok(()) | Err(Error::SHOULD_WAIT) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Plays again after [`RemoteOut::stop`] (the clock starts with the next samples).
    pub fn start(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::wire;

    #[test]
    fn messages() {
        assert_eq!(wire::parse_open(&wire::open(48000, 2)), Some((48000, 2)));
        assert_eq!(wire::parse_open(&wire::open(48000, 3)), None);
        assert_eq!(wire::parse_open(&wire::open(100, 1)), None);
        let m = wire::pcm(&[1, -2]);
        assert_eq!(wire::parse(&m), Some(wire::FromApp::Pcm(&[1, 0, 0xfe, 0xff])));
        assert_eq!(wire::parse(&[wire::STOP]), Some(wire::FromApp::Stop));
        assert_eq!(wire::parse(&[2, 1]), None);
        assert_eq!(wire::parse(&[]), None);
        let big = wire::pcm(&alloc::vec![0; wire::MAX_PCM / 2 + 1]);
        assert_eq!(wire::parse(&big), None);
    }
}
