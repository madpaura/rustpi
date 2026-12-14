//! The Broadcom chip behind SDIO function 1: its "backplane" (an internal AXI bus with the
//! chip's cores at fixed addresses) is reached through a 32 KiB window whose base the host sets
//! in three function-1 registers; accesses inside the window with bit 15 set are 32-bit.
//!
//! Register addresses and bits below are Broadcom's SDIO "SBSDIO" interface (as used by
//! open-source drivers for this family).
//!
//! Two chips: the Model B's BCM43430 (an ARM Cortex-M3 running from SOCSRAM at address 0) and,
//! **experimental**, the Model B+'s CYW43455 (an ARM Cortex-R4 running from its own TCM at
//! 0x198000, started through a reset vector at address 0). Where their cores sit comes from
//! the chip's enumeration ROM (the "EROM", as Linux's brcmfmac reads it), not from constants.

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

/// The chipcommon core (its first register is the chip ID, at 0xfc the enumeration ROM's
/// address). Always here: it is how the rest is found.
const CHIPCOMMON: u32 = 0x1800_0000;
const CC_EROMPTR: u32 = 0xfc;
/// Wrapper registers (the "AI" agent beside each core).
const AI_IOCTRL: u32 = 0x408;
const AI_RESETCTRL: u32 = 0x800;
const SICF_CLOCK_EN: u8 = 0x01;
const SICF_FGC: u8 = 0x02;
const AIRC_RESET: u8 = 0x01;
/// Cortex-R4 wrapper IOCTL: the CPU halted (out of reset, not running).
const CR4_IOCTL_CPUHALT: u8 = 0x20;
/// 802.11 core wrapper IOCTL: PHY clock and reset.
const D11_IOCTL_PHYCLOCKEN: u8 = 0x04;
const D11_IOCTL_PHYRESET: u8 = 0x08;
/// SOCSRAM bank index / power-down registers (4343x: bank 3 must not be remapped).
const SOCSRAM_BANKX_INDEX: u32 = 0x10;
const SOCSRAM_BANKX_PDA: u32 = 0x44;
/// Cortex-R4 TCM: capabilities (bank counts) and per-bank size.
const CR4_CAP: u32 = 0x04;
const CR4_BANKIDX: u32 = 0x40;
/// Linux's `ARMCR4_BANKINFO` (0x48 read zero: every bank then counted as 8 KiB).
const CR4_BANKINFO: u32 = 0x44;
/// The 43430's RAM: 512 KiB at backplane address 0.
const CM3_RAM_SIZE: u32 = 0x8_0000;
/// SDIO core: host interrupt mask (the firmware's mailbox interrupts, bits 4..7).
const SDIO_INT_HOST_MASK: u32 = 0x24;
const I_HMB_SW_MASK: u32 = 0x0000_00f0;

/// Chip IDs (the chip ID register's low 16 bits).
pub const ID_43430: u32 = 43430;
pub const ID_4345: u32 = 0x4345;

/// Core IDs in the enumeration ROM.
const CORE_SOCSRAM: u32 = 0x80e;
const CORE_80211: u32 = 0x812;
const CORE_PMU: u32 = 0x827;
const CORE_SDIO_DEV: u32 = 0x829;
const CORE_ARM_CM3: u32 = 0x82a;
const CORE_ARM_CR4: u32 = 0x83e;
const CORE_GCI: u32 = 0x840;

/// Enumeration ROM descriptors (Broadcom's "DMP" format).
const DESC_COMPONENT: u32 = 0x1;
const DESC_MASTER_PORT: u32 = 0x3;
const DESC_ADDRESS: u32 = 0x5;
const DESC_ADDRSIZE_GT32: u32 = 0x8;
const DESC_EOT: u32 = 0xf;
const SLAVE_SIZE_4K: u32 = 0;
const SLAVE_SIZE_8K: u32 = 1;
const SLAVE_SIZE_DESC: u32 = 3;
const SLAVE_TYPE_SLAVE: u32 = 0;
const SLAVE_TYPE_SWRAP: u32 = 2;
const SLAVE_TYPE_MWRAP: u32 = 3;

/// A descriptor's type, an address with a 64-bit flag counting as an address.
fn desc_type(v: u32) -> u32 {
    let t = v & 0xf;
    if t & !DESC_ADDRSIZE_GT32 == DESC_ADDRESS {
        DESC_ADDRESS
    } else {
        t
    }
}
/// Function-1: F2 FIFO watermark.
const SBSDIO_WATERMARK: u32 = 0x10008;
const HT_AVAIL_REQ: u8 = 0x10;
const HT_AVAIL: u8 = 0x80;
/// FBR of function 2: block size.
const FBR2_BLKSIZE: u32 = 0x210;
pub const F2_BLOCK: usize = 512;

pub const F1_BLOCK: usize = 64;

/// A core: its registers and its wrapper's.
#[derive(Clone, Copy, Debug, Default)]
pub struct Core {
    pub base: u32,
    pub wrap: u32,
}

/// The chip's processor, which decides how firmware is loaded and started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cpu {
    /// Cortex-M3, RAM in SOCSRAM at 0 (43430).
    Cm3,
    /// Cortex-R4, RAM in its TCM at `rambase` (4345x).
    Cr4,
}

pub struct Chip {
    /// Chip number ([`ID_43430`] for the Model B's, [`ID_4345`] for the B+'s 43455).
    pub id: u32,
    pub rev: u32,
    pub raw_id: u32,
    window: u32,
    pub cpu: Cpu,
    arm: Core,
    socram: Core,
    d11: Option<Core>,
    /// The SDIO device core's registers (mailboxes, interrupt status).
    pub sdio: u32,
    /// Where the firmware runs from, and how much RAM it has.
    pub rambase: u32,
    pub ramsize: u32,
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
            cpu: Cpu::Cm3,
            arm: Core::default(),
            socram: Core::default(),
            d11: None,
            sdio: 0,
            rambase: 0,
            ramsize: 0,
        };
        let raw = c.read32(h, CHIPCOMMON).map_err(|e| err("chip id", e))?;
        c.raw_id = raw;
        c.id = raw & 0xffff;
        c.rev = (raw >> 16) & 0xf;
        // Bits 28..31: the interconnect; only AXI ("AI", 1) chips have an enumeration ROM.
        if (raw >> 28) & 0xf != 1 {
            return Err(format!("chip {:#x} is not an AXI chip", raw));
        }
        c.scan(h).map_err(|e| err("enumeration ROM", e))?;
        Ok(c)
    }

    /// The chip's marketing name (the ID register says 0x4345 for the 43455).
    pub fn name(&self) -> String {
        match (self.id, self.rev) {
            (ID_4345, 6) => "43455".into(),
            (ID_4345, _) => "4345".into(),
            (id, _) => format!("{id}"),
        }
    }

    /// Finds the cores this driver needs in the enumeration ROM and sizes the RAM (Linux's
    /// `brcmf_chip_dmp_erom_scan` and `brcmf_chip_get_raminfo`, for the two chips here).
    fn scan(&mut self, h: &Sdhci) -> Result<(), SdioError> {
        let mut at = self.read32(h, CHIPCOMMON + CC_EROMPTR)?;
        let end = at.saturating_add(4096);
        let (mut cm3, mut cr4, mut socram, mut sdio) = (None, None, None, None);
        while at < end {
            let a = self.read32(h, at)?;
            at += 4;
            let ty = a & 0xf;
            if ty == DESC_EOT {
                break;
            }
            if ty != DESC_COMPONENT {
                continue;
            }
            let id = (a >> 8) & 0xfff;
            let b = self.read32(h, at)?;
            at += 4;
            if b & 0xf != DESC_COMPONENT {
                break; // not a component pair: the table is not what we think
            }
            let (nmw, nsw) = ((b >> 14) & 0x1f, (b >> 19) & 0x1f);
            if nmw + nsw == 0 && id != CORE_PMU && id != CORE_GCI {
                continue;
            }
            let Some(core) = self.core_addresses(h, &mut at, end)? else {
                continue;
            };
            match id {
                CORE_ARM_CM3 => cm3 = Some(core),
                CORE_ARM_CR4 => cr4 = Some(core),
                CORE_SOCSRAM => socram = Some(core),
                CORE_SDIO_DEV => sdio = Some(core),
                CORE_80211 if self.d11.is_none() => self.d11 = Some(core),
                _ => {}
            }
        }
        crate::info!(
            "wifi: cores: CM3 {:x?} CR4 {:x?} SOCSRAM {:x?} SDIO {:x?} 802.11 {:x?}",
            cm3.map(|c: Core| c.base),
            cr4.map(|c: Core| c.base),
            socram.map(|c: Core| c.base),
            sdio.map(|c: Core| c.base),
            self.d11.map(|c| c.base)
        );
        self.sdio = sdio.ok_or(SdioError::Unsupported)?.base;
        if let Some(arm) = cr4 {
            self.cpu = Cpu::Cr4;
            self.arm = arm;
            self.rambase = match self.id {
                ID_4345 => 0x19_8000,
                _ => return Err(SdioError::Unsupported),
            };
            // Out of reset and halted before its registers are read (Linux sets the chip
            // passive before `brcmf_chip_get_raminfo`): a core still in reset reads as no
            // banks (the Pi 4's chip, which nothing has started).
            let halted = self.read8(h, arm.wrap + AI_IOCTRL)? & CR4_IOCTL_CPUHALT;
            self.ai_reset(h, arm, halted, CR4_IOCTL_CPUHALT, CR4_IOCTL_CPUHALT)?;
            let cap = self.read32(h, arm.base + CR4_CAP)?;
            let banks = (cap & 0xf) + ((cap >> 4) & 0xf);
            let mut size = 0u32;
            for i in 0..banks {
                self.write32(h, arm.base + CR4_BANKIDX, i)?;
                let info = self.read32(h, arm.base + CR4_BANKINFO)?;
                size += ((info & 0x7f) + 1) * 8192;
            }
            self.ramsize = size;
        } else {
            self.cpu = Cpu::Cm3;
            self.arm = cm3.ok_or(SdioError::Unsupported)?;
            self.socram = socram.ok_or(SdioError::Unsupported)?;
            self.rambase = 0;
            self.ramsize = CM3_RAM_SIZE;
        }
        crate::info!(
            "wifi: {:?} CPU, RAM {} KiB at {:#x}",
            self.cpu,
            self.ramsize / 1024,
            self.rambase
        );
        if !(128 * 1024..=4 * 1024 * 1024).contains(&self.ramsize) {
            return Err(SdioError::Unsupported);
        }
        Ok(())
    }

    /// After a component's descriptor pair: its first register region and its wrapper (a
    /// master wrapper if it has master ports, else a slave one). `None` when the component has
    /// no address descriptors (the next component follows).
    fn core_addresses(
        &mut self,
        h: &Sdhci,
        at: &mut u32,
        end: u32,
    ) -> Result<Option<Core>, SdioError> {
        let first = self.read32(h, *at)?;
        let wraptype = match desc_type(first) {
            DESC_MASTER_PORT => {
                *at += 4;
                SLAVE_TYPE_MWRAP
            }
            DESC_ADDRESS => SLAVE_TYPE_SWRAP,
            _ => return Ok(None),
        };
        let (mut base, mut wrap) = (0, 0);
        while (base == 0 || wrap == 0) && *at < end {
            let v = self.read32(h, *at)?;
            match desc_type(v) {
                DESC_EOT | DESC_COMPONENT => break, // the next component's: leave it
                DESC_ADDRESS => {}
                _ => {
                    *at += 4;
                    continue;
                }
            }
            *at += 4;
            if v & DESC_ADDRSIZE_GT32 != 0 {
                *at += 4; // upper address word
            }
            let size_type = (v >> 4) & 3;
            if size_type == SLAVE_SIZE_DESC {
                let sz = self.read32(h, *at)?;
                *at += 4;
                if sz & DESC_ADDRSIZE_GT32 != 0 {
                    *at += 4;
                }
            }
            // Register regions are 4 or 8 KiB.
            if size_type != SLAVE_SIZE_4K && size_type != SLAVE_SIZE_8K {
                continue;
            }
            let stype = (v >> 6) & 3;
            if base == 0 && stype == SLAVE_TYPE_SLAVE {
                base = v & 0xffff_f000;
            }
            if wrap == 0 && stype == wraptype {
                wrap = v & 0xffff_f000;
            }
        }
        Ok((base != 0 && wrap != 0).then_some(Core { base, wrap }))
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

    /// Holds core `c` in reset (its wrapper: clock off, reset on).
    fn disable_core(&mut self, h: &Sdhci, c: Core) -> Result<(), SdioError> {
        let w = c.wrap;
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

    /// Resets core `c` and lets it run (clock forced on through the reset, then released).
    fn reset_core(&mut self, h: &Sdhci, c: Core) -> Result<(), SdioError> {
        self.disable_core(h, c)?;
        let w = c.wrap;
        self.write8(h, w + AI_IOCTRL, SICF_FGC | SICF_CLOCK_EN)?;
        self.read8(h, w + AI_IOCTRL)?;
        self.write8(h, w + AI_RESETCTRL, 0)?;
        sched::sleep(Duration::from_millis(1));
        self.write8(h, w + AI_IOCTRL, SICF_CLOCK_EN)?;
        self.read8(h, w + AI_IOCTRL)?;
        sched::sleep(Duration::from_millis(1));
        Ok(())
    }

    /// Linux's `brcmf_chip_ai_coredisable`: into reset with IOCTL `pre` set before and `reset`
    /// set during it (core-specific bits; clock forced on).
    fn ai_disable(&mut self, h: &Sdhci, c: Core, pre: u8, reset: u8) -> Result<(), SdioError> {
        let w = c.wrap;
        if self.read8(h, w + AI_RESETCTRL)? & AIRC_RESET == 0 {
            self.write8(h, w + AI_IOCTRL, pre | SICF_FGC | SICF_CLOCK_EN)?;
            self.read8(h, w + AI_IOCTRL)?;
            self.write8(h, w + AI_RESETCTRL, AIRC_RESET)?;
            for _ in 0..30 {
                if self.read8(h, w + AI_RESETCTRL)? & AIRC_RESET != 0 {
                    break;
                }
                sched::sleep(Duration::from_millis(1));
            }
        }
        self.write8(h, w + AI_IOCTRL, reset | SICF_FGC | SICF_CLOCK_EN)?;
        self.read8(h, w + AI_IOCTRL)?;
        Ok(())
    }

    /// Linux's `brcmf_chip_ai_resetcore`: [`ai_disable`](Self::ai_disable), out of reset,
    /// then IOCTL `post` with the clock on (no longer forced).
    fn ai_reset(&mut self, h: &Sdhci, c: Core, pre: u8, reset: u8, post: u8) -> Result<(), SdioError> {
        self.ai_disable(h, c, pre, reset)?;
        for _ in 0..50 {
            if self.read8(h, c.wrap + AI_RESETCTRL)? & AIRC_RESET == 0 {
                break;
            }
            self.write8(h, c.wrap + AI_RESETCTRL, 0)?;
            sched::sleep(Duration::from_millis(1));
        }
        self.write8(h, c.wrap + AI_IOCTRL, post | SICF_CLOCK_EN)?;
        self.read8(h, c.wrap + AI_IOCTRL)?;
        Ok(())
    }

    fn core_is_up(&mut self, h: &Sdhci, c: Core) -> Result<bool, SdioError> {
        let w = c.wrap;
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
        // The firmware from the start of RAM, the calibration (a few KiB) at its end.
        if firmware.len() < 64 || firmware.len() + nvram.len() + 64 > self.ramsize as usize {
            return Err(format!("a firmware of {} bytes does not fit", firmware.len()));
        }
        match self.cpu {
            Cpu::Cm3 => {
                let (arm, socram) = (self.arm, self.socram);
                self.disable_core(h, arm).map_err(e("hold the ARM"))?;
                self.disable_core(h, socram).map_err(e("SOCSRAM"))?;
                self.reset_core(h, socram).map_err(e("reset SOCSRAM"))?;
                self.write32(h, socram.base + SOCSRAM_BANKX_INDEX, 3)
                    .map_err(e("SRAM bank"))?;
                self.write32(h, socram.base + SOCSRAM_BANKX_PDA, 0)
                    .map_err(e("SRAM bank"))?;
            }
            Cpu::Cr4 => {
                // Out of reset but halted (Linux's `brcmf_chip_cr4_set_passive`), the radio's
                // PHY held in reset meanwhile.
                let arm = self.arm;
                let halted = self.read8(h, arm.wrap + AI_IOCTRL).map_err(e("ARM state"))?
                    & CR4_IOCTL_CPUHALT;
                self.ai_reset(h, arm, halted, CR4_IOCTL_CPUHALT, CR4_IOCTL_CPUHALT)
                    .map_err(e("halt the ARM"))?;
                if let Some(d11) = self.d11 {
                    self.ai_disable(
                        h,
                        d11,
                        D11_IOCTL_PHYRESET | D11_IOCTL_PHYCLOCKEN,
                        D11_IOCTL_PHYCLOCKEN,
                    )
                    .map_err(e("hold the radio"))?;
                }
            }
        }
        let (base, size) = (self.rambase, self.ramsize);
        let mut fw = alloc::vec::Vec::from(firmware);
        fw.resize(fw.len().next_multiple_of(4), 0);
        self.write_ram(h, base, &fw).map_err(e("firmware download"))?;
        // Verify the start of it.
        let mut check = [0u8; 64];
        self.read_ram(h, base, &mut check).map_err(e("read back"))?;
        if check[..] != fw[..64] {
            return Err("firmware read back differs".into());
        }
        let nv = nvram_blob(nvram);
        let words = (nv.len() / 4) as u32;
        let at = base + size - 4 - nv.len() as u32;
        self.write_ram(h, at, &nv).map_err(e("NVRAM download"))?;
        let token = ((!words & 0xffff) << 16) | (words & 0xffff);
        self.write32(h, base + size - 4, token)
            .map_err(e("NVRAM token"))?;
        // Run.
        let arm = self.arm;
        match self.cpu {
            Cpu::Cm3 => {
                self.reset_core(h, arm).map_err(e("start the ARM"))?;
            }
            Cpu::Cr4 => {
                // The CPU starts at address 0: the firmware's first word is its reset vector
                // (Linux's `brcmf_chip_cr4_set_active`).
                let vector = u32::from_le_bytes([fw[0], fw[1], fw[2], fw[3]]);
                self.write32(h, 0, vector).map_err(e("reset vector"))?;
                self.ai_reset(h, arm, CR4_IOCTL_CPUHALT, 0, 0)
                    .map_err(e("start the ARM"))?;
            }
        }
        if !self.core_is_up(h, arm).map_err(e("ARM state"))? {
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
            // A running firmware replaces the NVRAM token with its shared area's address.
            let last = self.read32(h, base + size - 4).unwrap_or(0);
            let csr = h.cmd52_read(1, SBSDIO_FUNC1_CHIPCLKCSR).unwrap_or(0);
            return Err(format!(
                "the HT clock never came (CHIPCLKCSR {:#x}; RAM's last word {:#x}, the token was {:#x}: {})",
                csr,
                last,
                token,
                if last == token { "the firmware did not run" } else { "the firmware ran" }
            ));
        }
        self.write32(h, self.sdio + SDIO_INT_HOST_MASK, I_HMB_SW_MASK)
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
