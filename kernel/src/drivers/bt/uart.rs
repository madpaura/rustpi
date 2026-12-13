//! The PL011 wired to the Bluetooth chip: 8N1 (RTS/CTS flow control where the board wires it:
//! the Pi 3B+, not the 3B), receive driven by the
//! interrupt into a ring, transmit a FIFO at a time (waiting on the transmit interrupt for room:
//! no polling).

use alloc::collections::VecDeque;
use core::time::Duration;

use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, SpinLock};
use crate::time::Instant;

const DR: usize = 0x00;
const FR: usize = 0x18;
const IBRD: usize = 0x24;
const FBRD: usize = 0x28;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IFLS: usize = 0x34;
const IMSC: usize = 0x38;
const MIS: usize = 0x40;
const ICR: usize = 0x44;

const FR_BUSY: u32 = 1 << 3;
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
/// 8 data bits, no parity, 1 stop bit, FIFOs on.
const LCR_8N1_FIFO: u32 = 0b11 << 5 | 1 << 4;
const CR_UARTEN: u32 = 1;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
const CR_RTSEN: u32 = 1 << 14;
const CR_CTSEN: u32 = 1 << 15;
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RT: u32 = 1 << 6;
/// Framing, parity, break and overrun errors.
const INT_ERR: u32 = 0xf << 7;
/// Error bits that come with a byte read from the data register.
const DR_ERR: u32 = 0xf00;
/// Bytes received and not yet taken: a few event bursts (scan results arrive in floods).
const RX_RING: usize = 16 * 1024;

struct State {
    imsc: u32,
    received: u64,
    rx: VecDeque<u8>,
    overflow: u64,
    errors: u64,
}

pub struct Uart {
    regs: MmioRegion,
    clock_hz: u32,
    flow_control: bool,
    st: SpinLock<State>,
    rx_ready: Event,
    tx_room: Event,
}

impl Uart {
    pub fn new(regs: MmioRegion, clock_hz: u32, flow_control: bool) -> Self {
        let mut rx = VecDeque::new();
        rx.reserve(RX_RING);
        Self {
            regs,
            clock_hz,
            flow_control,
            st: SpinLock::new(State {
                imsc: 0,
                received: 0,
                rx,
                overflow: 0,
                errors: 0,
            }),
            rx_ready: Event::new(),
            tx_room: Event::new(),
        }
    }

    /// (Re)programs the line at `baud` (with hardware flow control if wired); drops what the
    /// FIFOs held.
    pub fn configure(&self, baud: u32) {
        self.regs.write32(CR, 0);
        // The line control register may only change while the UART is idle: the last bits of
        // a byte take < 100 us at 115200.
        let until = Instant::now() + Duration::from_millis(2);
        while self.regs.read32(FR) & FR_BUSY != 0 && Instant::now() < until {
            core::hint::spin_loop();
        }
        self.regs.write32(LCR_H, 0); // flushes the FIFOs
        // Divisor in 64ths: clock / (16 * baud), rounded.
        let div = ((self.clock_hz as u64 * 4 + baud as u64 / 2) / baud as u64) as u32;
        self.regs.write32(IBRD, div >> 6);
        self.regs.write32(FBRD, div & 63);
        self.regs.write32(LCR_H, LCR_8N1_FIFO);
        // Interrupt at 1/8 full (receive; the timeout interrupt catches a partly filled FIFO)
        // and at 1/8 empty (transmit).
        self.regs.write32(IFLS, 0);
        self.regs.write32(ICR, 0x7ff);
        let mut st = self.st.lock();
        st.imsc = INT_RX | INT_RT | INT_ERR;
        self.regs.write32(IMSC, st.imsc);
        st.rx.clear();
        drop(st);
        let flow = if self.flow_control {
            CR_RTSEN | CR_CTSEN
        } else {
            0
        };
        self.regs.write32(CR, CR_UARTEN | CR_TXE | CR_RXE | flow);
    }

    /// Interrupt handler: drains the receive FIFO into the ring, wakes the transmitter.
    pub fn irq(&self) {
        let mis = self.regs.read32(MIS);
        let mut st = self.st.lock();
        if mis & (INT_RX | INT_RT | INT_ERR) != 0 {
            let mut got = false;
            while self.regs.read32(FR) & FR_RXFE == 0 {
                let d = self.regs.read32(DR);
                if d & DR_ERR != 0 {
                    st.errors += 1;
                }
                st.received += 1;
                if st.rx.len() < RX_RING {
                    st.rx.push_back(d as u8);
                    got = true;
                } else {
                    st.overflow += 1;
                }
            }
            self.regs.write32(ICR, INT_RX | INT_RT | INT_ERR);
            if got {
                self.rx_ready.set();
            }
        }
        if mis & INT_TX != 0 {
            st.imsc &= !INT_TX;
            self.regs.write32(IMSC, st.imsc);
            self.regs.write32(ICR, INT_TX);
            self.tx_room.set();
        }
    }

    /// Writes `b`, waiting (on the interrupt) while the FIFO is full; false if the chip held
    /// CTS off until `deadline`.
    pub fn write(&self, b: &[u8], deadline: Instant) -> bool {
        for &byte in b {
            while self.regs.read32(FR) & FR_TXFF != 0 {
                self.tx_room.reset();
                {
                    let mut st = self.st.lock();
                    st.imsc |= INT_TX;
                    self.regs.write32(IMSC, st.imsc);
                }
                if self.regs.read32(FR) & FR_TXFF == 0 {
                    break;
                }
                let now = Instant::now();
                if now >= deadline || !self.tx_room.wait_timeout(deadline - now) {
                    return false;
                }
            }
            self.regs.write32(DR, byte as u32);
        }
        true
    }

    /// Moves received bytes into `out`; returns how many.
    pub fn read(&self, out: &mut [u8]) -> usize {
        let mut st = self.st.lock();
        let n = out.len().min(st.rx.len());
        for (o, b) in out.iter_mut().zip(st.rx.drain(..n)) {
            *o = b;
        }
        n
    }

    /// Waits until bytes are waiting or `deadline`; whether some are.
    pub fn wait_rx(&self, deadline: Instant) -> bool {
        if !self.st.lock().rx.is_empty() {
            return true;
        }
        // Cleared after the wait, not before it: a kick (a request queued for the host thread)
        // that came after the thread looked at its requests must still end this wait. Cleared
        // before, it was lost and the thread slept until its next deadline, up to an hour
        // ("Connecting..." for good in Settings after Pair). At worst a stale signal costs one
        // extra turn of the caller's loop; data is never lost (the queue is looked at first).
        let now = Instant::now();
        let woken = now < deadline && self.rx_ready.wait_timeout(deadline - now);
        self.rx_ready.reset();
        woken
    }

    /// Wakes a waiter in [`Uart::wait_rx`] without data (a request for the host thread).
    pub fn kick(&self) {
        self.rx_ready.set();
    }

    /// Drops everything received so far.
    pub fn discard(&self) {
        self.st.lock().rx.clear();
    }

    /// A line for the log: clock, divisor, flag register (CTS is bit 0), bytes received, errors.
    pub fn describe(&self) -> alloc::string::String {
        let st = self.st.lock();
        alloc::format!(
            "clock {} Hz, IBRD {} FBRD {}, FR {:#x} (CTS {}), CR {:#x}, {} bytes received, {} line errors, flow control {}",
            self.clock_hz,
            self.regs.read32(IBRD),
            self.regs.read32(FBRD),
            self.regs.read32(FR),
            if self.regs.read32(FR) & 1 != 0 {
                "asserted"
            } else {
                "off"
            },
            self.regs.read32(CR),
            st.received,
            st.errors,
            if self.flow_control { "on" } else { "off" }
        )
    }

    /// (receive ring overflows, line errors).
    pub fn stats(&self) -> (u64, u64) {
        let st = self.st.lock();
        (st.overflow, st.errors)
    }
}
