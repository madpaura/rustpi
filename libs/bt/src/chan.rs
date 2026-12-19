//! L2CAP connection-oriented channels on a classic (BR/EDR) link: the signaling channel's
//! connection, configuration, disconnection and information commands (Bluetooth Core, Vol 3,
//! Part A, 4), in basic mode only (no retransmission or flow-control modes, which no audio
//! profile needs).
//!
//! [`Channels`] is one link's table and state machine. It is pure: signaling PDUs in, the PDUs
//! to send and what happened ([`Ev`]) out. A channel opens once both directions are
//! configured: our Configuration Request answered with success, and the peer's answered by us.
//! Allocates (a few small vectors per link).

use alloc::vec::Vec;

use crate::le16;

/// The classic signaling channel.
pub const CID_SIGNALING: u16 = 0x0001;
/// The first channel id a link hands out (0x0040..0xffff are dynamic).
const CID_DYNAMIC: u16 = 0x0040;

// Signaling command codes.
pub const COMMAND_REJECT: u8 = 0x01;
pub const CONNECTION_REQUEST: u8 = 0x02;
pub const CONNECTION_RESPONSE: u8 = 0x03;
pub const CONFIGURATION_REQUEST: u8 = 0x04;
pub const CONFIGURATION_RESPONSE: u8 = 0x05;
pub const DISCONNECTION_REQUEST: u8 = 0x06;
pub const DISCONNECTION_RESPONSE: u8 = 0x07;
pub const ECHO_REQUEST: u8 = 0x08;
pub const ECHO_RESPONSE: u8 = 0x09;
pub const INFORMATION_REQUEST: u8 = 0x0a;
pub const INFORMATION_RESPONSE: u8 = 0x0b;

/// Connection Response results.
pub const CONN_SUCCESS: u16 = 0x0000;
pub const CONN_PENDING: u16 = 0x0001;
pub const CONN_PSM_NOT_SUPPORTED: u16 = 0x0002;
pub const CONN_SECURITY_BLOCK: u16 = 0x0003;
pub const CONN_NO_RESOURCES: u16 = 0x0004;

/// Configuration Response results.
pub const CONF_SUCCESS: u16 = 0x0000;
pub const CONF_UNACCEPTABLE: u16 = 0x0001;
pub const CONF_REJECTED: u16 = 0x0002;
pub const CONF_UNKNOWN_OPTIONS: u16 = 0x0003;
pub const CONF_PENDING: u16 = 0x0004;

/// Configuration options.
const OPT_MTU: u8 = 0x01;
const OPT_FLUSH_TIMEOUT: u8 = 0x02;
const OPT_QOS: u8 = 0x03;
const OPT_RFC: u8 = 0x04;
const OPT_FCS: u8 = 0x05;
/// The "hint" bit of an option type: an unknown hinted option is skipped, not refused.
const OPT_HINT: u8 = 0x80;

/// Well-known PSMs.
pub const PSM_SDP: u16 = 0x0001;
pub const PSM_RFCOMM: u16 = 0x0003;
pub const PSM_AVCTP: u16 = 0x0017;
pub const PSM_AVDTP: u16 = 0x0019;

/// The MTU every channel has before configuration (and the least it may be configured to).
pub const DEFAULT_MTU: u16 = 672;
pub const MIN_MTU: u16 = 48;

/// Command reject reasons.
const REJECT_NOT_UNDERSTOOD: u16 = 0x0000;
const REJECT_INVALID_CID: u16 = 0x0002;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// We asked to connect: waiting for the Connection Response.
    Connecting,
    /// Connected: configuring (see `ours_done` / `theirs_done`).
    Config,
    Open,
    /// We asked to disconnect.
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chan {
    /// Our channel id (frames to us carry it) and the peer's (frames we send carry it).
    pub local: u16,
    pub remote: u16,
    pub psm: u16,
    pub state: State,
    /// Largest payload the peer takes (its MTU): what we may send.
    pub out_mtu: u16,
    /// Largest payload we take (our MTU, as configured).
    pub in_mtu: u16,
    /// We opened it (else the peer did).
    pub initiator: bool,
    ours_done: bool,
    theirs_done: bool,
    /// Identifier of our outstanding request on it (connect, configure, disconnect).
    pending_id: u8,
}

/// What changed on the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    /// Both directions configured: data may flow.
    Opened { local: u16, psm: u16 },
    /// Closed by either side (or refused before it opened: `refused` holds the result).
    Closed {
        local: u16,
        psm: u16,
        refused: Option<u16>,
    },
}

/// One link's channels.
#[derive(Debug)]
pub struct Channels {
    chans: Vec<Chan>,
    next_id: u8,
    next_cid: u16,
    /// Our MTU on every channel.
    in_mtu: u16,
}

impl Channels {
    /// A link's table; `in_mtu`: the payload size we accept (at least [`MIN_MTU`]).
    pub fn new(in_mtu: u16) -> Self {
        Self {
            chans: Vec::new(),
            next_id: 1,
            next_cid: CID_DYNAMIC,
            in_mtu: in_mtu.max(MIN_MTU),
        }
    }

    pub fn get(&self, local: u16) -> Option<&Chan> {
        self.chans.iter().find(|c| c.local == local)
    }

    /// The open channel to `psm` (the first, if several).
    pub fn by_psm(&self, psm: u16) -> Option<&Chan> {
        self.chans
            .iter()
            .find(|c| c.psm == psm && c.state == State::Open)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Chan> {
        self.chans.iter()
    }

    fn id(&mut self) -> u8 {
        let id = self.next_id;
        self.next_id = if id == 0xff { 1 } else { id + 1 };
        id
    }

    fn cid(&mut self) -> u16 {
        loop {
            let c = self.next_cid;
            self.next_cid = if c == 0xffff { CID_DYNAMIC } else { c + 1 };
            if !self.chans.iter().any(|x| x.local == c) {
                return c;
            }
        }
    }

    /// Opens a channel to `psm`: its local id, and the Connection Request to send.
    pub fn open(&mut self, psm: u16) -> (u16, Vec<u8>) {
        let local = self.cid();
        let id = self.id();
        self.chans.push(Chan {
            local,
            remote: 0,
            psm,
            state: State::Connecting,
            out_mtu: DEFAULT_MTU,
            in_mtu: self.in_mtu,
            initiator: true,
            ours_done: false,
            theirs_done: false,
            pending_id: id,
        });
        let mut d = [0u8; 4];
        d[..2].copy_from_slice(&psm.to_le_bytes());
        d[2..].copy_from_slice(&local.to_le_bytes());
        (local, command(CONNECTION_REQUEST, id, &d))
    }

    /// Closes channel `local`: the Disconnection Request to send (`None`: no such channel, or
    /// not connected yet, in which case it is simply forgotten).
    pub fn close(&mut self, local: u16) -> Option<Vec<u8>> {
        let i = self.chans.iter().position(|c| c.local == local)?;
        if self.chans[i].state == State::Connecting {
            self.chans.swap_remove(i);
            return None;
        }
        let id = self.id();
        let c = &mut self.chans[i];
        c.state = State::Closing;
        c.pending_id = id;
        Some(command(
            DISCONNECTION_REQUEST,
            id,
            &cid_pair(c.remote, c.local),
        ))
    }

    /// The link went down: every channel is gone.
    pub fn link_lost(&mut self, ev: &mut Vec<Ev>) {
        for c in self.chans.drain(..) {
            ev.push(Ev::Closed {
                local: c.local,
                psm: c.psm,
                refused: None,
            });
        }
    }

    /// Handles a signaling frame (one or more commands). `accept(psm)` says whether an incoming
    /// connection to `psm` is taken. Responses and requests to send go to `out` (each a
    /// signaling payload for [`CID_SIGNALING`]), events to `ev`.
    pub fn signal(
        &mut self,
        frame: &[u8],
        accept: impl Fn(u16) -> bool,
        out: &mut Vec<Vec<u8>>,
        ev: &mut Vec<Ev>,
    ) {
        let mut at = 0;
        while at + 4 <= frame.len() {
            let code = frame[at];
            let id = frame[at + 1];
            let len = le16(frame, at + 2).unwrap_or(0) as usize;
            let Some(data) = frame.get(at + 4..at + 4 + len) else {
                out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[]));
                return;
            };
            self.command(code, id, data, &accept, out, ev);
            at += 4 + len;
        }
    }

    fn command(
        &mut self,
        code: u8,
        id: u8,
        d: &[u8],
        accept: &impl Fn(u16) -> bool,
        out: &mut Vec<Vec<u8>>,
        ev: &mut Vec<Ev>,
    ) {
        let w = |at: usize| le16(d, at);
        match code {
            CONNECTION_REQUEST => {
                let (Some(psm), Some(scid)) = (w(0), w(2)) else {
                    return out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[]));
                };
                if !accept(psm) || !(CID_DYNAMIC..).contains(&scid) {
                    let r = if accept(psm) {
                        CONN_NO_RESOURCES
                    } else {
                        CONN_PSM_NOT_SUPPORTED
                    };
                    return out.push(conn_response(id, 0, scid, r));
                }
                let local = self.cid();
                out.push(conn_response(id, local, scid, CONN_SUCCESS));
                let cid = self.id();
                self.chans.push(Chan {
                    local,
                    remote: scid,
                    psm,
                    state: State::Config,
                    out_mtu: DEFAULT_MTU,
                    in_mtu: self.in_mtu,
                    initiator: false,
                    ours_done: false,
                    theirs_done: false,
                    pending_id: cid,
                });
                out.push(config_request(cid, scid, self.in_mtu));
            }
            CONNECTION_RESPONSE => {
                let (Some(dcid), Some(scid), Some(result)) = (w(0), w(2), w(4)) else {
                    return;
                };
                let Some(i) = self.chans.iter().position(|c| {
                    c.state == State::Connecting && (c.local == scid || c.pending_id == id)
                }) else {
                    return;
                };
                match result {
                    CONN_SUCCESS => {
                        let cid = self.id();
                        let c = &mut self.chans[i];
                        c.remote = dcid;
                        c.state = State::Config;
                        c.pending_id = cid;
                        out.push(config_request(cid, dcid, c.in_mtu));
                    }
                    CONN_PENDING => {}
                    r => {
                        let c = self.chans.swap_remove(i);
                        ev.push(Ev::Closed {
                            local: c.local,
                            psm: c.psm,
                            refused: Some(r),
                        });
                    }
                }
            }
            CONFIGURATION_REQUEST => {
                let (Some(dcid), Some(flags)) = (w(0), w(2)) else {
                    return out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[]));
                };
                let Some(i) = self.chans.iter().position(|c| c.local == dcid) else {
                    return out.push(reject(id, REJECT_INVALID_CID, &cid_pair(dcid, 0)));
                };
                let remote = self.chans[i].remote;
                match parse_options(&d[4..]) {
                    Ok(o) => {
                        let c = &mut self.chans[i];
                        if let Some(mtu) = o.mtu {
                            c.out_mtu = mtu;
                        }
                        // A continued request (flags bit 0) is answered piece by piece; the
                        // channel is configured once the last piece is.
                        out.push(config_response(id, remote, flags & 1, CONF_SUCCESS, &[]));
                        if flags & 1 == 0 {
                            c.theirs_done = true;
                            self.maybe_open(i, ev);
                        }
                    }
                    Err(Refuse::Unacceptable(opts)) => {
                        out.push(config_response(id, remote, 0, CONF_UNACCEPTABLE, &opts))
                    }
                    Err(Refuse::Unknown(opts)) => {
                        out.push(config_response(id, remote, 0, CONF_UNKNOWN_OPTIONS, &opts))
                    }
                }
            }
            CONFIGURATION_RESPONSE => {
                let (Some(scid), Some(_flags), Some(result)) = (w(0), w(2), w(4)) else {
                    return;
                };
                let Some(i) = self.chans.iter().position(|c| c.local == scid) else {
                    return;
                };
                match result {
                    CONF_SUCCESS => {
                        self.chans[i].ours_done = true;
                        self.maybe_open(i, ev);
                    }
                    CONF_PENDING => {}
                    CONF_UNACCEPTABLE => {
                        // The peer wants other values: take its MTU if it named one we can
                        // live with, else give up.
                        let mtu = parse_options(d.get(6..).unwrap_or(&[]))
                            .ok()
                            .and_then(|o| o.mtu)
                            .filter(|&m| m >= MIN_MTU && m <= self.chans[i].in_mtu);
                        match mtu {
                            Some(m) => {
                                let cid = self.id();
                                let c = &mut self.chans[i];
                                c.in_mtu = m;
                                c.pending_id = cid;
                                out.push(config_request(cid, c.remote, m));
                            }
                            None => self.drop_chan(i, out, ev),
                        }
                    }
                    _ => self.drop_chan(i, out, ev),
                }
            }
            DISCONNECTION_REQUEST => {
                let (Some(dcid), Some(scid)) = (w(0), w(2)) else {
                    return out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[]));
                };
                let Some(i) = self
                    .chans
                    .iter()
                    .position(|c| c.local == dcid && c.remote == scid)
                else {
                    return out.push(reject(id, REJECT_INVALID_CID, &cid_pair(scid, dcid)));
                };
                out.push(command(DISCONNECTION_RESPONSE, id, &cid_pair(dcid, scid)));
                let c = self.chans.swap_remove(i);
                ev.push(Ev::Closed {
                    local: c.local,
                    psm: c.psm,
                    refused: None,
                });
            }
            DISCONNECTION_RESPONSE => {
                let Some(scid) = w(2) else { return };
                if let Some(i) = self
                    .chans
                    .iter()
                    .position(|c| c.local == scid && c.state == State::Closing)
                {
                    let c = self.chans.swap_remove(i);
                    ev.push(Ev::Closed {
                        local: c.local,
                        psm: c.psm,
                        refused: None,
                    });
                }
            }
            ECHO_REQUEST => out.push(command(ECHO_RESPONSE, id, &[])),
            INFORMATION_REQUEST => {
                let Some(t) = w(0) else {
                    return out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[]));
                };
                let mut r = Vec::with_capacity(12);
                r.extend_from_slice(&t.to_le_bytes());
                match t {
                    // Connectionless MTU.
                    1 => {
                        r.extend_from_slice(&0u16.to_le_bytes());
                        r.extend_from_slice(&DEFAULT_MTU.to_le_bytes());
                    }
                    // Extended features: fixed channels only.
                    2 => {
                        r.extend_from_slice(&0u16.to_le_bytes());
                        r.extend_from_slice(&0x0000_0080u32.to_le_bytes());
                    }
                    // Fixed channels: the signaling channel.
                    3 => {
                        r.extend_from_slice(&0u16.to_le_bytes());
                        r.extend_from_slice(&0x02u64.to_le_bytes());
                    }
                    _ => r.extend_from_slice(&1u16.to_le_bytes()),
                }
                out.push(command(INFORMATION_RESPONSE, id, &r));
            }
            COMMAND_REJECT => {
                // A reject of one of our requests: the channel it was about cannot go on.
                if let Some(i) = self.chans.iter().position(|c| c.pending_id == id) {
                    if self.chans[i].state == State::Closing {
                        let c = self.chans.swap_remove(i);
                        ev.push(Ev::Closed {
                            local: c.local,
                            psm: c.psm,
                            refused: None,
                        });
                    } else if self.chans[i].state != State::Open {
                        self.drop_chan(i, out, ev);
                    }
                }
            }
            INFORMATION_RESPONSE | ECHO_RESPONSE => {}
            _ => out.push(reject(id, REJECT_NOT_UNDERSTOOD, &[])),
        }
    }

    fn maybe_open(&mut self, i: usize, ev: &mut Vec<Ev>) {
        let c = &mut self.chans[i];
        if c.ours_done && c.theirs_done && c.state == State::Config {
            c.state = State::Open;
            ev.push(Ev::Opened {
                local: c.local,
                psm: c.psm,
            });
        }
    }

    /// Gives up on a channel being set up: disconnects it.
    fn drop_chan(&mut self, i: usize, out: &mut Vec<Vec<u8>>, ev: &mut Vec<Ev>) {
        let id = self.id();
        let c = self.chans.swap_remove(i);
        out.push(command(
            DISCONNECTION_REQUEST,
            id,
            &cid_pair(c.remote, c.local),
        ));
        ev.push(Ev::Closed {
            local: c.local,
            psm: c.psm,
            refused: Some(CONF_UNACCEPTABLE),
        });
    }
}

/// A signaling command: code, identifier, length, data.
pub fn command(code: u8, id: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + data.len());
    v.push(code);
    v.push(id);
    v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(data);
    v
}

fn cid_pair(a: u16, b: u16) -> [u8; 4] {
    let mut d = [0u8; 4];
    d[..2].copy_from_slice(&a.to_le_bytes());
    d[2..].copy_from_slice(&b.to_le_bytes());
    d
}

fn reject(id: u8, reason: u16, data: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(2 + data.len());
    d.extend_from_slice(&reason.to_le_bytes());
    d.extend_from_slice(data);
    command(COMMAND_REJECT, id, &d)
}

fn conn_response(id: u8, dcid: u16, scid: u16, result: u16) -> Vec<u8> {
    let mut d = [0u8; 8];
    d[..2].copy_from_slice(&dcid.to_le_bytes());
    d[2..4].copy_from_slice(&scid.to_le_bytes());
    d[4..6].copy_from_slice(&result.to_le_bytes());
    command(CONNECTION_RESPONSE, id, &d)
}

fn config_request(id: u8, dcid: u16, mtu: u16) -> Vec<u8> {
    let mut d = [0u8; 8];
    d[..2].copy_from_slice(&dcid.to_le_bytes());
    d[4] = OPT_MTU;
    d[5] = 2;
    d[6..8].copy_from_slice(&mtu.to_le_bytes());
    command(CONFIGURATION_REQUEST, id, &d)
}

fn config_response(id: u8, scid: u16, flags: u16, result: u16, opts: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(6 + opts.len());
    d.extend_from_slice(&scid.to_le_bytes());
    d.extend_from_slice(&flags.to_le_bytes());
    d.extend_from_slice(&result.to_le_bytes());
    d.extend_from_slice(opts);
    command(CONFIGURATION_RESPONSE, id, &d)
}

#[derive(Debug, Default)]
struct Options {
    mtu: Option<u16>,
}

enum Refuse {
    /// Values we cannot take: the options with values we can, to send back.
    Unacceptable(Vec<u8>),
    /// Options we do not know (not hints): their types.
    Unknown(Vec<u8>),
}

fn parse_options(mut o: &[u8]) -> Result<Options, Refuse> {
    let mut r = Options::default();
    let mut unknown = Vec::new();
    let mut bad = Vec::new();
    while o.len() >= 2 {
        let (t, len) = (o[0], o[1] as usize);
        let Some(v) = o.get(2..2 + len) else { break };
        match t & !OPT_HINT {
            OPT_MTU if len == 2 => {
                let m = u16::from_le_bytes([v[0], v[1]]);
                if m < MIN_MTU {
                    bad.extend_from_slice(&[OPT_MTU, 2]);
                    bad.extend_from_slice(&MIN_MTU.to_le_bytes());
                } else {
                    r.mtu = Some(m);
                }
            }
            OPT_FLUSH_TIMEOUT | OPT_QOS | OPT_FCS => {}
            // Retransmission and flow control: basic mode (0) only.
            OPT_RFC if len >= 1 => {
                if v[0] != 0 {
                    bad.extend_from_slice(&[OPT_RFC, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                }
            }
            _ if t & OPT_HINT != 0 => {}
            _ => unknown.push(t),
        }
        o = &o[2 + len..];
    }
    if !unknown.is_empty() {
        Err(Refuse::Unknown(unknown))
    } else if !bad.is_empty() {
        Err(Refuse::Unacceptable(bad))
    } else {
        Ok(r)
    }
}

/// The H4 packets of one L2CAP frame on `cid` of a classic link, cut to the controller's ACL
/// buffer size `acl_len`: each packet goes to `send` (the first as a start, the rest as
/// continuations). False if the frame is too large for L2CAP.
pub fn h4_fragments(
    handle: u16,
    cid: u16,
    payload: &[u8],
    acl_len: usize,
    mut send: impl FnMut(&[u8]) -> bool,
) -> bool {
    let total = 4 + payload.len();
    if total > u16::MAX as usize + 4 || acl_len == 0 {
        return false;
    }
    let mut pkt = Vec::with_capacity(5 + acl_len.min(total));
    let mut at = 0; // offset into the L2CAP frame (header included)
    let header = {
        let mut h = [0u8; 4];
        h[..2].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        h[2..].copy_from_slice(&cid.to_le_bytes());
        h
    };
    while at < total {
        let n = acl_len.min(total - at);
        let pb = if at == 0 {
            crate::l2cap::PB_FIRST_FLUSHABLE
        } else {
            crate::l2cap::PB_CONTINUATION
        };
        pkt.clear();
        pkt.push(crate::h4::ACL);
        pkt.extend_from_slice(&((handle & 0x0fff) | pb << 12).to_le_bytes());
        pkt.extend_from_slice(&(n as u16).to_le_bytes());
        for k in at..at + n {
            pkt.push(if k < 4 { header[k] } else { payload[k - 4] });
        }
        if !send(&pkt) {
            return false;
        }
        at += n;
    }
    true
}
