//! The WiFi interface `wlan0`: a [`NetDevice`] for the network stack, the join state machine,
//! and the operations behind the `WIFI` syscall.
//!
//! One driver thread owns the traffic: it moves frames between the bus and the queues and turns
//! firmware events into state. Syscalls (scan, join, leave) take the bus lock for their ioctls,
//! then wait on the state for the outcome. The firmware runs the WPA2 handshake itself (its
//! supplicant): the host hands it the passphrase.
//!
//! Waiting: the chip signals the SDIO card interrupt when it has frames or events; the
//! handler masks it and wakes the driver thread, which services the chip and unmasks it (the
//! line is level, so nothing is lost). A 1 s fallback wake-up covers a missed interrupt (and
//! counts it); without an interrupt line the thread polls every few milliseconds.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use vibe_abi::{WifiNetwork, WifiStatus, wifi as w};

use super::sdpcm::{self, Bus, BusError, Rx};
use crate::drivers::net::{self, NetDevice};
use crate::object::Error;
use crate::sync::{Event, Mutex, SpinLock, WaitQueue};
use crate::time::Instant;
use crate::{info, sched, warn};

const MTU: usize = 1500;
const MAX_FRAME: usize = 1514;
const RX_QUEUE: usize = 256;
const TX_QUEUE: usize = 64;
const IDLE_POLL: Duration = Duration::from_millis(4);
const IRQ_FALLBACK: Duration = Duration::from_secs(1);
const SCAN_TIMEOUT: Duration = Duration::from_secs(12);
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_AFTER: Duration = Duration::from_secs(5);

const WLC_SET_WSEC: u32 = 134;
const WLC_SET_WPA_AUTH: u32 = 165;
const WPA_AUTH_PSK: u32 = 0x04;
const WPA2_AUTH_PSK: u32 = 0x80;
const TKIP_AES: u32 = 0x2 | 0x4;
/// PSK_SUP status: the 4-way handshake completed.
const SUP_KEYED: u32 = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Joining,
    Connected,
    Failed,
}

struct State {
    phase: Phase,
    reason: u32,
    ssid: Vec<u8>,
    /// Kept while joined, for reconnecting; erased on leave.
    psk: Vec<u8>,
    /// WPA1-only network (else WPA2 when a passphrase is given).
    wpa1: bool,
    ssid_ok: bool,
    link: bool,
    keyed: bool,
    /// Handshake trouble seen during the join (a timeout then means a wrong passphrase).
    auth_trouble: bool,
    joined_at: Option<Instant>,
    reconnect_at: Option<Instant>,
    scanning: bool,
    results: Vec<WifiNetwork>,
    /// The saved network's name (its record in the kernel's part of the secret store).
    saved: Option<Vec<u8>>,
    rssi: i32,
    channel: u32,
}

pub struct Wlan {
    mac: [u8; 6],
    link: AtomicBool,
    bus: Mutex<Bus>,
    state: SpinLock<State>,
    changed: WaitQueue,
    rx: SpinLock<VecDeque<Vec<u8>>>,
    rx_dropped: AtomicU64,
    tx: SpinLock<VecDeque<Vec<u8>>>,
    /// The frame the stack is writing ([`NetDevice::tx_slot`]); the stack serialises callers.
    tx_buf: UnsafeCell<[u8; MAX_FRAME]>,
    tx_blocked: AtomicBool,
    wake: Event,
    /// The controller's registers when its interrupt line is used ([`Wlan::on_irq`]).
    irq_regs: Option<crate::mm::mmio::MmioRegion>,
    /// Fallback wake-ups that found work (an interrupt that did not arrive).
    missed: AtomicU64,
    /// The interrupt handler is installed ([`Wlan::irq_installed`]); else the thread polls.
    irq_live: AtomicBool,
    irqs: AtomicU64,
    /// The radio is switched off ([`Wlan::set_power`]); read by the network status with the
    /// stack's lock held, hence an atomic.
    off: AtomicBool,
    /// Held while the radio is brought to the switch's position ([`Wlan::apply_power`]).
    power: Mutex<()>,
}

// SAFETY: `tx_buf` is only touched between `tx_slot` and `tx_commit`, which the network stack
// serialises (its lock); everything else is atomics and locks.
unsafe impl Sync for Wlan {}
// SAFETY: as above; the raw buffer holds plain bytes.
unsafe impl Send for Wlan {}

fn erase(v: &mut Vec<u8>) {
    for b in v.iter_mut() {
        // SAFETY: a valid byte of `v`; volatile so the erasure stays.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    v.clear();
}

impl Wlan {
    pub fn new(bus: Bus, mac: [u8; 6], irq: bool) -> Wlan {
        let irq_regs = irq.then(|| bus.h.regs());
        Wlan {
            mac,
            link: AtomicBool::new(false),
            bus: Mutex::new(bus),
            state: SpinLock::new(State {
                phase: Phase::Idle,
                reason: w::REASON_NONE,
                ssid: Vec::new(),
                psk: Vec::new(),
                wpa1: false,
                ssid_ok: false,
                link: false,
                keyed: false,
                auth_trouble: false,
                joined_at: None,
                reconnect_at: None,
                scanning: false,
                results: Vec::new(),
                saved: None,
                rssi: 0,
                channel: 0,
            }),
            changed: WaitQueue::new(),
            rx: SpinLock::new(VecDeque::new()),
            rx_dropped: AtomicU64::new(0),
            tx: SpinLock::new(VecDeque::new()),
            tx_buf: UnsafeCell::new([0; MAX_FRAME]),
            tx_blocked: AtomicBool::new(false),
            wake: Event::new(),
            irq_regs,
            missed: AtomicU64::new(0),
            irq_live: AtomicBool::new(false),
            irqs: AtomicU64::new(0),
            off: AtomicBool::new(false),
            power: Mutex::new(()),
        }
    }

    /// The interrupt handler is in place: the driver thread waits for it (call before `run`).
    pub fn irq_installed(&self) {
        self.irq_live
            .store(self.irq_regs.is_some(), Ordering::Release);
    }

    /// The SDIO controller's interrupt (IRQ context): the card has something for us.
    pub fn on_irq(&self) {
        if let Some(r) = &self.irq_regs {
            // On the Pi 4 the line is shared with the SD card's EMMC2. The card's interrupt is
            // not checked first: it is DAT1, which data transfers use too, so its status can
            // read clear for a raised line, and that interrupt was lost (the thread then
            // waited for its fallback wake-up: seconds of latency). An EMMC2 interrupt costs
            // the thread one look at the card instead.
            super::super::sdhci::mask_card_irq(r);
        }
        self.irqs.fetch_add(1, Ordering::Relaxed);
        self.wake.set();
    }

    /// The driver thread: frames both ways, events, reconnection. Never returns.
    pub fn run(&'static self) -> ! {
        let mut errors = 0u32;
        let mut shown = sdpcm::Stats::default();
        let mut shown_at = Instant::now();
        let mut irqs_shown = 0u64;
        let irq = self.irq_live.load(Ordering::Acquire);
        let mut woken = true;
        loop {
            let mut busy = false;
            let mut got = 0;
            {
                let mut bus = self.bus.lock();
                loop {
                    let Some(f) = self.tx.lock().pop_front() else {
                        break;
                    };
                    busy = true;
                    if let Err(e) = bus.send_data(&f) {
                        errors += 1;
                        if errors <= 10 {
                            warn!("wifi: send failed: {:?}", e);
                        }
                        break;
                    }
                }
                for _ in 0..64 {
                    match bus.poll() {
                        Ok(Some(Rx::Data(eth))) => {
                            let mut q = self.rx.lock();
                            if q.len() >= RX_QUEUE {
                                self.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            } else {
                                q.push_back(eth);
                                got += 1;
                            }
                        }
                        Ok(Some(Rx::Event(eth))) => self.event(&eth),
                        Ok(None) => break,
                        Err(e) => {
                            errors += 1;
                            if errors <= 10 {
                                warn!("wifi: receive failed: {:?}", e);
                            }
                            break;
                        }
                    }
                    busy = true;
                }
                if !woken && busy {
                    let n = self.missed.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_power_of_two() {
                        warn!(
                            "wifi: {} interrupt(s) missed (found by the fallback wake-up)",
                            n
                        );
                    }
                }
                if irq && !busy {
                    // Serviced: let the next interrupt through.
                    bus.h.set_card_irq(true);
                }
                // Diagnosis: every 10 s while frames move.
                if bus.stats != shown && shown_at.elapsed() >= Duration::from_secs(10) {
                    let s = bus.stats;
                    let irqs = self.irqs.load(Ordering::Relaxed);
                    if s.bad_credit != shown.bad_credit {
                        warn!(
                            "wifi: {} header(s) with a credit window that made no sense: two frames assumed",
                            s.bad_credit - shown.bad_credit
                        );
                    }
                    crate::debug!(
                        "wifi: stats rx ctl {} ev {} data {} glom {} other {} rxfail {} | tx {} credit-waits {} (max {} us) | irqs {} missed {} rx-dropped {}",
                        s.rx[0] - shown.rx[0],
                        s.rx[1] - shown.rx[1],
                        s.rx[2] - shown.rx[2],
                        s.rx[3] - shown.rx[3],
                        s.rx[4] - shown.rx[4],
                        s.rxfail - shown.rxfail,
                        s.tx - shown.tx,
                        s.credit_waits - shown.credit_waits,
                        s.credit_wait_max_us,
                        irqs - irqs_shown,
                        self.missed.load(Ordering::Relaxed),
                        self.rx_dropped.load(Ordering::Relaxed)
                    );
                    shown = s;
                    irqs_shown = irqs;
                    bus.stats.credit_wait_max_us = 0;
                    shown_at = Instant::now();
                }
            }
            if got > 0 || self.tx_blocked.swap(false, Ordering::AcqRel) {
                net::wake();
            }
            self.housekeeping();
            woken = true;
            if !busy {
                let t = if irq { IRQ_FALLBACK } else { IDLE_POLL };
                woken = self.wake.wait_timeout(t);
            }
            self.wake.reset();
        }
    }

    /// Join timeout and reconnection (driver thread).
    fn housekeeping(&'static self) {
        let now = Instant::now();
        let mut s = self.state.lock();
        if s.phase == Phase::Joining && s.joined_at.is_some_and(|t| now - t > JOIN_TIMEOUT) {
            let r = if s.auth_trouble {
                w::REASON_AUTH
            } else {
                w::REASON_TIMEOUT
            };
            self.fail(&mut s, r);
        }
        if s.phase == Phase::Failed && s.reconnect_at.is_some_and(|t| now >= t) {
            s.reconnect_at = None;
            let (ssid, psk, wpa1) = (s.ssid.clone(), s.psk.clone(), s.wpa1);
            drop(s);
            info!("wifi: reconnecting to {}", Ssid(&ssid));
            let mut psk = psk;
            let r = self.start_join(&ssid, &psk, wpa1);
            erase(&mut psk);
            if let Err(e) = r {
                warn!("wifi: reconnect failed: {:?}", e);
                let mut s = self.state.lock();
                s.reconnect_at = Some(Instant::now() + RECONNECT_AFTER * 6);
            }
        }
    }

    fn fail(&self, s: &mut State, reason: u32) {
        let was = s.phase;
        s.phase = Phase::Failed;
        s.reason = reason;
        if self.link.swap(false, Ordering::AcqRel) {
            net::wake();
        }
        // A connection that was working comes back by itself; a failed join does not retry.
        if was == Phase::Connected {
            s.reconnect_at = Some(Instant::now() + RECONNECT_AFTER);
        } else {
            erase(&mut s.psk);
        }
        self.changed.wake_all();
    }

    fn event(&self, eth: &[u8]) {
        let Some(ev) = sdpcm::parse_event(eth) else {
            return;
        };
        let mut s = self.state.lock();
        match ev.kind {
            sdpcm::E_ESCAN_RESULT => {
                if !s.scanning {
                    return;
                }
                if ev.status == 8 {
                    add_results(ev.data, &mut s.results);
                } else {
                    s.scanning = false;
                    self.changed.wake_all();
                }
                return;
            }
            sdpcm::E_SET_SSID if s.phase == Phase::Joining => {
                match ev.status {
                    0 => s.ssid_ok = true,
                    // NO_NETWORKS
                    3 => self.fail(&mut s, w::REASON_NOT_FOUND),
                    2 => self.fail(&mut s, w::REASON_TIMEOUT),
                    _ => {
                        warn!(
                            "wifi: join failed (status {}, reason {}{})",
                            ev.status,
                            ev.reason,
                            if s.auth_trouble {
                                ", after a key exchange problem"
                            } else {
                                ""
                            }
                        );
                        self.fail(&mut s, w::REASON_AUTH)
                    }
                }
            }
            sdpcm::E_LINK => {
                if ev.flags & 1 != 0 {
                    s.link = true;
                } else {
                    s.link = false;
                    match s.phase {
                        Phase::Connected => {
                            warn!("wifi: link lost (reason {})", ev.reason);
                            self.fail(&mut s, w::REASON_LOST);
                        }
                        Phase::Joining if s.ssid_ok => s.auth_trouble = true,
                        _ => {}
                    }
                }
            }
            sdpcm::E_PSK_SUP => {
                if ev.status == SUP_KEYED {
                    s.keyed = true;
                } else if ev.reason != 0 && s.phase == Phase::Joining {
                    s.auth_trouble = true;
                }
            }
            sdpcm::E_DEAUTH | sdpcm::E_DEAUTH_IND | sdpcm::E_DISASSOC | sdpcm::E_DISASSOC_IND => {
                match s.phase {
                    Phase::Joining => {
                        info!(
                            "wifi: sent away while joining (event {}, reason {})",
                            ev.kind, ev.reason
                        );
                        s.auth_trouble = true
                    }
                    Phase::Connected => {
                        warn!(
                            "wifi: disconnected by the access point (reason {})",
                            ev.reason
                        );
                        s.link = false;
                        self.fail(&mut s, w::REASON_LOST);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        if s.phase == Phase::Joining && s.ssid_ok && s.link && (s.keyed || s.psk.is_empty()) {
            s.phase = Phase::Connected;
            s.reason = w::REASON_NONE;
            s.reconnect_at = None;
            info!("wifi: connected to {}", Ssid(&s.ssid));
            self.link.store(true, Ordering::Release);
            net::wake();
            self.changed.wake_all();
        }
    }

    /// Hands the firmware the network and its key; the outcome comes as events.
    fn start_join(&self, ssid: &[u8], psk: &[u8], wpa1: bool) -> Result<(), BusError> {
        {
            let mut s = self.state.lock();
            s.phase = Phase::Joining;
            s.reason = w::REASON_NONE;
            s.ssid_ok = false;
            s.link = false;
            s.keyed = false;
            s.auth_trouble = false;
            s.joined_at = Some(Instant::now());
            s.reconnect_at = None;
        }
        if self.link.swap(false, Ordering::AcqRel) {
            net::wake();
        }
        let mut bus = self.bus.lock();
        // Which command the firmware refused, for the log (chips differ in what they take).
        let step = |what: &'static str, r: Result<(), BusError>| {
            if let Err(e) = &r {
                warn!("wifi: join: {} refused: {:?}", what, e);
            }
            r
        };
        let _ = bus.ioctl(sdpcm::WLC_DISASSOC, true, &mut [0u8; 4]);
        let bsscfg = |v: i32| {
            let mut b = [0u8; 8]; // bss config 0, then the value
            b[4..].copy_from_slice(&v.to_le_bytes());
            b
        };
        if psk.is_empty() {
            step("WLC_SET_WSEC", bus.set_u32(WLC_SET_WSEC, 0))?;
            step("sup_wpa", bus.set_var("bsscfg:sup_wpa", &bsscfg(0)))?;
        } else {
            step("WLC_SET_WSEC", bus.set_u32(WLC_SET_WSEC, TKIP_AES))?;
            step("sup_wpa", bus.set_var("bsscfg:sup_wpa", &bsscfg(1)))?;
            let _ = bus.set_var("bsscfg:sup_wpa2_eapver", &bsscfg(-1));
            let _ = bus.set_var("bsscfg:sup_wpa_tmo", &bsscfg(2500));
            sched::sleep(Duration::from_millis(2));
            // wsec_pmk: key length, flags (1: a passphrase, 0: 64 hex digits), key.
            let mut pmk = [0u8; 4 + w::PSK_MAX + 1];
            pmk[0..2].copy_from_slice(&(psk.len() as u16).to_le_bytes());
            let flags: u16 = if psk.len() < w::PSK_MAX { 1 } else { 0 };
            pmk[2..4].copy_from_slice(&flags.to_le_bytes());
            pmk[4..4 + psk.len()].copy_from_slice(psk);
            let r = bus.ioctl(sdpcm::WLC_SET_WSEC_PMK, true, &mut pmk);
            pmk.fill(0);
            step("WLC_SET_WSEC_PMK", r)?;
        }
        step("WLC_SET_INFRA", bus.set_u32(sdpcm::WLC_SET_INFRA, 1))?;
        step("WLC_SET_AUTH", bus.set_u32(sdpcm::WLC_SET_AUTH, 0))?;
        let auth = match (psk.is_empty(), wpa1) {
            (true, _) => 0,
            (false, true) => WPA_AUTH_PSK,
            (false, false) => WPA2_AUTH_PSK,
        };
        step("WLC_SET_WPA_AUTH", bus.set_u32(WLC_SET_WPA_AUTH, auth))?;
        let mut ss = [0u8; 4 + w::SSID_MAX];
        ss[0..4].copy_from_slice(&(ssid.len() as u32).to_le_bytes());
        ss[4..4 + ssid.len()].copy_from_slice(ssid);
        step(
            "WLC_SET_SSID",
            bus.ioctl(sdpcm::WLC_SET_SSID, true, &mut ss),
        )?;
        Ok(())
    }

    // ---- the WIFI syscall's operations ----------------------------------------------------

    pub fn scan(&self) -> Result<Vec<WifiNetwork>, Error> {
        if self.is_off() {
            return Err(Error::BAD_STATE);
        }
        {
            let mut s = self.state.lock();
            if s.scanning {
                return Err(Error::BUSY);
            }
            s.scanning = true;
            s.results.clear();
        }
        let r = start_escan(&mut self.bus.lock());
        if let Err(e) = r {
            warn!("wifi: scan refused: {:?}", e);
            self.state.lock().scanning = false;
            return Err(Error::IO);
        }
        self.changed
            .wait_timeout(|| !self.state.lock().scanning, SCAN_TIMEOUT);
        let mut s = self.state.lock();
        s.scanning = false;
        let mut v = core::mem::take(&mut s.results);
        drop(s);
        v.sort_by_key(|n| -n.rssi);
        Ok(v)
    }

    pub fn join(&self, ssid: &[u8], psk: &[u8]) -> Result<(), Error> {
        if self.is_off() {
            return Err(Error::BAD_STATE);
        }
        if ssid.is_empty() || ssid.len() > w::SSID_MAX {
            return Err(Error::INVALID);
        }
        let hex = psk.len() == w::PSK_MAX && psk.iter().all(|c| c.is_ascii_hexdigit());
        if !psk.is_empty() && !(8..w::PSK_MAX).contains(&psk.len()) && !hex {
            return Err(Error::INVALID);
        }
        // What the last scan saw of this network decides the key management.
        let seen = self.scan().ok().and_then(|v| {
            v.into_iter()
                .find(|n| &n.ssid[..n.ssid_len as usize] == ssid)
        });
        let Some(net_seen) = seen else {
            return Err(Error::NOT_FOUND);
        };
        match net_seen.security {
            w::SECURITY_WPA3 | w::SECURITY_ENTERPRISE | w::SECURITY_WEP => {
                return Err(Error::UNSUPPORTED);
            }
            w::SECURITY_OPEN if !psk.is_empty() => return Err(Error::INVALID),
            w::SECURITY_WPA2 if psk.is_empty() => return Err(Error::ACCESS),
            _ => {}
        }
        let wpa1 = net_seen._pad == 1;
        {
            let mut s = self.state.lock();
            erase(&mut s.psk);
            s.ssid = ssid.to_vec();
            s.psk = psk.to_vec();
            s.wpa1 = wpa1;
            s.rssi = net_seen.rssi;
            s.channel = net_seen.channel as u32;
        }
        info!("wifi: joining {}", Ssid(ssid));
        // The firmware drops commands for a moment after a scan (see below): let it settle.
        sched::sleep(Duration::from_millis(300));
        let mut r = self.start_join(ssid, psk, wpa1);
        if matches!(r, Err(BusError::Timeout)) {
            // Seen on the bench Pi: right after a scan, the first join's second command (set
            // the encryption mode) is received by the firmware and never answered; sent again
            // half a second later, the sequence goes through.
            info!("wifi: the firmware did not answer; trying the join again");
            sched::sleep(Duration::from_millis(500));
            r = self.start_join(ssid, psk, wpa1);
        }
        if let Err(e) = r {
            warn!("wifi: join refused by the firmware: {:?}", e);
            let mut s = self.state.lock();
            self.fail(&mut s, w::REASON_AUTH);
            return Err(Error::IO);
        }
        self.changed
            .wait_timeout(|| self.state.lock().phase != Phase::Joining, JOIN_TIMEOUT);
        let s = self.state.lock();
        match (s.phase, s.reason) {
            (Phase::Connected, _) => Ok(()),
            (_, w::REASON_NOT_FOUND) => Err(Error::NOT_FOUND),
            (_, w::REASON_AUTH) => Err(Error::ACCESS),
            _ => Err(Error::TIMED_OUT),
        }
    }

    /// Joins and, once connected, saves the network: true when saved.
    pub fn join_and_save(&self, ssid: &[u8], psk: &[u8]) -> Result<bool, Error> {
        self.join(ssid, psk)?;
        let wpa1 = self.state.lock().wpa1;
        match save(ssid, psk, wpa1) {
            Ok(()) => {
                info!("wifi: {} saved: joined again at every start", Ssid(ssid));
                self.state.lock().saved = Some(ssid.to_vec());
                Ok(true)
            }
            Err(e) => {
                info!("wifi: {} not saved ({:?})", Ssid(ssid), e);
                Ok(false)
            }
        }
    }

    /// Disconnects and deletes the saved network.
    pub fn forget(&self) {
        self.leave();
        if let Some(vol) = crate::fs::secret_volume() {
            match crate::fs::secrets::remove(&*vol, RECORD) {
                Ok(()) | Err(Error::NOT_FOUND) => info!("wifi: saved network forgotten"),
                Err(e) => warn!("wifi: cannot forget the saved network: {:?}", e),
            }
        }
        self.state.lock().saved = None;
    }

    /// Boot: once `/data` is mounted, joins the saved network if there is one (a few tries:
    /// the access point may still be starting too).
    pub fn autoconnect(&self) {
        let mut vol = None;
        for _ in 0..60 {
            vol = crate::fs::secret_volume();
            if vol.is_some() {
                break;
            }
            sched::sleep(Duration::from_millis(500));
        }
        let Some(vol) = vol else { return };
        if crate::fs::secrets::read(&*vol, OFF_RECORD).is_ok() {
            info!("wifi: switched off (as left): not joining");
            self.power_down();
            return;
        }
        self.join_saved();
    }

    /// Joins the saved network, if there is one (a few tries: the access point may still be
    /// starting too).
    fn join_saved(&self) {
        let Some(vol) = crate::fs::secret_volume() else {
            return;
        };
        let Ok(rec) = crate::fs::secrets::read(&*vol, RECORD) else {
            return;
        };
        let Some((ssid, psk, _wpa1)) = decode(rec.as_slice()) else {
            warn!("wifi: the saved network's record is damaged");
            return;
        };
        self.state.lock().saved = Some(ssid.to_vec());
        for attempt in 0..3 {
            if self.is_off() || matches!(self.state.lock().phase, Phase::Joining | Phase::Connected)
            {
                return; // switched off, or someone joined meanwhile
            }
            info!("wifi: joining the saved network {}", Ssid(ssid));
            match self.join(ssid, psk) {
                Ok(()) => return,
                // A network that took its password before can refuse one join (the key exchange
                // timing out, an access point throttling quick rejoins): tried again like any
                // other failure; a wrong password costs three tries.
                Err(Error::ACCESS) if attempt < 2 => {
                    warn!(
                        "wifi: the saved network refused the join (attempt {}): trying again in 10 s",
                        attempt + 1
                    );
                    sched::sleep(Duration::from_secs(10));
                }
                Err(Error::ACCESS) => {
                    warn!("wifi: the saved network refused its password three times");
                    return;
                }
                Err(e) if attempt < 2 => {
                    warn!("wifi: saved network: {:?}, trying again in 10 s", e);
                    sched::sleep(Duration::from_secs(10));
                }
                Err(e) => warn!("wifi: saved network: {:?}", e),
            }
        }
    }

    pub fn leave(&self) {
        {
            let mut s = self.state.lock();
            s.phase = Phase::Idle;
            s.reason = w::REASON_NONE;
            s.reconnect_at = None;
            erase(&mut s.psk);
        }
        let _ = self
            .bus
            .lock()
            .ioctl(sdpcm::WLC_DISASSOC, true, &mut [0u8; 4]);
        if self.link.swap(false, Ordering::AcqRel) {
            net::wake();
        }
        self.changed.wake_all();
        info!("wifi: disconnected");
    }

    pub fn is_off(&self) -> bool {
        self.off.load(Ordering::Acquire)
    }

    /// Switches off at boot (as left): disconnected, radio down.
    fn power_down(&self) {
        self.off.store(true, Ordering::Release);
        self.apply_power();
    }

    /// Brings the radio to the switch's position (`off`): off disconnects and takes the
    /// firmware down (Linux's `BRCMF_C_DOWN`; it may not answer: then the 2 s command timeout
    /// passes, harmlessly), on brings it up. Firmware commands take a while, so this runs in a
    /// kernel thread, never in the caller of `OP_POWER`; one at a time, each applying the
    /// latest position.
    fn apply_power(&self) {
        let _g = self.power.lock();
        self.apply_power_locked();
    }

    fn apply_power_locked(&self) {
        if self.is_off() {
            self.leave();
            if let Err(e) = self.bus.lock().set_u32(sdpcm::WLC_DOWN, 1) {
                warn!("wifi: the firmware did not go down: {:?}", e);
            }
        } else if let Err(e) = self.bus.lock().set_u32(sdpcm::WLC_UP, 1) {
            warn!("wifi: the firmware did not come up: {:?}", e);
        }
        // What may carry the network changed (a WiFi preference falls back to the cable while
        // the radio is off): choose again, and tell the watches.
        crate::net::preference_changed();
        self.changed.wake_all();
    }

    /// `OP_POWER`: the switch moves now (status, joins and scans refused while off, the
    /// network status); bringing the radio there, remembering it (a record in the kernel's
    /// part of the secret store, written to disk) and joining the saved network take a while,
    /// so a kernel thread does them and the caller (the desktop) is not held up.
    pub fn set_power(&'static self, on: bool) {
        if on != self.is_off() {
            return; // already so
        }
        self.off.store(!on, Ordering::Release);
        info!("wifi: switched {}", if on { "on" } else { "off" });
        crate::net::preference_changed();
        self.changed.wake_all();
        let r = sched::spawn("wifi-power", move || {
            // One switch at a time, each bringing the radio and the saved choice to the
            // switch's position as it is now (a quick off-on-off ends off, both places).
            let g = self.power.lock();
            let on = !self.is_off();
            self.apply_power_locked();
            if let Some(vol) = crate::fs::secret_volume() {
                let r = if on {
                    match crate::fs::secrets::remove(&*vol, OFF_RECORD) {
                        Err(Error::NOT_FOUND) => Ok(()),
                        r => r,
                    }
                } else {
                    crate::fs::secrets::write(&*vol, OFF_RECORD, &[1])
                };
                if let Err(e) = r {
                    warn!("wifi: cannot remember the switch: {:?}", e);
                }
            }
            drop(g);
            if on && !self.is_off() {
                self.join_saved();
            }
        });
        if r.is_err() {
            warn!("wifi: cannot start the power thread");
        }
    }

    pub fn status(&self) -> WifiStatus {
        let s = self.state.lock();
        let mut st = WifiStatus {
            state: match s.phase {
                _ if self.is_off() => w::STATE_OFF,
                Phase::Idle => w::STATE_IDLE,
                Phase::Joining => w::STATE_JOINING,
                Phase::Connected => w::STATE_CONNECTED,
                Phase::Failed => w::STATE_FAILED,
            },
            reason: s.reason,
            rssi: s.rssi,
            channel: s.channel,
            ssid_len: s.ssid.len() as u32,
            mac: self.mac,
            ..WifiStatus::default()
        };
        st.ssid[..s.ssid.len()].copy_from_slice(&s.ssid);
        if let Some(v) = &s.saved {
            st.flags |= w::STATUS_SAVED;
            st.saved_ssid_len = v.len() as u8;
            st.saved_ssid[..v.len()].copy_from_slice(v);
        }
        st
    }
}

impl NetDevice for Wlan {
    fn name(&self) -> &str {
        "wlan0"
    }
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        self.link.load(Ordering::Acquire)
    }
    fn mtu(&self) -> usize {
        MTU
    }
    fn receive(&self, budget: usize, f: &mut dyn FnMut(&[u8])) -> usize {
        let mut n = 0;
        while n < budget {
            let Some(frame) = self.rx.lock().pop_front() else {
                break;
            };
            f(&frame);
            n += 1;
        }
        n
    }
    fn tx_slot(&self) -> Option<(*mut u8, usize)> {
        if self.tx.lock().len() >= TX_QUEUE {
            self.tx_blocked.store(true, Ordering::Release);
            return None;
        }
        Some((self.tx_buf.get() as *mut u8, MAX_FRAME))
    }
    fn tx_commit(&self, len: usize) {
        // SAFETY: the stack wrote the frame between `tx_slot` and here, serialised by its lock.
        let buf: &[u8; MAX_FRAME] = unsafe { &*self.tx_buf.get() };
        self.tx.lock().push_back(buf[..len.min(MAX_FRAME)].to_vec());
    }
    fn tx_flush(&self) {
        self.wake.set();
    }
    fn rx_dropped(&self) -> u64 {
        self.rx_dropped.load(Ordering::Relaxed)
    }
    fn wireless(&self) -> bool {
        true
    }
}

/// An SSID for logs: printable ASCII kept, the rest escaped.
pub struct Ssid<'a>(pub &'a [u8]);

impl core::fmt::Display for Ssid<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("\"")?;
        for &c in self.0 {
            if (0x20..0x7f).contains(&c) && c != b'"' && c != b'\\' {
                core::fmt::Write::write_char(f, c as char)?;
            } else {
                write!(f, "\\x{:02x}", c)?;
            }
        }
        f.write_str("\"")
    }
}

/// Starts one active scan of every channel ("escan"); results come as events.
pub fn start_escan(bus: &mut Bus) -> Result<(), BusError> {
    let mut p = [0u8; 72];
    p[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
    p[4..6].copy_from_slice(&1u16.to_le_bytes()); // action: start
    p[6..8].copy_from_slice(&0x1234u16.to_le_bytes()); // sync id
    let sp = 8;
    p[sp + 36..sp + 42].fill(0xff); // any BSSID
    p[sp + 42] = 2; // any BSS type
    for o in [44, 48, 52, 56] {
        p[sp + o..sp + o + 4].copy_from_slice(&(-1i32).to_le_bytes()); // firmware defaults
    }
    bus.set_var("escan", &p)
}

/// Adds the BSSs of one escan result (wl_escan_result: buflen, version, sync id, count, BSS
/// infos) to `out`: one entry per (name, security), the strongest signal kept. Hidden networks
/// (no name) are left out. `_pad` carries 1 for a WPA1-only network.
fn add_results(d: &[u8], out: &mut Vec<WifiNetwork>) {
    if d.len() < 12 {
        return;
    }
    let count = u16::from_le_bytes([d[10], d[11]]) as usize;
    let mut off = 12;
    for _ in 0..count {
        let Some(b) = d.get(off..) else { break };
        if b.len() < 128 {
            break;
        }
        let len = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
        let b = &b[..len.clamp(128, b.len())];
        let sl = (b[18] as usize).min(w::SSID_MAX);
        let cap = u16::from_le_bytes([b[16], b[17]]);
        let rssi = i16::from_le_bytes([b[78], b[79]]) as i32;
        let (security, wpa1) = security(b, cap);
        if sl > 0 && !b[19..19 + sl].iter().all(|&c| c == 0) {
            let mut n = WifiNetwork {
                ssid_len: sl as u8,
                channel: b[72],
                security,
                _pad: wpa1 as u8,
                rssi,
                ..WifiNetwork::default()
            };
            n.ssid[..sl].copy_from_slice(&b[19..19 + sl]);
            n.bssid.copy_from_slice(&b[8..14]);
            let full = out.len() >= 64;
            match out
                .iter_mut()
                .find(|o| o.ssid == n.ssid && o.ssid_len == n.ssid_len && o.security == security)
            {
                Some(o) if o.rssi < rssi => *o = n,
                Some(_) => {}
                None if !full => out.push(n),
                None => {}
            }
        }
        if len == 0 {
            break;
        }
        off += len;
    }
}

/// The network's security from its information elements (RSN, WPA), else the privacy bit.
/// Returns (`SECURITY_*`, WPA1 only).
fn security(b: &[u8], cap: u16) -> (u8, bool) {
    let ie_off = u16::from_le_bytes([b[116], b[117]]) as usize;
    let ie_len = u32::from_le_bytes([b[120], b[121], b[122], b[123]]) as usize;
    let ies = b.get(ie_off..ie_off.saturating_add(ie_len)).unwrap_or(&[]);
    let (mut psk, mut sae, mut eap, mut wpa) = (false, false, false, false);
    let mut i = 0;
    while i + 2 <= ies.len() {
        let (id, l) = (ies[i], ies[i + 1] as usize);
        let Some(e) = ies.get(i + 2..i + 2 + l) else {
            break;
        };
        if id == 48 && e.len() >= 8 {
            // version, group cipher, pairwise count + suites, AKM count + suites
            let pc = u16::from_le_bytes([e[6], e[7]]) as usize;
            let a = 8 + pc * 4;
            if let Some(c) = e.get(a..a + 2) {
                let ac = u16::from_le_bytes([c[0], c[1]]) as usize;
                for k in 0..ac {
                    if let Some(s) = e.get(a + 2 + k * 4..a + 6 + k * 4)
                        && s[..3] == [0x00, 0x0f, 0xac]
                    {
                        match s[3] {
                            2 | 6 => psk = true,
                            8 => sae = true,
                            1 | 5 => eap = true,
                            _ => {}
                        }
                    }
                }
            }
        } else if id == 221 && e.len() >= 4 && e[..4] == [0x00, 0x50, 0xf2, 0x01] {
            wpa = true;
        }
        i += 2 + l;
    }
    if psk {
        (w::SECURITY_WPA2, false)
    } else if sae {
        (w::SECURITY_WPA3, false)
    } else if eap {
        (w::SECURITY_ENTERPRISE, false)
    } else if wpa {
        (w::SECURITY_WPA2, true)
    } else if cap & 0x10 != 0 {
        (w::SECURITY_WEP, false)
    } else {
        (w::SECURITY_OPEN, false)
    }
}

/// The saved network's record (kernel-only: the `SECRET_*` syscalls refuse `sys-` names).
const RECORD: &str = "sys-wifi";
/// Present while the radio is switched off ([`Wlan::set_power`]).
const OFF_RECORD: &str = "sys-wifi-off";
const RECORD_VERSION: u8 = 1;

/// Record: version, name length, name, key length, key, flags (bit 0: WPA1-only).
fn save(ssid: &[u8], psk: &[u8], wpa1: bool) -> Result<(), Error> {
    let vol = crate::fs::secret_volume().ok_or(Error::NOT_FOUND)?;
    let mut rec = crate::fs::secrets::SecretBuf::zeroed(4 + ssid.len() + psk.len());
    {
        let b = rec.as_mut_slice();
        b[0] = RECORD_VERSION;
        b[1] = ssid.len() as u8;
        b[2..2 + ssid.len()].copy_from_slice(ssid);
        let k = 2 + ssid.len();
        b[k] = psk.len() as u8;
        b[k + 1..k + 1 + psk.len()].copy_from_slice(psk);
        b[k + 1 + psk.len()] = wpa1 as u8;
    }
    crate::fs::secrets::write(&*vol, RECORD, rec.as_slice())
}

/// (name, key, WPA1-only) of a record.
fn decode(b: &[u8]) -> Option<(&[u8], &[u8], bool)> {
    if *b.first()? != RECORD_VERSION {
        return None;
    }
    let sl = *b.get(1)? as usize;
    let ssid = b.get(2..2 + sl)?;
    let pl = *b.get(2 + sl)? as usize;
    let psk = b.get(3 + sl..3 + sl + pl)?;
    let flags = *b.get(3 + sl + pl)?;
    (sl > 0 && sl <= w::SSID_MAX && pl <= w::PSK_MAX).then_some((ssid, psk, flags & 1 != 0))
}
