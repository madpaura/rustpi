//! A serial port on the Raspberry Pi's header (`vibe_abi::sys::UART_*`): the mini UART, TXD on
//! GPIO 14 (header pin 8), RXD on GPIO 15 (pin 10), 8N1, 3.3 V levels (a 5 V or RS-232 device
//! needs a level shifter). Cross the wires: your TXD to the device's RX, RXD to its TX, and GND.
//!
//! ```ignore
//! use vibe_rt::uart::Uart;
//! let port = Uart::open(9600)?;             // a GPS module
//! let mut line = Vec::new();
//! loop {
//!     let mut buf = [0u8; 256];
//!     let n = port.read(&mut buf, None)?;    // sleeps until bytes arrive
//!     line.extend_from_slice(&buf[..n]);
//! }
//! ```
//!
//! While a port is open the CPU stays at its full clock (the mini UART's baud rate is divided
//! from the core clock, which follows it). With Bluetooth off, GPIO 14/15 are the serial
//! console and the port cannot be opened.

use vibe_abi::signals;

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::Instant;

/// The header's serial port, owned until dropped.
pub struct Uart {
    h: Handle,
    baud: u32,
}

impl Uart {
    /// Opens the port at `baud` (300 ..= 1 000 000). Errors: `UNSUPPORTED`, `BUSY` (open
    /// elsewhere, or GPIO 14/15 opened as GPIO), `ACCESS` (the pins are the serial console).
    pub fn open(baud: u32) -> Result<Uart> {
        Self::open_port(0, baud)
    }

    /// Opens serial port `port`: 0 the header's mini UART (as [`open`](Self::open)), 1 and up
    /// the USB serial adapters (FTDI, CP210x, CH340/CH341, CDC-ACM boards such as an Arduino or
    /// a Pico) in the order they were plugged in. Errors as `open`, and `NOT_FOUND` (no adapter
    /// with that number); `PEER_CLOSED` from any call once the adapter is unplugged.
    pub fn open_port(port: u32, baud: u32) -> Result<Uart> {
        Self::open_with(port, 0, baud)
    }

    /// Opens the SoC's UART `n` on its header pins: 1 the mini UART (GPIO 14/15, as
    /// [`open`](Self::open)); on the Raspberry Pi 4 also 2..=5 (TXD/RXD on GPIO 0/1, 4/5, 8/9,
    /// 12/13). Errors as `open`, and `INVALID` (no such UART on this board).
    pub fn open_header(n: u32, baud: u32) -> Result<Uart> {
        Self::open_with(n, vibe_abi::uart::OPEN_HEADER, baud)
    }

    fn open_with(port: u32, flags: u64, baud: u32) -> Result<Uart> {
        let h = sys::uart_open(port, flags)?;
        // SAFETY: a fresh handle owned by us.
        let mut u = Uart { h: unsafe { Handle::from_raw(h as u32) }, baud: 115_200 };
        u.set_baud(baud)?;
        Ok(u)
    }

    /// Changes the baud rate; returns the one the divider gives (within a few percent).
    pub fn set_baud(&mut self, baud: u32) -> Result<u32> {
        let actual = sys::uart_config(self.h.raw(), baud)? as u32;
        self.baud = actual;
        Ok(actual)
    }

    pub fn baud(&self) -> u32 {
        self.baud
    }

    /// Received bytes, waiting until some arrive (or until `deadline`: `TIMED_OUT`).
    pub fn read(&self, buf: &mut [u8], deadline: Option<Instant>) -> Result<usize> {
        loop {
            match sys::uart_read(self.h.raw(), buf) {
                Ok(n) => return Ok(n as usize),
                Err(Error::SHOULD_WAIT) => {
                    self.h.wait(signals::READABLE, deadline)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Received bytes without waiting (0: none).
    pub fn try_read(&self, buf: &mut [u8]) -> Result<usize> {
        match sys::uart_read(self.h.raw(), buf) {
            Ok(n) => Ok(n as usize),
            Err(Error::SHOULD_WAIT) => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Queues all of `data` to send, waiting for room as needed.
    pub fn write_all(&self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            match sys::uart_write(self.h.raw(), data) {
                Ok(n) => data = &data[n as usize..],
                Err(Error::SHOULD_WAIT) => {
                    self.h.wait(signals::WRITABLE, None)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Waits until everything queued has left the transmitter.
    pub fn flush(&self) -> Result<()> {
        loop {
            let n = sys::uart_pending(self.h.raw())?;
            if n == 0 {
                return Ok(());
            }
            // About the time the rest takes on the wire, at 10 bits a byte.
            let us = (n * 10_000_000 / self.baud.max(1) as u64).max(200);
            crate::time::sleep(core::time::Duration::from_micros(us));
        }
    }
}

impl AsHandle for Uart {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}
