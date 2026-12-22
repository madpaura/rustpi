//! A2DP in the host: our audio source on a classic link. The device's AVDTP signaling channel
//! (whoever opens it: most headsets do, right after connecting; we do a second after our
//! service search otherwise), the stream's configuration and its media channel, starting and
//! suspending it as the program writing to the audio output asks (`audio::Inner::play`), and the
//! frames themselves: taken from the shared queue and sent as media packets on the stream's own
//! clock, at most [`LEAD`] ahead of it.
//!
//! A child of [`super::host`], beside [`super::classic`].

use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::bt_audio as abi;
use vibe_bt::avdtp::{self, Event, Source, State};
use vibe_bt::chan;

use super::{Conn, Host, addr_of};
use crate::drivers::bt::audio;
use crate::time::Instant;
use crate::{info, warn};

/// How far ahead of the stream's clock frames are sent (the device's buffer evens out the
/// rest).
const LEAD: Duration = Duration::from_millis(80);
/// How long we leave the device to set the stream up itself before we do.
const WAIT_FOR_DEVICE: Duration = Duration::from_millis(1500);
/// A gap this long with nothing to send counts as an underrun (the clock starts again).
const GAP: Duration = Duration::from_millis(40);

/// The A2DP stream of one link.
pub(super) struct Stream {
    pub src: Source,
    /// Our ids of the signaling channel, the media channel, and a media channel we are
    /// opening.
    sig: Option<u16>,
    media: Option<u16>,
    media_pending: Option<u16>,
    /// When we start the procedure ourselves (if the device has not by then).
    connect_at: Option<Instant>,
    seq: u16,
    timestamp: u32,
    packet: Vec<u8>,
    /// We asked to start or suspend and wait for the answer.
    asked: bool,
}

impl Stream {
    pub fn new(v13: bool) -> Self {
        Self {
            src: Source::new(v13),
            sig: None,
            media: None,
            media_pending: None,
            connect_at: None,
            seq: 0,
            timestamp: 0,
            packet: Vec::new(),
            asked: false,
        }
    }
}

/// The duration of `samples` at `rate`.
fn dur(samples: u64, rate: u32) -> Duration {
    Duration::from_nanos(samples.saturating_mul(1_000_000_000) / rate.max(1) as u64)
}

impl Host {
    /// Our search found an audio sink: the stream is set up by the device, or by us in a
    /// moment.
    pub(super) fn a2dp_found(&mut self, c: &mut Conn, a2dp_version: u16) {
        let Some(l) = c.classic.as_mut() else { return };
        let s = l.a2dp.get_or_insert_with(|| Stream::new(a2dp_version >= 0x0103));
        if s.sig.is_none() {
            s.connect_at = Some(Instant::now() + WAIT_FOR_DEVICE);
        }
    }

    /// An AVDTP channel opened (signaling first, then media).
    pub(super) fn a2dp_opened(&mut self, c: &mut Conn, local: u16, initiator: bool) {
        let handle = c.handle;
        let Some(l) = c.classic.as_mut() else { return };
        let s = l.a2dp.get_or_insert_with(|| Stream::new(true));
        if s.sig.is_none() {
            s.sig = Some(local);
            s.connect_at = None;
            if initiator && let Some(d) = s.src.connect() {
                let remote = l.chans.get(local).map_or(0, |ch| ch.remote);
                self.hci.send_l2cap_classic(handle, remote, &d);
            }
            return;
        }
        if s.media.is_none() && matches!(s.src.state, State::Open | State::Streaming) {
            s.media = Some(local);
            s.media_pending = None;
            let mtu = l.chans.get(local).map_or(0, |ch| ch.out_mtu);
            info!("bt: {}: audio stream ready (packets up to {} bytes)", addr_of(&c.peer), mtu);
            audio::set_state(abi::STATE_READY);
            return;
        }
        // A channel we have no use for.
        if let Some(d) = l.chans.close(local) {
            self.hci.send_l2cap_classic(handle, chan::CID_SIGNALING, &d);
        }
    }

    /// An AVDTP channel closed.
    pub(super) fn a2dp_closed(&mut self, c: &mut Conn, local: u16) {
        let handle = c.handle;
        let Some(l) = c.classic.as_mut() else { return };
        let Some(s) = l.a2dp.as_mut() else { return };
        if s.sig == Some(local) {
            // The stream goes with its signaling channel.
            let media = s.media.take();
            s.sig = None;
            s.src.reset();
            if let Some(m) = media
                && let Some(d) = l.chans.close(m)
            {
                self.hci.send_l2cap_classic(handle, chan::CID_SIGNALING, &d);
            }
            audio::set_state(abi::STATE_NONE);
        } else if s.media == Some(local) || s.media_pending == Some(local) {
            s.media = None;
            s.media_pending = None;
            audio::set_state(abi::STATE_CONNECTING);
        }
    }

    /// A signaling message on the stream's channel.
    pub(super) fn a2dp_signal(&mut self, c: &mut Conn, local: u16, p: &[u8]) {
        let handle = c.handle;
        let peer = c.peer;
        let Some(l) = c.classic.as_mut() else { return };
        let Some(s) = l.a2dp.as_mut() else { return };
        if s.sig != Some(local) {
            return;
        }
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        s.src.handle(p, &mut out, &mut ev);
        let remote = l.chans.get(local).map_or(0, |ch| ch.remote);
        for m in &out {
            self.hci.send_l2cap_classic(handle, remote, m);
        }
        for e in ev {
            let Some(s) = l.a2dp.as_mut() else { return };
            match e {
                Event::Configured(cfg) => {
                    let (rate, ch, blocks, subbands, _, bitpool) = cfg.numbers();
                    info!(
                        "bt: {}: audio stream SBC {} Hz, {} channel(s), {} blocks, {} sub-bands, \
                         bitpool {} ({} bytes a frame)",
                        addr_of(&peer),
                        rate,
                        ch,
                        blocks,
                        subbands,
                        bitpool,
                        cfg.frame_len()
                    );
                    audio::configured(peer, cfg);
                }
                Event::Opened { we_connect } => {
                    if we_connect {
                        let (m, req) = l.chans.open(chan::PSM_AVDTP);
                        s.media_pending = Some(m);
                        self.hci
                            .send_l2cap_classic(handle, chan::CID_SIGNALING, &req);
                    }
                }
                Event::Started => {
                    s.asked = false;
                    audio::with(true, |a| {
                        a.state = abi::STATE_STREAMING;
                        a.anchor = None;
                    });
                }
                Event::Suspended => {
                    s.asked = false;
                    audio::set_state(abi::STATE_READY);
                }
                Event::Closed => {
                    s.asked = false;
                    if let Some(m) = s.media.take()
                        && let Some(d) = l.chans.close(m)
                    {
                        self.hci
                            .send_l2cap_classic(handle, chan::CID_SIGNALING, &d);
                    }
                    audio::set_state(abi::STATE_CONNECTING);
                }
                Event::Failed(why) => {
                    s.asked = false;
                    warn!("bt: {}: audio stream: {}", addr_of(&peer), why);
                }
                Event::Delay(d) => audio::delay_reported(d),
            }
        }
    }

    /// The link's audio work now: our own procedure when it is time, start or suspend as
    /// the program asks, and the frames that are due. Returns when it needs to run again.
    pub(super) fn a2dp_pump(&mut self, c: &mut Conn, now: Instant) -> Option<Instant> {
        let handle = c.handle;
        let encrypted = c.encrypted;
        let l = c.classic.as_mut()?;
        let s = l.a2dp.as_mut()?;
        if let Some(t) = s.connect_at {
            if now < t {
                return Some(t);
            }
            s.connect_at = None;
            if s.sig.is_none() && encrypted {
                let (local, req) = l.chans.open(chan::PSM_AVDTP);
                let _ = local;
                self.hci
                    .send_l2cap_classic(handle, chan::CID_SIGNALING, &req);
            }
            return None;
        }
        let (Some(sig), Some(media)) = (s.sig, s.media) else {
            return None;
        };
        let sig_remote = l.chans.get(sig)?.remote;
        let media_ch = *l.chans.get(media)?;
        let (play, queued) = audio::with(false, |a| (a.play, a.queue.len()));
        // The headset's microphone is in use: music waits until it is closed.
        let voice = l.hfp.as_ref().is_some_and(|h| h.holds());
        let play = play && !voice;
        // Sniff off from the moment sound is wanted until the stream is suspended again.
        let active = voice || s.src.state == State::Streaming || (play && queued > 0);
        let s = {
            self.set_streaming(handle, l, active);
            l.a2dp.as_mut()?
        };
        if !s.asked {
            let msg = match s.src.state {
                State::Open if play && queued > 0 => {
                    audio::set_state(abi::STATE_STARTING);
                    s.src.start()
                }
                State::Streaming if !play => s.src.suspend(),
                _ => None,
            };
            if let Some(m) = msg {
                s.asked = true;
                self.hci.send_l2cap_classic(handle, sig_remote, &m);
            }
        }
        if s.src.state != State::Streaming {
            return None;
        }
        // Frames due by now + LEAD, a packet at a time.
        let cfg = s.src.config?;
        let (rate, _, blocks, subbands, _, _) = cfg.numbers();
        let per_frame = blocks as u64 * subbands as u64;
        let flen = cfg.frame_len();
        let per_packet = ((media_ch.out_mtu as usize).saturating_sub(avdtp::MEDIA_HEADER) / flen)
            .clamp(1, 15);
        loop {
            if self.hci.classic_credits() == 0 {
                // The controller's buffers are full: its "packets done" event may already have
                // been taken while we were busy, so look again shortly rather than wait for it.
                return Some(now + Duration::from_millis(5));
            }
            let take = audio::with(false, |a| {
                let frames = a.queue.len() / flen;
                let anchor = match a.anchor {
                    Some(t) => t,
                    None if frames > 0 => {
                        // The clock starts (again) at the first frame sent.
                        let back = dur(a.sent, rate).as_nanos() as u64;
                        let t = Instant::from_nanos(now.as_nanos().saturating_sub(back));
                        a.anchor = Some(t);
                        t
                    }
                    None => return Err(None),
                };
                let due = anchor + dur(a.sent, rate);
                if frames == 0 {
                    if now > due + GAP && a.sent > 0 {
                        // Ran dry: the clock starts again with the next frame.
                        a.underruns += 1;
                        a.anchor = None;
                    }
                    return Err(None);
                }
                if due > now + LEAD {
                    let lead = LEAD.as_nanos() as u64;
                    return Err(Some(Instant::from_nanos(due.as_nanos().saturating_sub(lead))));
                }
                let n = frames.min(per_packet);
                let bytes: Vec<u8> = a.queue.drain(..n * flen).collect();
                a.sent += n as u64 * per_frame;
                Ok((n, bytes))
            });
            match take {
                Ok((n, bytes)) => {
                    avdtp::media_packet(s.seq, s.timestamp, n as u8, &bytes, &mut s.packet);
                    s.seq = s.seq.wrapping_add(1);
                    s.timestamp = s.timestamp.wrapping_add((n as u64 * per_frame) as u32);
                    self.hci
                        .send_l2cap_classic(handle, media_ch.remote, &s.packet);
                }
                Err(next) => {
                    // Room in the queue again: the program may write.
                    audio::with(false, |_| ());
                    return next;
                }
            }
        }
    }

    /// Every link's audio work; the earliest time any needs to run again.
    pub(super) fn a2dp_all(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        let handles: Vec<u16> = self
            .conns
            .iter()
            .filter(|c| c.classic.as_ref().is_some_and(|l| l.a2dp.is_some()))
            .map(|c| c.handle)
            .collect();
        for h in handles {
            let Some(i) = self.conns.iter().position(|c| c.handle == h) else {
                continue;
            };
            let mut c = self.conns.swap_remove(i);
            let t = self.a2dp_pump(&mut c, now);
            self.conns.push(c);
            if let Some(t) = t {
                next = Some(next.map_or(t, |n: Instant| n.min(t)));
            }
        }
        next
    }
}
