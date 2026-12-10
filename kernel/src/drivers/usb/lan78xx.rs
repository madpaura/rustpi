//! Microchip LAN7800 USB gigabit Ethernet (`0424:7800`): the Raspberry Pi 3 Model B+'s wired
//! network (the Ethernet half of its LAN7515), also sold as USB adapters. **Experimental**: written
//! from the chip's Linux driver (`lan78xx`) and not yet run on hardware.
//!
//! Same shape as the Model B's [`smsc95xx`](super::smsc95xx): vendor control requests read and
//! write 32-bit registers; bulk IN carries received frames, bulk OUT frames to send, interrupt IN
//! status (here, PHY events). One frame per transfer both ways (no multiple-frame packing, no
//! burst cap, no checksum offload); the framing itself is `vibe_usb::lan78xx` (host-tested).
//! The MAC follows the PHY's speed and duplex by itself (MAC_CR auto bits), so link changes only
//! update the carrier.
//!
//! Threads, so nothing sleeps in interrupt context: `eth-rx` keeps a bulk-IN transfer pending
//! (the chip NAKs while it has nothing, USB_CFG0.BIR, and the DWC2 retries NAKs itself: an idle
//! link costs no CPU), `eth-tx` sends what the stack queued, `eth-link` reads the PHY when the
//! interrupt endpoint reports an event.
//!
//! The MAC address is the board's from the firmware (the B+ has no EEPROM on the LAN7515); on
//! another board (an adapter), a random locally administered one.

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
use crate::sync::{Event, SpinLock};
use crate::{info, sched, warn};
use vibe_usb::desc::{Interface, TransferType};
use vibe_usb::lan78xx::{self as frame, Rx};
use vibe_usb::setup::Setup;

const VENDOR_MICROCHIP: u16 = 0x0424;

// Registers (Linux `lan78xx.h`).
const ID_REV: u16 = 0x00;
const INT_STS: u16 = 0x0c;
const HW_CFG: u16 = 0x10;
const PMT_CTL: u16 = 0x14;
const USB_CFG0: u16 = 0x80;
const BURST_CAP: u16 = 0x90;
const BULK_IN_DLY: u16 = 0x94;
const INT_EP_CTL: u16 = 0x98;
const RFE_CTL: u16 = 0xb0;
const FCT_RX_CTL: u16 = 0xc0;
const FCT_TX_CTL: u16 = 0xc4;
const FCT_RX_FIFO_END: u16 = 0xc8;
const FCT_TX_FIFO_END: u16 = 0xcc;
const FCT_FLOW: u16 = 0xd0;
const MAC_CR: u16 = 0x100;
const MAC_RX: u16 = 0x104;
const MAC_TX: u16 = 0x108;
const FLOW: u16 = 0x10c;
const RX_ADDRH: u16 = 0x118;
const RX_ADDRL: u16 = 0x11c;
const MII_ACC: u16 = 0x120;
const MII_DATA: u16 = 0x124;
const MAF_HI0: u16 = 0x400;
const MAF_LO0: u16 = 0x404;

const HW_CFG_LRST: u32 = 1 << 1;
const HW_CFG_MEF: u32 = 1 << 4;
const HW_CFG_LED0_EN: u32 = 1 << 20;
const HW_CFG_LED1_EN: u32 = 1 << 21;
const PMT_CTL_PHY_RST: u32 = 1 << 4;
const PMT_CTL_READY: u32 = 1 << 7;
const USB_CFG_BCE: u32 = 1 << 5;
const USB_CFG_BIR: u32 = 1 << 6;
const INT_EP_PHY: u32 = 1 << 17;
const INT_STS_PHY: u32 = 1 << 17;
const RFE_CTL_DA_PERFECT: u32 = 1 << 1;
const RFE_CTL_BCAST_EN: u32 = 1 << 10;
const FCT_EN: u32 = 1 << 31;
const MAC_CR_AUTO_SPEED: u32 = 1 << 11;
const MAC_CR_AUTO_DUPLEX: u32 = 1 << 12;
const MAC_RX_RXEN: u32 = 1 << 0;
const MAC_RX_MAX_SIZE_SHIFT: u32 = 16;
const MAC_RX_MAX_SIZE_MASK: u32 = 0x3fff_0000;
const MAC_TX_TXEN: u32 = 1 << 0;
const MII_BUSY: u32 = 1 << 0;
const MII_WRITE: u32 = 1 << 1;
const MAF_HI_VALID: u32 = 1 << 31;
/// The chip's FIFOs (12 KiB each way), in 512-byte units less one, as Linux sets them.
const FIFO_END: u32 = (12 * 1024 - 512) / 512;

// PHY (internal, address 1): standard registers and the LAN88xx's interrupt pair.
const PHY_ADDR: u32 = 1;
const MII_BMCR: u32 = 0;
const MII_BMSR: u32 = 1;
const MII_ADVERTISE: u32 = 4;
const MII_LPA: u32 = 5;
const MII_CTRL1000: u32 = 9;
const MII_STAT1000: u32 = 10;
const PHY_INT_MASK: u32 = 0x19;
const PHY_INT_STS: u32 = 0x1a;
const PHY_INT_PIN_EN: u16 = 0x8000;
const PHY_INT_LINK_CHANGE: u16 = 0x6000;
const BMCR_RESET: u16 = 0x8000;
const BMCR_ANENABLE: u16 = 0x1000;
const BMCR_ANRESTART: u16 = 0x0200;
const BMSR_LSTATUS: u16 = 0x0004;
/// 100 and 10 Mbit/s, full and half duplex, 802.3, symmetric pause.
const ADVERTISE_ALL: u16 = 0x05e1;
const ADVERTISE_1000FULL: u16 = 0x0200;
const LPA_1000FULL: u16 = 0x0800;
const LPA_100FULL: u16 = 0x0100;
const LPA_100HALF: u16 = 0x0080;
const LPA_10FULL: u16 = 0x0040;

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

    fn modify(&self, reg: u16, clear: u32, set: u32) -> Result<(), XferError> {
        let v = self.read(reg)?;
        self.write(reg, (v & !clear) | set)
    }

    /// Waits until `reg & mask == want` (bounded at about `ms`, sleeping).
    fn wait(&self, reg: u16, mask: u32, want: u32, ms: u32) -> Result<bool, XferError> {
        for _ in 0..ms {
            if self.read(reg)? & mask == want {
                return Ok(true);
            }
            sched::sleep(Duration::from_millis(1));
        }
        Ok(false)
    }

    fn mdio(&self, idx: u32, write: Option<u16>) -> Result<u16, XferError> {
        self.wait(MII_ACC, MII_BUSY, 0, 100)?;
        if let Some(v) = write {
            self.write(MII_DATA, v as u32)?;
        }
        let w = if write.is_some() { MII_WRITE } else { 0 };
        self.write(MII_ACC, PHY_ADDR << 11 | (idx & 0x1f) << 6 | w | MII_BUSY)?;
        self.wait(MII_ACC, MII_BUSY, 0, 100)?;
        Ok(self.read(MII_DATA)? as u16)
    }
}

pub struct Lan78xx {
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
}

// SAFETY: `tx_buf` is only touched between `tx_slot` and `tx_commit`, which the network stack
// serialises (its lock); everything else is atomics and locks.
unsafe impl Sync for Lan78xx {}
// SAFETY: as above; the raw buffer holds plain bytes.
unsafe impl Send for Lan78xx {}

/// Whether `vendor:product` is a LAN7800 (the B+'s LAN7515 shows its Ethernet as one).
pub fn matches(vendor: u16, product: u16) -> bool {
    vendor == VENDOR_MICROCHIP && product == 0x7800
}

/// A LAN7800 in use (kept by the bus until the device goes away).
pub struct Handle(&'static Lan78xx);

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
        let mut m = [0u8; 6];
        let _ = crate::random::fill(&mut m);
        m[0] = (m[0] & 0xfe) | 0x02;
        m
    });
    let id = ctl.read(ID_REV).unwrap_or(0);
    info!(
        "eth: LAN78xx chip {:#06x} rev {} (experimental driver)",
        id >> 16,
        id & 0xffff
    );
    if let Err(e) = reset(&ctl, &mac) {
        warn!("eth: LAN78xx bring-up failed: {:?}", e);
        return None;
    }
    let bulk = |e: vibe_usb::desc::Endpoint| Target {
        addr: t.addr,
        ep: e.number(),
        ep_type: EpType::Bulk,
        max_packet: e.max_packet,
        speed: t.speed,
        tt: t.tt,
    };
    let dev: &'static Lan78xx = crate::drivers::virtio::leak(Lan78xx {
        name: net::next_wired_name(),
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
    });
    if let Some(e) = eint {
        let it = Target {
            ep: e.number(),
            ep_type: EpType::Interrupt,
            max_packet: e.max_packet,
            ..bulk(e)
        };
        let ms = interval_ms(t.speed, e.interval).max(8);
        if let Err(err) =
            hc.start_interrupt_in(it, ms, status_report, dev as *const Lan78xx as usize)
        {
            warn!("eth: no status pipe ({:?}): link changes seen every 10 s", err);
        }
    }
    let spawn = |name: &str, f: fn(&'static Lan78xx)| {
        if sched::spawn(name, move || f(dev)).is_err() {
            warn!("eth: cannot start {}", name);
        }
    };
    spawn("eth-rx", rx_thread);
    spawn("eth-tx", tx_thread);
    spawn("eth-link", link_thread);
    info!(
        "eth: {} LAN78xx, MAC {}",
        dev.name,
        mac.iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    );
    crate::hwinfo::set("ethernet.chip", "Microchip LAN7800 (USB, experimental driver)");
    net::register(dev);
    Some(Handle(dev))
}

/// Resets the chip and programs it (Linux's `lan78xx_reset` order, without the offloads).
fn reset(c: &Ctl, mac: &[u8; 6]) -> Result<(), XferError> {
    c.modify(HW_CFG, 0, HW_CFG_LRST)?;
    if !c.wait(HW_CFG, HW_CFG_LRST, 0, 1000)? {
        warn!("eth: lite reset did not finish");
    }
    // The address, for the receive filter's perfect match too.
    let lo = u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]);
    let hi = u32::from_le_bytes([mac[4], mac[5], 0, 0]);
    c.write(RX_ADDRL, lo)?;
    c.write(RX_ADDRH, hi)?;
    c.write(MAF_LO0, lo)?;
    c.write(MAF_HI0, hi | MAF_HI_VALID)?;
    // NAK an empty bulk-IN (hardware retries, no CPU); one frame per transfer.
    c.modify(USB_CFG0, USB_CFG_BCE, USB_CFG_BIR)?;
    c.write(BURST_CAP, 0)?;
    c.write(BULK_IN_DLY, 0x800)?;
    // The jack's two LEDs (link/activity, speed), as the B+'s device tree asks.
    c.modify(HW_CFG, HW_CFG_MEF, HW_CFG_LED0_EN | HW_CFG_LED1_EN)?;
    c.write(FCT_RX_FIFO_END, FIFO_END)?;
    c.write(FCT_TX_FIFO_END, FIFO_END)?;
    c.write(INT_STS, !0)?;
    c.write(FLOW, 0)?;
    c.write(FCT_FLOW, 0)?;
    c.write(RFE_CTL, RFE_CTL_BCAST_EN | RFE_CTL_DA_PERFECT)?;
    // The PHY: reset through the chip, wait until it is ready.
    c.modify(PMT_CTL, 0, PMT_CTL_PHY_RST)?;
    if !c.wait(PMT_CTL, PMT_CTL_PHY_RST | PMT_CTL_READY, PMT_CTL_READY, 1000)? {
        warn!("eth: PHY reset did not finish");
    }
    c.modify(MAC_CR, 0, MAC_CR_AUTO_SPEED | MAC_CR_AUTO_DUPLEX)?;
    c.modify(MAC_TX, 0, MAC_TX_TXEN)?;
    c.modify(FCT_TX_CTL, 0, FCT_EN)?;
    // Frames up to 1518 bytes + CRC.
    c.modify(
        MAC_RX,
        MAC_RX_MAX_SIZE_MASK,
        ((MAX_FRAME as u32 + 4) << MAC_RX_MAX_SIZE_SHIFT) & MAC_RX_MAX_SIZE_MASK,
    )?;
    c.modify(MAC_RX, 0, MAC_RX_RXEN)?;
    c.modify(FCT_RX_CTL, 0, FCT_EN)?;
    // PHY: advertise everything up to 1000 full, auto-negotiate, interrupt on link changes.
    c.mdio(MII_BMCR, Some(BMCR_RESET))?;
    for _ in 0..50 {
        if c.mdio(MII_BMCR, None)? & BMCR_RESET == 0 {
            break;
        }
        sched::sleep(Duration::from_millis(10));
    }
    c.mdio(MII_ADVERTISE, Some(ADVERTISE_ALL))?;
    c.mdio(MII_CTRL1000, Some(ADVERTISE_1000FULL))?;
    c.mdio(PHY_INT_MASK, Some(0))?;
    c.mdio(PHY_INT_STS, None)?; // clears it
    c.mdio(PHY_INT_MASK, Some(PHY_INT_PIN_EN | PHY_INT_LINK_CHANGE))?;
    c.mdio(MII_BMCR, Some(BMCR_ANENABLE | BMCR_ANRESTART))?;
    c.write(INT_EP_CTL, INT_EP_PHY)?;
    Ok(())
}

fn status_report(ctx: usize, data: Result<&[u8], XferError>) {
    // SAFETY: `ctx` is the leaked, never freed `Lan78xx` (see `attach`).
    let d = unsafe { &*(ctx as *const Lan78xx) };
    if let Ok(b) = data
        && b.len() >= 4
        && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & INT_STS_PHY != 0
    {
        d.link_wake.set();
    }
}

fn link_thread(d: &'static Lan78xx) {
    loop {
        if d.gone.load(Ordering::Acquire) {
            return;
        }
        d.link_wake.reset();
        let state = (|| -> Result<(bool, &'static str), XferError> {
            d.ctl.mdio(PHY_INT_STS, None)?;
            d.ctl.write(INT_STS, INT_STS_PHY)?;
            // BMSR latches link loss: read twice for the current state.
            d.ctl.mdio(MII_BMSR, None)?;
            let up = d.ctl.mdio(MII_BMSR, None)? & BMSR_LSTATUS != 0;
            let g = d.ctl.mdio(MII_STAT1000, None)? & (d.ctl.mdio(MII_CTRL1000, None)? << 2);
            let lpa = d.ctl.mdio(MII_LPA, None)? & d.ctl.mdio(MII_ADVERTISE, None)?;
            let speed = if g & LPA_1000FULL != 0 {
                "1000 Mbit/s full duplex"
            } else if lpa & LPA_100FULL != 0 {
                "100 Mbit/s full duplex"
            } else if lpa & LPA_100HALF != 0 {
                "100 Mbit/s half duplex"
            } else if lpa & LPA_10FULL != 0 {
                "10 Mbit/s full duplex"
            } else {
                "10 Mbit/s half duplex"
            };
            Ok((up, speed))
        })();
        let mut next = Duration::from_secs(10);
        match state {
            Ok((up, speed)) => {
                if d.link.swap(up, Ordering::AcqRel) != up {
                    if up {
                        info!("eth: {} link up, {}", d.name, speed);
                    } else {
                        info!("eth: {} link down", d.name);
                    }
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

fn rx_thread(d: &'static Lan78xx) {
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

fn deliver(d: &Lan78xx, b: &[u8]) {
    let mut any = false;
    for r in frame::rx_frames(b, MAX_FRAME) {
        match r {
            Rx::Frame(f) => {
                let mut q = d.rx.lock();
                if q.len() < RX_QUEUE {
                    q.push_back(f.to_vec());
                    any = true;
                } else {
                    d.rx_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Rx::Bad => {
                d.rx_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if any {
        net::wake();
    }
}

fn tx_thread(d: &'static Lan78xx) {
    let mut pid = Pid::Data0;
    let mps = d.bulk_out.max_packet.max(1) as usize;
    let mut pkt = alloc::vec![0u8; MAX_FRAME + frame::TX_HEADER];
    loop {
        if d.gone.load(Ordering::Acquire) {
            return;
        }
        d.tx_wake.reset();
        loop {
            // Not `while let`: the guard would hold the queue's spinlock across the transfer
            // (see the same loop in `smsc95xx`).
            let Some(f) = d.tx.lock().pop_front() else {
                break;
            };
            let len = f.len();
            let h = frame::TX_HEADER;
            pkt[..h].copy_from_slice(&frame::tx_header(len));
            pkt[h..h + len].copy_from_slice(&f);
            match d.ctl.hc.transfer(
                d.bulk_out,
                false,
                pid,
                &mut pkt[..h + len],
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

impl NetDevice for Lan78xx {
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
        self.tx.lock().push_back(buf[..len.min(MAX_FRAME)].to_vec());
    }
    fn tx_flush(&self) {
        self.tx_wake.set();
    }
    fn rx_dropped(&self) -> u64 {
        self.rx_dropped.load(Ordering::Relaxed)
    }
}

/// The chip went away (an adapter unplugged, or the B+'s hub reset): stop the threads' work.
pub fn detach(h: Handle) {
    h.0.gone.store(true, Ordering::Release);
    h.0.link.store(false, Ordering::Release);
    h.0.tx_wake.set();
    h.0.link_wake.set();
    net::wake();
}
