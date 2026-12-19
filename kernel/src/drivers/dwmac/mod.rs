//! Wired Ethernet on the Amlogic S905X3 boards (Banana Pi BPI-M5 / M2 Pro): a Synopsys
//! DesignWare GMAC 3.70a (normal descriptors, ring mode) behind Amlogic's glue, an MDIO
//! multiplexer, and a Realtek RTL8211F gigabit PHY on RGMII. Facts: `docs/bpi-m5-net-mmc.md`
//! Part A; everything that needs no hardware (register values, descriptors, rings, the PHY) is
//! the host-tested `vibe-gmac`.
//!
//! # Who runs what
//!
//! * The late-init stage `dwmac` ([`init`], init thread, well under a millisecond): finds an
//!   available `amlogic,meson-g12a-dwmac` node (silent on any other machine), reads what the
//!   tree says ([`glue::parse`]), switches the ETH memory power domain and the clock gates on,
//!   reads the core's version and HW feature register (refuses enhanced descriptors), picks the
//!   MAC address (tree, else the MAC registers as the firmware left them, read before any reset,
//!   else random), allocates the rings and buffers, installs the interrupt handler (line not yet
//!   enabled) and registers the interface with the link down, so the `net` stage after it finds
//!   it. It then starts the `eth` thread and returns.
//! * The `eth` thread: the rest of the platform (PRG_ETH0/1, the MDIO multiplexer, the pins,
//!   the PHY's hardware reset and its 1 s wait), the PHY's set-up over MDIO, the DMA's stop and
//!   software reset, the MAC/DMA programming; then it watches the link: once a second (a
//!   one-shot sleep, never a spin) it reads the PHY and applies speed and duplex to the MAC.
//!   That timer is the one deliberate exception to interrupt-driven I/O here: the PHY's
//!   interrupt line goes through the GPIO interrupt controller (`gpio_intc`), whose register
//!   facts are not in the fact sheet, and the MAC's RGMII in-band status interrupt is
//!   unverified for this PHY. One MDIO read sequence per second costs well under a millisecond.
//! * The interrupt (SPI 8): reads and clears the DMA status, masks the receive (and, when
//!   armed, transmit) interrupt, counts abnormal conditions, and only wakes the network thread.
//! * The network thread ([`NetDevice::receive`], `tx_*`): every frame is handled there: received
//!   frames straight out of the DMA buffers, transmit frames built in place (zero copy from the
//!   stack's side). The receive interrupt is re-armed when the ring is drained (one interrupt
//!   per burst); transmit completions are reclaimed lazily and the transmit interrupt is armed
//!   only while the ring is full.
//!
//! # Memory
//!
//! The GMAC is not cache-coherent (no `dma-coherent`): both descriptor rings live in one page of
//! Normal Non-cacheable memory ([`Pool`], shared with the xHCI driver), the buffers in cacheable
//! memory with explicit maintenance (A.12): a transmit buffer is cleaned before its descriptor
//! is handed over; a receive buffer is cleaned and invalidated before the DMA gets it and
//! invalidated again before it is read. Everything is below 4 GiB.
//!
//! Boot arguments: `dwmac=off` skips the driver; otherwise `dwmac=` takes a comma-separated
//! list ([`diag::Opts`]): `promisc` receives every frame (a test of the MAC address filter),
//! `fast` advertises 10/100 only, `slow` 10 only, `noeee` turns the PHY's EEE off, `flap`
//! restarts autonegotiation once, 10 s after the first link-up (a link flap without touching
//! the cable). `debug` logs each MDIO access of the set-up and dumps descriptors on receive
//! errors. Always: the transmit path's state (MAC, DMA, MMC, glue, PHY) at link-up, 5 s and
//! 30 s later and at link-down, and the first transmit errors with their TDES0.

mod diag;
mod glue;
mod mac;
#[cfg(feature = "selftest")]
mod tests;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use vibe_fdt::{Fdt, Node};
use vibe_gmac::desc::{Rx, RxError, TxError};
use vibe_gmac::phy::{self, Mdio};
use vibe_gmac::regs::{self, HwFeature, Speed, Version, dma, mac as macreg};
use vibe_gmac::ring::{DescMem, RxRing, TxRing};

use crate::drivers::meson_usb::{Fail, Io, Windows};
use crate::drivers::net::{self, NetDevice};
use crate::drivers::usb::xhci::mem::{Bounce, Mem, Pool, rmb, wmb};
use crate::mm::PAGE_SIZE;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, Mutex, SpinLock};
use crate::time::Instant;
use crate::{bootargs, debug, dtb, info, irq, sched, warn};

use glue::{Layout, MacSource};

const RX_SLOTS: usize = 128;
const TX_SLOTS: usize = 64;
/// Buffer stride (64-byte aligned, no cache line shared between two buffers).
const SLOT: usize = 2048;
/// RBS1: Linux's buffer size for MTU 1500 (1500 + 14 + 8 + 4 = 1526 bytes fit).
const RX_BUF: usize = 1536;
/// Largest frame handed to the DMA (without FCS: the MAC appends it).
const TX_CAP: usize = 1536;
const MTU: usize = 1500;
const LINK_PERIOD: Duration = Duration::from_secs(1);
/// `dwmac=flap`: how long after the first link-up autonegotiation is restarted.
const FLAP_AFTER: Duration = Duration::from_secs(10);
/// Seconds without a link before saying so once: the RTL8211F can spend more than 6 s failing
/// gigabit before it falls back to 100 Mbit/s by itself (bench), so give it about 15.
const NO_LINK_NOTE_S: u64 = 15;
/// Interrupts in a row that cleared nothing before the line is turned off.
const SPURIOUS_MAX: u32 = 10_000;
/// Receive error frames described in the log with `debug`.
const RX_ERROR_DUMPS: u64 = 20;
/// Transmit errors described in the log (each with its TDES0).
const TX_ERROR_LOGS: u64 = 20;
/// After a link-up, when the transmit path's state is logged again (frames counted by the MAC,
/// errors, the PHY): frames that leave the MAC but never reach the network show here.
const LINK_REPORTS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];
/// The interrupts enabled while running: Linux's set without the transmit interrupt (armed
/// only while the transmit ring is full).
const IE_RUNNING: u32 = dma::IE_DEFAULT & !dma::IE_TIE;

/// A ring's descriptors in the uncached page.
struct Descs {
    mem: Mem,
    off: usize,
}

impl DescMem for Descs {
    fn read(&mut self, idx: usize, word: usize) -> u32 {
        self.mem.read32(self.off + idx * vibe_gmac::desc::DESC_BYTES + 4 * word)
    }
    fn write(&mut self, idx: usize, word: usize, v: u32) {
        self.mem
            .write32(self.off + idx * vibe_gmac::desc::DESC_BYTES + 4 * word, v)
    }
    fn barrier(&mut self) {
        wmb();
    }
}

struct RxState {
    ring: RxRing,
    descs: Descs,
}

struct TxState {
    ring: TxRing,
    descs: Descs,
    /// The descriptor whose buffer the stack is writing (between `tx_slot` and `tx_commit`).
    reserved: Option<usize>,
    queued: usize,
}

/// Counters (relaxed atomics: statistics only).
#[derive(Default)]
struct Stats {
    rx_frames: AtomicU64,
    rx_bytes: AtomicU64,
    rx_crc: AtomicU64,
    rx_overflow: AtomicU64,
    rx_length: AtomicU64,
    rx_mii: AtomicU64,
    rx_giant: AtomicU64,
    rx_runt: AtomicU64,
    rx_other: AtomicU64,
    rx_fragments: AtomicU64,
    tx_frames: AtomicU64,
    tx_bytes: AtomicU64,
    tx_errors: AtomicU64,
    tx_carrier: AtomicU64,
    tx_full: AtomicU64,
    irqs: AtomicU64,
    dma_rx_suspended: AtomicU64,
    dma_overflow: AtomicU64,
    dma_underflow: AtomicU64,
    dma_stopped: AtomicU64,
    mac_irqs: AtomicU64,
}

impl Stats {
    fn rx_errors(&self) -> u64 {
        [
            &self.rx_crc,
            &self.rx_overflow,
            &self.rx_length,
            &self.rx_mii,
            &self.rx_giant,
            &self.rx_runt,
            &self.rx_other,
        ]
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum()
    }
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

pub struct Dwmac {
    /// The GMAC registers (MAC at 0, DMA at 0x1000).
    regs: MmioRegion,
    intid: u32,
    mac: [u8; 6],
    pool: Pool,
    rx_buf: Bounce,
    tx_buf: Bounce,
    rx: Mutex<RxState>,
    tx: Mutex<TxState>,
    /// DMA Interrupt Enable as last written (the interrupt handler and the network thread
    /// both change it).
    ie: SpinLock<u32>,
    /// The DMA is programmed and running: the rings may be used.
    ready: AtomicBool,
    link: AtomicBool,
    /// A fatal bus error stopped the DMA.
    fatal: AtomicBool,
    /// The interrupt line was turned off (an interrupt that clears nothing kept coming).
    irq_off: AtomicBool,
    spurious: AtomicU32,
    /// The transmit ring was full: the transmit interrupt is armed.
    tx_waiting: AtomicBool,
    /// `tx_slot` refused (full or not ready): wake the stack when that changes.
    tx_blocked: AtomicBool,
    /// Wakes the `eth` thread early (fatal error).
    wake: Event,
    stats: Stats,
}

impl Dwmac {
    fn rx_va(&self, i: usize) -> usize {
        self.rx_buf.va() + i * SLOT
    }
    fn rx_bus(&self, i: usize) -> u32 {
        (self.rx_buf.bus() + (i * SLOT) as u64) as u32
    }
    fn tx_va(&self, i: usize) -> usize {
        self.tx_buf.va() + i * SLOT
    }
    fn tx_bus(&self, i: usize) -> u32 {
        (self.tx_buf.bus() + (i * SLOT) as u64) as u32
    }

    /// Changes the DMA Interrupt Enable bits (thread or interrupt context).
    fn ie_update(&self, set: u32, clear: u32) {
        let mut ie = self.ie.lock();
        let v = (*ie & !clear) | set;
        if v != *ie {
            *ie = v;
            self.regs.write32(dma::INT_EN, v);
        }
    }

    fn reclaim(&self, st: &mut TxState) {
        let stats = &self.stats;
        st.ring.reclaim(&mut st.descs, &mut |i, s| {
            match vibe_gmac::desc::tx_result(s) {
                Ok(()) => return,
                Err(TxError::NoCarrier | TxError::LossOfCarrier) => {
                    bump(&stats.tx_errors);
                    bump(&stats.tx_carrier);
                }
                Err(_) => bump(&stats.tx_errors),
            }
            if stats.tx_errors.load(Ordering::Relaxed) <= TX_ERROR_LOGS {
                warn!(
                    "dwmac: transmit error in descriptor {}: {}",
                    i,
                    diag::tdes0_text(s)
                );
            }
        });
    }

    fn count_rx_error(&self, e: RxError) {
        let s = &self.stats;
        bump(match e {
            RxError::Crc => &s.rx_crc,
            RxError::Overflow => &s.rx_overflow,
            RxError::Length => &s.rx_length,
            RxError::Mii => &s.rx_mii,
            RxError::Giant | RxError::TooLong => &s.rx_giant,
            RxError::Runt => &s.rx_runt,
            RxError::Watchdog
            | RxError::LateCollision
            | RxError::Descriptor
            | RxError::Other => &s.rx_other,
        });
    }

    /// The counters, for the log.
    fn counters(&self) -> alloc::string::String {
        let s = &self.stats;
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        alloc::format!(
            "rx {} frames {} bytes, errors crc {} overflow {} length {} mii {} giant {} runt {} other {}, split {}; tx {} frames {} bytes, errors {} (carrier {}), ring full {}; interrupts {} (rx suspended {}, dma overflow {}, underflow {}, stopped/timeout {}, mac {})",
            g(&s.rx_frames),
            g(&s.rx_bytes),
            g(&s.rx_crc),
            g(&s.rx_overflow),
            g(&s.rx_length),
            g(&s.rx_mii),
            g(&s.rx_giant),
            g(&s.rx_runt),
            g(&s.rx_other),
            g(&s.rx_fragments),
            g(&s.tx_frames),
            g(&s.tx_bytes),
            g(&s.tx_errors),
            g(&s.tx_carrier),
            g(&s.tx_full),
            g(&s.irqs),
            g(&s.dma_rx_suspended),
            g(&s.dma_overflow),
            g(&s.dma_underflow),
            g(&s.dma_stopped),
            g(&s.mac_irqs)
        )
    }

    /// DMA state and the descriptors at both rings' current positions.
    fn dump(&self, why: &str) {
        let r = |o: usize| self.regs.read32(o);
        let s = r(dma::STATUS);
        warn!(
            "dwmac: {}: DMA status {:#010x} (receive {}, transmit {}), operation mode {:#010x}, interrupt enable {:#010x}, current RX descriptor {:#010x} buffer {:#010x}, TX descriptor {:#010x} buffer {:#010x}, missed frames {:#010x}, MAC configuration {:#010x}, MAC debug {:#010x}",
            why,
            s,
            regs::rx_state_name(s),
            regs::tx_state_name(s),
            r(dma::OP_MODE),
            r(dma::INT_EN),
            r(dma::CUR_RX_DESC),
            r(dma::CUR_RX_BUF),
            r(dma::CUR_TX_DESC),
            r(dma::CUR_TX_BUF),
            r(dma::MISSED),
            r(macreg::CONFIG),
            r(macreg::DEBUG)
        );
        let mut rx = self.rx.lock();
        let i = rx.ring.next();
        let w: [u32; 4] = core::array::from_fn(|k| rx.descs.read(i, k));
        drop(rx);
        let mut tx = self.tx.lock();
        let t = tx.ring.tail();
        let tw: [u32; 4] = core::array::from_fn(|k| tx.descs.read(t, k));
        let in_flight = tx.ring.in_flight();
        drop(tx);
        warn!(
            "dwmac: RX descriptor {} (next): {:#010x} {:#010x} {:#010x} {:#010x}; TX descriptor {} (oldest of {} in flight): {:#010x} {:#010x} {:#010x} {:#010x}",
            i, w[0], w[1], w[2], w[3], t, in_flight, tw[0], tw[1], tw[2], tw[3]
        );
    }
}

fn dwmac_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `start` with a leaked (never freed) `Dwmac`.
    let d: &Dwmac = unsafe { &*(ctx as *const Dwmac) };
    bump(&d.stats.irqs);
    let s = d.regs.read32(dma::STATUS);
    let ev = regs::status_events(s);
    if ev.clear != 0 {
        d.regs.write32(dma::STATUS, ev.clear);
    }
    let mut clear_ie = 0;
    if ev.rx {
        clear_ie |= dma::IE_RIE;
    }
    if ev.tx && d.tx_waiting.swap(false, Ordering::AcqRel) {
        clear_ie |= dma::IE_TIE;
    }
    if ev.rx_suspended {
        bump(&d.stats.dma_rx_suspended);
    }
    if ev.rx_overflow {
        bump(&d.stats.dma_overflow);
    }
    if ev.tx_underflow {
        bump(&d.stats.dma_underflow);
    }
    if ev.stopped_or_timeout {
        bump(&d.stats.dma_stopped);
    }
    if ev.fatal {
        d.fatal.store(true, Ordering::Release);
        clear_ie = u32::MAX;
        d.wake.set();
    }
    if ev.mac {
        // Masked at the MAC; should one still come, clear it at its source.
        bump(&d.stats.mac_irqs);
        let _ = d.regs.read32(macreg::INT_STATUS);
        let _ = d.regs.read32(macreg::RGSMIIIS);
        let _ = d.regs.read32(macreg::PMT);
    }
    if clear_ie != 0 {
        d.ie_update(0, clear_ie);
    }
    if ev.clear == 0 && !ev.mac {
        if d.spurious.fetch_add(1, Ordering::Relaxed) + 1 >= SPURIOUS_MAX {
            irq::disable(d.intid);
            d.irq_off.store(true, Ordering::Release);
            d.wake.set();
        }
    } else {
        d.spurious.store(0, Ordering::Relaxed);
    }
    net::wake();
}

impl NetDevice for Dwmac {
    fn name(&self) -> &str {
        "eth0"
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
        if !self.ready.load(Ordering::Acquire) {
            return 0;
        }
        let mut st = self.rx.lock();
        let st = &mut *st;
        let mut n = 0;
        let mut returned = false;
        loop {
            while n < budget {
                let Some((i, r)) = st.ring.peek(&mut st.descs) else {
                    break;
                };
                rmb();
                let va = self.rx_va(i);
                match r {
                    Rx::Frame { len } => {
                        // Lines loaded while the DMA was writing are dropped first.
                        self.pool.for_device_write(va, len);
                        // SAFETY: the DMA handed this buffer back (OWN clear) and writes it
                        // again only after `give_back` below; `len` <= RX_BUF bytes of it were
                        // written (checked by the classification) and are visible after the
                        // invalidate; the slice does not outlive this iteration.
                        let frame = unsafe { core::slice::from_raw_parts(va as *const u8, len) };
                        f(frame);
                        bump(&self.stats.rx_frames);
                        self.stats.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    }
                    Rx::Error(e) => {
                        self.count_rx_error(e);
                        if crate::console::enabled(crate::console::Level::Debug)
                            && self.stats.rx_errors() <= RX_ERROR_DUMPS
                        {
                            debug!(
                                "dwmac: receive error {:?} in descriptor {} (RDES0 {:#010x})",
                                e,
                                i,
                                st.ring.status(&mut st.descs)
                            );
                        }
                    }
                    Rx::Fragment { last } => {
                        if last {
                            bump(&self.stats.rx_fragments);
                        }
                    }
                }
                // No dirty line may be written back over the next frame.
                self.pool.for_device_write(va, RX_BUF);
                st.ring.give_back(&mut st.descs, self.rx_bus(i));
                returned = true;
                n += 1;
            }
            if n >= budget {
                break;
            }
            // Drained: re-arm the receive interrupt. RI is cleared first, so a frame that
            // lands after this point raises it again; one that landed before is seen below.
            self.regs.write32(dma::STATUS, dma::ST_RI);
            self.ie_update(dma::IE_RIE, 0);
            if st.ring.peek(&mut st.descs).is_none() {
                break;
            }
        }
        if returned {
            // Resumes a receive DMA suspended on a descriptor we owned (harmless otherwise).
            wmb();
            self.regs.write32(dma::RX_POLL, 1);
        }
        n
    }

    fn tx_slot(&self) -> Option<(*mut u8, usize)> {
        if !self.ready.load(Ordering::Acquire) || self.fatal.load(Ordering::Acquire) {
            self.tx_blocked.store(true, Ordering::Release);
            return None;
        }
        let mut st = self.tx.lock();
        if let Some(i) = st.reserved {
            return Some((self.tx_va(i) as *mut u8, TX_CAP));
        }
        self.reclaim(&mut st);
        if st.ring.next().is_none() {
            // Full: arm the transmit interrupt (every descriptor asks for one on completion,
            // so TI is raised by the next one done). TI is cleared first, then the ring
            // looked at again, so a completion in between is not missed.
            bump(&self.stats.tx_full);
            self.tx_waiting.store(true, Ordering::Release);
            self.tx_blocked.store(true, Ordering::Release);
            self.regs.write32(dma::STATUS, dma::ST_TI);
            self.ie_update(dma::IE_TIE, 0);
            self.reclaim(&mut st);
        }
        let i = st.ring.next()?;
        st.reserved = Some(i);
        Some((self.tx_va(i) as *mut u8, TX_CAP))
    }

    fn tx_commit(&self, len: usize) {
        let mut st = self.tx.lock();
        let st = &mut *st;
        let Some(i) = st.reserved.take() else { return };
        let len = len.min(TX_CAP);
        self.pool.to_device(self.tx_va(i), len);
        if st
            .ring
            .post(&mut st.descs, self.tx_bus(i), len, true)
            .is_some()
        {
            st.queued += 1;
            bump(&self.stats.tx_frames);
            self.stats.tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        }
    }

    fn tx_flush(&self) {
        let mut st = self.tx.lock();
        if st.queued > 0 {
            st.queued = 0;
            drop(st);
            wmb();
            self.regs.write32(dma::TX_POLL, 1);
        }
    }

    fn rx_dropped(&self) -> u64 {
        self.stats.rx_errors() + self.stats.rx_fragments.load(Ordering::Relaxed)
    }
}

/// The late-init stage `dwmac`: silent unless the tree has an available Amlogic DWMAC node.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = glue::find(fdt) else {
        return;
    };
    if bootargs::value("dwmac") == Some("off") {
        info!("dwmac: {} left alone (dwmac=off)", node.name());
        return;
    }
    if let Err(f) = start(fdt, &node) {
        warn!(
            "dwmac: Ethernet bring-up stopped at '{}': {}; the system carries on without wired network",
            f.step, f.why
        );
    }
}

fn mac_string(m: &[u8; 6]) -> alloc::string::String {
    alloc::format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0],
        m[1],
        m[2],
        m[3],
        m[4],
        m[5]
    )
}

/// The MAC address: the tree's, else the one the firmware left in MAC address 0, else random.
fn choose_mac(l: &Layout, regs: &MmioRegion) -> ([u8; 6], MacSource) {
    if let Some((a, prop)) = l.tree_mac {
        return (a, MacSource::Tree(prop));
    }
    let (hi, lo) = (
        regs.read32(macreg::ADDR0_HIGH),
        regs.read32(macreg::ADDR0_LOW),
    );
    if let Some(a) = regs::mac_from_regs(hi, lo) {
        return (a, MacSource::Registers);
    }
    let mut r = [0u8; 6];
    if crate::random::fill(&mut r).is_err() {
        // No entropy source: still unique enough for one link (the counter at this moment).
        r.copy_from_slice(&crate::time::ticks().to_le_bytes()[..6]);
    }
    (regs::local_mac(r), MacSource::Random)
}

fn order_for(bytes: usize) -> usize {
    bytes.div_ceil(PAGE_SIZE).next_power_of_two().trailing_zeros() as usize
}

fn start(fdt: &'static Fdt, node: &Node<'static>) -> Result<(), Fail> {
    let l = glue::parse(fdt, node)?;
    info!(
        "dwmac: {} at {:#x}, glue at {:#x}, interrupt {} ({:?}); phy-mode {}: the PHY adds {} TX / {} RX delay, the MAC {} ps TX / {} ps RX; PHY at MDIO address {}{}; DMA {}",
        l.name,
        l.mac.0,
        l.glue.0,
        l.irq.intid,
        l.irq.trigger,
        l.delays.mode,
        if l.delays.phy_tx { "2 ns" } else { "no" },
        if l.delays.phy_rx { "2 ns" } else { "no" },
        l.delays.mac_tx_steps * 2000,
        l.delays.mac_rx_ps,
        l.phy_addr,
        if l.phy_from_tree {
            " (phy-handle)"
        } else {
            " (assumed: no phy-handle)"
        },
        if l.dma_coherent {
            "coherent"
        } else {
            "not coherent"
        }
    );
    let mut io = Windows::new();
    let regs_w = io.map(l.mac.0, l.mac.1)?;
    for (pa, len) in l.windows() {
        io.map(pa, len)?;
    }
    glue::power_and_clocks(&mut io, &l)?;

    let ver = Version(regs_w.read32(macreg::VERSION));
    let hw = HwFeature(regs_w.read32(dma::HW_FEATURE));
    info!(
        "dwmac: core version {:#010x} (Synopsys {:x}.{:x}, user {:#04x}), HW feature {:#010x}: {} descriptors (bit 24 = {}){}{}{}{}, PHY interface field {}",
        ver.0,
        ver.synopsys() >> 4,
        ver.synopsys() & 0xF,
        ver.user(),
        hw.0,
        if hw.enhanced_desc() {
            "ENHANCED"
        } else {
            "normal"
        },
        hw.enhanced_desc() as u32,
        if hw.gmii() { ", 1000 Mbit/s" } else { "" },
        if hw.rx_coe_type2() {
            ", RX COE type 2"
        } else {
            ""
        },
        if hw.mmc() { ", MMC counters" } else { "" },
        if hw.present() {
            ""
        } else {
            " (register not implemented)"
        },
        hw.phy_interface()
    );
    if ver.synopsys() == 0 || ver.0 == 0xFFFF_FFFF {
        return Err(Fail::new(
            "identify",
            alloc::format!(
                "Version register reads {:#010x}: the MAC does not answer (clock gate or power domain?)",
                ver.0
            ),
        ));
    }
    if hw.enhanced_desc() {
        return Err(Fail::new(
            "descriptor format",
            alloc::format!(
                "HW feature {:#010x} has bit 24 set (enhanced descriptors): this driver knows only the normal layout",
                hw.0
            ),
        ));
    }

    let (mac_addr, src) = choose_mac(&l, &regs_w);
    match src {
        MacSource::Tree(p) => info!("dwmac: MAC address {} from the device tree ({})", mac_string(&mac_addr), p),
        MacSource::Registers => info!(
            "dwmac: MAC address {} from MAC address 0 as the firmware left it (no address in the device tree)",
            mac_string(&mac_addr)
        ),
        MacSource::Random => info!(
            "dwmac: MAC address {} generated (locally administered, from the kernel's randomness): no address in the device tree or the MAC registers",
            mac_string(&mac_addr)
        ),
    }

    // Rings in one uncached page, buffers in cacheable memory: all below 4 GiB.
    let pool = Pool::new(l.dma_coherent, l.dma_delta, true);
    let page = pool
        .page()
        .ok_or_else(|| Fail::new("memory", "no descriptor page below 4 GiB"))?;
    let rx_buf = Bounce::new(&pool, order_for(RX_SLOTS * SLOT))
        .ok_or_else(|| Fail::new("memory", "no receive buffers below 4 GiB"))?;
    let tx_buf = Bounce::new(&pool, order_for(TX_SLOTS * SLOT))
        .ok_or_else(|| Fail::new("memory", "no transmit buffers below 4 GiB"))?;
    pool.for_device_write(rx_buf.va(), RX_SLOTS * SLOT);
    let tx_off = RX_SLOTS * vibe_gmac::desc::DESC_BYTES;
    let mut rx = RxState {
        ring: RxRing::new(RX_SLOTS, RX_BUF),
        descs: Descs { mem: page, off: 0 },
    };
    let mut tx = TxState {
        ring: TxRing::new(TX_SLOTS),
        descs: Descs {
            mem: page,
            off: tx_off,
        },
        reserved: None,
        queued: 0,
    };
    let rx_base = rx_buf.bus();
    rx.ring
        .init(&mut rx.descs, &|i| (rx_base + (i * SLOT) as u64) as u32);
    tx.ring.init(&mut tx.descs);

    let d: &'static Dwmac = crate::drivers::virtio::leak(Dwmac {
        regs: regs_w,
        intid: l.irq.intid,
        mac: mac_addr,
        pool,
        rx_buf,
        tx_buf,
        rx: Mutex::new(rx),
        tx: Mutex::new(tx),
        ie: SpinLock::new(0),
        ready: AtomicBool::new(false),
        link: AtomicBool::new(false),
        fatal: AtomicBool::new(false),
        irq_off: AtomicBool::new(false),
        spurious: AtomicU32::new(0),
        tx_waiting: AtomicBool::new(false),
        tx_blocked: AtomicBool::new(false),
        wake: Event::new(),
        stats: Stats::default(),
    });
    // The line stays disabled until the DMA is programmed and the MAC's sources are masked.
    irq::register(l.irq.intid, dwmac_irq, d as *const Dwmac as usize)
        .map_err(|e| Fail::new("interrupt", alloc::format!("{:?}", e)))?;
    irq::set_trigger(l.irq.intid, l.irq.trigger);
    net::register(d);
    info!(
        "dwmac: eth0 registered (link down until the PHY reports one); {} RX / {} TX descriptors at {:#x} / {:#x}, buffers at {:#x} / {:#x}",
        RX_SLOTS,
        TX_SLOTS,
        page.bus(),
        page.bus() + tx_off as u64,
        d.rx_buf.bus(),
        d.tx_buf.bus()
    );
    if sched::spawn("eth", move || eth_thread(d, l, io)).is_err() {
        return Err(Fail::new("thread", "cannot start the eth thread"));
    }
    Ok(())
}

/// What the PHY turned out to be.
#[derive(Clone, Copy)]
struct PhyInfo {
    id: u32,
    rtl8211f: bool,
    addr: u8,
}

/// Without a PHY address in the tree: the first address 1..=31 that answers, else 0. The
/// RTL8211F also answers at 0, its broadcast address (bench), so a non-zero one is preferred.
fn scan_phy(io: &mut dyn Io, base: u64) -> Result<Option<u8>, Fail> {
    for addr in (1..32u8).chain(core::iter::once(0)) {
        let mut bus = mac::Bus {
            io: &mut *io,
            base,
            phy: addr,
            cr: regs::CSR_RANGE_150_250,
            trace: false,
        };
        let a = bus.read(phy::PHYID1)?;
        let b = bus.read(phy::PHYID2)?;
        if phy::id_present(phy::phy_id(a, b)) {
            return Ok(Some(addr));
        }
    }
    Ok(None)
}

fn setup_phy(io: &mut dyn Io, l: &Layout, trace: bool) -> Result<PhyInfo, Fail> {
    let addr = if l.phy_from_tree {
        l.phy_addr
    } else {
        match scan_phy(io, l.mac.0)? {
            Some(a) => {
                info!("dwmac: no PHY address in the device tree: a PHY answers at address {}", a);
                a
            }
            None => {
                return Err(Fail::new(
                    "phy identify",
                    "no PHY address in the device tree and none of 0..31 answers: check the MDIO mux, the pins and the PHY reset above",
                ));
            }
        }
    };
    let mut bus = mac::Bus {
        io,
        base: l.mac.0,
        phy: addr,
        cr: regs::CSR_RANGE_150_250,
        trace,
    };
    if l.reset.is_none() {
        mac::phy_soft_reset(&mut bus)?;
    }
    let id = phy::identify(&mut bus)?;
    if !phy::id_present(id) {
        return Err(Fail::new(
            "phy identify",
            alloc::format!(
                "no PHY answers at MDIO address {} (ID {:#010x}): check the MDIO mux, the pins and the PHY reset above",
                addr, id
            ),
        ));
    }
    let rtl8211f = phy::is_rtl8211f(id);
    if rtl8211f {
        phy::apply(
            &mut bus,
            &phy::rtl8211f_setup(l.delays.phy_tx, l.delays.phy_rx),
        )?;
        bus.write(phy::PAGE, phy::PAGE_MII)?;
        let (txcr, rxcr) = (bus.read(phy::TXCR)?, bus.read(phy::RXCR)?);
        bus.write(phy::PAGE, 0)?;
        let (bmcr, anar, gbcr) = (
            bus.read(phy::BMCR)?,
            bus.read(phy::ANAR)?,
            bus.read(phy::GBCR)?,
        );
        info!(
            "dwmac: PHY at address {}: ID {:#010x} ({}); set up: TX delay {} (TXCR {:#06x}), RX delay {} (RXCR {:#06x}), PME off, LEDs {:#06x}, BMCR {:#06x} ANAR {:#06x} GBCR {:#06x}: autonegotiation restarted (MDC = CSR clock / {})",
            addr,
            id,
            if id == phy::RTL8211F_ID {
                "RTL8211F"
            } else {
                "RTL8211F-VD"
            },
            if txcr & phy::TXCR_TX_DELAY != 0 {
                "on"
            } else {
                "off"
            },
            txcr,
            if rxcr & phy::RXCR_RX_DELAY != 0 {
                "on"
            } else {
                "off"
            },
            rxcr,
            phy::LEDCR_VALUE,
            bmcr,
            anar,
            gbcr,
            regs::csr_divider(regs::CSR_RANGE_150_250)
        );
        let o = diag::Opts::from_bootargs();
        if o.fast || o.slow || o.noeee {
            diag::apply_opts(&mut bus, o)?;
            info!(
                "dwmac: bench options:{}{}{}; autonegotiation restarted",
                if o.fast { " 10/100 only (no gigabit advertised)" } else { "" },
                if o.slow { " 10 Mbit/s only" } else { "" },
                if o.noeee { " EEE off (not advertised, PHY-mode EEE off)" } else { "" }
            );
        }
        match diag::phy_report(&mut bus) {
            Ok(s) => info!("dwmac: after set-up: {}", s),
            Err(f) => warn!("dwmac: PHY report: '{}': {}", f.step, f.why),
        }
    } else {
        phy::apply(&mut bus, &phy::GENERIC_SETUP)?;
        warn!(
            "dwmac: PHY at address {}: ID {:#010x}, not an RTL8211F: generic set-up only (its RGMII delays are NOT set for {})",
            addr, id, l.delays.mode
        );
    }
    Ok(PhyInfo { id, rtl8211f, addr })
}

impl Dwmac {
    /// Stops, resets and programs the DMA and MAC, then enables the interrupt.
    fn start_dma(&self, io: &mut dyn Io, l: &Layout) -> Result<(), Fail> {
        let base = l.mac.0;
        let b = mac::stop_and_reset(io, base)?;
        info!(
            "dwmac: DMA software reset done ({} ms of waiting); before it: MAC configuration {:#010x}, operation mode {:#010x}, bus mode {:#010x}, status {:#010x} (receive {}, transmit {}{})",
            b.reset_us / 1000,
            b.config,
            b.op_mode,
            b.bus_mode,
            b.status,
            regs::rx_state_name(b.status),
            regs::tx_state_name(b.status),
            if b.stopped {
                ""
            } else {
                ", NOT stopped within 10 ms"
            }
        );
        let page_bus = self.rx.lock().descs.mem.bus();
        let p = mac::Program {
            rx_list: page_bus as u32,
            tx_list: (page_bus + (RX_SLOTS * vibe_gmac::desc::DESC_BYTES) as u64) as u32,
            mac: self.mac,
            promiscuous: diag::Opts::from_bootargs().promisc,
            int_enable: IE_RUNNING,
        };
        *self.ie.lock() = IE_RUNNING;
        mac::program(io, base, &p);
        crate::drivers::meson_usb::check(io, "dma program")?;
        let r = |o: usize| self.regs.read32(o);
        let (hi, lo) = (r(macreg::ADDR0_HIGH), r(macreg::ADDR0_LOW));
        info!(
            "dwmac: DMA running: bus mode {:#010x}, operation mode {:#010x}, status {:#010x} (receive {}, transmit {}), interrupt enable {:#010x}, MAC configuration {:#010x}, frame filter {:#010x}{}, MAC address 0 {:#010x}/{:#010x}, interrupt mask {:#010x}; interrupt {} enabled",
            r(dma::BUS_MODE),
            r(dma::OP_MODE),
            r(dma::STATUS),
            regs::rx_state_name(r(dma::STATUS)),
            regs::tx_state_name(r(dma::STATUS)),
            r(dma::INT_EN),
            r(macreg::CONFIG),
            r(macreg::FRAME_FILTER),
            if p.promiscuous { " (promiscuous)" } else { "" },
            hi,
            lo,
            r(macreg::INT_MASK),
            self.intid
        );
        info!(
            "dwmac: receive filter: {}",
            filter_text(r(macreg::FRAME_FILTER))
        );
        self.ready.store(true, Ordering::Release);
        irq::enable(self.intid);
        Ok(())
    }
}

/// What the Frame Filter register lets through (databook bits; the reset value 0 is perfect
/// filtering of unicast on MAC address 0, broadcast accepted, multicast dropped).
fn filter_text(v: u32) -> &'static str {
    if v & (macreg::FILTER_RA | macreg::FILTER_PR) != 0 {
        "every frame (promiscuous / receive all)"
    } else if v & macreg::FILTER_PM != 0 {
        "unicast to MAC address 0, broadcast, every multicast"
    } else if v & !(macreg::FILTER_PM) == 0 {
        "unicast to MAC address 0 and broadcast (no multicast)"
    } else {
        "other bits set (see the register value above)"
    }
}

/// The `eth` thread: platform, PHY, DMA, then the link once a second.
fn eth_thread(d: &'static Dwmac, l: Layout, mut io: Windows) {
    let stop = |f: Fail| {
        warn!(
            "dwmac: Ethernet bring-up stopped at '{}': {}; eth0 stays without a link",
            f.step, f.why
        );
    };
    let t0 = Instant::now();
    if let Err(f) = glue::platform(&mut io, &l) {
        return stop(f);
    }
    let trace = crate::console::enabled(crate::console::Level::Debug);
    let phy_info = match setup_phy(&mut io, &l, trace) {
        Ok(p) => p,
        Err(f) => return stop(f),
    };
    let mut dma_ok = match d.start_dma(&mut io, &l) {
        Ok(()) => true,
        Err(f) => {
            warn!(
                "dwmac: '{}': {}; trying again when the PHY reports a link",
                f.step, f.why
            );
            false
        }
    };
    info!(
        "dwmac: bring-up done in {} ms; watching the link (PHY {:#010x}, read once a second)",
        t0.elapsed().as_micros() / 1000,
        phy_info.id
    );
    if dma_ok && d.tx_blocked.swap(false, Ordering::AcqRel) {
        net::wake();
    }
    link_loop(d, &l, &mut io, phy_info, &mut dma_ok);
}

/// The transmit path's state in two lines: the driver's counters with the MAC/DMA/MMC/glue
/// registers, and the PHY's registers.
fn link_report(d: &Dwmac, l: &Layout, io: &mut Windows, p: PhyInfo, when: &str) {
    info!(
        "dwmac: {}: {}; driver: {}",
        when,
        diag::mac_report(&d.regs, io, l.glue.0),
        d.counters()
    );
    if p.rtl8211f {
        let mut bus = mac::Bus {
            io,
            base: l.mac.0,
            phy: p.addr,
            cr: regs::CSR_RANGE_150_250,
            trace: false,
        };
        match diag::phy_report(&mut bus) {
            Ok(s) => info!("dwmac: {}: {}", when, s),
            Err(f) => warn!("dwmac: PHY report: '{}': {}", f.step, f.why),
        }
    }
}

fn link_loop(d: &'static Dwmac, l: &Layout, io: &mut Windows, p: PhyInfo, dma_ok: &mut bool) {
    let base = l.mac.0;
    let mut up = false;
    let mut mode: Option<(Speed, bool)> = None;
    // Since autonegotiation started, or the link was last lost (for the "no link" note).
    let mut since = Instant::now();
    let mut noted = false;
    let mut fatal_told = false;
    let mut irq_told = false;
    let mut mdio_errors: u32 = 0;
    // `dwmac=flap` (bench only): FLAP_AFTER after the first link-up, autonegotiation is
    // restarted once, so the link goes down and comes back without touching the cable (what
    // the network stack does on a link flap can be watched).
    let mut flap_at = diag::Opts::from_bootargs().flap.then_some(None::<Instant>);
    // Since the last link-up, and which of LINK_REPORTS comes next.
    let mut reports: Option<(Instant, usize)> = None;
    loop {
        if let Some(Some(at)) = flap_at
            && at.elapsed() >= FLAP_AFTER
        {
            flap_at = None;
            let mut bus = mac::Bus {
                io: &mut *io,
                base,
                phy: p.addr,
                cr: regs::CSR_RANGE_150_250,
                trace: false,
            };
            let r = bus
                .read(phy::BMCR)
                .and_then(|v| bus.write(phy::BMCR, v | phy::BMCR_ANRESTART).map(|()| v));
            match r {
                Ok(v) => info!(
                    "dwmac: dwmac=flap: autonegotiation restarted (BMCR {:#06x}): the link goes down and comes back",
                    v
                ),
                Err(f) => warn!("dwmac: dwmac=flap: '{}': {}", f.step, f.why),
            }
        }
        // A manual-reset event: reset before the flags it announces are looked at.
        d.wake.reset();
        if d.fatal.load(Ordering::Acquire) && !fatal_told {
            fatal_told = true;
            d.dump("fatal bus error, the DMA stopped");
            warn!("dwmac: eth0 is down until the next boot (a fatal bus error needs a full reset)");
            d.ready.store(false, Ordering::Release);
            d.link.store(false, Ordering::Release);
            irq::disable(d.intid);
            net::wake();
        }
        if d.irq_off.load(Ordering::Acquire) && !irq_told {
            irq_told = true;
            d.dump("an interrupt that clears nothing kept coming");
            warn!(
                "dwmac: interrupt {} turned off: frames are now only handled when something else wakes the network",
                d.intid
            );
        }
        let st = {
            let mut bus = mac::Bus {
                io,
                base,
                phy: p.addr,
                cr: regs::CSR_RANGE_150_250,
                trace: false,
            };
            phy::read_link(&mut bus, p.rtl8211f)
        };
        match st {
            Ok(s) => {
                mdio_errors = 0;
                let now_up = s.up && s.mode.is_some();
                if now_up && !*dma_ok && !fatal_told {
                    match d.start_dma(io, l) {
                        Ok(()) => {
                            *dma_ok = true;
                            // The programming left RE/TE off: apply the link afresh.
                            up = false;
                            if d.tx_blocked.swap(false, Ordering::AcqRel) {
                                net::wake();
                            }
                        }
                        Err(f) => warn!("dwmac: '{}' again with the link up: {}", f.step, f.why),
                    }
                }
                if now_up != up || (now_up && s.mode != mode) {
                    if let (true, Some((speed, full))) = (now_up, s.mode) {
                        let cfg = mac::link_up(io, base, speed, full);
                        info!(
                            "dwmac: link up: {} Mbit/s {} duplex (from {}; PHYSR {:#06x}, BMSR {:#06x}, partner ANLPAR {:#06x}, our GBCR {:#06x} / partner GBSR {:#06x}{}); MAC configuration {:#010x}",
                            speed.mbps(),
                            if full { "full" } else { "half" },
                            match s.source {
                                phy::Source::Physr => "PHYSR",
                                phy::Source::Generic => "the advertisements",
                                phy::Source::Forced => "BMCR (forced)",
                            },
                            s.physr,
                            s.bmsr,
                            s.anlpar,
                            s.gbcr,
                            s.gbsr,
                            if speed != Speed::M1000
                                && s.gbsr & phy::GBSR_LP_1000FULL != 0
                                && s.gbcr & phy::GBCR_1000FULL == 0
                            {
                                ": the PHY dropped its gigabit advertisement (two-pair cable?)"
                            } else {
                                ""
                            },
                            cfg
                        );
                        if s.mismatch() {
                            warn!(
                                "dwmac: PHYSR and the advertisement registers disagree (the advertisements give {:?}): PHYSR used",
                                s.generic
                            );
                        }
                    } else {
                        let cfg = mac::link_down(io, base);
                        info!(
                            "dwmac: link down (BMSR {:#06x}); MAC configuration {:#010x}; counters: {}",
                            s.bmsr,
                            cfg,
                            d.counters()
                        );
                    }
                    up = now_up;
                    mode = s.mode;
                    if up && flap_at == Some(None) {
                        flap_at = Some(Some(Instant::now()));
                    }
                    link_report(d, l, io, p, if up { "at link-up" } else { "at link-down" });
                    if !up {
                        since = Instant::now();
                        noted = false;
                    }
                    reports = up.then(|| (Instant::now(), 0));
                }
                if let Some((t, k)) = reports
                    && t.elapsed() >= LINK_REPORTS[k]
                {
                    let what = if k == 0 { "5 s after link-up" } else { "30 s after link-up" };
                    link_report(d, l, io, p, what);
                    reports = (k + 1 < LINK_REPORTS.len()).then_some((t, k + 1));
                }
                if !up && !noted && since.elapsed() >= Duration::from_secs(NO_LINK_NOTE_S) {
                    noted = true;
                    info!(
                        "dwmac: no link {} s after autonegotiation started or the link was lost (BMSR {:#06x}, BMCR {:#06x}): is a cable plugged in and the other end up?",
                        NO_LINK_NOTE_S, s.bmsr, s.bmcr
                    );
                }
            }
            Err(f) => {
                if mdio_errors.is_multiple_of(60) {
                    warn!("dwmac: reading the PHY: '{}': {}", f.step, f.why);
                }
                mdio_errors = mdio_errors.wrapping_add(1);
            }
        }
        // What the stack sees: a link, a running DMA, no fatal error.
        let usable = up && *dma_ok && !fatal_told;
        if d.link.swap(usable, Ordering::AcqRel) != usable {
            net::wake();
        }
        d.wake.wait_timeout(LINK_PERIOD);
    }
}
