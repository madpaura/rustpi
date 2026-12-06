//! SMSC LAN9512/9514 USB Ethernet (`0424:ec00`): the Raspberry Pi 3 Model B's wired network,
//! the Ethernet half of the chip that is also its USB hub.
//!
//! The chip is driven through vendor control requests (read/write a 32-bit register) and three
//! endpoints: bulk IN (received frames), bulk OUT (frames to send) and interrupt IN (status:
//! here, PHY events). Each received frame comes in its own bulk-IN transfer after a 4-byte status
//! word (frame length including the CRC, error summary); each sent frame goes out after two
//! command words (first/last segment and length). Checksum offload and multiple frames per
//! transfer stay off: one frame per transfer keeps the framing trivial.
//!
//! Threads, so nothing sleeps in interrupt context:
//! * `eth-rx` keeps a bulk-IN transfer pending. The chip NAKs while it has nothing (HW_CFG.BIR)
//!   and the DWC2 retries NAKs itself, so an idle link costs no CPU; frames go to a bounded queue
//!   the network thread empties ([`NetDevice::receive`]).
//! * `eth-tx` sends the frames the stack queued ([`NetDevice::tx_commit`]).
//! * `eth-link` reads the PHY when the interrupt endpoint reports an event (and once at start):
//!   carrier and duplex.
//!
//! The MAC address is the board's, from the firmware (the Pi 3 has no EEPROM on the LAN9514).

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use super::bus::{control, interval_ms};
use super::dwc2::{Dwc2, EpType, MAX_XFER, Pid, Target, XferError};
use crate::drivers::net::{self, NetDevice};
use crate::sync::{Event, Mutex, SpinLock};
use crate::{info, sched, warn};
use vibe_usb::desc::{Interface, TransferType};
use vibe_usb::setup::Setup;

const VENDOR_SMSC: u16 = 0x0424;

// Registers.
const ID_REV: u16 = 0x00;
const INT_STS: u16 = 0x08;
const TX_CFG: u16 = 0x10;
const HW_CFG: u16 = 0x14;
const PM_CTRL: u16 = 0x20;
const LED_GPIO_CFG: u16 = 0x24;
const AFC_CFG: u16 = 0x2c;
const BURST_CAP: u16 = 0x38;
const INT_EP_CTL: u16 = 0x68;
const BULK_IN_DLY: u16 = 0x6c;
const MAC_CR: u16 = 0x100;
const ADDRH: u16 = 0x104;
const ADDRL: u16 = 0x108;
const MII_ADDR: u16 = 0x114;
const MII_DATA: u16 = 0x118;
const FLOW: u16 = 0x11c;
const COE_CR: u16 = 0x130;

const TX_CFG_ON: u32 = 1 << 2;
const HW_CFG_LRST: u32 = 1 << 3;
const HW_CFG_BIR: u32 = 1 << 12;
const HW_CFG_MEF: u32 = 1 << 5;
const HW_CFG_BCE: u32 = 1 << 1;
const PM_CTRL_PHY_RST: u32 = 1 << 4;
const LED_SPD_LNK_FDX: u32 = 0x0111_0000;
const INT_EP_CTL_PHY: u32 = 1 << 15;
const MAC_CR_FDPX: u32 = 1 << 20;
const MAC_CR_TXEN: u32 = 1 << 3;
const MAC_CR_RXEN: u32 = 1 << 2;
const MII_BUSY: u32 = 1 << 0;
const MII_WRITE: u32 = 1 << 1;
const INT_STS_PHY: u32 = 1 << 15;

// PHY (internal, address 1).
const PHY_ADDR: u32 = 1;
const MII_BMCR: u32 = 0;
const MII_BMSR: u32 = 1;
const MII_ADVERTISE: u32 = 4;
const MII_LPA: u32 = 5;
const PHY_INT_SRC: u32 = 29;
const PHY_INT_MASK: u32 = 30;
const BMCR_RESET: u16 = 0x8000;
const BMCR_ANENABLE: u16 = 0x1000;
const BMCR_ANRESTART: u16 = 0x0200;
const BMSR_LSTATUS: u16 = 0x0004;
/// 100 and 10 Mbit/s, full and half duplex, 802.3.
const ADVERTISE_ALL: u16 = 0x01e1;
const LPA_100FULL: u16 = 0x0100;
const LPA_10FULL: u16 = 0x0040;
const LPA_100HALF: u16 = 0x0080;
/// Auto-negotiation complete and link down.
const PHY_INT_ANEG_LINKDOWN: u16 = 0x0040 | 0x0010;

const TX_CMD_A_FIRST: u32 = 1 << 13;
const TX_CMD_A_LAST: u32 = 1 << 12;
const RX_STS_ES: u32 = 1 << 15;

const MTU: usize = 1500;
/// Largest Ethernet frame without CRC (VLAN tag allowed).
const MAX_FRAME: usize = 1518;
const RX_QUEUE: usize = 64;
const TX_QUEUE: usize = 32;

struct Ctl {
    hc: &'static Dwc2,
    t: Target,
}

impl Ctl {
    fn read(&self, reg: u16) -> Result<u32, XferError> {
        let s = Setup {
            request_type: 0xc0,
            request: 0xa1,
            value: 0,
            index: reg,
            length: 4,
        };
        let mut b = [0u8; 4];
        control(self.hc, self.t, s, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn write(&self, reg: u16, v: u32) -> Result<(), XferError> {
        let s = Setup {
            request_type: 0x40,
            request: 0xa0,
            value: 0,
            index: reg,
            length: 4,
        };
        control(self.hc, self.t, s, &mut v.to_le_bytes()).map(|_| ())
    }

    /// Waits until `reg & mask` is clear (bounded, sleeping).
    fn wait_clear(&self, reg: u16, mask: u32) -> Result<bool, XferError> {
        for _ in 0..100 {
            if self.read(reg)? & mask == 0 {
                return Ok(true);
            }
            sched::sleep(Duration::from_millis(1));
        }
        Ok(false)
    }

    fn mdio(&self, idx: u32, write: Option<u16>) -> Result<u16, XferError> {
        self.wait_clear(MII_ADDR, MII_BUSY)?;
        if let Some(v) = write {
            self.write(MII_DATA, v as u32)?;
        }
        let w = if write.is_some() { MII_WRITE } else { 0 };
        self.write(MII_ADDR, PHY_ADDR << 11 | (idx & 0x1f) << 6 | w | MII_BUSY)?;
        self.wait_clear(MII_ADDR, MII_BUSY)?;
        Ok(self.read(MII_DATA)? as u16)
    }
}

pub struct Smsc {
    name: String,
    mac: [u8; 6],
    ctl: Ctl,
    bulk_in: Target,
    bulk_out: Target,
    link: AtomicBool,
    gone: AtomicBool,
    rx: SpinLock<VecDeque<Vec<u8>>>,
    rx_dropped: AtomicU64,
    tx: SpinLock<VecDeque<Vec<u8>>>,
    /// The frame the stack is writing ([`NetDevice::tx_slot`]); the stack serialises callers.
    tx_buf: UnsafeCell<[u8; MAX_FRAME]>,
    tx_wake: Event,
    link_wake: Event,
    /// The stack found the queue full: wake it once room is back.
    tx_blocked: AtomicBool,
    /// MAC_CR as last written (duplex follows the PHY).
    mac_cr: Mutex<u32>,
}

// SAFETY: `tx_buf` is only touched between `tx_slot` and `tx_commit`, which the network stack
// serialises (its lock); everything else is atomics and locks.
unsafe impl Sync for Smsc {}
// SAFETY: as above; the raw buffer holds plain bytes.
unsafe impl Send for Smsc {}

/// Whether `vendor:product` is a LAN9512/9514 (or the LAN9500 it is compatible with).
pub fn matches(vendor: u16, product: u16) -> bool {
    vendor == VENDOR_SMSC && matches!(product, 0xec00 | 0x9500 | 0x9e00)
}

/// A LAN95xx in use (kept by the bus until the device goes away).
pub struct Handle(&'static Smsc);

/// Sets up the chip behind control target `t` (its vendor interface `iface`) and registers it
/// as a network device. Thread context (the `usb` thread).
pub fn attach(hc: &'static Dwc2, t: &Target, iface: &Interface) -> Option<Handle> {
    let ep = |tt: TransferType, dir_in: bool| {
        iface
            .endpoints
            .iter()
            .flatten()
            .find(|e| e.transfer == tt && e.is_in() == dir_in)
            .copied()
    };
    let (ein, eout, eint) = (
        ep(TransferType::Bulk, true)?,
        ep(TransferType::Bulk, false)?,
        ep(TransferType::Interrupt, true),
    );
    let ctl = Ctl { hc, t: *t };
    let mac = crate::drivers::bcm2835_mbox::board_mac().unwrap_or_else(|| {
        // Locally administered, unicast, from the RNG (no firmware: not a Pi).
        let mut m = [0u8; 6];
        let _ = crate::random::fill(&mut m);
        m[0] = (m[0] & 0xfe) | 0x02;
        m
    });
    let mac_cr = match reset(&ctl, &mac) {
        Ok(v) => v,
        Err(e) => {
            warn!("eth: LAN95xx bring-up failed: {:?}", e);
            return None;
        }
    };
    let bulk = |e: vibe_usb::desc::Endpoint| Target {
        addr: t.addr,
        ep: e.number(),
        ep_type: EpType::Bulk,
        max_packet: e.max_packet,
        speed: t.speed,
        tt: t.tt,
    };
    let dev: &'static Smsc = crate::drivers::virtio::leak(Smsc {
        name: String::from("eth0"),
        mac,
        ctl,
        bulk_in: bulk(ein),
        bulk_out: bulk(eout),
        link: AtomicBool::new(false),
        gone: AtomicBool::new(false),
        rx: SpinLock::new(VecDeque::with_capacity(RX_QUEUE)),
        rx_dropped: AtomicU64::new(0),
        tx: SpinLock::new(VecDeque::with_capacity(TX_QUEUE)),
        tx_buf: UnsafeCell::new([0; MAX_FRAME]),
        tx_wake: Event::new(),
        link_wake: Event::new(),
        tx_blocked: AtomicBool::new(false),
        mac_cr: Mutex::new(mac_cr),
    });
    if let Some(e) = eint {
        let it = Target {
            ep: e.number(),
            ep_type: EpType::Interrupt,
            max_packet: e.max_packet,
            ..bulk(e)
        };
        let ms = interval_ms(t.speed, e.interval).max(8);
        if let Err(err) = hc.start_interrupt_in(it, ms, status_report, dev as *const Smsc as usize)
        {
            warn!("eth: no status pipe ({:?}): link changes go unnoticed", err);
        }
    }
    let spawn = |name: &str, f: fn(&'static Smsc)| {
        if sched::spawn(name, move || f(dev)).is_err() {
            warn!("eth: cannot start {}", name);
        }
    };
    spawn("eth-rx", rx_thread);
    spawn("eth-tx", tx_thread);
    spawn("eth-link", link_thread);
    let id = ctl_id(&dev.ctl);
    info!(
        "eth: {} LAN95xx (rev {:#x}), MAC {}",
        dev.name,
        id,
        mac.iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    );
    net::register(dev);
    Some(Handle(dev))
}

fn ctl_id(c: &Ctl) -> u32 {
    c.read(ID_REV).unwrap_or(0)
}

/// Resets the chip and programs it; returns MAC_CR.
fn reset(c: &Ctl, mac: &[u8; 6]) -> Result<u32, XferError> {
    c.write(HW_CFG, HW_CFG_LRST)?;
    if !c.wait_clear(HW_CFG, HW_CFG_LRST)? {
        warn!("eth: lite reset did not finish");
    }
    c.write(PM_CTRL, PM_CTRL_PHY_RST)?;
    if !c.wait_clear(PM_CTRL, PM_CTRL_PHY_RST)? {
        warn!("eth: PHY reset did not finish");
    }
    c.write(ADDRL, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]))?;
    c.write(ADDRH, u32::from_le_bytes([mac[4], mac[5], 0, 0]))?;
    // NAK an empty bulk-IN (hardware retries, no CPU), one frame per transfer.
    let hw = c.read(HW_CFG)?;
    c.write(
        HW_CFG,
        (hw | HW_CFG_BIR) & !(HW_CFG_MEF | HW_CFG_BCE) & !(3 << 9),
    )?;
    c.write(BURST_CAP, 0)?;
    c.write(BULK_IN_DLY, 0x2000)?;
    c.write(INT_STS, !0)?;
    c.write(LED_GPIO_CFG, LED_SPD_LNK_FDX)?;
    c.write(FLOW, 0)?;
    c.write(AFC_CFG, 0x00f8_30a1)?;
    c.write(COE_CR, 0)?;
    // PHY: reset, advertise everything, auto-negotiate, interrupt on completion / link loss.
    c.mdio(MII_BMCR, Some(BMCR_RESET))?;
    for _ in 0..50 {
        if c.mdio(MII_BMCR, None)? & BMCR_RESET == 0 {
            break;
        }
        sched::sleep(Duration::from_millis(10));
    }
    c.mdio(MII_ADVERTISE, Some(ADVERTISE_ALL))?;
    c.mdio(PHY_INT_SRC, None)?; // clears it
    c.mdio(PHY_INT_MASK, Some(PHY_INT_ANEG_LINKDOWN))?;
    c.mdio(MII_BMCR, Some(BMCR_ANENABLE | BMCR_ANRESTART))?;
    c.write(INT_EP_CTL, INT_EP_CTL_PHY)?;
    let mac_cr = MAC_CR_TXEN | MAC_CR_RXEN;
    c.write(MAC_CR, mac_cr)?;
    c.write(TX_CFG, TX_CFG_ON)?;
    Ok(mac_cr)
}

fn status_report(ctx: usize, data: Result<&[u8], XferError>) {
    // SAFETY: `ctx` is the leaked, never freed `Smsc` (see `attach`).
    let d = unsafe { &*(ctx as *const Smsc) };
    if let Ok(b) = data
        && b.len() >= 4
        && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & INT_STS_PHY != 0
    {
        d.link_wake.set();
    }
}

fn link_thread(d: &'static Smsc) {
    loop {
        if d.gone.load(Ordering::Acquire) {
            return;
        }
        d.link_wake.reset();
        let state = (|| -> Result<(bool, bool), XferError> {
            d.ctl.mdio(PHY_INT_SRC, None)?;
            d.ctl.write(INT_STS, INT_STS_PHY)?;
            // BMSR latches link loss: read twice for the current state.
            d.ctl.mdio(MII_BMSR, None)?;
            let up = d.ctl.mdio(MII_BMSR, None)? & BMSR_LSTATUS != 0;
            let lpa = d.ctl.mdio(MII_LPA, None)? & d.ctl.mdio(MII_ADVERTISE, None)?;
            let full = lpa & (LPA_100FULL | LPA_10FULL) != 0
                && (lpa & LPA_100FULL != 0 || lpa & LPA_100HALF == 0);
            Ok((up, full))
        })();
        let mut next = Duration::from_secs(10);
        match state {
            Ok((up, full)) => {
                let mut cr = d.mac_cr.lock();
                let want = if full {
                    *cr | MAC_CR_FDPX
                } else {
                    *cr & !MAC_CR_FDPX
                };
                if want != *cr && d.ctl.write(MAC_CR, want).is_ok() {
                    *cr = want;
                }
                drop(cr);
                if d.link.swap(up, Ordering::AcqRel) != up {
                    info!(
                        "eth: {} link {}",
                        d.name,
                        if up {
                            if full {
                                "up, full duplex"
                            } else {
                                "up, half duplex"
                            }
                        } else {
                            "down"
                        }
                    );
                    net::wake();
                }
            }
            Err(e) => {
                warn!("eth: reading the PHY: {:?} (again in 1 s)", e);
                next = Duration::from_secs(1);
            }
        }
        // The status pipe wakes us on PHY events; a slow look every 10 s covers a missed one.
        d.link_wake.wait_timeout(next);
    }
}

fn rx_thread(d: &'static Smsc) {
    let mut buf = alloc::vec![0u8; MAX_XFER];
    let mut pid = Pid::Data0;
    let mps = d.bulk_in.max_packet.max(1) as usize;
    loop {
        if d.gone.load(Ordering::Acquire) {
            return;
        }
        // Waits as long as the line is quiet (NAKs retried by the controller).
        match d
            .ctl
            .hc
            .transfer(d.bulk_in, true, pid, &mut buf, Duration::from_secs(60))
        {
            Ok(n) => {
                pid = pid.after(n.div_ceil(mps).max(1));
                deliver(d, &buf[..n]);
            }
            Err(XferError::Timeout) => {}
            Err(e) => {
                warn!("eth: receive: {:?}", e);
                sched::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Splits a bulk-IN transfer into frames (status word, frame with CRC, padding to 4 bytes).
fn deliver(d: &Smsc, mut b: &[u8]) {
    let mut any = false;
    while b.len() >= 4 {
        let sts = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let len = ((sts >> 16) & 0x3fff) as usize;
        if len < 4 + 14 || 4 + len > b.len() {
            break;
        }
        if sts & RX_STS_ES == 0 && len - 4 <= MAX_FRAME {
            let mut q = d.rx.lock();
            if q.len() < RX_QUEUE {
                q.push_back(b[4..4 + len - 4].to_vec());
                any = true;
            } else {
                d.rx_dropped.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            d.rx_dropped.fetch_add(1, Ordering::Relaxed);
        }
        let used = (4 + len).next_multiple_of(4);
        b = &b[used.min(b.len())..];
    }
    if any {
        net::wake();
    }
}

fn tx_thread(d: &'static Smsc) {
    let mut pid = Pid::Data0;
    let mps = d.bulk_out.max_packet.max(1) as usize;
    let mut pkt = alloc::vec![0u8; MAX_FRAME + 8];
    loop {
        if d.gone.load(Ordering::Acquire) {
            return;
        }
        d.tx_wake.reset();
        loop {
            // Not `while let`: its condition's guard would live through the body, holding the
            // queue's spinlock (IRQs masked) across the transfer, which sleeps until the USB
            // interrupt. The stack queueing the next frame then spins on the lock with IRQs
            // masked on the CPU that takes that interrupt: both wait forever (seen on the Pi
            // under a steady download).
            let Some(f) = d.tx.lock().pop_front() else {
                break;
            };
            let len = f.len();
            pkt[0..4].copy_from_slice(&(len as u32 | TX_CMD_A_FIRST | TX_CMD_A_LAST).to_le_bytes());
            pkt[4..8].copy_from_slice(&(len as u32).to_le_bytes());
            pkt[8..8 + len].copy_from_slice(&f);
            match d.ctl.hc.transfer(
                d.bulk_out,
                false,
                pid,
                &mut pkt[..8 + len],
                Duration::from_secs(2),
            ) {
                Ok(n) => pid = pid.after(n.div_ceil(mps).max(1)),
                Err(e) => warn!("eth: send: {:?}", e),
            }
            if d.tx_blocked.swap(false, Ordering::AcqRel) {
                net::wake();
            }
        }
        d.tx_wake.wait();
    }
}

impl NetDevice for Smsc {
    fn name(&self) -> &str {
        &self.name
    }
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        self.link.load(Ordering::Acquire) && !self.gone.load(Ordering::Acquire)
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
        let frame = &buf[..len.min(MAX_FRAME)];
        self.tx.lock().push_back(frame.to_vec());
    }
    fn tx_flush(&self) {
        self.tx_wake.set();
    }
    fn rx_dropped(&self) -> u64 {
        self.rx_dropped.load(Ordering::Relaxed)
    }
}

/// The chip went away (only if its hub did: it is on the board): stop the threads' work.
pub fn detach(h: Handle) {
    h.0.gone.store(true, Ordering::Release);
    h.0.link.store(false, Ordering::Release);
    h.0.tx_wake.set();
    h.0.link_wake.set();
    net::wake();
}
