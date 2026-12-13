//! SPI on the Raspberry Pi's header (`vibe_abi::sys::SPI_*`): SPI0, SCLK GPIO 11 (header pin
//! 23), MOSI GPIO 10 (19), MISO GPIO 9 (21), chip selects CE0 GPIO 8 (24) and CE1 GPIO 7 (26).
//!
//! ```ignore
//! use vibe_rt::spi::{Mode, Spi};
//! let spi = Spi::open()?;
//! spi.configure(1_000_000, Mode::Mode0)?;
//! // An MCP3008 ADC on CE0: read channel 0.
//! let mut rx = [0u8; 3];
//! spi.transfer(0, &[0x01, 0x80, 0x00], &mut rx)?;
//! let value = ((rx[1] as u16 & 3) << 8) | rx[2] as u16;
//! ```
//!
//! Every transfer is full duplex: as many bytes come in as go out, with the chip select held
//! active from the first to the last.

use alloc::vec;
use alloc::vec::Vec;

use vibe_abi::bus;

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;

/// Clock polarity and phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// CPOL 0, CPHA 0 (the most common).
    Mode0,
    Mode1,
    Mode2,
    Mode3,
}

/// SPI0, owned until dropped.
pub struct Spi {
    h: Handle,
}

impl Spi {
    /// Opens SPI0 (mode 0, 1 MHz). Errors: `UNSUPPORTED`, `BUSY`.
    pub fn open() -> Result<Spi> {
        Self::open_bus(0)
    }

    /// Opens bus `n`: 0 on every Pi; on the Raspberry Pi 4 also 3..=6 (MISO/MOSI/SCLK on GPIO
    /// 1-3, 5-7, 13-15, 19-21; CE0/CE1 on 0/24, 4/25, 12/26, 18/27). Errors as
    /// [`open`](Self::open), and `INVALID` (no such bus on this board).
    pub fn open_bus(n: u32) -> Result<Spi> {
        let h = sys::spi_open(n)?;
        // SAFETY: a fresh handle owned by us.
        Ok(Spi { h: unsafe { Handle::from_raw(h as u32) } })
    }

    /// Sets the clock (4 kHz ..= 32 MHz; rounded down to what the divider gives) and the mode.
    /// Returns the clock you get.
    pub fn configure(&self, hz: u32, mode: Mode) -> Result<u32> {
        self.configure_cs(hz, mode, false)
    }

    /// Like [`Spi::configure`], with the chip selects active high when `cs_high`.
    pub fn configure_cs(&self, hz: u32, mode: Mode, cs_high: bool) -> Result<u32> {
        let m = mode as u64 | if cs_high { bus::SPI_CS_HIGH } else { 0 };
        sys::spi_config(self.h.raw(), hz, m).map(|v| v as u32)
    }

    /// Sends `tx` to the device on chip select `cs` (0 or 1) while reading `rx` (the same
    /// length) back.
    pub fn transfer(&self, cs: u8, tx: &[u8], rx: &mut [u8]) -> Result<()> {
        if tx.len() != rx.len() {
            return Err(Error::INVALID);
        }
        sys::spi_transfer(self.h.raw(), cs, Some(tx), Some(rx), tx.len()).map(|_| ())
    }

    /// Sends `tx`, ignoring what comes back.
    pub fn write(&self, cs: u8, tx: &[u8]) -> Result<()> {
        sys::spi_transfer(self.h.raw(), cs, Some(tx), None, tx.len()).map(|_| ())
    }

    /// Reads `len` bytes while sending zeros.
    pub fn read(&self, cs: u8, len: usize) -> Result<Vec<u8>> {
        let mut rx = vec![0u8; len];
        sys::spi_transfer(self.h.raw(), cs, None, Some(&mut rx), len)?;
        Ok(rx)
    }
}

impl AsHandle for Spi {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}
