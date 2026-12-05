//! The Broadcom chip behind SDIO function 1: its "backplane" (an internal AXI bus with the
//! chip's cores at fixed addresses) is reached through a 32 KiB window whose base the host sets
//! in three function-1 registers; accesses inside the window with bit 15 set are 32-bit.
//!
//! Register addresses and bits below are Broadcom's SDIO "SBSDIO" interface (as used by
//! open-source drivers for this family).

use alloc::format;
use alloc::string::String;
use core::time::Duration;

use super::super::sdhci::{Sdhci, SdioError};
use crate::sched;

/// CCCR: I/O enable / ready.
const CCCR_IOEX: u32 = 0x02;
const CCCR_IORX: u32 = 0x03;
/// FBR of function 1: block size.
const FBR1_BLKSIZE: u32 = 0x110;

/// Function-1 registers.
const SBSDIO_FUNC1_SBADDRLOW: u32 = 0x1000a;
const SBSDIO_FUNC1_SBADDRMID: u32 = 0x1000b;
const SBSDIO_FUNC1_SBADDRHIGH: u32 = 0x1000c;
const SBSDIO_FUNC1_CHIPCLKCSR: u32 = 0x1000e;
const SBSDIO_FUNC1_SDIOPULLUP: u32 = 0x1000f;
const SBSDIO_SB_OFT_ADDR_MASK: u32 = 0x07fff;
const SBSDIO_SB_ACCESS_2_4B: u32 = 0x08000;

/// CHIPCLKCSR bits.
const FORCE_ALP: u8 = 0x01;
const ALP_AVAIL_REQ: u8 = 0x08;
const FORCE_HW_CLKREQ_OFF: u8 = 0x20;
const ALP_AVAIL: u8 = 0x40;

/// The chipcommon core (its first register is the chip ID).
const CHIPCOMMON: u32 = 0x1800_0000;

pub const F1_BLOCK: usize = 64;

pub struct Chip {
    /// Chip number (43430 for the Pi 3's).
    pub id: u32,
    pub rev: u32,
    pub raw_id: u32,
    window: u32,
}

fn err(what: &str, e: SdioError) -> String {
    format!("{what}: {e:?}")
}

impl Chip {
    /// Enables function 1, wakes the backplane clock (ALP) and identifies the chip.
    pub fn attach(h: &mut Sdhci) -> Result<Chip, String> {
        h.cmd52_write(0, CCCR_IOEX, 0x02)
            .map_err(|e| err("enable function 1", e))?;
        let mut ready = false;
        for _ in 0..100 {
            if h.cmd52_read(0, CCCR_IORX).map_err(|e| err("CCCR", e))? & 0x02 != 0 {
                ready = true;
                break;
            }
            sched::sleep(Duration::from_millis(1));
        }
        if !ready {
            return Err("function 1 never ready".into());
        }
        h.cmd52_write(0, FBR1_BLKSIZE, F1_BLOCK as u8)
            .map_err(|e| err("F1 block size", e))?;
        h.cmd52_write(0, FBR1_BLKSIZE + 1, 0)
            .map_err(|e| err("F1 block size", e))?;
        h.set_speed(25_000_000, false)
            .map_err(|e| err("25 MHz", e))?;
        // Ask for the ALP (backplane) clock and wait for it.
        h.cmd52_write(
            1,
            SBSDIO_FUNC1_CHIPCLKCSR,
            FORCE_HW_CLKREQ_OFF | ALP_AVAIL_REQ,
        )
        .map_err(|e| err("ALP request", e))?;
        let mut alp = false;
        for _ in 0..100 {
            let v = h
                .cmd52_read(1, SBSDIO_FUNC1_CHIPCLKCSR)
                .map_err(|e| err("CHIPCLKCSR", e))?;
            if v & ALP_AVAIL != 0 {
                alp = true;
                break;
            }
            sched::sleep(Duration::from_millis(1));
        }
        if !alp {
            return Err("the backplane clock (ALP) never came".into());
        }
        h.cmd52_write(1, SBSDIO_FUNC1_CHIPCLKCSR, FORCE_HW_CLKREQ_OFF | FORCE_ALP)
            .map_err(|e| err("force ALP", e))?;
        h.cmd52_write(1, SBSDIO_FUNC1_SDIOPULLUP, 0)
            .map_err(|e| err("pull-ups", e))?;
        let mut c = Chip {
            id: 0,
            rev: 0,
            raw_id: 0,
            window: u32::MAX,
        };
        let raw = c.read32(h, CHIPCOMMON).map_err(|e| err("chip id", e))?;
        c.raw_id = raw;
        c.id = raw & 0xffff;
        c.rev = (raw >> 16) & 0xf;
        Ok(c)
    }

    fn set_window(&mut self, h: &Sdhci, addr: u32) -> Result<(), SdioError> {
        let base = addr & !SBSDIO_SB_OFT_ADDR_MASK;
        if base == self.window {
            return Ok(());
        }
        h.cmd52_write(1, SBSDIO_FUNC1_SBADDRLOW, ((base >> 8) & 0x80) as u8)?;
        h.cmd52_write(1, SBSDIO_FUNC1_SBADDRMID, (base >> 16) as u8)?;
        h.cmd52_write(1, SBSDIO_FUNC1_SBADDRHIGH, (base >> 24) as u8)?;
        self.window = base;
        Ok(())
    }

    /// One 32-bit backplane read.
    pub fn read32(&mut self, h: &Sdhci, addr: u32) -> Result<u32, SdioError> {
        self.set_window(h, addr)?;
        let mut b = [0u8; 4];
        let a = (addr & SBSDIO_SB_OFT_ADDR_MASK) | SBSDIO_SB_ACCESS_2_4B;
        h.cmd53(false, 1, a, &mut b, F1_BLOCK, false)?;
        Ok(u32::from_le_bytes(b))
    }

    /// One 32-bit backplane write.
    pub fn write32(&mut self, h: &Sdhci, addr: u32, v: u32) -> Result<(), SdioError> {
        self.set_window(h, addr)?;
        let mut b = v.to_le_bytes();
        let a = (addr & SBSDIO_SB_OFT_ADDR_MASK) | SBSDIO_SB_ACCESS_2_4B;
        h.cmd53(true, 1, a, &mut b, F1_BLOCK, false)
    }
}
