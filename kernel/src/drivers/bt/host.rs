//! The Bluetooth host above HCI, as an LE central: scanning, connections, legacy pairing with
//! bonding (SMP), HID over GATT, input into the kernel input stream, and reconnecting paired
//! devices when they advertise again. Classic (BR/EDR) links, for audio devices: [`classic`].
//!
//! One thread, one loop: requests from the `BT` system call, then the packets that arrived,
//! then timers; then a snapshot for the system call. Everything a connection does is driven by
//! what arrives (no polling): a scan runs while a user asked for one or a paired device is not
//! connected (it advertises when it wants us back: a key press, a mouse move).

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::{BtAddr, BtDevice, BtStatus, bt as abi};
use vibe_bt::event::{self, Discovery as Seen, Event as HciEvent};
use vibe_bt::gatt::{Discovery, HidService, Next};
use vibe_bt::l2cap::{self, Acl, Reassembler};
use vibe_bt::{BdAddr, att, cmd, h4, smp};
use vibe_usb::hid::{Decoder, Event as HidEvent, ReportDescriptor, Role};

use super::bond::{self, Bond};

#[path = "classic.rs"]
mod classic;
#[path = "a2dp.rs"]
mod a2dp;
#[path = "hfp.rs"]
mod hfp;
use super::hci::{Hci, Packet};
use super::{Request, SHARED};
use crate::drivers::input::{self, DeviceKind, InputDeviceInfo, InputEvent};
use crate::time::{self, Instant};
use crate::{info, warn};

/// How long a scan asked for by a user lasts.
const USER_SCAN: Duration = Duration::from_secs(30);
/// Connection attempts: to pair, and to a paired device that advertised.
const CONNECT_USER: Duration = Duration::from_secs(10);
const CONNECT_AUTO: Duration = Duration::from_secs(5);
/// SMP's and ATT's transaction timeout.
const TRANSACTION: Duration = Duration::from_secs(30);
/// Our own service discovery: a HID device answers in well under a second, and a link whose
/// answers stopped (seen once in a while on the first link after boot) is better dropped and
/// made again (it reconnects in about 2 s) than waited on for ATT's full 30 s.
const DISCOVERY_ANSWER: Duration = Duration::from_secs(5);
/// Devices seen by a scan, kept for the list.
const MAX_SEEN: usize = 32;
const BUS_BLUETOOTH: u16 = 0x05;
/// Events published at once.
const BATCH: usize = 32;

const LE_CONNECTION_COMPLETE: u8 = 0x01;
const LE_CONNECTION_UPDATE_COMPLETE: u8 = 0x03;
const DISCONNECTION_COMPLETE: u8 = 0x05;
const ENCRYPTION_CHANGE: u8 = 0x08;
const ENCRYPTION_KEY_REFRESH: u8 = 0x30;
const LE_CREATE_CONNECTION: u16 = cmd::opcode(0x08, 0x000d);
const LE_CREATE_CONNECTION_CANCEL: u16 = cmd::opcode(0x08, 0x000e);
const LE_CONNECTION_UPDATE: u16 = cmd::opcode(0x08, 0x0013);
const LE_START_ENCRYPTION: u16 = cmd::opcode(0x08, 0x0019);
const DISCONNECT: u16 = cmd::opcode(0x01, 0x0006);

/// A pairing in progress (this host initiates, legacy pairing).
struct Pairing {
    preq: [u8; 7],
    pres: Option<[u8; 7]>,
    tk: [u8; 16],
    mrand: [u8; 16],
    sconfirm: Option<[u8; 16]>,
    /// Keys the device will distribute (agreed in the exchange).
    dist: u8,
    keys: smp::Keys,
    /// The short-term key is in use (encryption started with it).
    stk: bool,
    deadline: Instant,
}

/// A HID service in use on a connection.
struct Hid {
    desc: ReportDescriptor,
    decoder: Decoder,
    inputs: Vec<(u16, u8)>,
    id: u8,
    kind: DeviceKind,
}

struct Conn {
    handle: u16,
    /// The address it connected with.
    peer: BtAddr,
    /// The bond it belongs to (its identity address), once known.
    bond: Option<BtAddr>,
    /// Connected to pair (asked by a user).
    user: bool,
    encrypted: bool,
    reasm: Reassembler,
    pairing: Option<Pairing>,
    gatt: Option<Discovery>,
    /// An ATT request is outstanding until then.
    att_deadline: Option<Instant>,
    hid: Vec<Hid>,
    /// ACL packets received on this link, and the opcode of our last ATT request
    /// (diagnostics).
    acl_in: u32,
    last_att: u8,
    /// A classic link's state (`None`: an LE link).
    classic: Option<alloc::boxed::Box<classic::Link>>,
}

struct SeenDevice {
    addr: BtAddr,
    name: Option<String>,
    kind: u8,
    rssi: i8,
    /// Classic: class of device, and page scan mode and clock offset for paging it.
    class: Option<u32>,
    paging: Option<(u8, u16)>,
    /// LE: a public address whose adverts say it does classic too and is no input device
    /// (earbuds, speakers): it is paired on its classic side, where audio is.
    classic_too: bool,
}

struct Connecting {
    addr: BtAddr,
    deadline: Instant,
    user: bool,
    cancelled: bool,
}

pub struct Host {
    hci: Hci,
    bonds: Vec<Bond>,
    seen: Vec<SeenDevice>,
    conns: Vec<Conn>,
    /// The LE scan as the controller runs it now.
    scanning: bool,
    user_scan_until: Option<Instant>,
    connecting: Option<Connecting>,
    /// The last pairing asked for.
    pair_addr: BtAddr,
    pair_phase: u8,
    pair_reason: u32,
    passkey: u32,
    /// Paired devices not to reconnect before then (a failed attempt).
    backoff: Vec<(BtAddr, Instant)>,
    /// Input device ids by (identity, service index): reconnections keep their device.
    input_ids: Vec<(BtAddr, usize, u8)>,
    /// A classic inquiry is running.
    inquiring: bool,
    /// Paired classic devices still to call (start-up).
    reconnect: Vec<BtAddr>,
    /// The class of device of the connection request just accepted.
    incoming_class: Option<(BdAddr, u32)>,
    /// When the audio streams next need the thread.
    audio_next: Option<Instant>,
}

fn aes(key: &[u8; 16], block: &mut [u8; 16]) {
    vibe_crypto::cipher::aes::Aes128::new(key).encrypt_block(block)
}

fn addr_of(a: &BtAddr) -> BdAddr {
    BdAddr(a.addr)
}

fn bt_addr(addr_type: u8, a: [u8; 6]) -> BtAddr {
    BtAddr {
        addr: a,
        addr_type,
        _pad: 0,
    }
}

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut b = [0u8; N];
    crate::random::fill(&mut b).ok()?;
    Some(b)
}

/// `bt::KIND_*` from what a device says it is.
fn kind_code(k: Option<&str>) -> u8 {
    match k {
        None => abi::KIND_UNKNOWN,
        Some("keyboard") => abi::KIND_KEYBOARD,
        Some("mouse") => abi::KIND_MOUSE,
        Some("input device" | "joystick" | "gamepad" | "remote control" | "keyboard+mouse") => {
            abi::KIND_INPUT
        }
        Some("phone") => abi::KIND_PHONE,
        Some("computer") => abi::KIND_COMPUTER,
        Some("speaker" | "headphones" | "audio/video" | "media player") => abi::KIND_AUDIO,
        Some(_) => abi::KIND_OTHER,
    }
}

impl Host {
    pub fn new(hci: Hci) -> Self {
        let bonds = bond::load();
        Self {
            hci,
            reconnect: Self::classic_bonds(&bonds),
            inquiring: false,
            incoming_class: None,
            audio_next: None,
            bonds,
            seen: Vec::new(),
            conns: Vec::new(),
            scanning: false,
            user_scan_until: None,
            connecting: None,
            pair_addr: BtAddr::default(),
            pair_phase: abi::PAIR_IDLE,
            pair_reason: abi::REASON_NONE,
            passkey: 0,
            backoff: Vec::new(),
            input_ids: Vec::new(),
        }
    }

    pub fn run(mut self) -> ! {
        loop {
            while let Some(r) = SHARED.get().and_then(|s| s.take_request()) {
                self.request(r);
            }
            while let Some(p) = self.hci.inbox.pop_front() {
                self.packet(p);
            }
            self.timers();
            // The microphone first: whether music may play depends on it.
            self.audio_next = [self.hfp_all(), self.a2dp_all()].into_iter().flatten().min();
            self.update_scan();
            self.update_inquiry();
            self.reconnect_next();
            self.publish();
            let deadline = self.next_deadline();
            self.hci.poll(deadline);
        }
    }

    // ---- requests ----

    fn request(&mut self, r: Request) {
        // A dual-mode device found by its LE adverts: pair its classic side (A2DP lives there;
        // over LE only input devices are used).
        let r = match r {
            Request::Pair(a)
                if a.addr_type == 0
                    && self
                        .seen
                        .iter()
                        .any(|s| s.addr == a && s.classic_too) =>
            {
                info!(
                    "bt: {} also does classic Bluetooth (no input service): pairing there",
                    addr_of(&a)
                );
                Request::Pair(classic::classic_addr(BdAddr(a.addr)))
            }
            r => r,
        };
        match r {
            Request::Scan(on) => {
                self.user_scan_until = on.then(|| Instant::now() + USER_SCAN);
                if on {
                    self.seen.clear();
                    // Restart, so the duplicate filter reports everything again.
                    self.set_scan(false);
                }
            }
            Request::Pair(a) if a.addr_type == abi::ADDR_CLASSIC => {
                self.forget(a, false);
                self.pair_addr = a;
                self.pair_reason = abi::REASON_NONE;
                self.passkey = 0;
                self.pair_phase = abi::PAIR_CONNECTING;
                info!("bt: pairing with {} (classic)", addr_of(&a));
                if self.conns.iter().any(|c| c.peer.addr == a.addr) {
                    // Connected already (it called us): pair on that link.
                    if let Some(c) = self.conns.iter_mut().find(|c| c.peer.addr == a.addr) {
                        c.user = true;
                    }
                } else if !self.classic_connect(a, true) {
                    self.pair_failed(abi::REASON_ERROR);
                }
            }
            Request::Pair(a) => {
                self.forget(a, false);
                self.pair_addr = a;
                self.pair_reason = abi::REASON_NONE;
                self.passkey = 0;
                self.pair_phase = abi::PAIR_CONNECTING;
                let rssi = self
                    .seen
                    .iter()
                    .find(|s| s.addr.addr == a.addr)
                    .map_or(0, |s| s.rssi);
                info!("bt: pairing with {} ({} dBm)", addr_of(&a), rssi);
                if !self.connect(a, true) {
                    self.pair_failed(abi::REASON_ERROR);
                }
            }
            Request::Forget(a) => self.forget(a, true),
        }
    }

    /// Removes the bond of `a` (its identity, or an address its IRK resolves) and disconnects
    /// it.
    fn forget(&mut self, a: BtAddr, log: bool) {
        let before = self.bonds.len();
        self.bonds.retain(|b| {
            !(b.addr.addr == a.addr || b.keys.irk.is_some_and(|k| smp::resolves(&aes, &k, &a.addr)))
        });
        let handles: Vec<u16> = self
            .conns
            .iter()
            .filter(|c| c.peer.addr == a.addr || c.bond.is_some_and(|b| b.addr == a.addr))
            .map(|c| c.handle)
            .collect();
        for h in handles {
            self.disconnect(h);
        }
        if self.bonds.len() != before {
            bond::save(&self.bonds);
            if log {
                info!("bt: forgot {}", addr_of(&a));
            }
        }
    }

    // ---- scanning and connecting ----

    /// Scan while a user asked to, or while a paired device is not connected (to see it come
    /// back); not while a connection is being made.
    fn update_scan(&mut self) {
        let user = self.user_scan_until.is_some();
        // Paired LE devices advertise when they want us back; classic ones call us.
        let waiting = self.bonds.iter().any(|b| {
            b.addr.addr_type != abi::ADDR_CLASSIC
                && !self.conns.iter().any(|c| c.bond == Some(b.addr))
        });
        let want = (user || waiting) && self.connecting.is_none();
        if want != self.scanning {
            self.set_scan(want);
        }
    }

    fn set_scan(&mut self, on: bool) {
        if on {
            // Active (names come in scan responses), 30 ms of every 60 ms; duplicates filtered
            // (at 115200 baud a busy room's adverts would not fit otherwise).
            let p = cmd::le_scan_parameters(true, 96, 48);
            if let Err(e) = self.hci.command(cmd::LE_SET_SCAN_PARAMETERS, &p) {
                warn!("bt: scan parameters: {}", e);
                return;
            }
            match self.hci.command(cmd::LE_SET_SCAN_ENABLE, &[1, 1]) {
                Ok(_) => self.scanning = true,
                Err(e) => warn!("bt: starting a scan: {}", e),
            }
        } else {
            let _ = self.hci.command(cmd::LE_SET_SCAN_ENABLE, &[0, 0]);
            self.scanning = false;
        }
    }

    /// Starts connecting to `a`; false if the controller refused.
    fn connect(&mut self, a: BtAddr, user: bool) -> bool {
        if self.connecting.is_some() {
            return false;
        }
        if self.scanning {
            self.set_scan(false);
        }
        let mut p = [0u8; 25];
        // BlueZ's values: scan without gaps while initiating, a 30..50 ms interval (shorter
        // ones lost some devices' first packets: 0x3e "failed to be established").
        p[0..2].copy_from_slice(&96u16.to_le_bytes()); // scan interval 60 ms
        p[2..4].copy_from_slice(&96u16.to_le_bytes()); // window 60 ms
        p[4] = 0; // this peer, not the accept list
        p[5] = a.addr_type;
        p[6..12].copy_from_slice(&a.addr);
        p[12] = 0; // our public address
        p[13..15].copy_from_slice(&24u16.to_le_bytes()); // interval 30..50 ms: devices ask
        p[15..17].copy_from_slice(&40u16.to_le_bytes()); // for what they want afterwards
        p[17..19].copy_from_slice(&0u16.to_le_bytes()); // latency
        p[19..21].copy_from_slice(&200u16.to_le_bytes()); // supervision timeout 2 s
        if let Err(e) = self.hci.command(LE_CREATE_CONNECTION, &p) {
            warn!("bt: connecting to {}: {}", addr_of(&a), e);
            return false;
        }
        self.connecting = Some(Connecting {
            addr: a,
            deadline: Instant::now() + if user { CONNECT_USER } else { CONNECT_AUTO },
            user,
            cancelled: false,
        });
        true
    }

    fn disconnect(&mut self, handle: u16) {
        let mut p = [0u8; 3];
        p[..2].copy_from_slice(&handle.to_le_bytes());
        p[2] = 0x13; // remote user terminated connection
        let _ = self.hci.command(DISCONNECT, &p);
    }

    /// The bond a device belongs to: identity address, or a private address its IRK resolves.
    fn bond_for(&self, a: &BtAddr) -> Option<usize> {
        self.bonds.iter().position(|b| {
            b.addr.addr == a.addr
                || (a.addr_type == 1
                    && b.keys.irk.is_some_and(|k| smp::resolves(&aes, &k, &a.addr)))
        })
    }

    // ---- packets ----

    fn packet(&mut self, p: Packet) {
        match p.kind {
            h4::EVENT => {
                if let Some(e) = HciEvent::parse(&p.data) {
                    self.event(&e);
                }
            }
            h4::ACL => self.acl(&p.data),
            h4::SCO => self.voice_data(&p.data),
            _ => {}
        }
    }

    fn event(&mut self, e: &HciEvent<'_>) {
        if self.classic_event(e) {
            return;
        }
        let p = e.params;
        let h16 = |at: usize| {
            p.get(at..at + 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]) & 0x0fff)
        };
        match e.code {
            event::LE_META => match p.first() {
                Some(&event::LE_ADVERTISING_REPORT) => {
                    for d in e.discoveries() {
                        self.advertised(&d);
                    }
                }
                Some(&LE_CONNECTION_COMPLETE) if p.len() >= 18 => {
                    let mut a = [0u8; 6];
                    a.copy_from_slice(&p[6..12]);
                    if p[1] == 0 {
                        let w = |at: usize| u16::from_le_bytes([p[at], p[at + 1]]) as u32;
                        info!(
                            "bt: link {:#x}: interval {} us, latency {}, timeout {} ms",
                            h16(2).unwrap_or(0),
                            w(12) * 1250,
                            w(14),
                            w(16) * 10
                        );
                    }
                    self.connected(p[1], h16(2).unwrap_or(0), bt_addr(p[5], a));
                }
                Some(&LE_CONNECTION_UPDATE_COMPLETE) if p.len() >= 10 => {
                    let ms = u16::from_le_bytes([p[4], p[5]]) as u32 * 5 / 4;
                    crate::debug!(
                        "bt: connection {:#x}: interval {} ms",
                        h16(2).unwrap_or(0),
                        ms
                    );
                }
                _ => {}
            },
            DISCONNECTION_COMPLETE if p.len() >= 4 => {
                self.disconnected(h16(1).unwrap_or(0), p[3]);
            }
            ENCRYPTION_CHANGE if p.len() >= 4 => {
                self.encryption(h16(1).unwrap_or(0), p[0], p[3] != 0);
            }
            event::INQUIRY_COMPLETE => self.inquiring = false,
            ENCRYPTION_KEY_REFRESH if p.len() >= 3 => {
                self.encryption(h16(1).unwrap_or(0), p[0], true);
            }
            event::HARDWARE_ERROR => warn!("bt: controller hardware error {:?}", p.first()),
            _ => {}
        }
    }

    fn advertised(&mut self, d: &Seen<'_>) {
        let a = bt_addr(d.addr_type, d.addr.0);
        // A paired device asking to come back (connectable advertising).
        if matches!(d.le_event, Some(0) | Some(1))
            && self.connecting.is_none()
            && let Some(i) = self.bond_for(&a)
        {
            let id = self.bonds[i].addr;
            let now = Instant::now();
            let connected = self.conns.iter().any(|c| c.bond == Some(id));
            let waiting = self.backoff.iter().any(|(b, t)| *b == id && *t > now);
            if !connected && !waiting {
                info!(
                    "bt: {} is back: reconnecting ({} dBm)",
                    self.bonds[i].name,
                    d.rssi.unwrap_or(0)
                );
                self.connect(a, false);
                return;
            }
        }
        if self.user_scan_until.is_none() {
            return;
        }
        // A classic device (from an inquiry): its classic address.
        let a = if d.le_event.is_none() {
            classic::classic_addr(d.addr)
        } else {
            a
        };
        let name = d.name().map(String::from);
        let kind = kind_code(d.kind());
        let rssi = d.rssi.unwrap_or(0);
        let classic_too =
            d.le_event.is_some() && d.addr_type == 0 && d.classic_too() && !d.offers_hid();
        match self.seen.iter().position(|s| s.addr.addr == a.addr) {
            Some(i) => {
                let s = &mut self.seen[i];
                if d.le_event.is_none() {
                    s.addr = a;
                    s.class = d.class.or(s.class);
                    s.paging = d.paging.or(s.paging);
                }
                if name.is_some() {
                    s.name = name;
                }
                if kind != abi::KIND_UNKNOWN {
                    s.kind = kind;
                }
                if rssi != 0 {
                    s.rssi = rssi;
                }
                s.classic_too |= classic_too;
            }
            None if self.seen.len() < MAX_SEEN => self.seen.push(SeenDevice {
                addr: a,
                name,
                kind,
                rssi,
                class: d.class,
                paging: d.paging,
                classic_too,
            }),
            None => {}
        }
    }

    fn connected(&mut self, status: u8, handle: u16, peer: BtAddr) {
        let c = self.connecting.take();
        let user = c
            .as_ref()
            .is_some_and(|c| c.user && c.addr.addr == peer.addr)
            || (status != 0 && c.as_ref().is_some_and(|c| c.user));
        if status != 0 {
            let target = c.map(|c| c.addr).unwrap_or(peer);
            if user {
                info!(
                    "bt: could not connect to {} ({})",
                    addr_of(&target),
                    event::status_name(status)
                );
                self.pair_failed(abi::REASON_TIMEOUT);
            } else if let Some(i) = self.bond_for(&target) {
                let id = self.bonds[i].addr;
                self.set_backoff(id, Duration::from_secs(2));
            }
            return;
        }
        let bond = self.bond_for(&peer);
        info!(
            "bt: connected to {}{}",
            addr_of(&peer),
            bond.map(|i| alloc::format!(" ({})", self.bonds[i].name))
                .unwrap_or_default()
        );
        let mut conn = Conn {
            handle,
            peer,
            bond: bond.map(|i| self.bonds[i].addr),
            user,
            encrypted: false,
            reasm: Reassembler::new(),
            pairing: None,
            gatt: None,
            att_deadline: None,
            hid: Vec::new(),
            acl_in: 0,
            last_att: 0,
            classic: None,
        };
        if let Some(i) = bond {
            let k = self.bonds[i].keys;
            if let Some(ltk) = k.ltk {
                self.start_encryption(handle, &k.rand, k.ediv, &ltk);
            } else {
                self.start_discovery(&mut conn);
            }
        } else if user {
            self.start_pairing(&mut conn);
        } else {
            self.conns.push(conn);
            self.disconnect(handle);
            return;
        }
        self.conns.push(conn);
    }

    fn disconnected(&mut self, handle: u16, reason: u8) {
        self.hci.connection_closed(handle);
        if self.voice_disconnected(handle, reason) {
            return;
        }
        let Some(i) = self.conns.iter().position(|c| c.handle == handle) else {
            return;
        };
        let mut c = self.conns.swap_remove(i);
        for h in c.hid.iter_mut() {
            release(h);
        }
        if let Some(l) = c.classic.as_mut() {
            l.chans.link_lost(&mut Vec::new());
            if l.a2dp.is_some() {
                super::audio::set_state(vibe_abi::bt_audio::STATE_NONE);
            }
            if l.hfp.is_some() {
                super::mic::release(c.peer, vibe_abi::bt_mic::STATE_NONE);
            }
        }
        info!(
            "bt: {} disconnected ({:#04x} {})",
            addr_of(&c.peer),
            reason,
            event::status_name(reason)
        );
        if c.user && self.pair_phase != abi::PAIR_DONE && self.pair_phase != abi::PAIR_FAILED {
            self.pair_failed(abi::REASON_DISCONNECTED);
        }
        if let Some(b) = c.bond {
            self.set_backoff(b, Duration::from_secs(1));
        }
    }

    fn set_backoff(&mut self, a: BtAddr, d: Duration) {
        let t = Instant::now() + d;
        match self.backoff.iter_mut().find(|(b, _)| *b == a) {
            Some(e) => e.1 = t,
            None => self.backoff.push((a, t)),
        }
    }

    fn start_encryption(&mut self, handle: u16, rand: &[u8; 8], ediv: u16, ltk: &[u8; 16]) {
        let mut p = [0u8; 28];
        p[0..2].copy_from_slice(&handle.to_le_bytes());
        p[2..10].copy_from_slice(rand);
        p[10..12].copy_from_slice(&ediv.to_le_bytes());
        p[12..28].copy_from_slice(ltk);
        if let Err(e) = self.hci.command(LE_START_ENCRYPTION, &p) {
            warn!("bt: starting encryption: {}", e);
            self.disconnect(handle);
        }
    }

    fn encryption(&mut self, handle: u16, status: u8, on: bool) {
        let Some(i) = self.conns.iter().position(|c| c.handle == handle) else {
            return;
        };
        let ok = status == 0 && on;
        let mut c = self.conns.swap_remove(i);
        if c.classic.is_some() {
            self.classic_encrypted(&mut c, status, on);
            self.conns.push(c);
            return;
        }
        c.encrypted = ok;
        if let Some(p) = c.pairing.as_mut()
            && p.stk
        {
            if !ok {
                warn!(
                    "bt: encryption with the new key failed ({})",
                    event::status_name(status)
                );
                self.pair_failed(abi::REASON_REFUSED);
                self.disconnect(handle);
            } else if p.keys.complete(p.dist) {
                self.finish_pairing(&mut c);
            }
            self.conns.push(c);
            return;
        }
        if !ok {
            // A paired device that no longer knows our key (it was reset or paired elsewhere).
            info!(
                "bt: {} refused our saved key ({}): pair it again",
                addr_of(&c.peer),
                event::status_name(status)
            );
            if let Some(b) = c.bond {
                self.set_backoff(b, Duration::from_secs(60));
            }
            self.conns.push(c);
            self.disconnect(handle);
            return;
        }
        if c.gatt.is_none() && c.hid.is_empty() {
            self.start_discovery(&mut c);
        }
        self.conns.push(c);
    }

    fn acl(&mut self, data: &[u8]) {
        self.hci.acl_in = self.hci.acl_in.wrapping_add(1);
        let Some(a) = Acl::parse(data) else { return };
        let Some(i) = self.conns.iter().position(|c| c.handle == a.handle) else {
            return;
        };
        self.conns[i].acl_in = self.conns[i].acl_in.wrapping_add(1);
        let Some((cid, payload)) = self.conns[i].reasm.push(&a) else {
            return;
        };
        let payload = payload.to_vec();
        let mut c = self.conns.swap_remove(i);
        if c.classic.is_some() {
            self.classic_frame(&mut c, cid, &payload);
            self.conns.push(c);
            return;
        }
        match cid {
            l2cap::CID_ATT => self.att(&mut c, &payload),
            l2cap::CID_SMP => self.smp(&mut c, &payload),
            l2cap::CID_LE_SIGNALING => self.signaling(&c, &payload),
            _ => {}
        }
        self.conns.push(c);
    }

    // ---- pairing (SMP) ----

    fn send_smp(&mut self, c: &Conn, p: &[u8]) {
        self.hci.send_l2cap(c.handle, l2cap::CID_SMP, p);
    }

    fn start_pairing(&mut self, c: &mut Conn) {
        let Some(mrand) = random::<16>() else {
            warn!("bt: no randomness: cannot pair");
            self.pair_failed(abi::REASON_ERROR);
            self.disconnect(c.handle);
            return;
        };
        // A display: keyboards get a passkey to type (MITM protection), mice Just Works.
        let preq = smp::pairing_request(smp::IO_DISPLAY_ONLY, true);
        self.send_smp(c, &preq);
        c.pairing = Some(Pairing {
            preq,
            pres: None,
            tk: [0; 16],
            mrand,
            sconfirm: None,
            dist: 0,
            keys: smp::Keys::default(),
            stk: false,
            deadline: Instant::now() + TRANSACTION,
        });
        self.pair_phase = abi::PAIR_PAIRING;
    }

    fn smp_fail(&mut self, c: &mut Conn, reason: u8, why: &str) {
        warn!("bt: pairing with {} failed: {}", addr_of(&c.peer), why);
        self.send_smp(c, &[smp::PAIRING_FAILED, reason]);
        c.pairing = None;
        self.pair_failed(abi::REASON_REFUSED);
        self.disconnect(c.handle);
    }

    fn smp(&mut self, c: &mut Conn, p: &[u8]) {
        let Some(&op) = p.first() else { return };
        let ours = (0u8, self.hci.addr.0);
        let theirs = (c.peer.addr_type.min(1), c.peer.addr);
        match op {
            smp::SECURITY_REQUEST => {
                // Paired: encryption already started at connection. Unknown: only if a user
                // asked to pair (we already sent our request then).
                if c.pairing.is_none() && c.bond.is_none() && c.user {
                    self.start_pairing(c);
                }
            }
            smp::PAIRING_RESPONSE if p.len() == 7 => {
                let Some(pr) = c.pairing.as_mut() else { return };
                if pr.pres.is_some() {
                    return;
                }
                let pres: [u8; 7] = p.try_into().unwrap_or_default();
                let mitm = (pr.preq[3] | pres[3]) & smp::AUTH_MITM != 0;
                if pres[4] < 7 {
                    return self.smp_fail(c, smp::FAIL_ENCRYPTION_KEY_SIZE, "key too short");
                }
                let passkey = match smp::method(smp::IO_DISPLAY_ONLY, pres[1], mitm) {
                    smp::Method::JustWorks => None,
                    smp::Method::PasskeyShown => match random::<4>() {
                        Some(r) => Some(u32::from_le_bytes(r) % 1_000_000),
                        None => return self.smp_fail(c, smp::FAIL_UNSPECIFIED, "no randomness"),
                    },
                    smp::Method::PasskeyTyped => {
                        return self.smp_fail(
                            c,
                            smp::FAIL_AUTH_REQUIREMENTS,
                            "the device wants a passkey typed here",
                        );
                    }
                };
                let pr = c.pairing.as_mut().expect("pairing");
                pr.pres = Some(pres);
                pr.dist = pres[6] & pr.preq[6];
                pr.tk = smp::tk(passkey);
                pr.deadline = Instant::now() + TRANSACTION;
                let confirm = smp::c1(&aes, &pr.tk, &pr.mrand, &pr.preq, &pres, ours, theirs);
                if let Some(k) = passkey {
                    self.passkey = k;
                    self.pair_phase = abi::PAIR_PASSKEY;
                    info!("bt: type the passkey shown by `bt` on the keyboard, then Enter");
                }
                let mut m = [0u8; 17];
                m[0] = smp::PAIRING_CONFIRM;
                m[1..].copy_from_slice(&confirm);
                self.send_smp(c, &m);
            }
            smp::PAIRING_CONFIRM if p.len() == 17 => {
                let Some(pr) = c.pairing.as_mut() else { return };
                pr.sconfirm = p[1..17].try_into().ok();
                let mut m = [0u8; 17];
                m[0] = smp::PAIRING_RANDOM;
                m[1..].copy_from_slice(&pr.mrand);
                self.send_smp(c, &m);
            }
            smp::PAIRING_RANDOM if p.len() == 17 => {
                let Some(pr) = c.pairing.as_mut() else { return };
                let (Some(pres), Some(sconfirm)) = (pr.pres, pr.sconfirm) else {
                    return;
                };
                let srand: [u8; 16] = p[1..17].try_into().unwrap_or_default();
                let check = smp::c1(&aes, &pr.tk, &srand, &pr.preq, &pres, ours, theirs);
                if check != sconfirm {
                    return self.smp_fail(
                        c,
                        smp::FAIL_CONFIRM_VALUE,
                        "confirm value (wrong passkey?)",
                    );
                }
                let mut stk = smp::s1(&aes, &pr.tk, &srand, &pr.mrand);
                // Keys shorter than 16 bytes keep their low bytes.
                let size = pr.preq[4].min(pres[4]) as usize;
                for b in stk.iter_mut().skip(size) {
                    *b = 0;
                }
                pr.stk = true;
                self.pair_phase = abi::PAIR_PAIRING;
                self.start_encryption(c.handle, &[0; 8], 0, &stk);
            }
            smp::PAIRING_FAILED => {
                let reason = p.get(1).copied().unwrap_or(0);
                warn!(
                    "bt: {} refused pairing: {}",
                    addr_of(&c.peer),
                    smp::fail_reason(reason)
                );
                c.pairing = None;
                self.pair_failed(abi::REASON_REFUSED);
                self.disconnect(c.handle);
            }
            _ => {
                let Some(pr) = c.pairing.as_mut() else { return };
                if pr.keys.take(p) && c.encrypted && pr.keys.complete(pr.dist) {
                    self.finish_pairing(c);
                }
            }
        }
    }

    /// Keys in: the bond is saved, discovery starts.
    fn finish_pairing(&mut self, c: &mut Conn) {
        let Some(pr) = c.pairing.take() else { return };
        let identity = pr
            .keys
            .identity
            .map(|(t, a)| bt_addr(t, a))
            .unwrap_or(c.peer);
        let name = self
            .seen
            .iter()
            .find(|s| s.addr.addr == c.peer.addr)
            .and_then(|s| s.name.clone())
            .unwrap_or_else(|| alloc::format!("{}", addr_of(&identity)));
        let kind = self
            .seen
            .iter()
            .find(|s| s.addr.addr == c.peer.addr)
            .map_or(abi::KIND_UNKNOWN, |s| s.kind);
        self.bonds.retain(|b| b.addr.addr != identity.addr);
        if pr.dist & smp::KEY_ENC != 0 {
            if self.bonds.len() >= abi::MAX_PAIRED {
                self.bonds.remove(0);
            }
            self.bonds.push(Bond {
                addr: identity,
                keys: pr.keys,
                kind,
                name: name.clone(),
            });
            bond::save(&self.bonds);
            c.bond = Some(identity);
        }
        info!("bt: paired with {} ({})", name, addr_of(&identity));
        self.passkey = 0;
        self.pair_phase = abi::PAIR_DISCOVERING;
        self.start_discovery(c);
    }

    fn pair_failed(&mut self, reason: u32) {
        if matches!(self.pair_phase, abi::PAIR_IDLE | abi::PAIR_DONE) {
            return;
        }
        self.pair_phase = abi::PAIR_FAILED;
        self.pair_reason = reason;
        self.passkey = 0;
    }

    // ---- GATT and HID ----

    fn send_att(&mut self, c: &mut Conn, p: &att::Pdu) {
        if self.hci.send_l2cap(c.handle, l2cap::CID_ATT, p.bytes()) {
            c.last_att = p.bytes().first().copied().unwrap_or(0);
            let wait = if c.gatt.is_some() {
                DISCOVERY_ANSWER
            } else {
                TRANSACTION
            };
            c.att_deadline = Some(Instant::now() + wait);
        }
    }

    fn start_discovery(&mut self, c: &mut Conn) {
        let (d, req) = Discovery::start();
        c.gatt = Some(d);
        self.send_att(c, &req);
    }

    fn att(&mut self, c: &mut Conn, p: &[u8]) {
        let Some(&op) = p.first() else { return };
        if let Some((h, v)) = att::notification(p) {
            self.deliver(c, h, v);
        }
        // Requests from the device to us (we serve nothing): answered, so its side never waits.
        if att::is_peer_request(op) {
            if let Some(r) = att::answer_request(p) {
                self.hci.send_l2cap(c.handle, l2cap::CID_ATT, r.bytes());
            }
            return;
        }
        if op == att::HANDLE_VALUE_NTF || op & 0x40 != 0 {
            return;
        }
        let Some(g) = c.gatt.as_mut() else { return };
        c.att_deadline = None;
        match g.on_response(p) {
            Next::Send(r) => self.send_att(c, &r),
            Next::Done(services) => {
                c.gatt = None;
                self.use_hid(c, services);
            }
            Next::NeedSecurity => {
                c.gatt = None;
                if c.encrypted {
                    self.discovery_failed(c, "the device wants a stronger pairing");
                } else if c.user && c.pairing.is_none() {
                    self.start_pairing(c);
                } else {
                    self.discovery_failed(c, "the device wants to be paired first");
                }
            }
            Next::Fail(why) => {
                c.gatt = None;
                self.discovery_failed(c, why);
            }
        }
    }

    fn discovery_failed(&mut self, c: &mut Conn, why: &str) {
        info!("bt: {}: {}", addr_of(&c.peer), why);
        self.disconnect(c.handle);
        // Paired over LE but not an input device, with a public identity: dual-mode earbuds
        // whose adverts did not say so. Their classic side has the same address: drop the LE
        // bond (of no use here) and pair there; if nothing answers the page, pairing fails.
        let public = c.bond.unwrap_or(c.peer);
        if c.user && why == vibe_bt::gatt::NO_HID && public.addr_type == 0 {
            // Its LE link ending is not the pairing failing.
            c.user = false;
            self.forget(public, false);
            let a = classic::classic_addr(BdAddr(public.addr));
            info!("bt: {}: trying its classic side (audio devices pair there)", addr_of(&a));
            self.pair_addr = a;
            self.pair_phase = abi::PAIR_CONNECTING;
            if !self.classic_connect(a, true) {
                self.pair_failed(abi::REASON_NOT_HID);
            }
            return;
        }
        if c.user {
            self.pair_failed(abi::REASON_NOT_HID);
        }
    }

    fn use_hid(&mut self, c: &mut Conn, services: Vec<HidService>) {
        let identity = c.bond.unwrap_or(c.peer);
        let name = self
            .bonds
            .iter()
            .find(|b| Some(b.addr) == c.bond)
            .map(|b| b.name.clone())
            .unwrap_or_else(|| alloc::format!("{}", addr_of(&c.peer)));
        let mut device_kind = abi::KIND_INPUT;
        for (si, s) in services.into_iter().enumerate() {
            let desc = match ReportDescriptor::parse(&s.report_map) {
                Ok(d) => d,
                Err(e) => {
                    warn!("bt: {}: report map: {:?}", name, e);
                    continue;
                }
            };
            let kind = match desc.role() {
                Role::Keyboard => DeviceKind::Keyboard,
                Role::Mouse => DeviceKind::Mouse,
                Role::Tablet | Role::Other => continue,
            };
            device_kind = if kind == DeviceKind::Keyboard {
                abi::KIND_KEYBOARD
            } else {
                abi::KIND_MOUSE
            };
            let id = match self
                .input_ids
                .iter()
                .find(|(a, i, _)| *a == identity && *i == si)
            {
                Some(&(_, _, id)) => id,
                None => {
                    let id = input::register_device(InputDeviceInfo {
                        id: 0,
                        kind,
                        name: alloc::format!("Bluetooth {name}"),
                        abs: [None, None],
                        keys: if kind == DeviceKind::Keyboard { 256 } else { 5 },
                        ids: (BUS_BLUETOOTH, 0, 0, 0),
                    });
                    self.input_ids.push((identity, si, id));
                    id
                }
            };
            info!(
                "bt: input{} {:?} \"{}\" ({} input reports)",
                id,
                kind,
                name,
                s.inputs.len()
            );
            c.hid.push(Hid {
                desc,
                decoder: Decoder::new(),
                inputs: s.inputs,
                id,
                kind,
            });
        }
        if c.hid.is_empty() {
            self.discovery_failed(c, "no keyboard or mouse in its HID service");
            return;
        }
        if let Some(b) = self.bonds.iter_mut().find(|b| Some(b.addr) == c.bond)
            && b.kind != device_kind
        {
            b.kind = device_kind;
            bond::save(&self.bonds);
        }
        if c.user {
            self.pair_phase = abi::PAIR_DONE;
            c.user = false;
        }
    }

    fn deliver(&mut self, c: &mut Conn, handle: u16, value: &[u8]) {
        for h in c.hid.iter_mut() {
            let Some(&(_, id)) = h.inputs.iter().find(|(hh, _)| *hh == handle) else {
                continue;
            };
            let mut report = [0u8; 1 + att::DEFAULT_MTU];
            let n = if h.desc.uses_ids() {
                report[0] = id;
                let n = value.len().min(att::DEFAULT_MTU);
                report[1..1 + n].copy_from_slice(&value[..n]);
                1 + n
            } else {
                let n = value.len().min(report.len());
                report[..n].copy_from_slice(&value[..n]);
                n
            };
            let mut b = Batch::new(h.id, h.kind);
            h.decoder.decode(&h.desc, &report[..n], &mut |e| b.push(e));
            b.flush();
            return;
        }
    }

    fn signaling(&mut self, c: &Conn, p: &[u8]) {
        let mut out = [0u8; 16];
        if let Some((id, params)) = l2cap::conn_param_request(p) {
            let ok = l2cap::conn_params_valid(params);
            let result: u16 = if ok { 0 } else { 1 };
            if let Some(n) = l2cap::signaling(
                l2cap::SIG_CONN_PARAM_UPDATE_RSP,
                id,
                &result.to_le_bytes(),
                &mut out,
            ) {
                self.hci
                    .send_l2cap(c.handle, l2cap::CID_LE_SIGNALING, &out[..n]);
            }
            if ok {
                let mut u = [0u8; 14];
                u[0..2].copy_from_slice(&c.handle.to_le_bytes());
                for (i, v) in params.iter().enumerate() {
                    u[2 + i * 2..4 + i * 2].copy_from_slice(&v.to_le_bytes());
                }
                let _ = self.hci.command(LE_CONNECTION_UPDATE, &u);
            }
            return;
        }
        // Anything else that is a request (odd codes are responses): not understood.
        if let (Some(&code), Some(&id)) = (p.first(), p.get(1))
            && code != l2cap::SIG_COMMAND_REJECT
            && code & 1 == 0
            && let Some(n) = l2cap::signaling(l2cap::SIG_COMMAND_REJECT, id, &[0, 0], &mut out)
        {
            self.hci
                .send_l2cap(c.handle, l2cap::CID_LE_SIGNALING, &out[..n]);
        }
    }

    // ---- timers and the snapshot ----

    fn timers(&mut self) {
        let now = Instant::now();
        if self.user_scan_until.is_some_and(|t| now >= t) {
            self.user_scan_until = None;
        }
        if let Some(c) = self.connecting.as_mut()
            && now >= c.deadline
            && !c.cancelled
        {
            c.cancelled = true;
            let a = c.addr;
            // The controller then reports the attempt as failed (Connection Complete).
            let ok = if a.addr_type == abi::ADDR_CLASSIC {
                self.classic_cancel(&a)
            } else {
                self.hci.command(LE_CREATE_CONNECTION_CANCEL, &[]).is_ok()
            };
            if !ok {
                self.connecting = None;
            }
        }
        self.classic_timers(now);
        let expired: Vec<u16> = self
            .conns
            .iter()
            .filter(|c| {
                c.pairing.as_ref().is_some_and(|p| now >= p.deadline)
                    || c.att_deadline.is_some_and(|t| now >= t)
            })
            .map(|c| c.handle)
            .collect();
        for h in expired {
            if let Some(c) = self.conns.iter_mut().find(|c| c.handle == h) {
                warn!(
                    "bt: {}: no answer in time ({}, encrypted {}, ATT request {:#04x}, link ACL \
                     in {}, not yet sent by the controller {}; all ACL in {} out {}, {} buffers \
                     free; UART ring overflows {}, line errors {}, frames dropped {})",
                    addr_of(&c.peer),
                    if c.pairing.is_some() {
                        "pairing"
                    } else {
                        "reading its services"
                    },
                    c.encrypted,
                    c.last_att,
                    c.acl_in,
                    self.hci.in_flight(h),
                    self.hci.acl_in,
                    self.hci.acl_out,
                    self.hci.credits(),
                    self.hci.u.stats().0,
                    self.hci.u.stats().1,
                    self.hci.dropped()
                );
                c.pairing = None;
                c.att_deadline = None;
                if c.user {
                    self.pair_failed(abi::REASON_TIMEOUT);
                }
            }
            self.disconnect(h);
        }
        self.backoff.retain(|(_, t)| *t > now);
    }

    fn next_deadline(&self) -> Instant {
        let mut d = Instant::now() + Duration::from_secs(3600);
        let mut at = |t: Instant| d = d.min(t);
        if let Some(t) = self.user_scan_until {
            at(t);
        }
        if let Some(c) = &self.connecting
            && !c.cancelled
        {
            at(c.deadline);
        }
        for c in &self.conns {
            if let Some(p) = &c.pairing {
                at(p.deadline);
            }
            if let Some(t) = c.att_deadline {
                at(t);
            }
        }
        if let Some(t) = self.classic_deadline() {
            at(t);
        }
        if let Some(t) = self.audio_next {
            at(t);
        }
        // A backoff ending may let a paired device reconnect at its next advert: nothing to do
        // at that moment itself.
        d
    }

    fn publish(&self) {
        let Some(s) = SHARED.get() else { return };
        let status = BtStatus {
            state: abi::STATE_READY,
            flags: if self.user_scan_until.is_some() {
                abi::STATUS_SCANNING
            } else {
                0
            },
            addr: bt_addr(0, self.hci.addr.0),
            pair_addr: self.pair_addr,
            pair_phase: self.pair_phase,
            _pad: [0; 3],
            reason: self.pair_reason,
            passkey: if self.pair_phase == abi::PAIR_PASSKEY {
                self.passkey
            } else {
                0
            },
            connected: self.conns.len() as u32,
        };
        let name_of = |n: &str| {
            let mut out = [0u8; abi::NAME_MAX];
            let mut len = n.len().min(abi::NAME_MAX);
            while !n.is_char_boundary(len) {
                len -= 1;
            }
            out[..len].copy_from_slice(&n.as_bytes()[..len]);
            (out, len as u8)
        };
        let mut devices = Vec::new();
        for b in &self.bonds {
            let conn = self.conns.iter().find(|c| c.bond == Some(b.addr));
            let (name, name_len) = name_of(&b.name);
            devices.push(BtDevice {
                addr: b.addr,
                flags: abi::DEVICE_PAIRED
                    | if conn.is_some() {
                        abi::DEVICE_CONNECTED
                    } else {
                        0
                    }
                    | if conn.is_some_and(|c| !c.hid.is_empty()) {
                        abi::DEVICE_INPUT
                    } else {
                        0
                    },
                kind: b.kind,
                rssi: 0,
                name_len,
                _pad: [0; 4],
                name,
            });
        }
        let mut seen: Vec<&SeenDevice> = self
            .seen
            .iter()
            .filter(|s| self.bond_for(&s.addr).is_none())
            .collect();
        seen.sort_by_key(|s| {
            core::cmp::Reverse(s.rssi as i32 + if s.name.is_some() { 1000 } else { 0 })
        });
        for s in seen {
            let (name, name_len) = name_of(s.name.as_deref().unwrap_or(""));
            devices.push(BtDevice {
                addr: s.addr,
                flags: if self.conns.iter().any(|c| c.peer.addr == s.addr.addr) {
                    abi::DEVICE_CONNECTED
                } else {
                    0
                },
                kind: s.kind,
                rssi: s.rssi,
                name_len,
                _pad: [0; 4],
                name,
            });
        }
        s.publish(status, devices);
    }
}

/// Releases what a HID device held pressed (it disconnected).
fn release(h: &mut Hid) {
    let mut b = Batch::new(h.id, h.kind);
    h.decoder.reset(&mut |e| b.push(e));
    b.flush();
}

struct Batch {
    id: u8,
    kind: DeviceKind,
    now: u64,
    evs: [InputEvent; BATCH],
    n: usize,
}

impl Batch {
    fn new(id: u8, kind: DeviceKind) -> Self {
        Batch {
            id,
            kind,
            now: time::now_ns(),
            evs: [InputEvent::default(); BATCH],
            n: 0,
        }
    }

    fn push(&mut self, e: HidEvent) {
        self.evs[self.n] = InputEvent {
            time_ns: self.now,
            device: self.id,
            kind: self.kind as u8,
            ev_type: e.ev_type,
            code: e.code,
            _reserved: 0,
            value: e.value,
            raw: e.value,
        };
        self.n += 1;
        if self.n == BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.n > 0 {
            input::publish(&self.evs[..self.n]);
        }
        self.n = 0;
    }
}
