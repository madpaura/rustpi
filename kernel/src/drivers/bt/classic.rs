//! Classic (BR/EDR) links in the host: inquiry, paging and accepting, Secure Simple Pairing
//! (Just Works: we have neither display nor keyboard on the link's terms) with link keys kept
//! as bonds, encryption, L2CAP channels, our SDP server and a search of the device's audio
//! services.
//!
//! A child of [`super::host`] (it shares the host's state). A paired device is known by its
//! classic address ([`abi::ADDR_CLASSIC`]); its link key sits in the bond's key slot. Paired
//! headsets reconnect by calling us (we page-scan) and we page them once at start-up.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::{BtAddr, bt as abi};
use vibe_bt::chan::{self, Channels, Ev};
use vibe_bt::classic as hci;
use vibe_bt::event::{self, Event as HciEvent};
use vibe_bt::smp::Keys;
use vibe_bt::{BdAddr, cmd, sdp};

use super::{Bond, Conn, Connecting, Host, Reassembler, addr_of, bond};
use crate::time::Instant;
use crate::{info, warn};

/// Authentication, encryption and our service search must be done by then after a link is up.
const SETUP: Duration = Duration::from_secs(30);
/// Our MTU on classic channels.
const MTU: u16 = chan::DEFAULT_MTU;
/// Inquiry length: 8 x 1.28 s, restarted while a user scan lasts.
const INQUIRY_LENGTH: u8 = 8;
/// SDP answer size we ask for (it must fit our MTU with the PDU's header).
const SDP_MAX: u16 = MTU - 16;
/// What we look for on a device: audio sink (A2DP), hands-free (HFP).
const SEARCHES: [u16; 2] = [sdp::UUID_AUDIO_SINK, sdp::UUID_HANDSFREE];
/// Our SDP record handles.
const RECORD_A2DP: u32 = 0x0001_0001;
const RECORD_HFP: u32 = 0x0001_0002;

/// A classic link's own state (in its [`Conn`]).
pub(super) struct Link {
    pub chans: Channels,
    /// Our service search in progress.
    sdp: Option<Search>,
    /// What the device offers (from our search).
    pub services: Vec<sdp::Service>,
    /// Setup (authentication, encryption, search) must finish by then.
    pub deadline: Option<Instant>,
    /// Link key in use (authenticated) and encryption on.
    authenticated: bool,
    /// A link key arrived during this connection's pairing.
    key: Option<([u8; 16], u8)>,
    /// The device's class of device (from its connection request or our inquiry).
    class: u32,
    /// The A2DP stream, once the device has an audio sink.
    pub a2dp: Option<super::a2dp::Stream>,
    /// The hands-free connection (its microphone), once it has or offers one.
    pub hfp: Option<super::hfp::Hfp>,
    /// The link is in sniff mode (it sends only at its sniff anchors).
    sniff: bool,
    /// Sniff is not allowed on it now (audio streams), and we asked to leave it.
    streaming: bool,
}

impl Link {
    fn new(class: u32) -> Self {
        Self {
            chans: Channels::new(MTU),
            sdp: None,
            services: Vec::new(),
            deadline: Some(Instant::now() + SETUP),
            authenticated: false,
            key: None,
            class,
            a2dp: None,
            hfp: None,
            sniff: false,
            streaming: false,
        }
    }
}

/// Our SDP client: the channel, the searches left, the transaction, and the answer so far.
struct Search {
    local: u16,
    left: Vec<u16>,
    tid: u16,
    acc: Vec<u8>,
}

/// The classic form of an address.
pub(super) fn classic_addr(a: BdAddr) -> BtAddr {
    BtAddr {
        addr: a.0,
        addr_type: abi::ADDR_CLASSIC,
        _pad: 0,
    }
}

fn is_classic(a: &BtAddr) -> bool {
    a.addr_type == abi::ADDR_CLASSIC
}

/// Our SDP records.
fn server() -> sdp::Server {
    sdp::Server {
        records: alloc::vec![
            sdp::a2dp_source_record(RECORD_A2DP),
            sdp::hfp_ag_record(RECORD_HFP, super::hfp::CHANNEL, vibe_bt::hfp::SDP_FEATURES),
        ],
    }
}

impl Host {
    // ---- discovery ----

    /// Runs inquiry while a user scan lasts and nothing is being connected.
    pub(super) fn update_inquiry(&mut self) {
        let want = self.user_scan_until.is_some() && self.connecting.is_none();
        if want && !self.inquiring {
            match self
                .hci
                .command(cmd::INQUIRY, &cmd::inquiry(INQUIRY_LENGTH))
            {
                Ok(_) => self.inquiring = true,
                Err(e) => warn!("bt: starting an inquiry: {}", e),
            }
        } else if !want && self.inquiring {
            let _ = self.hci.command(cmd::INQUIRY_CANCEL, &[]);
            self.inquiring = false;
        }
    }

    /// Sniff mode off while audio streams, allowed again when it stops. A link in sniff sends
    /// only at its anchors (every few hundred ms): the controller's buffers drain slowly, its
    /// "packets done" reports stop for that long and the sound stalls. Headphones ask for
    /// sniff when a link is idle (a stream set up and not yet playing), so the policy alone
    /// is not enough: a link already in sniff is asked to leave it, as Linux does when it
    /// has data to send.
    pub(super) fn set_streaming(&mut self, handle: u16, l: &mut Link, on: bool) {
        if l.streaming != on {
            l.streaming = on;
            let policy = if on {
                hci::POLICY_ROLE_SWITCH
            } else {
                hci::POLICY_ROLE_SWITCH | hci::POLICY_SNIFF
            };
            if let Err(e) = self
                .hci
                .command(hci::WRITE_LINK_POLICY, &hci::link_policy(handle, policy))
            {
                warn!("bt: link {:#x}: link policy: {}", handle, e);
            }
            if on && l.sniff {
                info!("bt: link {:#x}: leaving sniff mode for audio", handle);
                if let Err(e) = self
                    .hci
                    .command(hci::EXIT_SNIFF_MODE, &hci::handle_param(handle))
                {
                    warn!("bt: link {:#x}: exit sniff mode: {}", handle, e);
                }
            }
        }
    }

    // ---- connecting ----

    /// Pages `a` (a classic address) to pair with it (`user`) or to reconnect a paired one.
    pub(super) fn classic_connect(&mut self, a: BtAddr, user: bool) -> bool {
        if self.connecting.is_some() {
            return false;
        }
        if self.inquiring {
            let _ = self.hci.command(cmd::INQUIRY_CANCEL, &[]);
            self.inquiring = false;
        }
        let (psrm, offset) = self
            .seen
            .iter()
            .find(|s| s.addr.addr == a.addr)
            .and_then(|s| s.paging)
            .unwrap_or((1, 0));
        let p = hci::create_connection(BdAddr(a.addr), psrm, offset);
        if let Err(e) = self.hci.command(hci::CREATE_CONNECTION, &p) {
            warn!("bt: paging {}: {}", addr_of(&a), e);
            return false;
        }
        self.connecting = Some(Connecting {
            addr: a,
            // The page timeout (5.12 s) ends a failed attempt by itself; this is a backstop.
            deadline: Instant::now() + Duration::from_secs(8),
            user,
            cancelled: false,
        });
        true
    }

    /// Cancels a page in progress (the controller then reports it failed).
    pub(super) fn classic_cancel(&mut self, a: &BtAddr) -> bool {
        self.hci
            .command(hci::CREATE_CONNECTION_CANCEL, &a.addr)
            .is_ok()
    }

    /// Pages the next paired classic device waiting for it (start-up), when nothing else is
    /// being connected.
    pub(super) fn reconnect_next(&mut self) {
        if self.connecting.is_some() || self.user_scan_until.is_some() {
            return;
        }
        while let Some(a) = self.reconnect.pop() {
            let up = self.conns.iter().any(|c| c.peer.addr == a.addr);
            if !up && self.bond_for(&a).is_some() {
                info!("bt: calling {}", addr_of(&a));
                self.classic_connect(a, false);
                return;
            }
        }
    }

    // ---- events ----

    /// Handles a classic event; false if it is not one.
    pub(super) fn classic_event(&mut self, e: &HciEvent<'_>) -> bool {
        let p = e.params;
        match e.code {
            event::INQUIRY_RESULT | event::INQUIRY_RESULT_RSSI | event::EXTENDED_INQUIRY_RESULT => {
                for d in e.discoveries() {
                    self.advertised(&d);
                }
            }
            event::INQUIRY_COMPLETE => {
                // Run again while the user scan lasts (`update_inquiry`).
                self.inquiring = false;
            }
            hci::CONNECTION_REQUEST => {
                if let Some((a, class, link)) = hci::connection_request(p) {
                    self.connection_request(a, class, link);
                }
            }
            hci::CONNECTION_COMPLETE => {
                if let Some(c) = hci::connection_complete(p)
                    && c.link == hci::LINK_ACL
                {
                    self.classic_connected(c.status, c.handle, c.addr);
                }
            }
            hci::LINK_KEY_REQUEST => {
                if let Some(a) = hci::address(p) {
                    let key = self
                        .bond_for(&classic_addr(a))
                        .and_then(|i| self.bonds[i].keys.ltk)
                        .filter(|_| !self.pairing_with(&a));
                    let _ = match key {
                        Some(k) => self
                            .hci
                            .command(hci::LINK_KEY_REQUEST_REPLY, &hci::link_key_reply(a, &k)),
                        None => self
                            .hci
                            .command(hci::LINK_KEY_REQUEST_NEGATIVE_REPLY, &a.0),
                    };
                }
            }
            hci::IO_CAPABILITY_REQUEST => {
                if let Some(a) = hci::address(p) {
                    if self.pairing_with(&a) {
                        let _ = self.hci.command(
                            hci::IO_CAPABILITY_REQUEST_REPLY,
                            &hci::io_capability_reply(a),
                        );
                    } else {
                        // Pairing is started here, never by a device on its own.
                        let mut r = [0u8; 7];
                        r[..6].copy_from_slice(&a.0);
                        r[6] = 0x18; // pairing not allowed
                        let _ = self
                            .hci
                            .command(hci::IO_CAPABILITY_REQUEST_NEGATIVE_REPLY, &r);
                    }
                }
            }
            hci::IO_CAPABILITY_RESPONSE => {
                if let Some((a, io, _, auth)) = hci::io_capability_response(p) {
                    crate::debug!("bt: {}: IO capability {}, authentication {:#x}", a, io, auth);
                }
            }
            hci::USER_CONFIRMATION_REQUEST => {
                if let Some((a, _)) = hci::user_confirmation(p) {
                    let op = if self.pairing_with(&a) {
                        hci::USER_CONFIRMATION_REQUEST_REPLY
                    } else {
                        hci::USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY
                    };
                    let _ = self.hci.command(op, &a.0);
                }
            }
            hci::USER_PASSKEY_REQUEST => {
                if let Some(a) = hci::address(p) {
                    let _ = self
                        .hci
                        .command(hci::USER_PASSKEY_REQUEST_NEGATIVE_REPLY, &a.0);
                }
            }
            hci::PIN_CODE_REQUEST => {
                // Legacy pairing (devices older than Bluetooth 2.1): headsets use 0000.
                if let Some(a) = hci::address(p) {
                    if self.pairing_with(&a) {
                        let mut r = [0u8; 23];
                        r[..6].copy_from_slice(&a.0);
                        r[6] = 4;
                        r[7..11].copy_from_slice(b"0000");
                        let _ = self.hci.command(hci::PIN_CODE_REQUEST_REPLY, &r);
                    } else {
                        let _ = self
                            .hci
                            .command(hci::PIN_CODE_REQUEST_NEGATIVE_REPLY, &a.0);
                    }
                }
            }
            hci::SIMPLE_PAIRING_COMPLETE => {
                if let Some((st, a)) = hci::simple_pairing_complete(p)
                    && st != 0
                    && self.pairing_with(&a)
                {
                    info!("bt: pairing with {} failed ({})", a, event::status_name(st));
                    self.pair_failed(abi::REASON_REFUSED);
                }
            }
            hci::LINK_KEY_NOTIFICATION => {
                if let Some((a, key, kind)) = hci::link_key_notification(p)
                    && let Some(c) = self
                        .conns
                        .iter_mut()
                        .find(|c| c.peer.addr == a.0 && c.classic.is_some())
                    && let Some(l) = c.classic.as_mut()
                {
                    l.key = Some((key, kind));
                }
            }
            hci::AUTHENTICATION_COMPLETE => {
                if let Some((st, h)) = hci::status_handle(p) {
                    self.authenticated(h, st);
                }
            }
            hci::ROLE_CHANGE => {
                if let Some((st, a, role)) = hci::role_change(p)
                    && st == 0
                {
                    crate::debug!(
                        "bt: {}: we are now {}",
                        a,
                        if role == 0 { "central" } else { "peripheral" }
                    );
                }
            }
            hci::MODE_CHANGE => {
                if let Some((st, h, mode, interval)) = hci::mode_change(p)
                    && st == 0
                {
                    let (mut audio, mut leave) = (false, false);
                    if let Some(l) = self
                        .conns
                        .iter_mut()
                        .find(|c| c.handle == h)
                        .and_then(|c| c.classic.as_mut())
                    {
                        l.sniff = mode == 2;
                        audio = l.a2dp.is_some();
                        // Asked for before our policy reached the controller.
                        leave = l.sniff && l.streaming;
                    }
                    let text = if mode == 2 { "sniff" } else { "active" };
                    if audio {
                        info!("bt: link {:#x}: {} ({} us)", h, text, interval as u32 * 625);
                    } else {
                        crate::debug!("bt: link {:#x}: {} ({} us)", h, text, interval as u32 * 625);
                    }
                    if leave
                        && let Err(e) = self
                            .hci
                            .command(hci::EXIT_SNIFF_MODE, &hci::handle_param(h))
                    {
                        warn!("bt: link {:#x}: exit sniff mode: {}", h, e);
                    }
                }
            }
            hci::SYNC_CONNECTION_COMPLETE => {
                if let Some(s) = hci::sync_complete(p) {
                    self.voice_connected(&s);
                }
            }
            0x2d /* Synchronous Connection Changed */ => {}
            _ => return false,
        }
        true
    }

    /// Whether a user asked to pair with `a` and it is under way.
    fn pairing_with(&self, a: &BdAddr) -> bool {
        self.pair_addr.addr == a.0
            && matches!(
                self.pair_phase,
                abi::PAIR_CONNECTING | abi::PAIR_PAIRING
            )
    }

    fn connection_request(&mut self, a: BdAddr, class: u32, link: u8) {
        let ca = classic_addr(a);
        if link != hci::LINK_ACL {
            // Voice links are ours to open, when a program wants the microphone.
            let mut r = [0u8; 7];
            r[..6].copy_from_slice(&a.0);
            r[6] = 0x0d; // limited resources
            let _ = self.hci.command(hci::REJECT_SYNCHRONOUS_CONNECTION, &r);
            return;
        }
        let known = self.bond_for(&ca).is_some() || self.pairing_with(&a);
        if !known {
            info!("bt: {} wants to connect: not paired, refused", a);
            let _ = self.hci.command(
                hci::REJECT_CONNECTION_REQUEST,
                &hci::reject_connection(a, 0x0f),
            );
            return;
        }
        self.incoming_class = Some((a, class));
        // We stay where we are if the device insists; asking to be central keeps several
        // headsets and the LE devices on one schedule.
        let _ = self.hci.command(
            hci::ACCEPT_CONNECTION_REQUEST,
            &hci::accept_connection(a, 0),
        );
    }

    fn classic_connected(&mut self, status: u8, handle: u16, a: BdAddr) {
        let ca = classic_addr(a);
        let ours = self
            .connecting
            .as_ref()
            .is_some_and(|c| c.addr.addr == a.0);
        let c = if ours { self.connecting.take() } else { None };
        let user = c.as_ref().is_some_and(|c| c.user);
        if status != 0 {
            if user {
                info!("bt: could not reach {} ({})", a, event::status_name(status));
                self.pair_failed(abi::REASON_TIMEOUT);
            }
            return;
        }
        self.hci.set_classic(handle);
        let _ = self.hci.command(
            hci::WRITE_LINK_POLICY,
            &hci::link_policy(handle, hci::POLICY_ROLE_SWITCH | hci::POLICY_SNIFF),
        );
        let class = self
            .incoming_class
            .take()
            .filter(|(x, _)| *x == a)
            .map(|(_, c)| c)
            .or_else(|| {
                self.seen
                    .iter()
                    .find(|s| s.addr.addr == a.0)
                    .and_then(|s| s.class)
            })
            .unwrap_or(0);
        let bond = self.bond_for(&ca);
        info!(
            "bt: connected to {}{}",
            a,
            bond.map(|i| alloc::format!(" ({})", self.bonds[i].name))
                .unwrap_or_default()
        );
        let pairing = user || self.pairing_with(&a);
        if pairing {
            self.pair_phase = abi::PAIR_PAIRING;
        }
        self.conns.push(Conn {
            handle,
            peer: ca,
            bond: bond.map(|i| self.bonds[i].addr),
            user: pairing,
            encrypted: false,
            reasm: Reassembler::new(),
            pairing: None,
            gatt: None,
            att_deadline: None,
            hid: Vec::new(),
            acl_in: 0,
            last_att: 0,
            classic: Some(Box::new(Link::new(class))),
        });
        // Authenticate (a stored key, or pairing), then encrypt.
        if let Err(e) = self
            .hci
            .command(hci::AUTHENTICATION_REQUESTED, &hci::handle(handle))
        {
            warn!("bt: authenticating {}: {}", a, e);
            self.disconnect(handle);
        }
    }

    fn authenticated(&mut self, handle: u16, status: u8) {
        let Some(i) = self.conns.iter().position(|c| c.handle == handle) else {
            return;
        };
        if status != 0 {
            let c = &self.conns[i];
            let (peer, bond, user) = (c.peer, c.bond, c.user);
            if user {
                info!(
                    "bt: pairing with {} failed ({})",
                    addr_of(&peer),
                    event::status_name(status)
                );
                self.pair_failed(abi::REASON_REFUSED);
            } else if let Some(b) = bond {
                info!(
                    "bt: {} refused our saved key ({}): pair it again",
                    addr_of(&peer),
                    event::status_name(status)
                );
                self.set_backoff(b, Duration::from_secs(60));
            }
            self.disconnect(handle);
            return;
        }
        // A new key from this pairing: the bond.
        let new_key = self.conns[i].classic.as_mut().and_then(|l| l.key.take());
        if let Some((key, kind)) = new_key {
            self.save_classic_bond(i, key, kind);
        }
        if let Some(l) = self.conns[i].classic.as_mut() {
            l.authenticated = true;
        }
        // A device may start encryption itself (our request is then refused): its Encryption
        // Change comes either way, and the setup deadline ends a link that never gets there.
        if let Err(e) = self
            .hci
            .command(hci::SET_CONNECTION_ENCRYPTION, &hci::set_encryption(handle, true))
        {
            warn!("bt: asking for encryption: {} (waiting for the device's)", e);
        }
    }

    fn save_classic_bond(&mut self, i: usize, key: [u8; 16], key_type: u8) {
        let peer = self.conns[i].peer;
        let seen = self.seen.iter().find(|s| s.addr.addr == peer.addr);
        let name = seen
            .and_then(|s| s.name.clone())
            .unwrap_or_else(|| alloc::format!("{}", addr_of(&peer)));
        let class = self.conns[i].classic.as_ref().map_or(0, |l| l.class);
        let kind = super::kind_code(event::class_name(class)).max(seen.map_or(0, |s| s.kind));
        self.bonds.retain(|b| b.addr.addr != peer.addr);
        if self.bonds.len() >= abi::MAX_PAIRED {
            self.bonds.remove(0);
        }
        self.bonds.push(Bond {
            addr: peer,
            keys: Keys {
                ltk: Some(key),
                ediv: key_type as u16,
                identity: Some((abi::ADDR_CLASSIC, peer.addr)),
                master: true,
                ..Keys::default()
            },
            kind,
            name: name.clone(),
        });
        bond::save(&self.bonds);
        self.conns[i].bond = Some(peer);
        info!("bt: paired with {} ({}, key type {})", name, addr_of(&peer), key_type);
    }

    /// Encryption on a classic link changed: once on, our service search starts.
    pub(super) fn classic_encrypted(&mut self, c: &mut Conn, status: u8, on: bool) {
        let ok = status == 0 && on;
        c.encrypted = ok;
        if !ok {
            warn!(
                "bt: {}: encryption {} ({})",
                addr_of(&c.peer),
                if on { "failed" } else { "turned off" },
                event::status_name(status)
            );
            if c.user {
                self.pair_failed(abi::REASON_REFUSED);
            }
            self.disconnect(c.handle);
            return;
        }
        if c.user {
            self.pair_phase = abi::PAIR_DISCOVERING;
        }
        let Some(l) = c.classic.as_mut() else { return };
        if l.sdp.is_none() && l.services.is_empty() {
            let (local, req) = l.chans.open(chan::PSM_SDP);
            l.sdp = Some(Search {
                local,
                left: SEARCHES.to_vec(),
                tid: 0,
                acc: Vec::new(),
            });
            self.hci
                .send_l2cap_classic(c.handle, chan::CID_SIGNALING, &req);
        }
    }

    // ---- data ----

    /// An L2CAP frame on a classic link.
    pub(super) fn classic_frame(&mut self, c: &mut Conn, cid: u16, payload: &[u8]) {
        if cid == chan::CID_SIGNALING {
            let (mut out, mut ev) = (Vec::new(), Vec::new());
            let encrypted = c.encrypted;
            if let Some(l) = c.classic.as_mut() {
                // SDP is open to anyone connected; audio needs the encrypted link.
                l.chans.signal(
                    payload,
                    |psm| {
                        psm == chan::PSM_SDP
                            || (encrypted && matches!(psm, chan::PSM_AVDTP | chan::PSM_RFCOMM))
                    },
                    &mut out,
                    &mut ev,
                );
            }
            for p in out {
                self.hci
                    .send_l2cap_classic(c.handle, chan::CID_SIGNALING, &p);
            }
            for e in ev {
                self.channel_event(c, e);
            }
            return;
        }
        let Some(ch) = c.classic.as_ref().and_then(|l| l.chans.get(cid)).copied() else {
            return;
        };
        if ch.state != chan::State::Open {
            return;
        }
        match ch.psm {
            chan::PSM_SDP if ch.initiator => self.search_answer(c, payload),
            chan::PSM_SDP => {
                let rsp = server().respond(payload, ch.out_mtu);
                self.hci.send_l2cap_classic(c.handle, ch.remote, &rsp);
            }
            // Signaling (media from a sink: none expected).
            chan::PSM_AVDTP => self.a2dp_signal(c, cid, payload),
            chan::PSM_RFCOMM => self.hfp_frame(c, cid, payload),
            _ => {}
        }
    }

    fn channel_event(&mut self, c: &mut Conn, e: Ev) {
        match e {
            Ev::Opened { local, psm } => {
                crate::debug!("bt: {}: channel {:#x} (PSM {:#x}) open", addr_of(&c.peer), local, psm);
                let initiator = c
                    .classic
                    .as_ref()
                    .and_then(|l| l.chans.get(local))
                    .is_some_and(|ch| ch.initiator);
                match psm {
                    chan::PSM_SDP if initiator => self.next_search(c),
                    chan::PSM_AVDTP => self.a2dp_opened(c, local, initiator),
                    chan::PSM_RFCOMM => self.hfp_opened(c, local, initiator),
                    _ => {}
                }
            }
            Ev::Closed { local, psm, refused } => {
                if psm == chan::PSM_AVDTP {
                    self.a2dp_closed(c, local);
                }
                if psm == chan::PSM_RFCOMM {
                    self.hfp_closed(c, local);
                }
                if let Some(r) = refused {
                    info!(
                        "bt: {}: channel to PSM {:#x} refused ({:#x})",
                        addr_of(&c.peer),
                        psm,
                        r
                    );
                }
                let ours = c
                    .classic
                    .as_ref()
                    .and_then(|l| l.sdp.as_ref())
                    .is_some_and(|s| s.local == local);
                if ours {
                    // The search ended early: what we have is what there is.
                    if let Some(l) = c.classic.as_mut() {
                        l.sdp = None;
                    }
                    self.services_found(c);
                }
            }
        }
    }

    /// Sends the next search on our SDP channel, or closes it when none is left.
    fn next_search(&mut self, c: &mut Conn) {
        let Some(l) = c.classic.as_mut() else { return };
        let Some(s) = l.sdp.as_mut() else { return };
        let Some(ch) = l.chans.get(s.local).copied() else {
            return;
        };
        match s.left.first() {
            Some(&uuid) => {
                s.tid = s.tid.wrapping_add(1);
                s.acc.clear();
                let req = sdp::search_attribute_request(s.tid, uuid, SDP_MAX, &[]);
                self.hci.send_l2cap_classic(c.handle, ch.remote, &req);
            }
            None => {
                let local = s.local;
                l.sdp = None;
                if let Some(d) = l.chans.close(local) {
                    self.hci
                        .send_l2cap_classic(c.handle, chan::CID_SIGNALING, &d);
                }
                self.services_found(c);
            }
        }
    }

    /// An answer on our SDP channel: collected until complete, continued otherwise.
    fn search_answer(&mut self, c: &mut Conn, pdu: &[u8]) {
        let Some(l) = c.classic.as_mut() else { return };
        let Some(s) = l.sdp.as_mut() else { return };
        let Some(remote) = l.chans.get(s.local).map(|ch| ch.remote) else {
            return;
        };
        let done = match sdp::parse_pdu(pdu) {
            Some((sdp::SEARCH_ATTRIBUTE_RESPONSE, tid, p)) if tid == s.tid => {
                match sdp::search_attribute_response(p) {
                    Some((part, cont)) if s.acc.len() + part.len() <= 8192 => {
                        s.acc.extend_from_slice(part);
                        if cont.is_empty() {
                            true
                        } else {
                            s.tid = s.tid.wrapping_add(1);
                            let uuid = s.left[0];
                            let req = sdp::search_attribute_request(s.tid, uuid, SDP_MAX, cont);
                            self.hci.send_l2cap_classic(c.handle, remote, &req);
                            false
                        }
                    }
                    _ => {
                        s.acc.clear();
                        true
                    }
                }
            }
            // An error answer (or garbage): this search found nothing.
            Some((_, tid, _)) if tid == s.tid => {
                s.acc.clear();
                true
            }
            _ => false,
        };
        if done {
            let found = sdp::services(&s.acc);
            s.left.remove(0);
            l.services.extend(found);
            self.next_search(c);
        }
    }

    /// Our search is over: the link is set up. A pairing is done.
    fn services_found(&mut self, c: &mut Conn) {
        let Some(l) = c.classic.as_mut() else { return };
        l.deadline = None;
        let names: Vec<&str> = l
            .services
            .iter()
            .map(|s| {
                let u = s.class;
                if u == sdp::uuid16(sdp::UUID_AUDIO_SINK) {
                    "audio sink (A2DP)"
                } else if u == sdp::uuid16(sdp::UUID_HANDSFREE) {
                    "hands-free (HFP)"
                } else {
                    "other"
                }
            })
            .collect();
        info!(
            "bt: {} offers: {}",
            addr_of(&c.peer),
            if names.is_empty() {
                alloc::string::String::from("no audio service")
            } else {
                names.join(", ")
            }
        );
        let sink = l
            .services
            .iter()
            .find(|s| s.class == sdp::uuid16(sdp::UUID_AUDIO_SINK))
            .copied();
        let hands_free = l
            .services
            .iter()
            .find(|s| s.class == sdp::uuid16(sdp::UUID_HANDSFREE))
            .and_then(|s| s.rfcomm);
        let audio = !l.services.is_empty();
        if audio
            && let Some(b) = self.bonds.iter_mut().find(|b| Some(b.addr) == c.bond)
            && b.kind != abi::KIND_AUDIO
        {
            b.kind = abi::KIND_AUDIO;
            bond::save(&self.bonds);
        }
        if c.user {
            self.pair_phase = abi::PAIR_DONE;
            c.user = false;
        }
        if let Some(s) = sink {
            self.a2dp_found(c, s.version.unwrap_or(0x0102));
        }
        if let Some(ch) = hands_free {
            self.hfp_found(c, ch);
        }
    }

    // ---- timers ----

    /// Links whose setup did not finish in time are dropped.
    pub(super) fn classic_timers(&mut self, now: Instant) {
        let late: Vec<u16> = self
            .conns
            .iter()
            .filter(|c| {
                c.classic
                    .as_ref()
                    .and_then(|l| l.deadline)
                    .is_some_and(|t| now >= t)
            })
            .map(|c| c.handle)
            .collect();
        for h in late {
            if let Some(c) = self.conns.iter_mut().find(|c| c.handle == h) {
                warn!(
                    "bt: {}: setup not finished in {} s (authenticated {}, encrypted {})",
                    addr_of(&c.peer),
                    SETUP.as_secs(),
                    c.classic.as_ref().is_some_and(|l| l.authenticated),
                    c.encrypted
                );
                if let Some(l) = c.classic.as_mut() {
                    l.deadline = None;
                }
                if c.user {
                    c.user = false;
                    self.pair_failed(abi::REASON_TIMEOUT);
                }
            }
            self.disconnect(h);
        }
    }

    pub(super) fn classic_deadline(&self) -> Option<Instant> {
        self.conns
            .iter()
            .filter_map(|c| c.classic.as_ref().and_then(|l| l.deadline))
            .min()
    }

    /// The paired classic devices to call at start-up.
    pub(super) fn classic_bonds(bonds: &[Bond]) -> Vec<BtAddr> {
        bonds.iter().map(|b| b.addr).filter(is_classic).collect()
    }
}
