//! The Raspberry Pi 4's wired Ethernet: Broadcom GENET v5 (`brcm,bcm2711-genet-v5`) with its
//! BCM54213PE PHY over RGMII, registered as `eth0`.
//!
//! The register model is Linux's and U-Boot's `bcmgenet`:
//! - **Descriptors are on the chip** (the RX and TX DMA blocks hold 256 three-word descriptors
//!   each), so only the frame buffers live in RAM. One ring is used per direction: the default
//!   ring 16, over the first [`N_RX`] / [`N_TX`] descriptors, each with a fixed 2 KiB buffer.
//!   The controller is not cache-coherent: buffers are cleaned before a transmit and
//!   invalidated before a received frame is read.
//! - **Progress is counted by 16-bit producer/consumer indices** (the hardware's own counters
//!   cannot be reset to 0: the driver starts from where they are); the descriptor position is
//!   tracked separately, from the ring's start.
//! - **Interrupts** (the first line, `INTRL2_0`): received frames (one per interrupt, then
//!   masked until the network thread has drained the ring) and, only while the transmit ring
//!   is full, completed transmits. Frames are handled in the network thread, never in the
//!   interrupt.
//! - **The PHY** is set up for `rgmii-rxid` (its RX clock skew on, its TX clock delay off; the
//!   MAC's own TX delay stays on), then advertises 10/100/1000 and autonegotiates. Its
//!   interrupt line is not wired (Linux polls it on the Pi 4 too), so an `eth` thread reads the
//!   link once a second, the one timer this driver keeps, as `dwmac` does.
//! - Received frames come with two bytes of padding before them (`RBUF_ALIGN_2B`) and without
//!   their FCS; transmitted frames get their FCS from the MAC and are padded to 60 bytes here.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use vibe_gmac::phy::{self, Mdio};
use vibe_gmac::regs::Speed;

use super::net::{self, NetDevice};
use crate::arch::aarch64::cpu;
use crate::drivers::usb::xhci::mem::{rmb, wmb};
use crate::mm::mmio::MmioRegion;
use crate::mm::{self, PhysAddr, frame};
use crate::sync::{Event, Mutex};
use crate::time::Instant;
use crate::{bootargs, dtb, info, irq, sched, warn};

const SYS_REV_CTRL: usize = 0x00;
const SYS_PORT_CTRL: usize = 0x04;
const PORT_MODE_EXT_GPHY: u32 = 3;
const SYS_RBUF_FLUSH_CTRL: usize = 0x08;

const EXT_RGMII_OOB_CTRL: usize = 0x8c;
const RGMII_LINK: u32 = 1 << 4;
const OOB_DISABLE: u32 = 1 << 5;
const RGMII_MODE_EN: u32 = 1 << 6;
const ID_MODE_DIS: u32 = 1 << 16;

const INTRL2_0: usize = 0x200;
const INTRL2_1: usize = 0x240;
const INTR_STAT: usize = 0x00;
const INTR_CLEAR: usize = 0x08;
const INTR_MASK_STATUS: usize = 0x0c;
const INTR_MASK_SET: usize = 0x10;
const INTR_MASK_CLEAR: usize = 0x14;
const IRQ_RX: u32 = 1 << 13;
const IRQ_TX: u32 = 1 << 16;

const RBUF_CTRL: usize = 0x300;
const RBUF_ALIGN_2B: u32 = 1 << 1;
const RBUF_TBUF_SIZE_CTRL: usize = 0x3b4;

const UMAC_CMD: usize = 0x808;
const CMD_TX_EN: u32 = 1 << 0;
const CMD_RX_EN: u32 = 1 << 1;
const CMD_SPEED_SHIFT: u32 = 2;
const CMD_PROMISC: u32 = 1 << 4;
const CMD_HD_EN: u32 = 1 << 10;
const CMD_SW_RESET: u32 = 1 << 13;
const CMD_LCL_LOOP_EN: u32 = 1 << 15;
const UMAC_MAC0: usize = 0x80c;
const UMAC_MAC1: usize = 0x810;
const UMAC_MAX_FRAME_LEN: usize = 0x814;
const MAX_FRAME: u32 = 1536;
const UMAC_TX_FLUSH: usize = 0xb34;
const UMAC_MIB_CTRL: usize = 0xd80;
const MIB_RESET_ALL: u32 = 0x7;

const MDIO_CMD: usize = 0xe14;
const MDIO_START_BUSY: u32 = 1 << 29;
const MDIO_READ_FAIL: u32 = 1 << 28;
const MDIO_RD: u32 = 2 << 26;
const MDIO_WR: u32 = 1 << 26;

/// Descriptor blocks: three words each (length/status, address low, address high).
const RX_DESC: usize = 0x2000;
const TX_DESC: usize = 0x4000;
const DESC: usize = 12;
const DESC_ADDR_LO: usize = 4;
const DESC_ADDR_HI: usize = 8;
const LEN_SHIFT: u32 = 16;
const ST_OWN: u32 = 0x8000;
const ST_EOP: u32 = 0x4000;
const ST_SOP: u32 = 0x2000;
const ST_TX_CRC: u32 = 0x0040;
const ST_TX_QTAG: u32 = 0x3f << 7;
/// Overrun, CRC, receive error, no-octet, too long.
const ST_RX_ERRORS: u32 = 0x001f;

/// Ring 16's registers in each DMA block, and the block's own.
const RX_RING: usize = 0x3000;
const TX_RING: usize = 0x5000;
const RX_DMA: usize = 0x3040;
const TX_DMA: usize = 0x5040;
const RDMA_WRITE_PTR: usize = 0x00;
const RDMA_PROD_INDEX: usize = 0x08;
const RDMA_CONS_INDEX: usize = 0x0c;
const RDMA_XON_XOFF_THRESH: usize = 0x28;
const RDMA_READ_PTR: usize = 0x2c;
const TDMA_READ_PTR: usize = 0x00;
const TDMA_CONS_INDEX: usize = 0x08;
const TDMA_PROD_INDEX: usize = 0x0c;
const TDMA_FLOW_PERIOD: usize = 0x28;
const TDMA_WRITE_PTR: usize = 0x2c;
const RING_BUF_SIZE: usize = 0x10;
const RING_START: usize = 0x14;
const RING_END: usize = 0x1c;
const RING_MBUF_DONE_THRESH: usize = 0x24;
const DMA_RING_CFG: usize = 0x00;
const DMA_CTRL: usize = 0x04;
const DMA_STATUS: usize = 0x08;
const DMA_SCB_BURST_SIZE: usize = 0x0c;
const DMA_EN: u32 = 1 << 0;
const DMA_DISABLED: u32 = 1 << 0;
const DEFAULT_RING: u32 = 16;

const N_RX: usize = 128;
const N_TX: usize = 64;
const BUF: usize = 2048;
const RX_PAD: usize = 2;
const MTU: usize = 1500;
const MIN_FRAME: usize = 60;

const LINK_PERIOD: Duration = Duration::from_secs(1);

struct RxState {
    /// The next descriptor the hardware fills (from the ring's start).
    pos: usize,
    /// Our consumer index (what we have taken), mirrored in `RDMA_CONS_INDEX`.
    cons: u16,
}

struct TxState {
    pos: usize,
    /// Our producer index (frames queued), written to `TDMA_PROD_INDEX` at a flush.
    prod: u16,
    reserved: bool,
    queued: usize,
}

pub struct Genet {
    regs: MmioRegion,
    intid: u32,
    mac: [u8; 6],
    rx_pa: PhysAddr,
    tx_pa: PhysAddr,
    rx: Mutex<RxState>,
    tx: Mutex<TxState>,
    ready: AtomicBool,
    link: AtomicBool,
    tx_waiting: AtomicBool,
    tx_blocked: AtomicBool,
    rx_errors: AtomicU64,
    rx_frames: AtomicU64,
    tx_frames: AtomicU64,
    irqs: AtomicU64,
    wake: Event,
}

impl Genet {
    fn rx_va(&self, i: usize) -> usize {
        self.rx_pa.to_virt().as_usize() + i * BUF
    }
    fn tx_va(&self, i: usize) -> usize {
        self.tx_pa.to_virt().as_usize() + i * BUF
    }
    fn r(&self, off: usize) -> u32 {
        self.regs.read32(off)
    }
    fn w(&self, off: usize, v: u32) {
        self.regs.write32(off, v)
    }

    /// U-Boot's UMAC reset: flush the receive buffer, reset the MAC, clear the counters, the
    /// frame size, two-byte receive alignment.
    fn umac_reset(&self) {
        let f = self.r(SYS_RBUF_FLUSH_CTRL);
        self.w(SYS_RBUF_FLUSH_CTRL, f | 2);
        spin(Duration::from_micros(10));
        self.w(SYS_RBUF_FLUSH_CTRL, f & !2);
        spin(Duration::from_micros(10));
        self.w(SYS_RBUF_FLUSH_CTRL, 0);
        spin(Duration::from_micros(10));
        // Until SYS_RBUF_FLUSH_CTRL's MAC reset bit (1) is clear, the MAC's registers do not
        // answer: an access is a bus error (an SError, taken by the next program to run). After
        // a cold boot from the SD card the bit is set (Linux: "bad default"); a network boot
        // leaves it clear, the bootloader having used the controller. So nothing of the MAC is
        // touched before this.
        self.w(UMAC_CMD, 0);
        self.w(UMAC_CMD, CMD_SW_RESET | CMD_LCL_LOOP_EN);
        spin(Duration::from_micros(2));
        self.w(UMAC_CMD, 0);
        // The transmit FIFO flushed, now that the MAC answers (see above).
        self.w(UMAC_TX_FLUSH, 1);
        spin(Duration::from_micros(10));
        self.w(UMAC_TX_FLUSH, 0);
        self.w(UMAC_MIB_CTRL, MIB_RESET_ALL);
        self.w(UMAC_MIB_CTRL, 0);
        self.w(UMAC_MAX_FRAME_LEN, MAX_FRAME);
        self.w(RBUF_CTRL, self.r(RBUF_CTRL) | RBUF_ALIGN_2B);
        self.w(RBUF_TBUF_SIZE_CTRL, 1);
    }

    /// Both DMA engines stopped (the transmit FIFO is flushed by `umac_reset`, once the MAC
    /// answers).
    fn stop_dma(&self) {
        for base in [TX_DMA, RX_DMA] {
            self.w(base + DMA_CTRL, self.r(base + DMA_CTRL) & !DMA_EN);
            let t = Instant::now();
            while self.r(base + DMA_STATUS) & DMA_DISABLED == 0
                && t.elapsed() < Duration::from_millis(10)
            {
                spin(Duration::from_micros(10));
            }
        }
    }

    /// Ring 16 of each direction over our descriptors and buffers, the indices taken from the
    /// hardware, then both engines started.
    fn start_dma(&self) {
        let rb = RX_RING;
        self.w(RX_DMA + DMA_SCB_BURST_SIZE, 8);
        self.w(rb + RING_START, 0);
        self.w(rb + RDMA_READ_PTR, 0);
        self.w(rb + RDMA_WRITE_PTR, 0);
        self.w(rb + RING_END, (N_RX * DESC / 4 - 1) as u32);
        let prod = self.r(rb + RDMA_PROD_INDEX) as u16;
        self.w(rb + RDMA_CONS_INDEX, prod as u32);
        self.w(rb + RING_BUF_SIZE, (N_RX as u32) << 16 | BUF as u32);
        self.w(rb + RDMA_XON_XOFF_THRESH, 5 << 16 | (N_RX as u32 >> 4));
        self.w(rb + RING_MBUF_DONE_THRESH, 1);
        for i in 0..N_RX {
            let d = RX_DESC + i * DESC;
            let pa = self.rx_pa.as_u64() + (i * BUF) as u64;
            self.w(d + DESC_ADDR_LO, pa as u32);
            self.w(d + DESC_ADDR_HI, (pa >> 32) as u32);
            self.w(d, (BUF as u32) << LEN_SHIFT | ST_OWN);
        }
        *self.rx.lock() = RxState { pos: 0, cons: prod };
        self.w(RX_DMA + DMA_RING_CFG, 1 << DEFAULT_RING);

        let tb = TX_RING;
        self.w(TX_DMA + DMA_SCB_BURST_SIZE, 8);
        self.w(tb + RING_START, 0);
        self.w(tb + TDMA_READ_PTR, 0);
        self.w(tb + TDMA_WRITE_PTR, 0);
        self.w(tb + RING_END, (N_TX * DESC / 4 - 1) as u32);
        let cons = self.r(tb + TDMA_CONS_INDEX) as u16;
        self.w(tb + TDMA_PROD_INDEX, cons as u32);
        self.w(tb + RING_MBUF_DONE_THRESH, 1);
        self.w(tb + TDMA_FLOW_PERIOD, 0);
        self.w(tb + RING_BUF_SIZE, (N_TX as u32) << 16 | BUF as u32);
        *self.tx.lock() = TxState {
            pos: 0,
            prod: cons,
            reserved: false,
            queued: 0,
        };
        self.w(TX_DMA + DMA_RING_CFG, 1 << DEFAULT_RING);

        let ctrl = 1 << (DEFAULT_RING + 1) | DMA_EN;
        self.w(TX_DMA + DMA_CTRL, ctrl);
        self.w(RX_DMA + DMA_CTRL, self.r(RX_DMA + DMA_CTRL) | ctrl);
    }

    fn tx_in_flight(&self, st: &TxState) -> usize {
        let cons = self.r(TX_RING + TDMA_CONS_INDEX) as u16;
        st.prod.wrapping_sub(cons) as usize
    }

    /// The MAC follows the PHY's link.
    fn apply_link(&self, mode: Option<(Speed, bool)>) {
        let oob = self.r(EXT_RGMII_OOB_CTRL);
        match mode {
            Some((speed, full)) => {
                let code = match speed {
                    Speed::M10 => 0,
                    Speed::M100 => 1,
                    Speed::M1000 => 2,
                };
                self.w(EXT_RGMII_OOB_CTRL, (oob & !OOB_DISABLE) | RGMII_LINK);
                let mut cmd = code << CMD_SPEED_SHIFT | CMD_TX_EN | CMD_RX_EN;
                if !full {
                    cmd |= CMD_HD_EN;
                }
                if bootargs::value("genet") == Some("promisc") {
                    cmd |= CMD_PROMISC;
                }
                self.w(UMAC_CMD, cmd);
            }
            None => {
                self.w(UMAC_CMD, self.r(UMAC_CMD) & !(CMD_TX_EN | CMD_RX_EN));
                self.w(EXT_RGMII_OOB_CTRL, oob & !RGMII_LINK);
            }
        }
    }
}

/// A pause of a few microseconds (hardware handshakes only).
fn spin(d: Duration) {
    let t = Instant::now();
    while t.elapsed() < d {
        core::hint::spin_loop();
    }
}

fn genet_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered with a leaked (never freed) `Genet`.
    let d: &Genet = unsafe { &*(ctx as *const Genet) };
    d.irqs.fetch_add(1, Ordering::Relaxed);
    let st = d.r(INTRL2_0 + INTR_STAT) & !d.r(INTRL2_0 + INTR_MASK_STATUS);
    if st == 0 {
        return;
    }
    d.w(INTRL2_0 + INTR_CLEAR, st);
    // Masked until the network thread has done the work (receive re-arms it when drained).
    let mut mask = st & IRQ_RX;
    if st & IRQ_TX != 0 {
        mask |= IRQ_TX;
        d.tx_waiting.store(false, Ordering::Release);
    }
    if mask != 0 {
        d.w(INTRL2_0 + INTR_MASK_SET, mask);
    }
    net::wake();
}

impl NetDevice for Genet {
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
        let mut n = 0;
        loop {
            let prod = self.r(RX_RING + RDMA_PROD_INDEX) as u16;
            rmb();
            while n < budget && st.cons != prod {
                let i = st.pos;
                let ls = self.r(RX_DESC + i * DESC);
                let len = (ls >> LEN_SHIFT) as usize & 0x0fff;
                let va = self.rx_va(i);
                let whole = ls & (ST_SOP | ST_EOP) == ST_SOP | ST_EOP;
                if !whole || ls & ST_RX_ERRORS != 0 || len <= RX_PAD + 14 || len > BUF {
                    self.rx_errors.fetch_add(1, Ordering::Relaxed);
                } else {
                    // Lines loaded while the DMA was writing are dropped first.
                    cpu::dcache_clean_inval_poc(va, len);
                    // SAFETY: the hardware filled this buffer (the producer index passed it)
                    // and writes it again only after the consumer index below gives it back;
                    // `len` <= BUF; the slice does not outlive this iteration.
                    let frame = unsafe {
                        core::slice::from_raw_parts((va + RX_PAD) as *const u8, len - RX_PAD)
                    };
                    f(frame);
                    self.rx_frames.fetch_add(1, Ordering::Relaxed);
                }
                st.pos = (st.pos + 1) % N_RX;
                st.cons = st.cons.wrapping_add(1);
                n += 1;
            }
            self.w(RX_RING + RDMA_CONS_INDEX, st.cons as u32);
            if n >= budget {
                break;
            }
            // Drained: re-arm the interrupt (its status cleared first, so a frame landing
            // after this raises it again; one that landed before is seen by the re-read).
            self.w(INTRL2_0 + INTR_CLEAR, IRQ_RX);
            self.w(INTRL2_0 + INTR_MASK_CLEAR, IRQ_RX);
            if self.r(RX_RING + RDMA_PROD_INDEX) as u16 == st.cons {
                break;
            }
        }
        n
    }

    fn tx_slot(&self) -> Option<(*mut u8, usize)> {
        if !self.ready.load(Ordering::Acquire) {
            self.tx_blocked.store(true, Ordering::Release);
            return None;
        }
        let mut st = self.tx.lock();
        if st.reserved {
            return Some((self.tx_va(st.pos) as *mut u8, BUF));
        }
        // Room counts what was queued but not yet flushed as in flight.
        if self.tx_in_flight(&st) >= N_TX {
            // Full: arm the transmit interrupt (cleared first, then looked at again, so a
            // completion in between is not missed).
            self.tx_blocked.store(true, Ordering::Release);
            self.tx_waiting.store(true, Ordering::Release);
            self.w(INTRL2_0 + INTR_CLEAR, IRQ_TX);
            self.w(INTRL2_0 + INTR_MASK_CLEAR, IRQ_TX);
            if self.tx_in_flight(&st) >= N_TX {
                return None;
            }
        }
        st.reserved = true;
        Some((self.tx_va(st.pos) as *mut u8, BUF))
    }

    fn tx_commit(&self, len: usize) {
        let mut st = self.tx.lock();
        if !st.reserved {
            return;
        }
        st.reserved = false;
        let i = st.pos;
        let va = self.tx_va(i);
        let mut len = len.min(MAX_FRAME as usize);
        if len < MIN_FRAME {
            // SAFETY: the slot is BUF bytes, ours until the producer index passes it.
            unsafe { core::ptr::write_bytes((va + len) as *mut u8, 0, MIN_FRAME - len) };
            len = MIN_FRAME;
        }
        cpu::dcache_clean_poc(va, len);
        let d = TX_DESC + i * DESC;
        let pa = self.tx_pa.as_u64() + (i * BUF) as u64;
        self.w(d + DESC_ADDR_LO, pa as u32);
        self.w(d + DESC_ADDR_HI, (pa >> 32) as u32);
        self.w(
            d,
            (len as u32) << LEN_SHIFT | ST_TX_QTAG | ST_TX_CRC | ST_SOP | ST_EOP,
        );
        st.pos = (st.pos + 1) % N_TX;
        st.prod = st.prod.wrapping_add(1);
        st.queued += 1;
        self.tx_frames.fetch_add(1, Ordering::Relaxed);
    }

    fn tx_flush(&self) {
        let mut st = self.tx.lock();
        if st.queued > 0 {
            st.queued = 0;
            wmb();
            self.w(TX_RING + TDMA_PROD_INDEX, st.prod as u32);
        }
    }

    fn rx_dropped(&self) -> u64 {
        self.rx_errors.load(Ordering::Relaxed)
    }
}

/// Clause-22 access to the PHY through the UniMAC's MDIO block.
struct Bus<'a> {
    d: &'a Genet,
    phy: u8,
}

impl Mdio for Bus<'_> {
    type Error = &'static str;

    fn read(&mut self, reg: u8) -> Result<u16, Self::Error> {
        let v = self.op(MDIO_RD | (reg as u32) << 16)?;
        if v & MDIO_READ_FAIL != 0 {
            return Err("MDIO read failed (no answer from the PHY)");
        }
        Ok(v as u16)
    }

    fn write(&mut self, reg: u8, v: u16) -> Result<(), Self::Error> {
        self.op(MDIO_WR | (reg as u32) << 16 | v as u32).map(|_| ())
    }
}

impl Bus<'_> {
    fn op(&mut self, cmd: u32) -> Result<u32, &'static str> {
        let d = self.d;
        let cmd = cmd | (self.phy as u32) << 21;
        d.w(MDIO_CMD, cmd);
        d.w(MDIO_CMD, cmd | MDIO_START_BUSY);
        // One frame is 64 MDC cycles (about 25 us at 2.5 MHz).
        let t = Instant::now();
        loop {
            let v = d.r(MDIO_CMD);
            if v & MDIO_START_BUSY == 0 {
                return Ok(v);
            }
            if t.elapsed() > Duration::from_millis(5) {
                return Err("MDIO operation did not complete");
            }
            spin(Duration::from_micros(5));
        }
    }
}

// BCM54xx shadow registers (Linux `bcm-phy-lib`).
const AUX_CTL: u8 = 0x18;
const AUXCTL_SHDWSEL_MISC: u16 = 0x07;
const AUXCTL_MISC_WREN: u16 = 0x8000;
const AUXCTL_MISC_RGMII_SKEW_EN: u16 = 0x0100;
const AUXCTL_READ_SHIFT: u16 = 12;
const SHD: u8 = 0x1c;
const SHD_WRITE: u16 = 0x8000;
const SHD_CLK_CTL: u16 = 0x03;
const SHD_CLK_GTXCLK_EN: u16 = 1 << 9;

/// `rgmii-rxid`: the PHY delays the received clock (RXC-RXD skew on) but not the transmitted
/// one (GTXCLK delay off: the MAC delays it); then the generic advertisement and a restart of
/// autonegotiation.
fn setup_phy(bus: &mut Bus) -> Result<u32, &'static str> {
    let id = phy::identify(bus)?;
    if !phy::id_present(id) {
        return Err("no PHY answers at the tree's address");
    }
    bus.write(
        AUX_CTL,
        AUXCTL_SHDWSEL_MISC << AUXCTL_READ_SHIFT | AUXCTL_SHDWSEL_MISC,
    )?;
    let misc = bus.read(AUX_CTL)?;
    bus.write(
        AUX_CTL,
        (misc | AUXCTL_MISC_WREN | AUXCTL_MISC_RGMII_SKEW_EN) & !0x7 | AUXCTL_SHDWSEL_MISC,
    )?;
    bus.write(SHD, SHD_CLK_CTL << 10)?;
    let clk = bus.read(SHD)? & 0x3ff;
    bus.write(
        SHD,
        SHD_WRITE | SHD_CLK_CTL << 10 | (clk & !SHD_CLK_GTXCLK_EN),
    )?;
    phy::apply(bus, &phy::GENERIC_SETUP)?;
    Ok(id)
}

/// One reading of the link: BMSR twice (a lost link latches low), then the advertisements.
fn read_link(bus: &mut Bus) -> Result<Option<(Speed, bool)>, &'static str> {
    let _ = bus.read(phy::BMSR)?;
    let bmsr = bus.read(phy::BMSR)?;
    if bmsr & phy::BMSR_LSTATUS == 0 || bmsr & phy::BMSR_ANEGCOMPLETE == 0 {
        return Ok(None);
    }
    let anar = bus.read(phy::ANAR)?;
    let anlpar = bus.read(phy::ANLPAR)?;
    let gbcr = bus.read(phy::GBCR)?;
    let gbsr = bus.read(phy::GBSR)?;
    Ok(phy::generic_mode(anar, anlpar, gbcr, gbsr))
}

fn eth_thread(d: &'static Genet, phy_addr: u8) {
    let t0 = Instant::now();
    let mut bus = Bus { d, phy: phy_addr };
    let id = match setup_phy(&mut bus) {
        Ok(id) => id,
        Err(e) => {
            warn!("genet: PHY {}: {}; eth0 stays without a link", phy_addr, e);
            return;
        }
    };
    info!(
        "genet: PHY {:#010x} at {} set up in {} ms; watching the link (read once a second)",
        id,
        phy_addr,
        t0.elapsed().as_millis()
    );
    let mut mode = None;
    let mut errors = 0u32;
    loop {
        d.wake.reset();
        match read_link(&mut bus) {
            Ok(m) => {
                errors = 0;
                if m != mode {
                    d.apply_link(m);
                    match m {
                        Some((speed, full)) => info!(
                            "genet: link up: {} Mbit/s {} duplex",
                            speed.mbps(),
                            if full { "full" } else { "half" }
                        ),
                        None => info!(
                            "genet: link down (received {} frames, {} errors, sent {}, {} interrupts)",
                            d.rx_frames.load(Ordering::Relaxed),
                            d.rx_errors.load(Ordering::Relaxed),
                            d.tx_frames.load(Ordering::Relaxed),
                            d.irqs.load(Ordering::Relaxed)
                        ),
                    }
                    mode = m;
                    d.link.store(m.is_some(), Ordering::Release);
                    if m.is_some() {
                        d.tx_blocked.store(false, Ordering::Release);
                    }
                    net::wake();
                }
            }
            Err(e) => {
                if errors.is_multiple_of(60) {
                    warn!("genet: reading the PHY: {}", e);
                }
                errors = errors.wrapping_add(1);
            }
        }
        d.wake.wait_timeout(LINK_PERIOD);
    }
}

/// The PHY's MDIO address: the `phy-handle` node's `reg`, else 1 (the Pi 4's).
fn phy_address(fdt: &vibe_fdt::Fdt<'_>, node: &dtb::Node) -> u8 {
    node.prop_u32("phy-handle")
        .and_then(|h| fdt.find_phandle(h))
        .and_then(|p| p.prop_u32("reg"))
        .filter(|&a| a < 32)
        .map_or(1, |a| a as u8)
}

/// Late-init stage `genet`: the Pi 4's Ethernet, registered as `eth0` with the link down; an
/// `eth` thread sets up the PHY and follows the link. Silent elsewhere; `genet=off` leaves it
/// alone, `genet=promisc` receives every frame.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_available("brcm,bcm2711-genet-v5").next() else {
        return;
    };
    if bootargs::value("genet") == Some("off") {
        info!("genet: left alone (genet=off)");
        return;
    }
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("genet: node without a translatable reg");
        return;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x10000) else {
        warn!("genet: cannot map {:#x}", pa);
        return;
    };
    // GENET v5 reports major version 6 here; nothing (QEMU) reads 0.
    let rev = regs.read32(SYS_REV_CTRL);
    if (rev >> 24) & 0xf != 6 {
        info!("genet: no GENET v5 at {:#x} (revision {:#x})", pa, rev);
        return;
    }
    let Some(spec) = dtb::irq_spec(fdt, &node, 0) else {
        warn!("genet: no interrupt in the tree");
        return;
    };
    let mac: [u8; 6] = match node.prop("local-mac-address") {
        Some(m) if m.len() == 6 && m != [0; 6] => m.try_into().unwrap_or([0; 6]),
        _ => {
            warn!("genet: no local-mac-address in the tree");
            return;
        }
    };
    // Buffers below the machine's DMA limit (the GENET's bus maps RAM 1:1).
    let limit = mm::dma::limit().unwrap_or(usize::MAX);
    let order = |bytes: usize| (bytes / 4096).trailing_zeros() as usize;
    let Some(rx_pa) = frame::alloc_order_below(order(N_RX * BUF), limit) else {
        warn!("genet: no memory for the receive buffers");
        return;
    };
    let Some(tx_pa) = frame::alloc_order_below(order(N_TX * BUF), limit) else {
        frame::free_order(rx_pa, order(N_RX * BUF));
        warn!("genet: no memory for the transmit buffers");
        return;
    };
    // No dirty line may be written back over a frame the DMA wrote.
    cpu::dcache_clean_inval_poc(rx_pa.to_virt().as_usize(), N_RX * BUF);
    let d: &'static Genet = Box::leak(Box::new(Genet {
        regs,
        intid: spec.intid,
        mac,
        rx_pa,
        tx_pa,
        rx: Mutex::new(RxState { pos: 0, cons: 0 }),
        tx: Mutex::new(TxState {
            pos: 0,
            prod: 0,
            reserved: false,
            queued: 0,
        }),
        ready: AtomicBool::new(false),
        link: AtomicBool::new(false),
        tx_waiting: AtomicBool::new(false),
        tx_blocked: AtomicBool::new(false),
        rx_errors: AtomicU64::new(0),
        rx_frames: AtomicU64::new(0),
        tx_frames: AtomicU64::new(0),
        irqs: AtomicU64::new(0),
        wake: Event::new(),
    }));
    // Every interrupt masked and cleared while the MAC is set up.
    for l2 in [INTRL2_0, INTRL2_1] {
        d.w(l2 + INTR_MASK_SET, u32::MAX);
        d.w(l2 + INTR_CLEAR, u32::MAX);
    }
    d.stop_dma();
    d.umac_reset();
    d.w(SYS_PORT_CTRL, PORT_MODE_EXT_GPHY);
    // rgmii-rxid: the MAC delays its transmit clock (ID mode on), the PHY the receive one.
    d.w(
        EXT_RGMII_OOB_CTRL,
        (d.r(EXT_RGMII_OOB_CTRL) | RGMII_MODE_EN) & !ID_MODE_DIS,
    );
    d.w(
        UMAC_MAC0,
        u32::from_be_bytes([mac[0], mac[1], mac[2], mac[3]]),
    );
    d.w(UMAC_MAC1, (mac[4] as u32) << 8 | mac[5] as u32);
    d.start_dma();
    if let Err(e) = irq::register_spec(spec, genet_irq, d as *const Genet as usize) {
        warn!("genet: interrupt {}: {:?}", spec.intid, e);
        d.stop_dma();
        return;
    }
    d.w(INTRL2_0 + INTR_MASK_CLEAR, IRQ_RX);
    d.ready.store(true, Ordering::Release);
    info!(
        "genet: eth0 {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} (GENET v5 revision {:#x}, interrupt {})",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], rev, d.intid
    );
    crate::hwinfo::set("network.ethernet", "GENET v5, BCM54213PE");
    net::register(d);
    let phy_addr = phy_address(fdt, &node);
    if sched::spawn("eth", move || eth_thread(d, phy_addr)).is_err() {
        warn!("genet: cannot start the eth thread");
    }
}
