//! Amlogic Meson UART (`amlogic,meson-gx-uart`, `amlogic,meson-ao-uart`): the Banana Pi BPI-M5's
//! debug console (`uart_AO`). Register map and procedure from Linux's `meson_uart.c` (fact sheet
//! `docs/bpi-m5-port.md`, section 2); no emulator models it, so this driver uses only what that
//! driver proves on hardware: the thresholds RX 1 / TX 32, the status flags TX_FULL, TX_EMPTY,
//! RX_EMPTY and XMIT_BUSY. The FIFO fill-level fields of STATUS and the exact comparison of the
//! MISC thresholds are not used.
//!
//! The controller has no interrupt status or clear register, and its GIC line is edge
//! triggered: a handler that returns while a condition is still asserted may never be called
//! again. So the receive side drains RFIFO until RX_EMPTY, and TX_INT_EN is on only while the
//! console's drain thread waits for FIFO room, enabled with the FIFO full (see `console`).
//!
//! CONTROL holds the interrupt enables next to TX_EN/RX_EN and the error-clear bit: the console
//! keeps its value (written only under the console lock) and passes it in, as it keeps the
//! PL011's interrupt mask.

use core::arch::asm;

use crate::mm::mmio::MmioRegion;

const WFIFO: usize = 0x00;
const RFIFO: usize = 0x04;
const CONTROL: usize = 0x08;
const STATUS: usize = 0x0c;
const MISC: usize = 0x10;
// REG5 (0x14, the baud rate generator) is never written: U-Boot leaves 115200 configured.

const CTRL_TX_EN: u32 = 1 << 12;
const CTRL_RX_EN: u32 = 1 << 13;
/// No RTS/CTS (Linux sets it unless hardware flow control is asked for).
const CTRL_TWO_WIRE: u32 = 1 << 15;
const CTRL_TX_RST: u32 = 1 << 22;
const CTRL_RX_RST: u32 = 1 << 23;
const CTRL_CLEAR_ERR: u32 = 1 << 24;
pub const CTRL_RX_INT_EN: u32 = 1 << 27;
pub const CTRL_TX_INT_EN: u32 = 1 << 28;

const ST_PARITY_ERR: u32 = 1 << 16;
const ST_FRAME_ERR: u32 = 1 << 17;
/// TX FIFO written while full (Linux counts it as an overrun).
const ST_TX_FIFO_WERR: u32 = 1 << 18;
const ST_ERRORS: u32 = ST_PARITY_ERR | ST_FRAME_ERR | ST_TX_FIFO_WERR;
const ST_RX_EMPTY: u32 = 1 << 20;
const ST_TX_FULL: u32 = 1 << 21;
// Also in STATUS, unused here: 22 TX_EMPTY, 25 XMIT_BUSY (transmitter idle: TX_EMPTY and not
// XMIT_BUSY).

/// FIFO depth of the AO UARTs (Linux's default; `uart_A` has 128, the console never uses it).
pub const FIFO_DEPTH: usize = 64;
/// MISC: RX interrupt at 1 byte waiting, TX interrupt at half the FIFO (Linux's values).
const MISC_THRESHOLDS: u32 = ((FIFO_DEPTH as u32 / 2) << 8) | 1;
/// Status reads a polled writer makes for one byte before giving up the rest of its burst (a
/// transmitter that never drains must not hang the boot or a panic). A byte takes 87 us at
/// 115200 baud; a device register read takes far longer than 1 ns, so this is way above that.
const POLL_LIMIT: u32 = 1 << 20;

#[derive(Clone, Copy)]
pub struct Meson {
    regs: MmioRegion,
}

impl Meson {
    pub fn new(regs: MmioRegion) -> Self {
        Self { regs }
    }

    fn status(&self) -> u32 {
        self.regs.read32(STATUS)
    }

    /// Takes the UART over from the boot loader: clears errors, makes sure the transmitter and
    /// receiver are on, interrupts off, sets Linux's thresholds. Neither FIFO is reset (U-Boot's
    /// last line may still be in the transmit FIFO), the baud rate is left alone. Returns the
    /// CONTROL value now in force (the console's copy).
    pub fn attach(&self) -> u32 {
        let ctrl = (self.regs.read32(CONTROL) | CTRL_TX_EN | CTRL_RX_EN | CTRL_TWO_WIRE)
            & !(CTRL_TX_INT_EN | CTRL_RX_INT_EN | CTRL_TX_RST | CTRL_RX_RST | CTRL_CLEAR_ERR);
        self.regs.write32(MISC, MISC_THRESHOLDS);
        self.clear_errors(ctrl);
        ctrl
    }

    /// Writes CONTROL (the console's copy, under its lock).
    pub fn set_control(&self, ctrl: u32) {
        self.regs.write32(CONTROL, ctrl);
    }

    /// Pulses CLEAR_ERR (it does not clear itself), leaving `ctrl` in force.
    pub fn clear_errors(&self, ctrl: u32) {
        self.regs.write32(CONTROL, ctrl | CTRL_CLEAR_ERR);
        self.regs.write32(CONTROL, ctrl & !CTRL_CLEAR_ERR);
    }

    pub fn tx_full(&self) -> bool {
        self.status() & ST_TX_FULL != 0
    }

    /// Writes bytes of `b` while the FIFO is not full; returns how many it took. Never waits.
    pub fn put(&self, b: &[u8]) -> usize {
        let mut n = 0;
        while n < b.len() && !self.tx_full() {
            self.regs.write32(WFIFO, b[n] as u32);
            n += 1;
        }
        #[cfg(feature = "selftest")]
        super::tests::writing(&b[..n]);
        // SAFETY: a barrier only (device writes complete before the transmitter is released:
        // the next burst may come from another CPU).
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        n
    }

    /// Writes `b` (already translated), polling for FIFO room: early boot, a flush, a panic.
    /// A FIFO that stays full for [`POLL_LIMIT`] status reads drops the rest of `b` (returns
    /// `false`).
    pub fn write_polled(&self, b: &[u8]) -> bool {
        let mut done = 0;
        while done < b.len() {
            done += self.put(&b[done..]);
            if done == b.len() {
                break;
            }
            let mut tries = 0;
            while self.tx_full() {
                tries += 1;
                if tries >= POLL_LIMIT {
                    return false;
                }
                core::hint::spin_loop();
            }
        }
        true
    }

    /// Panic path: writes `s` (LF -> CRLF), polling; stops at a FIFO that does not drain.
    pub fn write_bytes(&self, s: &[u8]) {
        for &b in s {
            if (b == b'\n' && !self.write_polled(b"\r")) || !self.write_polled(&[b]) {
                return;
            }
        }
    }

    /// Whether a received byte waits: `None` if RFIFO is empty, else what the caller must do
    /// before reading it ([`read_rx`](Self::read_rx)).
    pub fn rx_poll(&self) -> Option<Rx> {
        let st = self.status();
        if st & ST_RX_EMPTY != 0 {
            None
        } else {
            Some(Rx {
                clear_errors: st & ST_ERRORS != 0,
                bad: st & (ST_PARITY_ERR | ST_FRAME_ERR) != 0,
            })
        }
    }

    /// Pops the received byte [`rx_poll`](Self::rx_poll) saw.
    pub fn read_rx(&self) -> u8 {
        self.regs.read32(RFIFO) as u8
    }
}

/// A received byte waits ([`Meson::rx_poll`]).
pub struct Rx {
    /// Error flags are set: pulse CLEAR_ERR ([`Meson::clear_errors`], under the console lock,
    /// which owns CONTROL) before reading the byte, as Linux does.
    pub clear_errors: bool,
    /// The byte came with a parity or frame error (a frame error with a 0 byte is a break).
    pub bad: bool,
}
