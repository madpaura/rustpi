//! AVDTP, the audio/video distribution transport (AVDTP 1.3), for an A2DP source: signaling
//! messages, the SBC codec capability, our one stream endpoint's state machine, and the media
//! packets (RTP with the SBC payload header) that carry the frames.
//!
//! [`Source`] is pure: signaling payloads in, payloads to send and [`Event`]s out. It answers a
//! sink that configures the stream itself (most headsets do, once connected), and runs the
//! initiator's procedure (discover, capabilities, configure, open) when we connect first.
//! Allocates.

use alloc::vec::Vec;

// Message types (bits 0..1 of the header) and packet types (bits 2..3).
const MSG_COMMAND: u8 = 0;
const MSG_GENERAL_REJECT: u8 = 1;
const MSG_ACCEPT: u8 = 2;
const MSG_REJECT: u8 = 3;
const PKT_SINGLE: u8 = 0;
const PKT_START: u8 = 1;
const PKT_CONTINUE: u8 = 2;
const PKT_END: u8 = 3;

// Signal identifiers.
pub const DISCOVER: u8 = 0x01;
pub const GET_CAPABILITIES: u8 = 0x02;
pub const SET_CONFIGURATION: u8 = 0x03;
pub const GET_CONFIGURATION: u8 = 0x04;
pub const RECONFIGURE: u8 = 0x05;
pub const OPEN: u8 = 0x06;
pub const START: u8 = 0x07;
pub const CLOSE: u8 = 0x08;
pub const SUSPEND: u8 = 0x09;
pub const ABORT: u8 = 0x0a;
pub const SECURITY_CONTROL: u8 = 0x0b;
pub const GET_ALL_CAPABILITIES: u8 = 0x0c;
pub const DELAY_REPORT: u8 = 0x0d;

// Service categories.
pub const CAT_MEDIA_TRANSPORT: u8 = 0x01;
pub const CAT_CONTENT_PROTECTION: u8 = 0x04;
pub const CAT_MEDIA_CODEC: u8 = 0x07;
pub const CAT_DELAY_REPORTING: u8 = 0x08;

// Error codes.
pub const ERR_BAD_ACP_SEID: u8 = 0x12;
pub const ERR_SEP_IN_USE: u8 = 0x13;
pub const ERR_SEP_NOT_IN_USE: u8 = 0x14;
pub const ERR_BAD_SERV_CATEGORY: u8 = 0x17;
pub const ERR_BAD_STATE: u8 = 0x31;
pub const ERR_UNSUPPORTED_CONFIGURATION: u8 = 0x29;
pub const ERR_NOT_SUPPORTED_COMMAND: u8 = 0x19;

/// Media type audio, codec SBC.
const MEDIA_AUDIO: u8 = 0x00;
const CODEC_SBC: u8 = 0x00;

/// Our only stream endpoint: an audio source.
pub const OUR_SEID: u8 = 1;

/// The SBC codec information element: what one side can do (several bits per field set) or
/// what a stream uses (one bit each), and the bitpool range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbcCaps {
    /// Bits: 16 kHz 0x80, 32 kHz 0x40, 44.1 kHz 0x20, 48 kHz 0x10.
    pub freq: u8,
    /// Bits: mono 0x08, dual 0x04, stereo 0x02, joint stereo 0x01.
    pub mode: u8,
    /// Bits: 4 blocks 0x80, 8 0x40, 12 0x20, 16 0x10.
    pub blocks: u8,
    /// Bits: 4 sub-bands 0x08, 8 0x04.
    pub subbands: u8,
    /// Bits: SNR 0x02, loudness 0x01.
    pub alloc: u8,
    pub min_bitpool: u8,
    pub max_bitpool: u8,
}

impl SbcCaps {
    /// What our encoder does: everything, bitpool 2..=53 (A2DP's high quality at most).
    pub const OURS: SbcCaps = SbcCaps {
        freq: 0xf0,
        mode: 0x0f,
        blocks: 0xf0,
        subbands: 0x0c,
        alloc: 0x03,
        min_bitpool: 2,
        max_bitpool: 53,
    };

    pub fn parse(b: &[u8]) -> Option<SbcCaps> {
        let b = b.get(..4)?;
        Some(SbcCaps {
            freq: b[0] & 0xf0,
            mode: b[0] & 0x0f,
            blocks: b[1] & 0xf0,
            subbands: b[1] & 0x0c,
            alloc: b[1] & 0x03,
            min_bitpool: b[2],
            max_bitpool: b[3],
        })
    }

    pub fn bytes(&self) -> [u8; 4] {
        [
            self.freq | self.mode,
            self.blocks | self.subbands | self.alloc,
            self.min_bitpool,
            self.max_bitpool,
        ]
    }

    /// The configuration to use with a sink that can do `self`: 44.1 kHz (else 48), joint
    /// stereo (else stereo, dual, mono), 16 blocks, 8 sub-bands, loudness, the highest bitpool
    /// both take (at most 53). `None` if nothing is common.
    pub fn choose(&self) -> Option<SbcCaps> {
        let pick = |have: u8, prefs: &[u8]| prefs.iter().copied().find(|p| have & p != 0);
        let ours = SbcCaps::OURS;
        let max = self.max_bitpool.min(ours.max_bitpool);
        let min = self.min_bitpool.max(ours.min_bitpool);
        if min > max {
            return None;
        }
        Some(SbcCaps {
            freq: pick(self.freq, &[0x20, 0x10, 0x40, 0x80])?,
            mode: pick(self.mode, &[0x01, 0x02, 0x04, 0x08])?,
            blocks: pick(self.blocks, &[0x10, 0x20, 0x40, 0x80])?,
            subbands: pick(self.subbands, &[0x04, 0x08])?,
            alloc: pick(self.alloc, &[0x01, 0x02])?,
            min_bitpool: min,
            max_bitpool: max,
        })
    }

    /// Whether a configuration (one bit per field) is one we can encode.
    pub fn is_config_we_take(&self) -> bool {
        let one = |v: u8, mask: u8| v.count_ones() == 1 && v & mask != 0;
        let o = SbcCaps::OURS;
        one(self.freq, o.freq)
            && one(self.mode, o.mode)
            && one(self.blocks, o.blocks)
            && one(self.subbands, o.subbands)
            && one(self.alloc, o.alloc)
            && self.min_bitpool >= 2
            && self.min_bitpool <= self.max_bitpool
            && self.max_bitpool <= 250
    }

    /// The channel mode as SBC numbers it: 0 mono, 1 dual, 2 stereo, 3 joint stereo.
    pub fn mode_code(&self) -> u8 {
        match self.mode {
            0x08 => 0,
            0x04 => 1,
            0x02 => 2,
            _ => 3,
        }
    }

    /// Bytes in one SBC frame of this configuration (at the bitpool [`SbcCaps::numbers`]
    /// gives).
    pub fn frame_len(&self) -> usize {
        let (_, nch, nb, ns, _, bp) = self.numbers();
        let (nch, nb, ns, bp) = (nch as usize, nb as usize, ns as usize, bp as usize);
        4 + (4 * ns * nch).div_ceil(8)
            + match self.mode_code() {
                0 | 1 => (nb * nch * bp).div_ceil(8),
                2 => (nb * bp).div_ceil(8),
                _ => (ns + nb * bp).div_ceil(8),
            }
    }

    /// The configuration's numbers: (sampling rate, channels, blocks, sub-bands, SNR
    /// allocation, bitpool to use: its maximum, at most 53).
    pub fn numbers(&self) -> (u32, u8, u8, u8, bool, u8) {
        let rate = match self.freq {
            0x80 => 16_000,
            0x40 => 32_000,
            0x10 => 48_000,
            _ => 44_100,
        };
        let channels = if self.mode == 0x08 { 1 } else { 2 };
        let blocks = match self.blocks {
            0x80 => 4,
            0x40 => 8,
            0x20 => 12,
            _ => 16,
        };
        let subbands = if self.subbands == 0x08 { 4 } else { 8 };
        (
            rate,
            channels,
            blocks,
            subbands,
            self.alloc == 0x02,
            self.max_bitpool.min(53),
        )
    }
}

/// One signaling message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg<'a> {
    pub label: u8,
    /// [`MSG_COMMAND`] ... as the header says.
    pub kind: u8,
    pub signal: u8,
    pub data: &'a [u8],
}

/// Parses a whole (single-packet) message; `None` for fragments and garbage.
pub fn parse(p: &[u8]) -> Option<Msg<'_>> {
    let h = *p.first()?;
    if (h >> 2) & 3 != PKT_SINGLE {
        return None;
    }
    Some(Msg {
        label: h >> 4,
        kind: h & 3,
        signal: *p.get(1)? & 0x3f,
        data: &p[2..],
    })
}

fn message(label: u8, kind: u8, signal: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(2 + data.len());
    v.push(label << 4 | PKT_SINGLE << 2 | kind);
    v.push(signal);
    v.extend_from_slice(data);
    v
}

/// The capabilities of a service capability list as (category, data) pairs. Stops at a
/// malformed entry.
pub fn categories(mut b: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    core::iter::from_fn(move || {
        let (&cat, rest) = b.split_first()?;
        let (&len, rest) = rest.split_first()?;
        let v = rest.get(..len as usize)?;
        b = &rest[len as usize..];
        Some((cat, v))
    })
}

/// The SBC capability in a capability list, if any.
pub fn sbc_in(caps: &[u8]) -> Option<SbcCaps> {
    categories(caps)
        .find(|(c, v)| *c == CAT_MEDIA_CODEC && v.len() >= 6 && v[0] >> 4 == MEDIA_AUDIO && v[1] == CODEC_SBC)
        .and_then(|(_, v)| SbcCaps::parse(&v[2..]))
}

/// A capability list: media transport, SBC with `sbc`, and delay reporting if `delay`.
fn caps_list(sbc: &SbcCaps, delay: bool) -> Vec<u8> {
    let mut v = alloc::vec![CAT_MEDIA_TRANSPORT, 0, CAT_MEDIA_CODEC, 6, MEDIA_AUDIO << 4, CODEC_SBC];
    v.extend_from_slice(&sbc.bytes());
    if delay {
        v.extend_from_slice(&[CAT_DELAY_REPORTING, 0]);
    }
    v
}

/// Where our endpoint is (AVDTP 1.3, 9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Configured,
    /// Open: the media channel may be (or is being) connected.
    Open,
    Streaming,
    Closing,
}

/// Where our own procedure (as initiator) is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    None,
    Discover,
    Capabilities,
    Configure,
    Open,
    Start,
    Suspend,
}

/// What happened, for the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The stream is configured with this SBC setting.
    Configured(SbcCaps),
    /// Open: the initiator now connects the media channel (`we_connect`: that is us).
    Opened { we_connect: bool },
    /// Media may flow (until suspended or closed).
    Started,
    Suspended,
    /// Closed or aborted: the media channel goes, the endpoint is idle again.
    Closed,
    /// Our procedure failed (or found no sink that takes SBC).
    Failed(&'static str),
    /// The sink's playback delay, in 1/10 ms (delay reporting).
    Delay(u16),
}

/// Our audio source endpoint on one link.
pub struct Source {
    pub state: State,
    step: Step,
    label: u8,
    /// The sink endpoint we talk to.
    pub peer_seid: u8,
    /// The configuration in use.
    pub config: Option<SbcCaps>,
    /// Sink endpoints found by our discovery, still to try.
    candidates: Vec<u8>,
    /// The peer speaks AVDTP 1.3 (Get All Capabilities, delay reporting).
    v13: bool,
    peer_delay: bool,
}

impl Source {
    /// `v13`: the sink's AVDTP version (from SDP) is 1.3 or later.
    pub fn new(v13: bool) -> Self {
        Self {
            state: State::Idle,
            step: Step::None,
            label: 0,
            peer_seid: 0,
            config: None,
            candidates: Vec::new(),
            v13,
            peer_delay: false,
        }
    }

    fn command(&mut self, signal: u8, data: &[u8]) -> Vec<u8> {
        self.label = (self.label + 1) & 0x0f;
        message(self.label, MSG_COMMAND, signal, data)
    }

    /// Starts our procedure: discover the sink's endpoints (then configure and open one).
    pub fn connect(&mut self) -> Option<Vec<u8>> {
        if self.state != State::Idle || self.step != Step::None {
            return None;
        }
        self.step = Step::Discover;
        Some(self.command(DISCOVER, &[]))
    }

    /// Asks to start streaming (state Open).
    pub fn start(&mut self) -> Option<Vec<u8>> {
        if self.state != State::Open || self.step != Step::None {
            return None;
        }
        self.step = Step::Start;
        let s = self.peer_seid << 2;
        Some(self.command(START, &[s]))
    }

    /// Asks to suspend streaming (state Streaming).
    pub fn suspend(&mut self) -> Option<Vec<u8>> {
        if self.state != State::Streaming || self.step != Step::None {
            return None;
        }
        self.step = Step::Suspend;
        let s = self.peer_seid << 2;
        Some(self.command(SUSPEND, &[s]))
    }

    /// The signaling channel or the link went: back to idle.
    pub fn reset(&mut self) {
        *self = Source::new(self.v13);
    }

    /// Handles one signaling payload; answers and commands go to `out`, events to `ev`.
    pub fn handle(&mut self, p: &[u8], out: &mut Vec<Vec<u8>>, ev: &mut Vec<Event>) {
        let Some(h) = p.first().copied() else { return };
        let pkt = (h >> 2) & 3;
        if pkt != PKT_SINGLE {
            // Fragmented messages are never needed at our sizes: refused.
            if pkt == PKT_START && p.len() >= 3 {
                out.push(message(h >> 4, MSG_GENERAL_REJECT, p[2] & 0x3f, &[]));
            }
            let _ = (PKT_CONTINUE, PKT_END);
            return;
        }
        let Some(m) = parse(p) else { return };
        match m.kind {
            MSG_COMMAND => self.answer(&m, out, ev),
            MSG_ACCEPT | MSG_REJECT | MSG_GENERAL_REJECT if m.label == self.label => {
                self.reply(&m, out, ev)
            }
            _ => {}
        }
    }

    /// A command from the peer (it acts as initiator).
    fn answer(&mut self, m: &Msg<'_>, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Event>) {
        let accept = |d: &[u8]| message(m.label, MSG_ACCEPT, m.signal, d);
        let reject = |d: &[u8]| message(m.label, MSG_REJECT, m.signal, d);
        let seid = m.data.first().map(|b| b >> 2);
        let ours = seid == Some(OUR_SEID);
        match m.signal {
            DISCOVER => {
                let in_use = (self.state != State::Idle) as u8;
                out.push(accept(&[OUR_SEID << 2 | in_use << 1, MEDIA_AUDIO << 4]))
            }
            GET_CAPABILITIES | GET_ALL_CAPABILITIES if ours => {
                let all = m.signal == GET_ALL_CAPABILITIES;
                out.push(accept(&caps_list(&SbcCaps::OURS, all)))
            }
            SET_CONFIGURATION if ours => {
                if self.state != State::Idle {
                    return out.push(reject(&[0, ERR_SEP_IN_USE]));
                }
                let caps = m.data.get(2..).unwrap_or(&[]);
                let sbc = sbc_in(caps).filter(|s| s.is_config_we_take());
                let unknown = categories(caps).find(|(c, _)| {
                    !matches!(*c, CAT_MEDIA_TRANSPORT | CAT_MEDIA_CODEC | CAT_DELAY_REPORTING)
                });
                if let Some((c, _)) = unknown {
                    return out.push(reject(&[c, ERR_BAD_SERV_CATEGORY]));
                }
                let Some(sbc) = sbc else {
                    return out.push(reject(&[CAT_MEDIA_CODEC, ERR_UNSUPPORTED_CONFIGURATION]));
                };
                self.peer_seid = m.data.get(1).map_or(0, |b| b >> 2);
                self.peer_delay = categories(caps).any(|(c, _)| c == CAT_DELAY_REPORTING);
                self.config = Some(sbc);
                self.state = State::Configured;
                self.step = Step::None;
                out.push(accept(&[]));
                ev.push(Event::Configured(sbc));
            }
            GET_CONFIGURATION if ours => match self.config {
                Some(c) => out.push(accept(&caps_list(&c, self.peer_delay))),
                None => out.push(reject(&[ERR_BAD_STATE])),
            },
            RECONFIGURE if ours => out.push(reject(&[0, ERR_NOT_SUPPORTED_COMMAND])),
            OPEN if ours => {
                if self.state != State::Configured {
                    return out.push(reject(&[ERR_BAD_STATE]));
                }
                self.state = State::Open;
                out.push(accept(&[]));
                ev.push(Event::Opened { we_connect: false });
            }
            START if ours => {
                if self.state != State::Open {
                    return out.push(reject(&[OUR_SEID << 2, ERR_BAD_STATE]));
                }
                self.state = State::Streaming;
                out.push(accept(&[]));
                ev.push(Event::Started);
            }
            SUSPEND if ours => {
                if self.state != State::Streaming {
                    return out.push(reject(&[OUR_SEID << 2, ERR_BAD_STATE]));
                }
                self.state = State::Open;
                out.push(accept(&[]));
                ev.push(Event::Suspended);
            }
            CLOSE if ours => {
                if !matches!(self.state, State::Open | State::Streaming) {
                    return out.push(reject(&[ERR_BAD_STATE]));
                }
                out.push(accept(&[]));
                self.closed(ev);
            }
            ABORT if ours => {
                out.push(accept(&[]));
                self.closed(ev);
            }
            DELAY_REPORT if ours => {
                if let Some(d) = m.data.get(1..3) {
                    ev.push(Event::Delay(u16::from_be_bytes([d[0], d[1]])));
                }
                out.push(accept(&[]));
            }
            SECURITY_CONTROL if ours => out.push(reject(&[ERR_NOT_SUPPORTED_COMMAND])),
            GET_CAPABILITIES | GET_ALL_CAPABILITIES | SET_CONFIGURATION | GET_CONFIGURATION
            | RECONFIGURE | OPEN | START | SUSPEND | CLOSE | ABORT | DELAY_REPORT
            | SECURITY_CONTROL => {
                let e = if m.signal == SET_CONFIGURATION || m.signal == RECONFIGURE {
                    alloc::vec![0, ERR_BAD_ACP_SEID]
                } else if matches!(m.signal, START | SUSPEND) {
                    alloc::vec![m.data.first().copied().unwrap_or(0), ERR_BAD_ACP_SEID]
                } else {
                    alloc::vec![ERR_BAD_ACP_SEID]
                };
                out.push(reject(&e))
            }
            _ => out.push(message(m.label, MSG_GENERAL_REJECT, m.signal, &[])),
        }
    }

    fn closed(&mut self, ev: &mut Vec<Event>) {
        self.state = State::Idle;
        self.step = Step::None;
        self.config = None;
        ev.push(Event::Closed);
    }

    /// The peer's answer to our command.
    fn reply(&mut self, m: &Msg<'_>, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Event>) {
        let ok = m.kind == MSG_ACCEPT;
        let step = core::mem::replace(&mut self.step, Step::None);
        match (step, m.signal) {
            (Step::Discover, DISCOVER) => {
                if !ok {
                    return ev.push(Event::Failed("the device refused to list its endpoints"));
                }
                // Audio sinks not in use.
                self.candidates = m
                    .data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter(|e| e[0] & 0x02 == 0 && e[1] >> 4 == MEDIA_AUDIO && e[1] & 0x08 != 0)
                    .map(|e| e[0] >> 2)
                    .collect();
                self.next_candidate(out, ev);
            }
            (Step::Capabilities, GET_CAPABILITIES | GET_ALL_CAPABILITIES) => {
                let choice = if ok {
                    sbc_in(m.data).and_then(|c| c.choose())
                } else {
                    None
                };
                let Some(c) = choice else {
                    return self.next_candidate(out, ev);
                };
                self.peer_delay = categories(m.data).any(|(c, _)| c == CAT_DELAY_REPORTING);
                let mut d = alloc::vec![self.peer_seid << 2, OUR_SEID << 2];
                d.extend_from_slice(&caps_list(&c, self.peer_delay));
                self.config = Some(c);
                self.step = Step::Configure;
                out.push(self.command(SET_CONFIGURATION, &d));
            }
            (Step::Configure, SET_CONFIGURATION) => {
                if !ok {
                    self.config = None;
                    return self.next_candidate(out, ev);
                }
                self.state = State::Configured;
                if let Some(c) = self.config {
                    ev.push(Event::Configured(c));
                }
                self.step = Step::Open;
                let s = self.peer_seid << 2;
                out.push(self.command(OPEN, &[s]));
            }
            (Step::Open, OPEN) => {
                if ok {
                    self.state = State::Open;
                    ev.push(Event::Opened { we_connect: true });
                } else {
                    ev.push(Event::Failed("the device refused to open the stream"));
                }
            }
            (Step::Start, START) => {
                if ok {
                    self.state = State::Streaming;
                    ev.push(Event::Started);
                } else {
                    ev.push(Event::Failed("the device refused to start the stream"));
                }
            }
            (Step::Suspend, SUSPEND) => {
                if ok {
                    self.state = State::Open;
                    ev.push(Event::Suspended);
                }
            }
            (s, _) => self.step = s,
        }
    }

    /// Asks the next sink endpoint for its capabilities, or gives up.
    fn next_candidate(&mut self, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Event>) {
        if self.candidates.is_empty() {
            return ev.push(Event::Failed("no audio sink that takes SBC"));
        }
        self.peer_seid = self.candidates.remove(0);
        self.step = Step::Capabilities;
        let sig = if self.v13 {
            GET_ALL_CAPABILITIES
        } else {
            GET_CAPABILITIES
        };
        let s = self.peer_seid << 2;
        out.push(self.command(sig, &[s]));
    }
}

/// RTP header size and the SBC payload header after it.
pub const MEDIA_HEADER: usize = 12 + 1;

/// A media packet: RTP (version 2, payload type 96, our SSRC 1) with `seq` and `timestamp` (in
/// samples), the SBC payload header (`frames` frames, not fragmented), then the frames.
pub fn media_packet(seq: u16, timestamp: u32, frames: u8, data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[0x80, 0x60]);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.push(frames & 0x0f);
    out.extend_from_slice(data);
}
