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
/// Cores of the 43430 (fixed addresses on this chip family) and their wrappers' registers.
const SDIO_CORE: u32 = 0x1800_2000;
const ARM_CM3: u32 = 0x1800_3000;
const SOCSRAM: u32 = 0x1800_4000;
const WRAPPER: u32 = 0x0010_0000;
const AI_IOCTRL: u32 = 0x408;
const AI_RESETCTRL: u32 = 0x800;
const SICF_CLOCK_EN: u8 = 0x01;
const SICF_FGC: u8 = 0x02;
const AIRC_RESET: u8 = 0x01;
/// SOCSRAM bank index / power-down registers (4343x: bank 3 must not be remapped).
const SOCSRAM_BANKX_INDEX: u32 = SOCSRAM + 0x10;
const SOCSRAM_BANKX_PDA: u32 = SOCSRAM + 0x44;
/// The 43430's RAM: 512 KiB at backplane address 0.
pub const RAM_SIZE: u32 = 0x8_0000;
/// SDIO core: host interrupt mask (the firmware's mailbox interrupts, bits 4..7).
const SDIO_INT_HOST_MASK: u32 = SDIO_CORE + 0x24;
const I_HMB_SW_MASK: u32 = 0x0000_00f0;
/// Function-1: F2 FIFO watermark.
const SBSDIO_WATERMARK: u32 = 0x10008;
const HT_AVAIL_REQ: u8 = 0x10;
const HT_AVAIL: u8 = 0x80;
/// FBR of function 2: block size.
const FBR2_BLKSIZE: u32 = 0x210;
pub const F2_BLOCK: usize = 512;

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

    /// One byte of the backplane (CMD52 inside the window).
    fn write8(&mut self, h: &Sdhci, addr: u32, v: u8) -> Result<(), SdioError> {
        self.set_window(h, addr)?;
        h.cmd52_write(1, addr & SBSDIO_SB_OFT_ADDR_MASK, v)
            .map(|_| ())
    }

    fn read8(&mut self, h: &Sdhci, addr: u32) -> Result<u8, SdioError> {
        self.set_window(h, addr)?;
        h.cmd52_read(1, addr & SBSDIO_SB_OFT_ADDR_MASK)
    }

    /// Holds core `base` in reset (its wrapper: clock off, reset on).
    fn disable_core(&mut self, h: &Sdhci, base: u32) -> Result<(), SdioError> {
        let w = base + WRAPPER;
        if self.read8(h, w + AI_RESETCTRL)? & AIRC_RESET != 0 {
            return Ok(());
        }
        self.write8(h, w + AI_IOCTRL, 0)?;
        self.read8(h, w + AI_IOCTRL)?;
        sched::sleep(Duration::from_millis(1));
        self.write8(h, w + AI_RESETCTRL, AIRC_RESET)?;
        sched::sleep(Duration::from_millis(1));
        Ok(())
    }

    /// Resets core `base` and lets it run (clock forced on through the reset, then released).
    fn reset_core(&mut self, h: &Sdhci, base: u32) -> Result<(), SdioError> {
        self.disable_core(h, base)?;
        let w = base + WRAPPER;
        self.write8(h, w + AI_IOCTRL, SICF_FGC | SICF_CLOCK_EN)?;
        self.read8(h, w + AI_IOCTRL)?;
        self.write8(h, w + AI_RESETCTRL, 0)?;
        sched::sleep(Duration::from_millis(1));
        self.write8(h, w + AI_IOCTRL, SICF_CLOCK_EN)?;
        self.read8(h, w + AI_IOCTRL)?;
        sched::sleep(Duration::from_millis(1));
        Ok(())
    }

    fn core_is_up(&mut self, h: &Sdhci, base: u32) -> Result<bool, SdioError> {
        let w = base + WRAPPER;
        let io = self.read8(h, w + AI_IOCTRL)?;
        let rst = self.read8(h, w + AI_RESETCTRL)?;
        Ok(io & (SICF_FGC | SICF_CLOCK_EN) == SICF_CLOCK_EN && rst & AIRC_RESET == 0)
    }

    /// Writes `data` (a multiple of 4 bytes) to backplane RAM at `addr`, window by window.
    fn write_ram(&mut self, h: &Sdhci, mut addr: u32, data: &[u8]) -> Result<(), SdioError> {
        let mut off = 0;
        while off < data.len() {
            let room = (SBSDIO_SB_OFT_ADDR_MASK + 1 - (addr & SBSDIO_SB_OFT_ADDR_MASK)) as usize;
            // Whole 64-byte blocks where possible (block mode), the tail in byte mode.
            let n = (data.len() - off).min(room).min(2048);
            let n = if n >= F1_BLOCK { n - n % F1_BLOCK } else { n };
            let mut chunk = alloc::vec::Vec::from(&data[off..off + n]);
            chunk.resize(n.next_multiple_of(4), 0);
            self.set_window(h, addr)?;
            let a = (addr & SBSDIO_SB_OFT_ADDR_MASK) | SBSDIO_SB_ACCESS_2_4B;
            h.cmd53(true, 1, a, &mut chunk, F1_BLOCK, false)?;
            off += n;
            addr += n as u32;
        }
        Ok(())
    }

    fn read_ram(&mut self, h: &Sdhci, addr: u32, out: &mut [u8]) -> Result<(), SdioError> {
        self.set_window(h, addr)?;
        let a = (addr & SBSDIO_SB_OFT_ADDR_MASK) | SBSDIO_SB_ACCESS_2_4B;
        h.cmd53(false, 1, a, out, F1_BLOCK, false)
    }

    /// Loads `firmware` and the radio calibration `nvram` (text) and starts the chip's ARM; then
    /// waits for the HT clock and function 2.
    pub fn boot(&mut self, h: &mut Sdhci, firmware: &[u8], nvram: &[u8]) -> Result<(), String> {
        let e = |what: &'static str| move |x: SdioError| err(what, x);
        self.disable_core(h, ARM_CM3).map_err(e("hold the ARM"))?;
        self.disable_core(h, SOCSRAM).map_err(e("SOCSRAM"))?;
        self.reset_core(h, SOCSRAM).map_err(e("reset SOCSRAM"))?;
        self.write32(h, SOCSRAM_BANKX_INDEX, 3)
            .map_err(e("SRAM bank"))?;
        self.write32(h, SOCSRAM_BANKX_PDA, 0)
            .map_err(e("SRAM bank"))?;
        let mut fw = alloc::vec::Vec::from(firmware);
        fw.resize(fw.len().next_multiple_of(4), 0);
        self.write_ram(h, 0, &fw).map_err(e("firmware download"))?;
        // Verify the start of it.
        let mut check = [0u8; 64];
        self.read_ram(h, 0, &mut check).map_err(e("read back"))?;
        if check[..] != fw[..64] {
            return Err("firmware read back differs".into());
        }
        let nv = nvram_blob(nvram);
        let words = (nv.len() / 4) as u32;
        let at = RAM_SIZE - 4 - nv.len() as u32;
        self.write_ram(h, at, &nv).map_err(e("NVRAM download"))?;
        let token = ((!words & 0xffff) << 16) | (words & 0xffff);
        self.write32(h, RAM_SIZE - 4, token)
            .map_err(e("NVRAM token"))?;
        // Run.
        self.reset_core(h, ARM_CM3).map_err(e("start the ARM"))?;
        if !self.core_is_up(h, ARM_CM3).map_err(e("ARM state"))? {
            return Err("the ARM core did not come out of reset".into());
        }
        h.cmd52_write(1, SBSDIO_FUNC1_CHIPCLKCSR, HT_AVAIL_REQ)
            .map_err(e("HT request"))?;
        let mut ht = false;
        for _ in 0..200 {
            let v = h
                .cmd52_read(1, SBSDIO_FUNC1_CHIPCLKCSR)
                .map_err(e("CHIPCLKCSR"))?;
            if v & HT_AVAIL != 0 {
                ht = true;
                break;
            }
            sched::sleep(Duration::from_millis(5));
        }
        if !ht {
            return Err("the HT clock never came (firmware not running?)".into());
        }
        self.write32(h, SDIO_INT_HOST_MASK, I_HMB_SW_MASK)
            .map_err(e("host interrupt mask"))?;
        h.cmd52_write(1, SBSDIO_WATERMARK, 8)
            .map_err(e("F2 watermark"))?;
        // Function 2 (the data path) on.
        h.cmd52_write(0, CCCR_IOEX, 0x06)
            .map_err(e("enable function 2"))?;
        let mut ready = false;
        for _ in 0..200 {
            if h.cmd52_read(0, CCCR_IORX).map_err(e("CCCR"))? & 0x04 != 0 {
                ready = true;
                break;
            }
            sched::sleep(Duration::from_millis(5));
        }
        if !ready {
            return Err("function 2 never ready".into());
        }
        h.cmd52_write(0, FBR2_BLKSIZE, (F2_BLOCK & 0xff) as u8)
            .map_err(e("F2 block size"))?;
        h.cmd52_write(0, FBR2_BLKSIZE + 1, (F2_BLOCK >> 8) as u8)
            .map_err(e("F2 block size"))?;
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

/// The radio calibration file as the firmware wants it: `key=value` entries without comments
/// or blank lines, each NUL-terminated, then a NUL, padded to a multiple of 4 bytes.
fn nvram_blob(text: &[u8]) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::new();
    for line in text.split(|&c| c == b'\n') {
        let line = match line.iter().position(|&c| c == b'#') {
            Some(i) => &line[..i],
            None => line,
        };
        let start = line.iter().position(|c| !c.is_ascii_whitespace());
        let end = line.iter().rposition(|c| !c.is_ascii_whitespace());
        if let (Some(s), Some(e)) = (start, end)
            && line[s..=e].contains(&b'=')
        {
            out.extend_from_slice(&line[s..=e]);
            out.push(0);
        }
    }
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}
