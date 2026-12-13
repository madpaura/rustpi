//! The BCM2711's extra PL011 UARTs (UART2..5, `arm,pl011` behind the `uartN` aliases) for
//! programs (`UART_OPEN` with `uart::OPEN_HEADER`), on the header pins of the Pi 4's tree
//! (`uartN_pins`, alternate function 4): UART2 TXD/RXD on GPIO 0/1, UART3 on 4/5, UART4 on 8/9,
//! UART5 on 12/13. 8N1, interrupt-driven both ways through 4 KiB queues, like the mini UART: the
//! owner's handle is `READABLE` while bytes wait, `WRITABLE` while the send queue has room.
//!
//! The firmware's tree marks these nodes "disabled" (Linux enables them with overlays, which
//! also claim their pins at boot); here a port is set up when a program opens it, which takes
//! its pins then (`status` deliberately not checked, as for I2C bus 1 and SPI0). All PL011s
//! share one interrupt, also the Bluetooth UART's: every handler checks its own UART first.
//! The UART clock is the firmware's (`bcm2835_clk::uart_clock_hz`, 48 MHz on the Pi 4); unlike
//! the mini UART's it does not follow the core clock, so nothing needs holding at maximum.

use core::sync::atomic::{AtomicBool, Ordering};

use vibe_abi::{signals, uart as uabi};

use crate::drivers::bcm2835_clk;
use crate::dtb;
use crate::irq;
use crate::mm::{self, mmio::MmioRegion};
use crate::object::SignalState;
use crate::sync::{Once, SpinLock};
use crate::{info, warn};

const DR: usize = 0x00;
const FR: usize = 0x18;
const IBRD: usize = 0x24;
const FBRD: usize = 0x28;
const LCRH: usize = 0x2c;
const CR: usize = 0x30;
const IFLS: usize = 0x34;
const IMSC: usize = 0x38;
const MIS: usize = 0x40;
const ICR: usize = 0x44;

const FR_BUSY: u32 = 1 << 3;
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
/// LCRH: 8 data bits, FIFOs on.
const LCRH_8N1_FIFO: u32 = 0b11 << 5 | 1 << 4;
const CR_UARTEN: u32 = 1 << 0;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
/// Interrupts: receive, transmit, receive timeout (a few bytes waiting under the level).
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RT: u32 = 1 << 6;

/// The UART clock when the firmware cannot tell it (the Pi 4's default).
const UART_HZ: u32 = 48_000_000;

/// The ports this driver serves: UART2..=UART5.
pub const FIRST: u8 = 2;
pub const LAST: u8 = 5;

/// TXD, RXD of UART `n` (2..=5) on the header, alternate function 4.
pub fn pins(n: u8) -> Option<[u32; 2]> {
    match n {
        2 => Some([0, 1]),
        3 => Some([4, 5]),
        4 => Some([8, 9]),
        5 => Some([12, 13]),
        _ => None,
    }
}

/// A byte ring of `uabi::QUEUE` bytes.
struct Ring {
    buf: [u8; uabi::QUEUE],
    head: usize,
    len: usize,
}

impl Ring {
    const fn new() -> Ring {
        Ring {
            buf: [0; uabi::QUEUE],
            head: 0,
            len: 0,
        }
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

pub struct Pl011 {
    n: u8,
    regs: MmioRegion,
    clock: u32,
    state: SpinLock<State>,
    open: AtomicBool,
}

static PORTS: [Once<Option<Pl011>>; 4] = [Once::new(), Once::new(), Once::new(), Once::new()];

/// UART `n` (2..=5), set up on first use; `None` without one (not a Pi 4).
pub fn get(n: u8) -> Option<&'static Pl011> {
    if !(FIRST..=LAST).contains(&n) {
        return None;
    }
    let slot = &PORTS[(n - FIRST) as usize];
    if let Some(p) = slot.get() {
        return p.as_ref();
    }
    let fdt = dtb::get();
    let node = fdt
        .alias(&alloc::format!("uart{n}"))
        .and_then(|path| fdt.find_path(path))
        .filter(|node| node.is_compatible("arm,pl011"));
    let p = node.as_ref().and_then(|node| {
        let (pa, _) = fdt.translate_reg(node).next()?;
        let regs = mm::ioremap(pa as usize, 0x1000).ok()?;
        Some(Pl011 {
            n,
            regs,
            clock: bcm2835_clk::uart_clock_hz().unwrap_or(UART_HZ),
            state: SpinLock::new(State {
                rx: Ring::new(),
                tx: Ring::new(),
                watcher: 0,
                overruns: 0,
            }),
            open: AtomicBool::new(false),
        })
    });
    let p = slot.set(p).unwrap_or_else(|_| slot.get().expect("set"));
    if let (Some(u), Some(node)) = (p, node) {
        // Quiet until opened.
        u.regs.write32(IMSC, 0);
        u.regs.write32(CR, 0);
        let ctx = u as *const Pl011 as usize;
        match dtb::irq_spec(fdt, &node, 0).map(|s| (s.intid, irq::register_shared(s, on_irq, ctx)))
        {
            Some((i, Ok(()))) => info!("uart{}: PL011, {} Hz clock, interrupt {}", n, u.clock, i),
            Some((i, Err(_))) => warn!("uart{}: interrupt {} not shareable", n, i),
            None => warn!("uart{}: no interrupt described", n),
        }
    }
    p.as_ref()
}

impl Pl011 {
    /// Takes the port: false if it is open already.
    pub fn take(&self) -> bool {
        !self.open.swap(true, Ordering::AcqRel)
    }

    /// Gives back a port taken but never started (its pins could not be had).
    pub fn release_unstarted(&self) {
        self.open.store(false, Ordering::Release);
    }

    pub fn number(&self) -> u8 {
        self.n
    }

    fn r(&self, off: usize) -> u32 {
        self.regs.read32(off)
    }
    fn w(&self, off: usize, v: u32) {
        self.regs.write32(off, v)
    }

    /// Feeds the transmit FIFO from the queue; the TX interrupt only while bytes wait.
    fn pump(&self, s: &mut State) {
        while s.tx.len > 0 && self.r(FR) & FR_TXFF == 0 {
            let b = s.tx.pop().unwrap_or(0);
            self.w(DR, b as u32);
        }
        let ints = INT_RX | INT_RT | if s.tx.len > 0 { INT_TX } else { 0 };
        self.w(IMSC, ints);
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
        // SAFETY: `watcher` is the owner's signal state, cleared under this lock (`stop`)
        // before the owner goes away.
        unsafe { &*(s.watcher as *const SignalState) }
            .update(signals::READABLE | signals::WRITABLE, set);
    }

    fn drain_rx(&self, s: &mut State) {
        while self.r(FR) & FR_RXFE == 0 {
            // Bits 8..11 are framing/parity/break/overrun errors: the byte is kept anyway.
            let b = self.r(DR) as u8;
            if !s.rx.push(b) {
                s.overruns += 1;
            }
        }
    }
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a `Pl011` in `PORTS`, a static `Once` that is never cleared.
    let u = unsafe { &*(ctx as *const Pl011) };
    // The line is shared with the other PL011s (and the Bluetooth UART): ours only.
    let mis = u.r(MIS);
    if mis == 0 {
        return;
    }
    u.w(ICR, mis);
    let mut s = u.state.lock();
    u.drain_rx(&mut s);
    u.pump(&mut s);
    u.refresh(&s);
}

impl crate::drivers::serial::SerialPort for Pl011 {
    fn start(&self, baud: u32, watcher: &SignalState) -> u32 {
        {
            let mut s = self.state.lock();
            s.rx = Ring::new();
            s.tx = Ring::new();
            s.watcher = watcher as *const SignalState as usize;
        }
        self.w(CR, 0);
        self.w(IMSC, 0);
        self.w(ICR, 0x7ff);
        let actual = self.set_baud(baud);
        self.w(LCRH, LCRH_8N1_FIFO);
        // Receive interrupt at 1/2 full, transmit at 1/8 (room for 28 bytes).
        self.w(IFLS, 0b010 << 3);
        self.w(CR, CR_UARTEN | CR_TXE | CR_RXE);
        let mut s = self.state.lock();
        self.pump(&mut s);
        self.refresh(&s);
        actual
    }

    /// Divisor = clock / (16 x baud) with a 6-bit fraction, rounded to the nearest.
    fn set_baud(&self, baud: u32) -> u32 {
        let baud = baud.max(1) as u64;
        let div64 = ((self.clock as u64 * 4 + baud / 2) / baud).clamp(64, 0xffff << 6 | 63);
        let (ibrd, fbrd) = (div64 >> 6, div64 & 63);
        // The PL011 latches IBRD/FBRD with a write to LCRH.
        let busy = self.r(CR) & CR_UARTEN != 0;
        if busy {
            while self.r(FR) & FR_BUSY != 0 {
                core::hint::spin_loop();
            }
        }
        self.w(IBRD, ibrd as u32);
        self.w(FBRD, fbrd as u32);
        self.w(LCRH, LCRH_8N1_FIFO);
        (self.clock as u64 * 4 / div64) as u32
    }

    fn read(&self, out: &mut [u8]) -> usize {
        let mut s = self.state.lock();
        // Bytes under the FIFO's level (before the timeout interrupt) count too.
        self.drain_rx(&mut s);
        let mut n = 0;
        while n < out.len() {
            let Some(b) = s.rx.pop() else { break };
            out[n] = b;
            n += 1;
        }
        self.refresh(&s);
        n
    }

    fn write(&self, data: &[u8]) -> usize {
        let mut s = self.state.lock();
        let n = data.iter().take_while(|&&b| s.tx.push(b)).count();
        self.pump(&mut s);
        self.refresh(&s);
        n
    }

    fn pending(&self) -> usize {
        let s = self.state.lock();
        // Not exact for the FIFO (its fill level is not readable): busy counts as one byte.
        s.tx.len + (self.r(FR) & FR_BUSY != 0) as usize
    }

    fn stop(&self) {
        self.w(IMSC, 0);
        self.w(CR, 0);
        self.state.lock().watcher = 0;
        self.open.store(false, Ordering::Release);
    }
}
