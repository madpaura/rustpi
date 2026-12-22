//! The hands-free profile in the host: a headset's microphone. The control connection (RFCOMM
//! on the classic link, opened by the headset or by us shortly after our service search), and
//! the voice link, which exists only while a program holds the microphone open
//! ([`super::super::mic`]): music is suspended first (a headset does one or the other), then
//! the codec is agreed and a synchronous connection set up, falling back from wideband to
//! narrowband. Nothing plays towards the headset meanwhile: it gets silence, a packet for each
//! one received, which keeps its pace without a timer.
//!
//! A child of [`super::host`], beside [`super::classic`].

use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::{BtAddr, bt_mic as abi};
use vibe_bt::chan;
use vibe_bt::classic::{self as hci, Sco, SyncComplete, SyncParams};
use vibe_bt::event;
use vibe_bt::hfp::{Ag, Codec, Ev, MsbcSilence};
use vibe_bt::rfcomm::{self, Mux};

use super::classic::Link;
use super::{Conn, Host, addr_of};
use crate::drivers::bt::mic;
use crate::time::Instant;
use crate::{info, warn};

/// Our server channel (in our service record).
pub(super) const CHANNEL: u8 = 1;
/// How long we leave the headset to connect by itself before we do.
const WAIT_FOR_DEVICE: Duration = Duration::from_millis(2500);
/// How long it may take to confirm a codec, and a voice link to come up.
const CODEC_ANSWER: Duration = Duration::from_secs(3);
const SETUP: Duration = Duration::from_secs(10);
/// A voice link the headset ended is opened again after this, so many times.
const AGAIN: Duration = Duration::from_millis(1000);
const TRIES: u8 = 3;

enum Voice {
    Off,
    /// The codec was offered.
    Asked {
        codec: Codec,
        until: Instant,
    },
    /// Setup number `step` of the codec's list is under way.
    Setup {
        codec: Codec,
        step: usize,
        until: Instant,
    },
    On {
        handle: u16,
        codec: Codec,
        silence: MsbcSilence,
    },
    /// We asked to end it.
    Closing {
        handle: u16,
    },
    /// Given up until the program closes the microphone.
    Failed,
}

/// A headset's hands-free connection.
pub(super) struct Hfp {
    /// Its server channel, from our search.
    channel: Option<u8>,
    connect_at: Option<Instant>,
    /// The L2CAP channel, the serial session on it and its data channel.
    l2: Option<u16>,
    mux: Option<Mux>,
    dlci: Option<u8>,
    ag: Ag,
    voice: Voice,
    not_before: Option<Instant>,
    ended: u8,
}

impl Hfp {
    fn new() -> Self {
        Self {
            channel: None,
            connect_at: None,
            l2: None,
            mux: None,
            dlci: None,
            ag: Ag::new(),
            voice: Voice::Off,
            not_before: None,
            ended: 0,
        }
    }

    /// The microphone needs the headset now: music waits.
    pub fn holds(&self) -> bool {
        match self.voice {
            Voice::Off => self.ag.is_ready() && mic::wanted(),
            Voice::Failed => false,
            _ => true,
        }
    }
}

fn setups(codec: Codec) -> &'static [SyncParams] {
    match codec {
        Codec::Cvsd => &SyncParams::CVSD,
        Codec::Msbc => &SyncParams::MSBC,
    }
}

fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::Cvsd => "narrowband (CVSD, 8 kHz)",
        Codec::Msbc => "wideband (mSBC, 16 kHz)",
    }
}

impl Host {
    /// Our search found hands-free on server channel `channel`.
    pub(super) fn hfp_found(&mut self, c: &mut Conn, channel: u8) {
        let Some(l) = c.classic.as_mut() else { return };
        let h = l.hfp.get_or_insert_with(Hfp::new);
        h.channel = Some(channel);
        if h.l2.is_none() {
            h.connect_at = Some(Instant::now() + WAIT_FOR_DEVICE);
        }
    }

    /// An RFCOMM channel opened.
    pub(super) fn hfp_opened(&mut self, c: &mut Conn, local: u16, initiator: bool) {
        let handle = c.handle;
        let Some(l) = c.classic.as_mut() else { return };
        let mtu = l.chans.get(local).map_or(0, |ch| ch.out_mtu);
        let h = l.hfp.get_or_insert_with(Hfp::new);
        if h.mux.is_some() {
            // Both sides opened one at the same moment: the first stays.
            if let Some(d) = l.chans.close(local) {
                self.hci.send_l2cap_classic(handle, chan::CID_SIGNALING, &d);
            }
            return;
        }
        let mut m = Mux::new(initiator, mtu, CHANNEL);
        let mut out = Vec::new();
        if initiator && let Some(ch) = h.channel {
            m.open(ch, &mut out);
        }
        h.l2 = Some(local);
        h.mux = Some(m);
        h.dlci = None;
        h.ag = Ag::new();
        h.connect_at = None;
        self.hfp_send(handle, l, out);
    }

    /// The RFCOMM channel closed: the control connection is gone, the voice link with it.
    pub(super) fn hfp_closed(&mut self, c: &mut Conn, local: u16) {
        let peer = c.peer;
        let Some(h) = c.classic.as_mut().and_then(|l| l.hfp.as_mut()) else {
            return;
        };
        if h.l2 != Some(local) {
            return;
        }
        h.l2 = None;
        h.mux = None;
        h.dlci = None;
        h.ag = Ag::new();
        self.hfp_stop(h);
        mic::release(peer, abi::STATE_NONE);
    }

    /// Ends the voice link, if there is one.
    fn hfp_stop(&mut self, h: &mut Hfp) {
        match h.voice {
            Voice::On { handle, .. } => {
                let _ = self
                    .hci
                    .command(hci::DISCONNECT, &hci::disconnect(handle, 0x13));
                h.voice = Voice::Closing { handle };
            }
            Voice::Asked { .. } | Voice::Failed => h.voice = Voice::Off,
            // Setup: `voice_connected` finds that nobody wants it.
            _ => {}
        }
    }

    /// Sends L2CAP payloads on the link's RFCOMM channel.
    fn hfp_send(&mut self, handle: u16, l: &Link, out: Vec<Vec<u8>>) {
        let remote = l
            .hfp
            .as_ref()
            .and_then(|h| h.l2)
            .and_then(|id| l.chans.get(id))
            .map(|ch| ch.remote);
        if let Some(remote) = remote {
            for p in out {
                self.hci.send_l2cap_classic(handle, remote, &p);
            }
        }
    }

    /// A payload on an RFCOMM channel.
    pub(super) fn hfp_frame(&mut self, c: &mut Conn, local: u16, payload: &[u8]) {
        let (handle, peer) = (c.handle, c.peer);
        let Some(l) = c.classic.as_mut() else { return };
        let Some(h) = l.hfp.as_mut().filter(|h| h.l2 == Some(local)) else {
            return;
        };
        let Some(m) = h.mux.as_mut() else { return };
        let (mut out, mut ev, mut todo) = (Vec::new(), Vec::new(), Vec::new());
        m.handle(payload, &mut out, &mut ev);
        let mut over = false;
        for e in ev {
            match e {
                rfcomm::Ev::Opened { dlci } => h.dlci = Some(dlci),
                rfcomm::Ev::Data { dlci, data } if h.dlci == Some(dlci) => {
                    crate::debug!("bt: hands-free < {:?}", core::str::from_utf8(&data));
                    let mut answer = Vec::new();
                    h.ag.handle(&data, &mut answer, &mut todo);
                    if !answer.is_empty() {
                        crate::debug!("bt: hands-free > {:?}", core::str::from_utf8(&answer));
                        m.send(dlci, &answer, &mut out);
                    }
                }
                rfcomm::Ev::Data { .. } => {}
                rfcomm::Ev::Closed { dlci } => over |= h.dlci.is_none_or(|d| d == dlci),
                rfcomm::Ev::Ended => over = true,
            }
        }
        self.hfp_send(handle, l, out);
        if over {
            if let Some(d) = l.chans.close(local) {
                self.hci.send_l2cap_classic(handle, chan::CID_SIGNALING, &d);
            }
            self.hfp_closed(c, local);
            return;
        }
        for e in todo {
            match e {
                Ev::Ready => {
                    let best = l.hfp.as_ref().map_or(Codec::Cvsd, |h| h.ag.best());
                    info!(
                        "bt: {}: microphone ready, {}",
                        addr_of(&peer),
                        codec_name(best)
                    );
                    if !mic::wanted() {
                        mic::release(peer, abi::STATE_READY);
                    }
                }
                Ev::Open(codec) => self.voice_setup(handle, peer, l, codec, 0),
                // We open the link when a program wants the microphone, not on demand.
                Ev::AudioWanted => {}
                Ev::Assistant(on) => info!(
                    "bt: {}: assistant button {}",
                    addr_of(&peer),
                    if on { "pressed" } else { "released" }
                ),
                Ev::MicGain(g) => crate::debug!("bt: {}: microphone gain {}", addr_of(&peer), g),
            }
        }
    }

    /// Asks the controller for a voice link: setup `step` of `codec`, or what comes after the
    /// last one.
    fn voice_setup(
        &mut self,
        handle: u16,
        peer: BtAddr,
        l: &mut Link,
        codec: Codec,
        mut step: usize,
    ) {
        if !l
            .hfp
            .as_ref()
            .is_some_and(|h| matches!(h.voice, Voice::Asked { .. } | Voice::Setup { .. }))
        {
            return;
        }
        loop {
            let Some(p) = setups(codec).get(step) else {
                if codec == Codec::Msbc {
                    // Narrowband then: the headset has to agree first.
                    self.voice_ask(handle, peer, l, Codec::Cvsd);
                } else {
                    warn!("bt: {}: no voice link could be set up", addr_of(&peer));
                    self.voice_failed(handle, peer, l);
                }
                return;
            };
            if let Some(h) = l.hfp.as_mut() {
                h.voice = Voice::Setup {
                    codec,
                    step,
                    until: Instant::now() + SETUP,
                };
            }
            match self.hci.command(
                hci::SETUP_SYNCHRONOUS_CONNECTION,
                &hci::setup_sync(handle, p),
            ) {
                Ok(_) => return,
                Err(e) => {
                    info!(
                        "bt: {}: voice link {} #{}: {}",
                        addr_of(&peer),
                        codec_name(codec),
                        step + 1,
                        e
                    );
                    step += 1;
                }
            }
        }
    }

    /// Offers `codec` to the headset (or opens the link at once when it has no say).
    fn voice_ask(&mut self, handle: u16, peer: BtAddr, l: &mut Link, codec: Codec) {
        let Some(h) = l.hfp.as_mut() else { return };
        h.voice = Voice::Asked {
            codec,
            until: Instant::now() + CODEC_ANSWER,
        };
        mic::set_state(abi::STATE_OPENING);
        let (mut say, mut ev, mut out) = (Vec::new(), Vec::new(), Vec::new());
        h.ag.open(codec, &mut say, &mut ev);
        if let (Some(m), Some(d)) = (h.mux.as_mut(), h.dlci) {
            m.send(d, &say, &mut out);
        }
        self.hfp_send(handle, l, out);
        for e in ev {
            if let Ev::Open(c) = e {
                self.voice_setup(handle, peer, l, c, 0);
            }
        }
    }

    /// Tells the headset that the voice link is over.
    fn voice_bye(&mut self, handle: u16, l: &mut Link) {
        let Some(h) = l.hfp.as_mut() else { return };
        let (mut say, mut out) = (Vec::new(), Vec::new());
        h.ag.close(&mut say);
        if !say.is_empty()
            && let (Some(m), Some(d)) = (h.mux.as_mut(), h.dlci)
        {
            m.send(d, &say, &mut out);
        }
        self.hfp_send(handle, l, out);
    }

    fn voice_failed(&mut self, handle: u16, peer: BtAddr, l: &mut Link) {
        self.voice_bye(handle, l);
        if let Some(h) = l.hfp.as_mut() {
            h.voice = Voice::Failed;
        }
        mic::release(peer, abi::STATE_FAILED);
    }

    /// Synchronous Connection Complete.
    pub(super) fn voice_connected(&mut self, s: &SyncComplete) {
        let i = self
            .conns
            .iter()
            .position(|c| c.peer.addr == s.addr.0 && c.classic.is_some());
        let mut taken = false;
        if let Some(i) = i {
            let mut c = self.conns.swap_remove(i);
            let (handle, peer) = (c.handle, c.peer);
            if let Some(l) = c.classic.as_mut()
                && let Some(h) = l.hfp.as_mut()
                && let Voice::Setup { codec, step, .. } = h.voice
            {
                if s.status == 0 {
                    info!(
                        "bt: {}: microphone on, {}, {} link, packets of {} bytes",
                        addr_of(&peer),
                        codec_name(codec),
                        if s.link == hci::LINK_ESCO {
                            "eSCO"
                        } else {
                            "SCO"
                        },
                        s.rx_len
                    );
                    h.voice = Voice::On {
                        handle: s.handle,
                        codec,
                        silence: MsbcSilence::default(),
                    };
                    taken = true;
                    // Closed meanwhile: the next pump ends the link.
                    mic::opened(peer, codec);
                } else {
                    info!(
                        "bt: {}: voice link {} #{}: {}",
                        addr_of(&peer),
                        codec_name(codec),
                        step + 1,
                        event::status_name(s.status)
                    );
                    self.voice_setup(handle, peer, l, codec, step + 1);
                }
            }
            self.conns.push(c);
        }
        if s.status == 0 && !taken {
            let _ = self
                .hci
                .command(hci::DISCONNECT, &hci::disconnect(s.handle, 0x13));
        }
    }

    /// A link ended; true if it was a voice link.
    pub(super) fn voice_disconnected(&mut self, handle: u16, reason: u8) -> bool {
        for c in &mut self.conns {
            let peer = c.peer;
            let Some(h) = c.classic.as_mut().and_then(|l| l.hfp.as_mut()) else {
                continue;
            };
            match h.voice {
                Voice::On { handle: v, .. } if v == handle => {
                    info!(
                        "bt: {}: the headset ended the voice link ({})",
                        addr_of(&peer),
                        event::status_name(reason)
                    );
                    h.ended += 1;
                    h.not_before = Some(Instant::now() + AGAIN);
                    let give_up = h.ended >= TRIES;
                    h.voice = if give_up { Voice::Failed } else { Voice::Off };
                    mic::release(
                        peer,
                        if give_up {
                            abi::STATE_FAILED
                        } else {
                            abi::STATE_READY
                        },
                    );
                    return true;
                }
                Voice::Closing { handle: v } if v == handle => {
                    h.voice = Voice::Off;
                    let s = if h.ag.is_ready() {
                        abi::STATE_READY
                    } else {
                        abi::STATE_NONE
                    };
                    mic::release(peer, s);
                    info!("bt: {}: microphone off", addr_of(&peer));
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    /// A synchronous data packet: to the program; silence goes back.
    pub(super) fn voice_data(&mut self, p: &[u8]) {
        let Some(s) = Sco::parse(p) else { return };
        let mut quiet = [0u8; 255];
        let mut n = 0;
        for c in &mut self.conns {
            if let Some(h) = c.classic.as_mut().and_then(|l| l.hfp.as_mut())
                && let Voice::On {
                    handle,
                    codec,
                    silence,
                } = &mut h.voice
                && *handle == s.handle
            {
                mic::push(s.data, s.status == 0);
                n = s.data.len().min(self.hci.sco_len);
                if *codec == Codec::Msbc {
                    silence.fill(&mut quiet[..n]);
                }
                break;
            }
        }
        if n > 0 {
            self.hci.send_sco(s.handle, &quiet[..n]);
        }
    }

    /// A link's hands-free work now; returns when it needs to run again.
    fn hfp_pump(&mut self, c: &mut Conn, now: Instant) -> Option<Instant> {
        let (handle, peer, encrypted) = (c.handle, c.peer, c.encrypted);
        let l = c.classic.as_mut()?;
        let playing = l
            .a2dp
            .as_ref()
            .is_some_and(|s| s.src.state == vibe_bt::avdtp::State::Streaming);
        let music = l.a2dp.is_some();
        let h = l.hfp.as_mut()?;
        if let Some(t) = h.connect_at {
            if now < t {
                return Some(t);
            }
            h.connect_at = None;
            if h.l2.is_none() && encrypted {
                let (_, req) = l.chans.open(chan::PSM_RFCOMM);
                self.hci
                    .send_l2cap_classic(handle, chan::CID_SIGNALING, &req);
            }
            return None;
        }
        let wanted = mic::wanted();
        if !wanted {
            h.ended = 0;
            h.not_before = None;
            match h.voice {
                Voice::On { .. } | Voice::Asked { .. } => {
                    self.hfp_stop(h);
                    if matches!(h.voice, Voice::Off) {
                        mic::release(peer, abi::STATE_READY);
                    }
                    self.voice_bye(handle, l);
                    if !music {
                        self.set_streaming(handle, l, false);
                    }
                }
                Voice::Failed => h.voice = Voice::Off,
                _ => {}
            }
            return None;
        }
        match h.voice {
            Voice::Off if h.ag.is_ready() => {
                if let Some(t) = h.not_before.filter(|t| *t > now) {
                    return Some(t);
                }
                // The music stream is being suspended (`a2dp_pump`); its answer wakes us.
                if playing || !mic::claim(peer) {
                    return None;
                }
                let best = h.ag.best();
                self.set_streaming(handle, l, true);
                self.voice_ask(handle, peer, l, best);
                None
            }
            Voice::Asked { codec, until } => {
                if now >= until {
                    warn!("bt: {}: no answer about the voice codec", addr_of(&peer));
                    if codec == Codec::Msbc {
                        self.voice_ask(handle, peer, l, Codec::Cvsd);
                    } else {
                        // Old firmware that says it chooses codecs and never does.
                        self.voice_setup(handle, peer, l, Codec::Cvsd, 0);
                    }
                    return Some(now + CODEC_ANSWER);
                }
                Some(until)
            }
            Voice::Setup { until, .. } => {
                if now >= until {
                    warn!("bt: {}: the voice link did not come up", addr_of(&peer));
                    self.voice_failed(handle, peer, l);
                    return None;
                }
                Some(until)
            }
            _ => None,
        }
    }

    /// Every link's hands-free work; the earliest time any needs to run again.
    pub(super) fn hfp_all(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        for i in 0..self.conns.len() {
            if !self.conns[i]
                .classic
                .as_ref()
                .is_some_and(|l| l.hfp.is_some())
            {
                continue;
            }
            // Out and back at the same place: nothing below touches the list.
            let last = self.conns.len() - 1;
            let mut c = self.conns.swap_remove(i);
            let t = self.hfp_pump(&mut c, now);
            self.conns.push(c);
            self.conns.swap(i, last);
            next = [next, t].into_iter().flatten().min();
        }
        next
    }
}
