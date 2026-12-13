//! I2C on the Raspberry Pi's header (`vibe_abi::sys::I2C_*`): bus 1, SDA on GPIO 2 (header pin
//! 3), SCL on GPIO 3 (header pin 5). The Pi has 1.8 kΩ pull-ups on both, so devices connect
//! directly (3.3 V devices only).
//!
//! ```ignore
//! use vibe_rt::i2c::I2c;
//! let bus = I2c::open()?;                    // 100 kHz; bus.set_speed(400_000)? for fast mode
//! let id = bus.read_reg(0x76, 0xd0)?;        // a BME280's chip id register: 0x60
//! bus.write_reg(0x76, 0xf4, 0x27)?;
//! let mut raw = [0u8; 6];
//! bus.read_regs(0x76, 0xf7, &mut raw)?;
//! ```
//!
//! A transfer that nothing acknowledges fails with `NOT_FOUND` (no device at that address);
//! [`I2c::probe`] and [`I2c::scan`] use that to find devices.

use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;

/// The header's I2C bus, owned until dropped (its pins are then GPIO inputs again).
pub struct I2c {
    h: Handle,
}

impl I2c {
    /// Opens bus 1 at 100 kHz. Errors: `UNSUPPORTED` (not a Raspberry Pi), `BUSY` (another
    /// program has it, or a GPIO handle has GPIO 2 or 3).
    pub fn open() -> Result<I2c> {
        Self::open_bus(1)
    }

    /// Opens bus `n`: 1 (SDA GPIO 2, SCL 3) on every Pi; on the Raspberry Pi 4 also 3..=6 (SDA/SCL
    /// on GPIO 4/5, 8/9, 12/13, 22/23). Errors as [`open`](Self::open), and `INVALID` (no such
    /// bus on this board).
    pub fn open_bus(n: u32) -> Result<I2c> {
        let h = sys::i2c_open(n)?;
        // SAFETY: a fresh handle owned by us.
        Ok(I2c { h: unsafe { Handle::from_raw(h as u32) } })
    }

    /// The bus clock: 100 000 (standard), 400 000 (fast), 10 000 ..= 1 000 000.
    pub fn set_speed(&self, hz: u32) -> Result<()> {
        sys::i2c_config(self.h.raw(), hz).map(|_| ())
    }

    /// Writes `bytes` to the device at 7-bit address `addr`.
    pub fn write(&self, addr: u8, bytes: &[u8]) -> Result<()> {
        sys::i2c_transfer(self.h.raw(), addr, bytes, &mut []).map(|_| ())
    }

    /// Reads `buf.len()` bytes from `addr`.
    pub fn read(&self, addr: u8, buf: &mut [u8]) -> Result<()> {
        sys::i2c_transfer(self.h.raw(), addr, &[], buf).map(|_| ())
    }

    /// Writes `write`, then reads `read.len()` bytes (a stop between the two).
    pub fn write_read(&self, addr: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        sys::i2c_transfer(self.h.raw(), addr, write, read).map(|_| ())
    }

    /// One register of a device with 8-bit register addresses.
    pub fn read_reg(&self, addr: u8, reg: u8) -> Result<u8> {
        let mut b = [0u8];
        self.write_read(addr, &[reg], &mut b)?;
        Ok(b[0])
    }

    /// `buf.len()` registers from `reg` on (devices auto-increment the register address).
    pub fn read_regs(&self, addr: u8, reg: u8, buf: &mut [u8]) -> Result<()> {
        self.write_read(addr, &[reg], buf)
    }

    pub fn write_reg(&self, addr: u8, reg: u8, value: u8) -> Result<()> {
        self.write(addr, &[reg, value])
    }

    /// Does a device answer at `addr`? (A one-byte read: harmless for most devices.)
    pub fn probe(&self, addr: u8) -> Result<bool> {
        match self.read(addr, &mut [0u8]) {
            Ok(()) => Ok(true),
            Err(Error::NOT_FOUND) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The addresses that answer, from 0x08 to 0x77 (the others are reserved).
    pub fn scan(&self) -> Result<Vec<u8>> {
        let mut found = Vec::new();
        for a in 0x08..=0x77u8 {
            if self.probe(a)? {
                found.push(a);
            }
        }
        Ok(found)
    }
}

impl AsHandle for I2c {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}
