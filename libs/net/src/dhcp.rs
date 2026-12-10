//! DHCPv4 client (RFC 2131 / 2132): DISCOVER → OFFER → REQUEST → ACK, renewal at T1
//! (unicast to the server), rebinding at T2 (broadcast), expiry, NAK handling.
//!
//! Retransmissions: a second apart for the first [`SETTLE`] seconds after the link came up
//! (a fresh link may pass no frames for seconds: measured on the Banana Pi bench), then RFC
//! 2131 4.1: 4 s, doubling up to 64 s, each randomised by ±1 s.
//! Once bound, the only timer is T1 (hours with typical leases), so a configured, idle
//! interface takes no wakeups.
//!
//! The link: nothing is sent while it is down. When it comes up, the exchange starts over at
//! once (new transaction id, back-off reset); a lease still running is kept and confirmed by
//! INIT-REBOOT (RFC 2131 3.2: a broadcast REQUEST for the address, no server id; ACK keeps
//! it, NAK drops it and discovers, silence keeps it for the rest of its time).
//!
//! Replies are taken in every form RFC 2131 4.1 lets a server use: broadcast (we set the
//! BROADCAST flag while we have no address), or unicast to the offered address and our MAC
//! (servers that ignore the flag), or a subnet broadcast; the stack hands the client any
//! UDP datagram from port 67 to 68 while it has no address. A trace of what was sent,
//! received, dropped and decided is kept on request ([`Client::set_trace`], [`Note`]).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::addr::{Ipv4Addr, MacAddr};
use crate::rng::Rng;
use crate::wire::{be32, put16, put32};

pub const SERVER_PORT: u16 = 67;
pub const CLIENT_PORT: u16 = 68;

const S: u64 = 1_000_000_000;
const MAGIC: u32 = 0x6382_5363;
const FIXED_LEN: usize = 240;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

const OPT_PAD: u8 = 0;
const OPT_SUBNET: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_HOSTNAME: u8 = 12;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE: u8 = 51;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_PARAMS: u8 = 55;
const OPT_MAX_SIZE: u8 = 57;
const OPT_T1: u8 = 58;
const OPT_T2: u8 = 59;
const OPT_CLIENT_ID: u8 = 61;
const OPT_END: u8 = 255;

pub const MAX_DNS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Init,
    Selecting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
    /// Not running (static configuration, or no link).
    Stopped,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Init => "init",
            State::Selecting => "selecting",
            State::Requesting => "requesting",
            State::Bound => "bound",
            State::Renewing => "renewing",
            State::Rebinding => "rebinding",
            State::Stopped => "stopped",
        }
    }
}

/// What the server gave us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    pub dns: [Option<Ipv4Addr>; MAX_DNS],
    pub server: Ipv4Addr,
    /// Lease duration in seconds (`u32::MAX` = infinite).
    pub lease_secs: u32,
    pub t1_at: u64,
    pub t2_at: u64,
    pub expires_at: u64,
}

/// A message to send: UDP payload and destination (`BROADCAST` or the server's unicast
/// address while renewing).
pub struct Outgoing {
    pub dst: Ipv4Addr,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    None,
    /// A new or renewed lease: (re)configure the interface.
    Bound(Lease),
    /// The lease ended (expired or NAKed): unconfigure.
    Lost,
}

/// How a received message reached us (for the trace and the acceptance rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rx {
    /// IPv4 source and destination.
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    /// The Ethernet destination was the broadcast address (else our own).
    pub eth_broadcast: bool,
}

/// One entry of the client's trace ([`Client::set_trace`]): what was sent, what was received
/// and what became of it, and state changes, each stamped with the time it happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Sent {
        at: u64,
        kind: u8,
        xid: u32,
        /// The BROADCAST flag we set (ask the server to answer by broadcast).
        broadcast_flag: bool,
        ciaddr: Ipv4Addr,
        requested: Option<Ipv4Addr>,
        server: Option<Ipv4Addr>,
        dst: Ipv4Addr,
        secs: u16,
        /// Messages sent in this exchange, this one included.
        attempt: u32,
        /// When the next retransmission (or timer) is due.
        next: Option<u64>,
    },
    Received {
        at: u64,
        kind: u8,
        xid: u32,
        /// The xid we were waiting for.
        ours: u32,
        flags: u16,
        yiaddr: Ipv4Addr,
        giaddr: Ipv4Addr,
        server: Option<Ipv4Addr>,
        rx: Rx,
        /// `None`: taken; else why it was dropped.
        dropped: Option<&'static str>,
    },
    /// Dropped before the client could look inside (the stack's checks).
    DroppedEarly {
        at: u64,
        rx: Rx,
        why: &'static str,
    },
    State {
        at: u64,
        from: State,
        to: State,
        why: &'static str,
        next: Option<u64>,
    },
}

/// Entries kept until the caller takes them (older ones are dropped and counted).
const TRACE_MAX: usize = 64;

fn kind_name(k: u8) -> &'static str {
    match k {
        DISCOVER => "DISCOVER",
        OFFER => "OFFER",
        REQUEST => "REQUEST",
        4 => "DECLINE",
        ACK => "ACK",
        NAK => "NAK",
        7 => "RELEASE",
        8 => "INFORM",
        0 => "(no type)",
        _ => "(unknown type)",
    }
}

struct Ms(u64);

impl core::fmt::Display for Ms {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{:03} s", self.0 / S, (self.0 % S) / 1_000_000)
    }
}

struct NextAt(Option<u64>, u64);

impl core::fmt::Display for NextAt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            None => f.write_str("no timer"),
            Some(u64::MAX) => f.write_str("no timer (infinite lease)"),
            Some(t) => write!(f, "next at {} (in {})", Ms(t), Ms(t.saturating_sub(self.1))),
        }
    }
}

impl core::fmt::Display for Note {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Note::Sent {
                at,
                kind,
                xid,
                broadcast_flag,
                ciaddr,
                requested,
                server,
                dst,
                secs,
                attempt,
                next,
            } => {
                write!(
                    f,
                    "{}: sent {} #{} xid {:#010x} to {}, flags {}, ciaddr {}, secs {}",
                    Ms(at),
                    kind_name(kind),
                    attempt,
                    xid,
                    dst,
                    if broadcast_flag { "BROADCAST" } else { "0" },
                    ciaddr,
                    secs
                )?;
                if let Some(r) = requested {
                    write!(f, ", requested {}", r)?;
                }
                if let Some(s) = server {
                    write!(f, ", server id {}", s)?;
                }
                write!(f, "; {}", NextAt(next, at))
            }
            Note::Received {
                at,
                kind,
                xid,
                ours,
                flags,
                yiaddr,
                giaddr,
                server,
                rx,
                dropped,
            } => {
                write!(
                    f,
                    "{}: received {} xid {:#010x}{} from {} to {} ({} frame), flags {:#06x}, yiaddr {}",
                    Ms(at),
                    kind_name(kind),
                    xid,
                    if xid == ours { "" } else { " (not ours)" },
                    rx.src,
                    rx.dst,
                    if rx.eth_broadcast { "broadcast" } else { "unicast" },
                    flags,
                    yiaddr
                )?;
                if !giaddr.is_unspecified() {
                    write!(f, ", relay {}", giaddr)?;
                }
                match server {
                    Some(s) => write!(f, ", server id {}", s)?,
                    None => f.write_str(", no server id")?,
                }
                match dropped {
                    None => f.write_str(": taken"),
                    Some(why) => write!(f, ": DROPPED, {}", why),
                }
            }
            Note::DroppedEarly { at, rx, why } => write!(
                f,
                "{}: DHCP reply from {} to {} ({} frame) DROPPED by the stack: {}",
                Ms(at),
                rx.src,
                rx.dst,
                if rx.eth_broadcast { "broadcast" } else { "unicast" },
                why
            ),
            Note::State {
                at,
                from,
                to,
                why,
                next,
            } => write!(
                f,
                "{}: {} -> {}: {}; {}",
                Ms(at),
                from.name(),
                to.name(),
                why,
                NextAt(next, at)
            ),
        }
    }
}

pub struct Client {
    pub state: State,
    mac: MacAddr,
    xid: u32,
    tries: u32,
    retry_at: Option<u64>,
    /// Time the current exchange started (`secs` field).
    started: u64,
    offer: Option<(Ipv4Addr, Ipv4Addr)>,
    pub lease: Option<Lease>,
    /// Requesting the lease we hold again after the link came back (RFC 2131 INIT-REBOOT):
    /// `state` reads `Requesting`.
    reboot: bool,
    /// Until then (the first seconds after the link came up or the client started),
    /// retransmissions are a second apart instead of RFC 2131's back-off.
    settle_until: u64,
    /// Messages of this exchange sent on the RFC back-off (after the settling window).
    backoff_n: u32,
    trace: bool,
    notes: VecDeque<Note>,
    notes_lost: u32,
}

/// RFC-paced REQUESTs after an OFFER before starting over (4 s, 8 s, then 16 s later: about
/// 28 s after the settling window).
const REQUEST_TRIES: u32 = 3;
/// RFC-paced REQUESTs confirming a lease after the link came back before keeping it
/// unconfirmed (as above; the address stays in use meanwhile).
const REBOOT_TRIES: u32 = 3;

/// The settling window after link-up. Measured on the Banana Pi bench (a home router): for
/// 4.5 to 7 s after the PHY reports the link, no frame passes in either direction (the MAC
/// receives nothing, pings both ways are lost), whether the link came up through gigabit's
/// fallback to 100 Mbit/s or at 10/100 directly; afterwards none is lost. RFC 2131's 4 s, 8 s
/// back-off puts the first DISCOVER that can be answered at 12 s; a message a second while the
/// link settles (at most ten small broadcasts) gets the lease within about a second of the
/// network passing frames. The RFC back-off applies after it.
pub const SETTLE: u64 = 10 * S;
/// Retransmission interval while settling (randomised by ±250 ms).
pub const SETTLE_STEP: u64 = S;

/// Delay before retransmitting the `tries`-th message of an exchange (>= 1): RFC 2131 4.1,
/// 4 s doubling up to 64 s, randomised by a uniform ±1 s (so two clients that started
/// together drift apart).
fn retransmit_delay(tries: u32, rng: &mut Rng) -> u64 {
    let base = (4 * S) << tries.saturating_sub(1).min(4);
    base - S + rng.below(2 * S + 1)
}

/// Parsed message (only what we use).
struct Msg {
    op: u8,
    xid: u32,
    flags: u16,
    ciaddr: Ipv4Addr,
    yiaddr: Ipv4Addr,
    giaddr: Ipv4Addr,
    chaddr: [u8; 6],
    kind: u8,
    server: Option<Ipv4Addr>,
    requested: Option<Ipv4Addr>,
    subnet: Option<Ipv4Addr>,
    router: Option<Ipv4Addr>,
    dns: [Option<Ipv4Addr>; MAX_DNS],
    lease: Option<u32>,
    t1: Option<u32>,
    t2: Option<u32>,
}

fn ip_at(b: &[u8], i: usize) -> Ipv4Addr {
    Ipv4Addr([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn parse(b: &[u8]) -> Option<Msg> {
    if b.len() < FIXED_LEN || be32(b, 236) != MAGIC || b[1] != 1 || b[2] != 6 {
        return None;
    }
    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&b[28..34]);
    let mut m = Msg {
        op: b[0],
        xid: be32(b, 4),
        flags: u16::from_be_bytes([b[10], b[11]]),
        ciaddr: ip_at(b, 12),
        yiaddr: ip_at(b, 16),
        giaddr: ip_at(b, 24),
        chaddr,
        kind: 0,
        server: None,
        requested: None,
        subnet: None,
        router: None,
        dns: [None; MAX_DNS],
        lease: None,
        t1: None,
        t2: None,
    };
    let mut o = &b[FIXED_LEN..];
    while let Some(&code) = o.first() {
        match code {
            OPT_PAD => {
                o = &o[1..];
                continue;
            }
            OPT_END => break,
            _ => {}
        }
        let Some(&len) = o.get(1) else { break };
        let len = len as usize;
        let Some(v) = o.get(2..2 + len) else { break };
        let ip = (len >= 4).then(|| ip_at(v, 0));
        let u32v = (len == 4).then(|| be32(v, 0));
        match code {
            OPT_MSG_TYPE if len == 1 => m.kind = v[0],
            OPT_SERVER_ID if len == 4 => m.server = ip,
            OPT_REQUESTED_IP if len == 4 => m.requested = ip,
            OPT_SUBNET if len == 4 => m.subnet = ip,
            OPT_ROUTER => m.router = ip,
            OPT_DNS => {
                for (i, slot) in m.dns.iter_mut().enumerate() {
                    if len >= 4 * (i + 1) {
                        *slot = Some(ip_at(v, 4 * i));
                    }
                }
            }
            OPT_LEASE => m.lease = u32v,
            OPT_T1 => m.t1 = u32v,
            OPT_T2 => m.t2 = u32v,
            _ => {}
        }
        o = &o[2 + len..];
    }
    Some(m)
}

impl Client {
    pub fn new(mac: MacAddr) -> Self {
        Client {
            state: State::Stopped,
            mac,
            xid: 0,
            tries: 0,
            retry_at: None,
            started: 0,
            offer: None,
            lease: None,
            reboot: false,
            settle_until: 0,
            backoff_n: 0,
            trace: false,
            notes: VecDeque::new(),
            notes_lost: 0,
        }
    }

    /// Keeps a trace of what the client sends, receives and decides ([`Note`]), for the
    /// caller to take with [`take_notes`](Self::take_notes). Off by default.
    pub fn set_trace(&mut self, on: bool) {
        self.trace = on;
        if !on {
            self.notes.clear();
        }
    }

    /// Moves the trace into `out`; returns how many entries were dropped (the oldest, when
    /// more than 64 waited) since the last call.
    pub fn take_notes(&mut self, out: &mut Vec<Note>) -> u32 {
        out.extend(self.notes.drain(..));
        core::mem::take(&mut self.notes_lost)
    }

    fn note(&mut self, n: Note) {
        if !self.trace {
            return;
        }
        if self.notes.len() >= TRACE_MAX {
            self.notes.pop_front();
            self.notes_lost = self.notes_lost.saturating_add(1);
        }
        self.notes.push_back(n);
    }

    fn note_state(&mut self, from: State, why: &'static str, now: u64) {
        if from != self.state {
            let n = Note::State {
                at: now,
                from,
                to: self.state,
                why,
                next: self.retry_at,
            };
            self.note(n);
        }
    }

    fn note_sent(&mut self, o: &Outgoing, now: u64) {
        if !self.trace {
            return;
        }
        let Some(m) = parse(&o.payload) else { return };
        let n = Note::Sent {
            at: now,
            kind: m.kind,
            xid: m.xid,
            broadcast_flag: m.flags & 0x8000 != 0,
            ciaddr: m.ciaddr,
            requested: m.requested,
            server: m.server,
            dst: o.dst,
            secs: u16::from_be_bytes([o.payload[8], o.payload[9]]),
            attempt: self.tries,
            next: self.retry_at,
        };
        self.note(n);
    }

    /// A reply the stack dropped before handing it over (bad checksum, not addressed to us).
    pub fn note_dropped(&mut self, rx: Rx, why: &'static str, now: u64) {
        self.note(Note::DroppedEarly { at: now, rx, why });
    }

    fn note_received(&mut self, m: &Msg, rx: Rx, dropped: Option<&'static str>, now: u64) {
        let n = Note::Received {
            at: now,
            kind: m.kind,
            xid: m.xid,
            ours: self.xid,
            flags: m.flags,
            yiaddr: m.yiaddr,
            giaddr: m.giaddr,
            server: m.server,
            rx,
            dropped,
        };
        self.note(n);
    }

    /// (Re)starts from scratch: DISCOVER now, with a new transaction and the back-off reset.
    pub fn start(&mut self, now: u64, rng: &mut Rng) {
        self.start_why(now, rng, "start");
    }

    fn start_why(&mut self, now: u64, rng: &mut Rng, why: &'static str) {
        let before = self.state;
        self.state = State::Init;
        self.lease = None;
        self.offer = None;
        self.reboot = false;
        self.new_exchange(now, rng);
        self.settle_until = now.saturating_add(SETTLE);
        self.note_state(before, why, now);
    }

    /// The link went down: nothing is sent until it is back (the caller stops polling), and
    /// what happens then is [`link_up`](Self::link_up)'s decision.
    pub fn link_down(&mut self, now: u64) {
        if self.state != State::Stopped {
            let n = Note::State {
                at: now,
                from: self.state,
                to: self.state,
                why: "link down: waiting for the link",
                next: None,
            };
            self.note(n);
        }
    }

    /// The link came (back) up: whatever was in progress belonged to another link state, so
    /// the exchange starts over at once with a new transaction id and the back-off reset.
    /// With a lease still running, the address is kept and confirmed first (RFC 2131 3.2,
    /// INIT-REBOOT: a broadcast REQUEST for it, no server id), since the link may now lead
    /// to another network; without one, DISCOVER.
    pub fn link_up(&mut self, now: u64, rng: &mut Rng) {
        match self.state {
            State::Stopped => {}
            _ => match self.lease {
                Some(l) if now < l.expires_at => {
                    let before = self.state;
                    self.state = State::Requesting;
                    self.reboot = true;
                    self.offer = None;
                    self.new_exchange(now, rng);
                    self.settle_until = now.saturating_add(SETTLE);
                    let n = Note::State {
                        at: now,
                        from: before,
                        to: self.state,
                        why: "link up: confirming the lease (INIT-REBOOT)",
                        next: self.retry_at,
                    };
                    self.note(n);
                }
                _ => self.start_why(now, rng, "link up: starting over"),
            },
        }
    }

    pub fn stop(&mut self) {
        self.state = State::Stopped;
        self.retry_at = None;
        self.reboot = false;
    }

    fn new_exchange(&mut self, now: u64, rng: &mut Rng) {
        self.xid = rng.next_u32();
        self.tries = 0;
        self.backoff_n = 0;
        self.started = now;
        self.retry_at = Some(now);
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if self.state == State::Stopped {
            return None;
        }
        self.retry_at
    }

    /// True while confirming a lease after the link came back (shown as `requesting`).
    pub fn confirming(&self) -> bool {
        self.reboot
    }

    /// Timer work: returns a message to send when one is due.
    pub fn poll(&mut self, now: u64, rng: &mut Rng) -> (Option<Outgoing>, Event) {
        let Some(at) = self.retry_at else {
            return (None, Event::None);
        };
        if now < at {
            return (None, Event::None);
        }
        let before = self.state;
        let mut why = "retransmission";
        // Lease timers first.
        if let Some(l) = self.lease {
            if now >= l.expires_at {
                self.start_why(now, rng, "lease expired");
                let o = self.send(DISCOVER, now, rng);
                return (Some(o), Event::Lost);
            }
            if self.state == State::Bound && now >= l.t1_at {
                self.state = State::Renewing;
                why = "T1: renewing with the server";
                self.new_exchange(now, rng);
            }
            if self.state == State::Renewing && now >= l.t2_at {
                self.state = State::Rebinding;
                why = "T2: rebinding with any server";
                self.new_exchange(now, rng);
            }
        }
        let kind = match self.state {
            State::Init | State::Selecting => {
                self.state = State::Selecting;
                why = "discovering";
                DISCOVER
            }
            State::Requesting if self.reboot && self.backoff_n >= REBOOT_TRIES => {
                // RFC 2131 3.2: no answer to INIT-REBOOT: the lease may be used for the rest
                // of its time. Back to its timers.
                let l = self.lease.expect("confirming a lease");
                self.reboot = false;
                self.state = State::Bound;
                self.retry_at = Some(l.t1_at.max(now));
                self.note_state(before, "no answer while confirming: keeping the lease", now);
                return (None, Event::None);
            }
            State::Requesting if !self.reboot && self.backoff_n >= REQUEST_TRIES => {
                // The server went silent after offering: start over.
                self.start_why(now, rng, "no ACK after the OFFER: starting over");
                self.state = State::Selecting;
                why = "discovering";
                DISCOVER
            }
            State::Requesting | State::Renewing | State::Rebinding => REQUEST,
            State::Bound | State::Stopped => return (None, Event::None),
        };
        let o = self.send(kind, now, rng);
        self.note_state(before, why, now);
        (Some(o), Event::None)
    }

    /// Builds message `kind`, counts it and sets the retransmission time: a second apart
    /// while the link settles ([`SETTLE`]), then RFC 2131 4.1 (4 s, doubling up to 64 s,
    /// each randomised by ±1 s); while renewing or rebinding, 4.4.5 (half the time left, at
    /// least a minute, never past the next stage).
    fn send(&mut self, kind: u8, now: u64, rng: &mut Rng) -> Outgoing {
        let o = self.message(kind, now);
        self.tries += 1;
        self.retry_at = Some(match (self.state, self.lease) {
            (State::Renewing, Some(l)) => retry_before(now, l.t2_at),
            (State::Rebinding, Some(l)) => retry_before(now, l.expires_at),
            _ if now < self.settle_until => now + SETTLE_STEP - S / 4 + rng.below(S / 2 + 1),
            _ => {
                self.backoff_n += 1;
                now + retransmit_delay(self.backoff_n, rng)
            }
        });
        self.note_sent(&o, now);
        o
    }

    /// Handles a message received on the client port.
    pub fn input(
        &mut self,
        payload: &[u8],
        rx: Rx,
        now: u64,
        rng: &mut Rng,
    ) -> (Option<Outgoing>, Event) {
        let Some(m) = parse(payload) else {
            self.note(Note::DroppedEarly {
                at: now,
                rx,
                why: "not a DHCP message (short, bad magic or hardware type)",
            });
            return (None, Event::None);
        };
        let why = if m.op != 2 {
            Some("not a reply (op)")
        } else if m.xid != self.xid {
            Some("transaction id is not the current one")
        } else if m.chaddr != self.mac.0 {
            Some("for another client (chaddr)")
        } else {
            None
        };
        if let Some(why) = why {
            self.note_received(&m, rx, Some(why), now);
            return (None, Event::None);
        }
        let before = self.state;
        let r = self.input_msg(&m, rx, now, rng);
        self.note_state(before, kind_name(m.kind), now);
        r
    }

    fn input_msg(&mut self, m: &Msg, rx: Rx, now: u64, rng: &mut Rng) -> (Option<Outgoing>, Event) {
        match (self.state, m.kind) {
            (State::Selecting, OFFER) => {
                let Some(server) = m.server else {
                    self.note_received(m, rx, Some("OFFER without a server id"), now);
                    return (None, Event::None);
                };
                if !m.yiaddr.is_unicast() {
                    self.note_received(m, rx, Some("offered address is not unicast"), now);
                    return (None, Event::None);
                }
                self.note_received(m, rx, None, now);
                self.offer = Some((m.yiaddr, server));
                self.state = State::Requesting;
                self.tries = 0;
                self.backoff_n = 0;
                (Some(self.send(REQUEST, now, rng)), Event::None)
            }
            (State::Requesting | State::Renewing | State::Rebinding, ACK) => {
                if !m.yiaddr.is_unicast() {
                    self.note_received(m, rx, Some("acknowledged address is not unicast"), now);
                    return (None, Event::None);
                }
                self.note_received(m, rx, None, now);
                let secs = m.lease.unwrap_or(3600).max(10);
                let at = |s: u64| now.saturating_add(s.saturating_mul(S));
                let (t1, t2) = if secs == u32::MAX {
                    (u64::MAX, u64::MAX)
                } else {
                    let s = secs as u64;
                    let t1 = m.t1.map_or(s / 2, |v| v as u64).min(s);
                    let t2 = m.t2.map_or(s * 7 / 8, |v| v as u64).clamp(t1, s);
                    (at(t1), at(t2))
                };
                let prefix = m
                    .subnet
                    .and_then(|s| s.mask_prefix())
                    .unwrap_or(24)
                    .clamp(1, 30);
                let server = m
                    .server
                    .or(self.offer.map(|o| o.1))
                    .unwrap_or(Ipv4Addr::BROADCAST);
                let lease = Lease {
                    addr: m.yiaddr,
                    prefix,
                    router: m.router.filter(|r| r.is_unicast()),
                    dns: m.dns.map(|d| d.filter(|a| a.is_unicast())),
                    server,
                    lease_secs: secs,
                    t1_at: t1,
                    t2_at: t2,
                    expires_at: if secs == u32::MAX {
                        u64::MAX
                    } else {
                        at(secs as u64)
                    },
                };
                self.lease = Some(lease);
                self.state = State::Bound;
                self.reboot = false;
                self.retry_at = Some(lease.t1_at);
                (None, Event::Bound(lease))
            }
            (State::Requesting | State::Renewing | State::Rebinding, NAK) => {
                self.note_received(m, rx, None, now);
                let had = self.lease.is_some();
                self.state = State::Init;
                self.lease = None;
                self.offer = None;
                self.reboot = false;
                self.new_exchange(now, rng);
                (None, if had { Event::Lost } else { Event::None })
            }
            _ => {
                self.note_received(m, rx, Some("not expected in this state"), now);
                (None, Event::None)
            }
        }
    }

    fn message(&self, kind: u8, now: u64) -> Outgoing {
        let mut b = Vec::with_capacity(FIXED_LEN + 64);
        b.resize(FIXED_LEN, 0);
        b[0] = 1; // BOOTREQUEST
        b[1] = 1;
        b[2] = 6;
        put32(&mut b, 4, self.xid);
        let secs = ((now.saturating_sub(self.started)) / S).min(0xffff) as u16;
        put16(&mut b, 8, secs);
        // RFC 2131 table 5: ciaddr while renewing or rebinding (we have the address and
        // answer at it), else zero with the BROADCAST flag: no address to receive at yet (a
        // server may still unicast to the offered address and our MAC; both are taken).
        let renewing = matches!(self.state, State::Renewing | State::Rebinding);
        if renewing && let Some(l) = self.lease {
            b[12..16].copy_from_slice(&l.addr.0); // ciaddr
        } else {
            put16(&mut b, 10, 0x8000); // reply by broadcast: we have no address yet
        }
        b[28..34].copy_from_slice(&self.mac.0);
        put32(&mut b, 236, MAGIC);
        b.extend_from_slice(&[OPT_MSG_TYPE, 1, kind]);
        b.extend_from_slice(&[OPT_CLIENT_ID, 7, 1]);
        b.extend_from_slice(&self.mac.0);
        if kind == REQUEST
            && self.state == State::Requesting
            && let Some((addr, server)) = self.offer
        {
            b.extend_from_slice(&[OPT_REQUESTED_IP, 4]);
            b.extend_from_slice(&addr.0);
            b.extend_from_slice(&[OPT_SERVER_ID, 4]);
            b.extend_from_slice(&server.0);
        } else if kind == REQUEST
            && self.reboot
            && let Some(l) = self.lease
        {
            // INIT-REBOOT: the address we hold, no server id.
            b.extend_from_slice(&[OPT_REQUESTED_IP, 4]);
            b.extend_from_slice(&l.addr.0);
        }
        b.extend_from_slice(&[OPT_MAX_SIZE, 2, 0x05, 0xdc]);
        b.extend_from_slice(&[OPT_HOSTNAME, 6]);
        b.extend_from_slice(b"vibeos");
        b.extend_from_slice(&[
            OPT_PARAMS, 5, OPT_SUBNET, OPT_ROUTER, OPT_DNS, OPT_LEASE, OPT_T1,
        ]);
        b.push(OPT_END);
        // Some servers ignore BOOTP messages shorter than 300 bytes.
        if b.len() < 300 {
            b.resize(300, 0);
        }
        let dst = match (self.state, self.lease) {
            (State::Renewing, Some(l)) if l.server.is_unicast() => l.server,
            _ => Ipv4Addr::BROADCAST,
        };
        Outgoing { dst, payload: b }
    }
}

fn retry_before(now: u64, limit: u64) -> u64 {
    let left = limit.saturating_sub(now);
    (now + (left / 2).max(60 * S)).min(limit).max(now + S / 10)
}

/// Builds a server reply (used by tests to play the DHCP server).
#[allow(clippy::too_many_arguments)]
pub fn server_reply(
    request: &[u8],
    kind: u8,
    yiaddr: Ipv4Addr,
    server: Ipv4Addr,
    mask: Ipv4Addr,
    router: Ipv4Addr,
    dns: Ipv4Addr,
    lease_secs: u32,
) -> Option<Vec<u8>> {
    let r = parse(request)?;
    if r.op != 1 {
        return None;
    }
    let mut b = alloc::vec![0u8; FIXED_LEN];
    b[0] = 2;
    b[1] = 1;
    b[2] = 6;
    put32(&mut b, 4, r.xid);
    b[16..20].copy_from_slice(&yiaddr.0);
    b[28..34].copy_from_slice(&r.chaddr);
    put32(&mut b, 236, MAGIC);
    b.extend_from_slice(&[OPT_MSG_TYPE, 1, kind]);
    b.extend_from_slice(&[OPT_SERVER_ID, 4]);
    b.extend_from_slice(&server.0);
    b.extend_from_slice(&[OPT_SUBNET, 4]);
    b.extend_from_slice(&mask.0);
    b.extend_from_slice(&[OPT_ROUTER, 4]);
    b.extend_from_slice(&router.0);
    b.extend_from_slice(&[OPT_DNS, 4]);
    b.extend_from_slice(&dns.0);
    b.extend_from_slice(&[OPT_LEASE, 4]);
    b.extend_from_slice(&lease_secs.to_be_bytes());
    b.push(OPT_END);
    Some(b)
}

/// Message type of a client message (tests).
pub fn message_type(b: &[u8]) -> Option<u8> {
    parse(b).map(|m| m.kind)
}

pub mod kind {
    pub const DISCOVER: u8 = super::DISCOVER;
    pub const OFFER: u8 = super::OFFER;
    pub const REQUEST: u8 = super::REQUEST;
    pub const ACK: u8 = super::ACK;
    pub const NAK: u8 = super::NAK;
}
