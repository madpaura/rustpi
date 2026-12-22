//! RFCOMM: serial channels over one L2CAP channel (GSM 07.10 with Bluetooth's credit flow
//! control), as much as the hands-free profile needs: one session either side may start, a few
//! data channels, no retransmission (L2CAP is reliable).
//!
//! [`Mux`] is fed whole L2CAP payloads and gives payloads to send and [`Ev`]ents; it knows
//! nothing of time.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

const SABM: u8 = 0x2f;
const UA: u8 = 0x63;
const DM: u8 = 0x0f;
const DISC: u8 = 0x43;
const UIH: u8 = 0xef;
/// Poll/final bit; on a data frame: a credit byte follows the header.
const PF: u8 = 0x10;

// Control channel message types.
const PN: u8 = 0x20;
const TEST: u8 = 0x08;
const FCON: u8 = 0x28;
const FCOFF: u8 = 0x18;
const MSC: u8 = 0x38;
const RPN: u8 = 0x24;
const RLS: u8 = 0x14;
const NSC: u8 = 0x04;

/// Modem signals we announce: ready to communicate, ready to receive, data valid.
const V24: u8 = 0x8d;
/// Credits given with the parameter negotiation (its field holds 0..=7) and the level credits
/// are topped up to.
const FIRST_CREDITS: u8 = 7;
const CREDITS: u8 = 16;
/// Bytes a data frame adds: address, control, two length bytes, credits, checksum.
const OVERHEAD: u16 = 6;
/// Channels and unsent bytes a peer can make us hold.
const MAX_DLCS: usize = 4;
const MAX_QUEUED: usize = 8192;

const fn crc_table() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xe0 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u8; 256] = crc_table();

/// The frame check sequence over `b`.
fn fcs(b: &[u8]) -> u8 {
    0xff - b.iter().fold(0xff, |c, &x| CRC[(c ^ x) as usize])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Waiting for the session, or for the answer to our parameter negotiation.
    Negotiating,
    /// Our SABM is out.
    Connecting,
    Open,
}

struct Dlc {
    dlci: u8,
    state: State,
    /// Largest data field.
    mtu: u16,
    /// Credit flow control agreed; else the peer takes everything.
    credited: bool,
    /// Frames we may still send, and the peer may.
    tx: u16,
    rx: u8,
    out: VecDeque<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ev {
    Opened {
        dlci: u8,
    },
    Data {
        dlci: u8,
        data: Vec<u8>,
    },
    Closed {
        dlci: u8,
    },
    /// The session ended: close the L2CAP channel.
    Ended,
}

pub struct Mux {
    initiator: bool,
    up: bool,
    /// Largest data field the L2CAP channel leaves.
    max: u16,
    /// Our server channel.
    server: u8,
    dlcs: Vec<Dlc>,
}

impl Mux {
    /// A session on an L2CAP channel whose peer takes `out_mtu` bytes; `initiator`: we opened
    /// the channel. The peer may connect to our server channel `server`.
    pub fn new(initiator: bool, out_mtu: u16, server: u8) -> Self {
        Self {
            initiator,
            up: false,
            max: out_mtu.saturating_sub(OVERHEAD).clamp(23, 1000),
            server,
            dlcs: Vec::new(),
        }
    }

    /// Opens the peer's server channel `channel` (starting the session if we are the
    /// initiator): its id.
    pub fn open(&mut self, channel: u8, out: &mut Vec<Vec<u8>>) -> u8 {
        let dlci = (channel & 0x1f) << 1 | !self.initiator as u8;
        if self.dlcs.iter().any(|d| d.dlci == dlci) {
            return dlci;
        }
        self.dlcs.push(self.dlc(dlci));
        if self.up {
            self.negotiate(dlci, out);
        } else if self.initiator {
            out.push(self.control(SABM, 0, true));
        }
        dlci
    }

    /// Closes channel `dlci`.
    pub fn close(&mut self, dlci: u8, out: &mut Vec<Vec<u8>>) {
        let n = self.dlcs.len();
        self.dlcs.retain(|d| d.dlci != dlci);
        if self.dlcs.len() != n {
            out.push(self.control(DISC, dlci, true));
        }
    }

    /// Queues `data` on `dlci` and sends what the peer's credits allow. False if the channel
    /// is not open or too much waits.
    pub fn send(&mut self, dlci: u8, data: &[u8], out: &mut Vec<Vec<u8>>) -> bool {
        let Some(i) = self.dlcs.iter().position(|d| d.dlci == dlci) else {
            return false;
        };
        let d = &mut self.dlcs[i];
        if d.state != State::Open || d.out.len() + data.len() > MAX_QUEUED {
            return false;
        }
        d.out.extend(data);
        self.flush(i, out);
        true
    }

    /// An L2CAP payload from the peer.
    pub fn handle(&mut self, p: &[u8], out: &mut Vec<Vec<u8>>, ev: &mut Vec<Ev>) {
        let Some((addr, ctrl, body, check)) = parse(p) else {
            return;
        };
        // The checksum covers address and control of UIH frames, the length too of others.
        let covered = if ctrl & !PF == UIH { 2 } else { 3 };
        if fcs(&p[..covered.min(p.len())]) != check {
            return;
        }
        let dlci = addr >> 2;
        match ctrl & !PF {
            SABM => self.connect(dlci, out, ev),
            UA => self.accepted(dlci, out, ev),
            DISC => {
                let known = dlci == 0 || self.dlcs.iter().any(|d| d.dlci == dlci);
                out.push(self.control(if known { UA } else { DM }, dlci, false));
                self.gone(dlci, ev);
            }
            DM => self.gone(dlci, ev),
            UIH if dlci == 0 => self.message(body, out, ev),
            UIH => self.data(dlci, ctrl & PF != 0, body, out, ev),
            _ => {}
        }
    }

    // ---- frames ----

    fn dlc(&self, dlci: u8) -> Dlc {
        Dlc {
            dlci,
            state: State::Negotiating,
            mtu: self.max.min(127),
            credited: false,
            tx: 0,
            rx: 0,
            out: VecDeque::new(),
        }
    }

    /// A SABM, DISC (`command`) or UA, DM frame.
    fn control(&self, kind: u8, dlci: u8, command: bool) -> Vec<u8> {
        let cr = command == self.initiator;
        let mut f = alloc::vec![dlci << 2 | (cr as u8) << 1 | 1, kind | PF, 1];
        f.push(fcs(&f));
        f
    }

    /// A UIH frame, giving `credits` with it.
    fn uih(&self, dlci: u8, credits: Option<u8>, data: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(data.len() + OVERHEAD as usize);
        f.push(dlci << 2 | (self.initiator as u8) << 1 | 1);
        f.push(UIH | if credits.is_some() { PF } else { 0 });
        let check = fcs(&f);
        put_len(&mut f, data.len());
        f.extend(credits);
        f.extend_from_slice(data);
        f.push(check);
        f
    }

    /// A control channel message.
    fn mcc(&self, kind: u8, command: bool, value: &[u8]) -> Vec<u8> {
        let mut m = alloc::vec![kind << 2 | (command as u8) << 1 | 1];
        put_len(&mut m, value.len());
        m.extend_from_slice(value);
        self.uih(0, None, &m)
    }

    fn negotiate(&mut self, dlci: u8, out: &mut Vec<Vec<u8>>) {
        let m = self.max.to_le_bytes();
        out.push(self.mcc(PN, true, &[dlci, 0xf0, 7, 0, m[0], m[1], 0, FIRST_CREDITS]));
    }

    // ---- events ----

    fn connect(&mut self, dlci: u8, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Ev>) {
        if dlci == 0 {
            self.up = true;
            out.push(self.control(UA, 0, false));
            return;
        }
        let known = self.dlcs.iter().any(|d| d.dlci == dlci);
        if !self.up || !known && !self.takes(dlci) {
            out.push(self.control(DM, dlci, false));
            return;
        }
        if !known {
            // No parameter negotiation before: the defaults, no credits.
            self.dlcs.push(self.dlc(dlci));
        }
        out.push(self.control(UA, dlci, false));
        self.opened(dlci, out, ev);
    }

    /// Whether the peer may open `dlci`: our server channel.
    fn takes(&self, dlci: u8) -> bool {
        dlci == self.server << 1 | self.initiator as u8 && self.dlcs.len() < MAX_DLCS
    }

    fn accepted(&mut self, dlci: u8, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Ev>) {
        if dlci != 0 {
            if self
                .dlcs
                .iter()
                .any(|d| d.dlci == dlci && d.state == State::Connecting)
            {
                self.opened(dlci, out, ev);
            }
        } else if !self.up {
            self.up = true;
            let waiting: Vec<u8> = self.dlcs.iter().map(|d| d.dlci).collect();
            for d in waiting {
                self.negotiate(d, out);
            }
        }
    }

    fn opened(&mut self, dlci: u8, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Ev>) {
        let Some(d) = self.dlcs.iter_mut().find(|d| d.dlci == dlci) else {
            return;
        };
        if d.state != State::Open {
            d.state = State::Open;
            out.push(self.mcc(MSC, true, &[dlci << 2 | 3, V24]));
            ev.push(Ev::Opened { dlci });
        }
    }

    fn gone(&mut self, dlci: u8, ev: &mut Vec<Ev>) {
        let mut closed = |d: &Dlc| {
            let go = dlci == 0 || d.dlci == dlci;
            if go {
                ev.push(Ev::Closed { dlci: d.dlci });
            }
            !go
        };
        self.dlcs.retain(|d| closed(d));
        if dlci == 0 {
            self.up = false;
            ev.push(Ev::Ended);
        }
    }

    fn message(&mut self, m: &[u8], out: &mut Vec<Vec<u8>>, _ev: &mut Vec<Ev>) {
        let Some((&t, rest)) = m.split_first() else {
            return;
        };
        let Some((len, at)) = get_len(rest) else {
            return;
        };
        let Some(v) = rest.get(at..at + len) else {
            return;
        };
        let (kind, command) = (t >> 2, t & 2 != 0);
        match kind {
            PN if v.len() == 8 => self.parameters(v, command, out),
            MSC if command && v.len() >= 2 => out.push(self.mcc(MSC, false, v)),
            // Line settings mean nothing here: agreed to as they are.
            RPN if command && v.len() == 1 => {
                // Asked for ours: 9600 8N1, no flow control.
                out.push(self.mcc(RPN, false, &[v[0], 3, 3, 0, 0x11, 0x13, 0x7f, 0x3f]));
            }
            RPN | RLS | TEST | FCON | FCOFF if command => out.push(self.mcc(kind, false, v)),
            _ if command => out.push(self.mcc(NSC, false, &[t])),
            _ => {}
        }
    }

    fn parameters(&mut self, v: &[u8], command: bool, out: &mut Vec<Vec<u8>>) {
        let dlci = v[0] & 0x3f;
        let mtu = u16::from_le_bytes([v[4], v[5]]);
        let i = self.dlcs.iter().position(|d| d.dlci == dlci);
        let i = match i {
            Some(i) => i,
            None if command && self.takes(dlci) => {
                self.dlcs.push(self.dlc(dlci));
                self.dlcs.len() - 1
            }
            None => {
                if command {
                    out.push(self.control(DM, dlci, false));
                }
                return;
            }
        };
        let max = self.max;
        let d = &mut self.dlcs[i];
        if d.state == State::Open {
            // Too late to change; the answer says what is.
            if command {
                let m = d.mtu.to_le_bytes();
                out.push(self.mcc(PN, false, &[dlci, 0, v[2], 0, m[0], m[1], 0, 0]));
            }
            return;
        }
        d.mtu = mtu.clamp(1, max);
        d.credited = v[1] & 0xf0 == if command { 0xf0 } else { 0xe0 };
        if d.credited {
            d.tx = (v[7] & 7) as u16;
            d.rx = FIRST_CREDITS;
        }
        if command {
            let (m, cl) = (d.mtu.to_le_bytes(), if d.credited { 0xe0 } else { 0 });
            let k = if d.credited { FIRST_CREDITS } else { 0 };
            out.push(self.mcc(PN, false, &[dlci, cl, v[2], 0, m[0], m[1], 0, k]));
        } else if d.state == State::Negotiating {
            d.state = State::Connecting;
            out.push(self.control(SABM, dlci, true));
        }
    }

    fn data(
        &mut self,
        dlci: u8,
        credits: bool,
        mut p: &[u8],
        out: &mut Vec<Vec<u8>>,
        ev: &mut Vec<Ev>,
    ) {
        let Some(i) = self.dlcs.iter().position(|d| d.dlci == dlci) else {
            out.push(self.control(DM, dlci, false));
            return;
        };
        let d = &mut self.dlcs[i];
        if d.state != State::Open {
            return;
        }
        if credits && d.credited {
            let Some((&k, rest)) = p.split_first() else {
                return;
            };
            d.tx = d.tx.saturating_add(k as u16);
            p = rest;
        }
        if !p.is_empty() {
            d.rx = d.rx.saturating_sub(1);
            ev.push(Ev::Data {
                dlci,
                data: p.to_vec(),
            });
        }
        if d.credited && d.rx <= CREDITS / 4 {
            let more = CREDITS - d.rx;
            d.rx = CREDITS;
            out.push(self.uih(dlci, Some(more), &[]));
        }
        self.flush(i, out);
    }

    fn flush(&mut self, i: usize, out: &mut Vec<Vec<u8>>) {
        loop {
            let d = &mut self.dlcs[i];
            if d.out.is_empty() || d.credited && d.tx == 0 {
                return;
            }
            d.tx = d.tx.saturating_sub(1);
            // One byte less than agreed leaves room for a credit byte.
            let n = d.out.len().min((d.mtu as usize - 1).max(1));
            let (dlci, piece) = (d.dlci, d.out.drain(..n).collect::<Vec<u8>>());
            out.push(self.uih(dlci, None, &piece));
        }
    }
}

fn put_len(v: &mut Vec<u8>, n: usize) {
    if n < 128 {
        v.push((n as u8) << 1 | 1);
    } else {
        v.extend_from_slice(&[(n as u8 & 0x7f) << 1, (n >> 7) as u8]);
    }
}

/// A length field at the start of `b`, and its size.
fn get_len(b: &[u8]) -> Option<(usize, usize)> {
    let a = *b.first()? as usize;
    if a & 1 != 0 {
        Some((a >> 1, 1))
    } else {
        Some((a >> 1 | (*b.get(1)? as usize) << 7, 2))
    }
}

/// Address, control, everything between the length and the checksum (a data frame's credit
/// byte, which the length does not count, included), checksum.
fn parse(p: &[u8]) -> Option<(u8, u8, &[u8], u8)> {
    let (addr, ctrl) = (*p.first()?, *p.get(1)?);
    let (len, n) = get_len(p.get(2..)?)?;
    let extra = (ctrl == UIH | PF && addr >> 2 != 0) as usize;
    let at = 2 + n;
    // A UIH frame with the credit bit on a channel without credits has no such byte.
    let body = match p.len().checked_sub(at + 1)? {
        have if have == len + extra => p.get(at..at + have)?,
        have if have == len => p.get(at..at + len)?,
        _ => return None,
    };
    Some((addr, ctrl, body, *p.last()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two sessions wired together: runs until nothing is left to deliver.
    fn run(a: &mut Mux, b: &mut Mux, first: Vec<Vec<u8>>) -> (Vec<Ev>, Vec<Ev>) {
        let (mut to_b, mut to_a) = (first, Vec::new());
        let (mut ea, mut eb) = (Vec::new(), Vec::new());
        for _ in 0..200 {
            if to_a.is_empty() && to_b.is_empty() {
                return (ea, eb);
            }
            for p in core::mem::take(&mut to_b) {
                b.handle(&p, &mut to_a, &mut eb);
            }
            for p in core::mem::take(&mut to_a) {
                a.handle(&p, &mut to_b, &mut ea);
            }
        }
        panic!("the two sides never come to rest");
    }

    #[test]
    fn frames_on_the_wire() {
        // The well-known opening frame of every RFCOMM session.
        let mut m = Mux::new(true, 672, 1);
        let mut out = Vec::new();
        assert_eq!(m.open(2, &mut out), 4);
        assert_eq!(out, [[0x03, 0x3f, 0x01, 0x1c]]);
        // Its answer.
        let r = Mux::new(false, 672, 1);
        assert_eq!(r.control(UA, 0, false), [0x03, 0x73, 0x01, 0xd7]);
    }

    #[test]
    fn either_side_opens_a_channel() {
        for by_initiator in [true, false] {
            let (mut a, mut b) = (Mux::new(true, 672, 3), Mux::new(false, 200, 5));
            let mut out = Vec::new();
            let (ea, eb) = if by_initiator {
                assert_eq!(a.open(5, &mut out), 10);
                run(&mut a, &mut b, out)
            } else {
                // The session first, then the acceptor's channel.
                out.push(a.control(SABM, 0, true));
                run(&mut a, &mut b, out);
                let mut out = Vec::new();
                assert_eq!(b.open(3, &mut out), 7);
                let (eb, ea) = run(&mut b, &mut a, out);
                (ea, eb)
            };
            let dlci = if by_initiator { 10 } else { 7 };
            assert_eq!(ea, [Ev::Opened { dlci }]);
            assert_eq!(eb, [Ev::Opened { dlci }]);
            assert_eq!(a.dlcs[0].mtu, b.dlcs[0].mtu);
            // Far more than the credits at once, both ways.
            let text: Vec<u8> = (0..8000u32).map(|i| i as u8).collect();
            for flip in [false, true] {
                let (x, y) = if flip {
                    (&mut b, &mut a)
                } else {
                    (&mut a, &mut b)
                };
                let mut out = Vec::new();
                assert!(x.send(dlci, &text, &mut out));
                assert!(out.len() <= CREDITS as usize);
                let (_, ev) = run(x, y, out);
                let mut got = Vec::new();
                for e in ev {
                    let Ev::Data { data, .. } = e else {
                        panic!("{e:?}")
                    };
                    got.extend(data);
                }
                assert!(got == text);
            }
            let mut out = Vec::new();
            a.close(dlci, &mut out);
            assert_eq!(run(&mut a, &mut b, out).1, [Ev::Closed { dlci }]);
        }
    }

    #[test]
    fn unknown_channels_are_refused() {
        let (mut a, mut b) = (Mux::new(true, 672, 3), Mux::new(false, 672, 5));
        let mut out = Vec::new();
        let dlci = a.open(9, &mut out);
        let (ea, eb) = run(&mut a, &mut b, out);
        assert_eq!(ea, [Ev::Closed { dlci }]);
        assert!(eb.is_empty() && !a.send(dlci, b"x", &mut Vec::new()));
    }

    #[test]
    fn hostile_frames_do_no_harm() {
        let mut s = 0x1234_5678u32;
        let mut m = Mux::new(false, 672, 1);
        let mut o = Vec::new();
        for _ in 0..200_000 {
            let mut p = Vec::new();
            for _ in 0..1 + s % 14 {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                p.push(s as u8);
            }
            if p.len() > 3 {
                p[1] = [SABM, DISC, UIH, UA, DM, UIH | PF, UIH, SABM | PF][p[1] as usize & 7];
                let (n, l) = (p.len(), if p[1] & !PF == UIH { 2 } else { 3 });
                p[2] = ((n - 4) as u8) << 1 | 1;
                p[n - 1] = fcs(&p[..l]);
            }
            m.handle(&p, &mut o, &mut Vec::new());
            o.clear();
            assert!(m.dlcs.len() <= MAX_DLCS);
        }
    }
}
