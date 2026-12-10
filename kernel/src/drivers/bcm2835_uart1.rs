//! The BCM2835 mini UART (`brcm,bcm2835-aux-uart`, "UART1"), for programs (`UART_*`): TXD on
//! GPIO 14, RXD on GPIO 15 (alternate function 5), 8N1. Interrupt-driven both ways through
//! 4 KiB queues; the owner's handle is `READABLE` while bytes wait and `WRITABLE` while the
//! send queue has room.
//!
//! Its baud rate is the core clock / (8 x (BAUD + 1)), and the Pi 3's core clock follows the
//! ARM clock's turbo state (250 or 400 MHz): an open port holds the ARM clock at its maximum
//! (`bcm2835_clk::hold_max`) and the divider uses the measured core clock.

use core::sync::atomic::{AtomicBool, Ordering};

use vibe_abi::{signals, uart as uabi};

use crate::drivers::bcm2835_clk;
use crate::dtb;
use crate::irq;
use crate::mm::{self, mmio::MmioRegion};
use crate::object::SignalState;
use crate::sync::{Once, SpinLock};
use crate::{info, warn};

/// Offsets from the AUX block (0x7e215000).
const AUX_ENABLES: usize = 0x04;
const MU_IO: usize = 0x40;
const MU_IER: usize = 0x44;
const MU_IIR: usize = 0x48;
const MU_LCR: usize = 0x4c;
const MU_MCR: usize = 0x50;
const MU_LSR: usize = 0x54;
const MU_CNTL: usize = 0x60;
const MU_STAT: usize = 0x64;
const MU_BAUD: usize = 0x68;

/// IER: receive / transmit interrupts (the datasheet swaps them; this is what the chip does).
const IER_RX: u32 = 1 << 0;
const IER_TX: u32 = 1 << 1;
const LSR_DATA: u32 = 1 << 0;
const LSR_TX_ROOM: u32 = 1 << 5;
const LSR_TX_IDLE: u32 = 1 << 6;

const CORE_HZ: u32 = 400_000_000;

/// A byte ring of `uabi::QUEUE` bytes.
struct Ring {
    buf: [u8; uabi::QUEUE],
    head: usize,
    len: usize,
}

impl Ring {
    const fn new() -> Ring {
        Ring { buf: [0; uabi::QUEUE], head: 0, len: 0 }
    }
    fn push(&mut self, b: u8) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        let i = (self.head + self.len) % self.buf.len();
        self.buf[i] = b;
        self.len += 1;
        true
    }
    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.head];
        self.head = (self.head + 1) % self.buf.len();
        self.len -= 1;
        Some(b)
    }
    fn room(&self) -> usize {
        self.buf.len() - self.len
    }
}

struct State {
    rx: Ring,
    tx: Ring,
    /// The owner's signal state (0: none).
    watcher: usize,
    /// Bytes lost to a full receive queue.
    overruns: u64,
}

pub struct MiniUart {
    regs: MmioRegion,
    state: SpinLock<State>,
}

static UART1: Once<Option<MiniUart>> = Once::new();
static OPEN: AtomicBool = AtomicBool::new(false);

pub fn get() -> Option<&'static MiniUart> {
    if let Some(u) = UART1.get() {
        return u.as_ref();
    }
    let fdt = dtb::get();
    let node = fdt.find_compatible("brcm,bcm2835-aux-uart").next();
    let u = node.as_ref().and_then(|n| {
        let (pa, _) = fdt.translate_reg(n).next()?;
        // The node is the UART's registers (AUX + 0x40); map the whole AUX block from its page.
        let regs = mm::ioremap((pa as usize) & !0xfff, 0x1000).ok()?;
        let base_off = (pa as usize) & 0xfff;
        if base_off != 0x040 {
            return None;
        }
        Some(MiniUart { regs, state: SpinLock::new(State { rx: Ring::new(), tx: Ring::new(), watcher: 0, overruns: 0 }) })
    });
    let u = UART1.set(u).unwrap_or_else(|_| UART1.get().expect("set"));
    if let (Some(mu), Some(n)) = (u, node) {
        match dtb::irq_spec(fdt, &n, 0).map(|s| (s.intid, irq::register_spec(s, on_irq, mu as *const MiniUart as usize))) {
            Some((i, Ok(()))) => info!("uart1: mini UART, interrupt {}", i),
            Some((i, Err(_))) => warn!("uart1: interrupt {} already taken", i),
            None => warn!("uart1: no interrupt described"),
        }
    }
    u.as_ref()
}

/// The AUX block's offset within the mapped page (the page starts at AUX).
fn r(u: &MiniUart, off: usize) -> u32 {
    u.regs.read32(off)
}
fn w(u: &MiniUart, off: usize, v: u32) {
    u.regs.write32(off, v)
}

/// Takes the port: false if it is open already.
pub fn take() -> bool {
    !OPEN.swap(true, Ordering::AcqRel)
}

impl MiniUart {
    /// Gives back a port taken but never started (its pins could not be had).
    pub fn release_unstarted(&self) {
        OPEN.store(false, Ordering::Release);
    }
}

impl MiniUart {
    /// Starts the port at `baud`, 8N1, receiving (thread context). Returns the actual baud.
    pub fn start(&self, baud: u32, watcher: &SignalState) -> u32 {
        bcm2835_clk::hold_max();
        {
            let mut s = self.state.lock();
            s.rx = Ring::new();
            s.tx = Ring::new();
            s.watcher = watcher as *const SignalState as usize;
        }
        w(self, AUX_ENABLES, r(self, AUX_ENABLES) | 1);
        w(self, MU_IER, 0);
        w(self, MU_CNTL, 0);
        w(self, MU_LCR, 3);
        w(self, MU_MCR, 0);
        w(self, MU_IIR, 0xc6);
        let actual = self.set_baud(baud);
        w(self, MU_CNTL, 3);
        w(self, MU_IER, IER_RX);
        self.refresh(&self.state.lock());
        actual
    }

    pub fn set_baud(&self, baud: u32) -> u32 {
        let core = bcm2835_clk::core_clock_measured_hz().unwrap_or(CORE_HZ);
        let div = (core / (8 * baud.max(1))).clamp(1, 65536);
        w(self, MU_BAUD, div - 1);
        core / (8 * div)
    }

    /// Stops the port and gives the clock back.
    pub fn stop(&self) {
        w(self, MU_IER, 0);
        w(self, MU_CNTL, 0);
        w(self, AUX_ENABLES, r(self, AUX_ENABLES) & !1);
        self.state.lock().watcher = 0;
        bcm2835_clk::release_max();
        OPEN.store(false, Ordering::Release);
    }

    /// Received bytes into `out`; how many.
    pub fn read(&self, out: &mut [u8]) -> usize {
        let mut s = self.state.lock();
        let mut n = 0;
        while n < out.len() {
            let Some(b) = s.rx.pop() else { break };
            out[n] = b;
            n += 1;
        }
        self.refresh(&s);
        n
    }

    /// Queues bytes to send; how many fit.
    pub fn write(&self, data: &[u8]) -> usize {
        let mut s = self.state.lock();
        let n = data.iter().take_while(|&&b| s.tx.push(b)).count();
        self.pump(&mut s);
        self.refresh(&s);
        n
    }

    /// Bytes not yet on the wire (queued, or in the transmitter's FIFO).
    pub fn pending(&self) -> usize {
        let s = self.state.lock();
        let fifo = ((r(self, MU_STAT) >> 24) & 0xf) as usize;
        let busy = r(self, MU_LSR) & LSR_TX_IDLE == 0;
        s.tx.len + fifo + busy as usize
    }

    /// Feeds the transmitter from the queue; the TX interrupt only while bytes wait.
    fn pump(&self, s: &mut State) {
        while s.tx.len > 0 && r(self, MU_LSR) & LSR_TX_ROOM != 0 {
            let b = s.tx.pop().unwrap_or(0);
            w(self, MU_IO, b as u32);
        }
        let ier = if s.tx.len > 0 { IER_RX | IER_TX } else { IER_RX };
        w(self, MU_IER, ier);
    }

    /// The owner's `READABLE` / `WRITABLE`.
    fn refresh(&self, s: &State) {
        if s.watcher == 0 {
            return;
        }
        let mut set = 0;
        if s.rx.len > 0 {
            set |= signals::READABLE;
        }
        if s.tx.room() > 0 {
            set |= signals::WRITABLE;
        }
        // SAFETY: `watcher` is the owner's signal state, cleared under this lock (`stop`) before
        // the owner goes away.
        unsafe { &*(s.watcher as *const SignalState) }.update(signals::READABLE | signals::WRITABLE, set);
    }
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the `MiniUart` in `UART1`, a static `Once` that is never cleared.
    let u = unsafe { &*(ctx as *const MiniUart) };
    if r(u, AUX_ENABLES) & 1 == 0 {
        return;
    }
    let mut s = u.state.lock();
    while r(u, MU_LSR) & LSR_DATA != 0 {
        let b = r(u, MU_IO) as u8;
        if !s.rx.push(b) {
            s.overruns += 1;
        }
    }
    u.pump(&mut s);
    u.refresh(&s);
}

impl crate::drivers::serial::SerialPort for MiniUart {
    fn start(&self, baud: u32, watcher: &SignalState) -> u32 {
        MiniUart::start(self, baud, watcher)
    }
    fn set_baud(&self, baud: u32) -> u32 {
        MiniUart::set_baud(self, baud)
    }
    fn read(&self, out: &mut [u8]) -> usize {
        MiniUart::read(self, out)
    }
    fn write(&self, data: &[u8]) -> usize {
        MiniUart::write(self, data)
    }
    fn pending(&self) -> usize {
        MiniUart::pending(self)
    }
    fn stop(&self) {
        MiniUart::stop(self)
    }
}
