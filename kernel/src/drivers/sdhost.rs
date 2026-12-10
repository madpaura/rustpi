//! SD card on the BCM2835 "SDHOST" controller (`brcm,bcm2835-sdhost`): the Raspberry Pi 3's
//! card slot. (The other SD controller, the Arasan SDHCI, is wired to the WiFi chip.)
//!
//! This file is the controller: its registers, handshakes and quirks, behind the `vibe-mmc`
//! library's [`vibe_mmc::Host`] trait. The protocol (SD Physical Layer Simplified
//! Specification: CMD0, CMD8, ACMD41, CMD2, CMD3, CMD9, CMD7, ACMD6, 512-byte block reads and
//! writes with CMD17/18/24/25, multi-block transfers ended with CMD12) is the library's
//! ([`vibe_mmc::init::init_sd`], [`vibe_mmc::io`]), and what the card holds is registered by
//! [`super::mmc`] (the safety rules of the card's contents are there). Data moves through the
//! controller's 16-word FIFO by the CPU (programmed I/O).
//!
//! Waiting: the controller's handshakes (command accepted, FIFO data, write busy) are polled —
//! a spin of at most 200 us, then 1 ms sleeps — rather than taken as interrupts: a command takes
//! microseconds at 25 MHz and a FIFO refill a few, so the spin almost always wins, and a slow
//! card costs sleeps, never a spinning CPU.

use alloc::sync::Arc;
use core::time::Duration;

use vibe_mmc::{Buf, Error, Request, Resp};

use super::bcm2835_gpio::{self, Function};
use super::mmc::{self, CardHost, MmcCard, Policy};
use crate::dtb;
use crate::mm::mmio::MmioRegion;
use crate::time::Instant;
use crate::{info, mm, sched, warn};

const SDCMD: usize = 0x00;
const SDARG: usize = 0x04;
const SDTOUT: usize = 0x08;
const SDCDIV: usize = 0x0c;
const SDRSP0: usize = 0x10;
const SDHSTS: usize = 0x20;
const SDVDD: usize = 0x30;
const SDEDM: usize = 0x34;
const SDHCFG: usize = 0x38;
const SDHBCT: usize = 0x3c;
const SDDATA: usize = 0x40;
const SDHBLC: usize = 0x50;

const CMD_NEW: u32 = 0x8000;
const CMD_FAIL: u32 = 0x4000;
const CMD_BUSYWAIT: u32 = 0x800;
const CMD_NO_RESPONSE: u32 = 0x400;
const CMD_LONG_RESPONSE: u32 = 0x200;
const CMD_WRITE: u32 = 0x80;
const CMD_READ: u32 = 0x40;

const HSTS_BUSY_IRPT: u32 = 0x400;
const HSTS_REW_TIME_OUT: u32 = 0x80;
const HSTS_CMD_TIME_OUT: u32 = 0x40;
const HSTS_CRC16: u32 = 0x20;
const HSTS_CRC7: u32 = 0x10;
const HSTS_FIFO_ERROR: u32 = 0x08;
const HSTS_DATA_FLAG: u32 = 0x01;
const HSTS_ERRORS: u32 =
    HSTS_REW_TIME_OUT | HSTS_CMD_TIME_OUT | HSTS_CRC16 | HSTS_CRC7 | HSTS_FIFO_ERROR;
/// Every status bit, written back to clear them.
const HSTS_CLEAR: u32 = 0x7f8;

const HCFG_BUSY_IRPT_EN: u32 = 1 << 10;
const HCFG_SLOW_CARD: u32 = 1 << 3;
const HCFG_WIDE_EXT_BUS: u32 = 1 << 2;
const HCFG_WIDE_INT_BUS: u32 = 1 << 1;

const EDM_FSM_MASK: u32 = 0xf;
const EDM_FSM_DATAMODE: u32 = 0x1;
/// An open-ended multi-block write whose last block is done: waiting for the next one.
const EDM_FSM_WRITESTART1: u32 = 0xa;
const EDM_FORCE_DATA_MODE: u32 = 1 << 19;
const EDM_FIFO_LEVEL_SHIFT: u32 = 4;
const EDM_READ_THRESHOLD_SHIFT: u32 = 14;
const EDM_WRITE_THRESHOLD_SHIFT: u32 = 9;
const EDM_THRESHOLD_MASK: u32 = 0x1f;
const FIFO_WORDS: u32 = 16;

/// Blocks per command (SDHBLC has 9 bits).
const MAX_BLOCKS: u32 = 128;
const INIT_HZ: u32 = 400_000;
const DATA_HZ: u32 = 25_000_000;
const CMD_TIMEOUT: Duration = Duration::from_millis(500);
const DATA_TIMEOUT: Duration = Duration::from_millis(1000);

/// The card protocol's settings for this slot: default speed at 25 MHz, 4 bits, no SCR, the
/// card's ACMD41 polled for up to 1 s.
const CONFIG: vibe_mmc::Config = vibe_mmc::Config {
    max_hz: DATA_HZ,
    bus_width: 4,
    high_speed: false,
    read_scr: false,
    op_cond_timeout_ms: 1000,
    op_cond_period_us: 1000,
    mmc_rca: 1,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SdError {
    /// The card did not answer the command.
    Timeout,
    /// The card stayed busy (DAT0) past the data timeout.
    BusyTimeout,
    /// The FIFO did not move in time.
    DataTimeout,
    /// CRC, FIFO or other transfer error (`SDHSTS` bits).
    Transfer(u32),
    /// The controller never accepted or finished the command.
    Stuck,
}

impl From<SdError> for Error {
    fn from(e: SdError) -> Error {
        match e {
            SdError::Timeout => Error::NoResponse,
            SdError::BusyTimeout => Error::Busy,
            SdError::DataTimeout => Error::DataTimeout,
            SdError::Transfer(st) if st & HSTS_CMD_TIME_OUT != 0 => Error::NoResponse,
            SdError::Transfer(st) if st & HSTS_CRC7 != 0 => Error::ResponseCrc,
            SdError::Transfer(st) if st & HSTS_CRC16 != 0 => Error::DataCrc,
            SdError::Transfer(st) if st & HSTS_REW_TIME_OUT != 0 => Error::DataTimeout,
            SdError::Transfer(st) => Error::Controller(st),
            SdError::Stuck => Error::Controller(0),
        }
    }
}

/// Response kinds (they select the SDCMD flags).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rsp {
    None,
    /// 48-bit; `crc`: whether a CRC7 error matters (R3 has no CRC).
    Short {
        crc: bool,
    },
    /// 48-bit with busy signalling on DAT0 (R1b).
    Busy,
    /// 136-bit (R2: CID, CSD).
    Long,
}

impl From<Resp> for Rsp {
    fn from(r: Resp) -> Rsp {
        match r {
            Resp::None => Rsp::None,
            Resp::R1b => Rsp::Busy,
            Resp::R2 => Rsp::Long,
            Resp::R3 => Rsp::Short { crc: false },
            Resp::R1 | Resp::R6 | Resp::R7 => Rsp::Short { crc: true },
        }
    }
}

/// A buffer for the FIFO: filled from it (read) or emptied into it (write).
enum Pio<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

struct Host {
    regs: MmioRegion,
    core_hz: u32,
    hcfg: u32,
}

/// Waits for `cond`: spins up to 200 us, then sleeps 1 ms between looks, up to `timeout`.
fn wait(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        let waited = start.elapsed();
        if waited > timeout {
            return cond();
        }
        if waited > Duration::from_micros(200) {
            sched::sleep(Duration::from_millis(1));
        } else {
            core::hint::spin_loop();
        }
    }
}

impl Host {
    /// f = core / (div + 2); returns f.
    fn set_clock(&self, hz: u32) -> u32 {
        let div = (self.core_hz.div_ceil(hz.max(1)))
            .saturating_sub(2)
            .min(0x7ff);
        self.regs.write32(SDCDIV, div);
        self.core_hz / (div + 2)
    }

    fn reset(&mut self) {
        let r = &self.regs;
        r.write32(SDVDD, 0);
        r.write32(SDCMD, 0);
        r.write32(SDARG, 0);
        r.write32(SDTOUT, 0x00f0_0000);
        r.write32(SDCDIV, 0x7ff);
        r.write32(SDHSTS, HSTS_CLEAR);
        r.write32(SDHCFG, 0);
        r.write32(SDHBCT, 0);
        r.write32(SDHBLC, 0);
        // FIFO thresholds as the Linux driver sets them (a silicon bug with deeper FIFO use).
        let mut edm = r.read32(SDEDM);
        edm &= !((EDM_THRESHOLD_MASK << EDM_READ_THRESHOLD_SHIFT)
            | (EDM_THRESHOLD_MASK << EDM_WRITE_THRESHOLD_SHIFT));
        edm |= (4 << EDM_READ_THRESHOLD_SHIFT) | (4 << EDM_WRITE_THRESHOLD_SHIFT);
        r.write32(SDEDM, edm);
        sched::sleep(Duration::from_millis(20));
        r.write32(SDVDD, 1);
        sched::sleep(Duration::from_millis(20));
        self.hcfg = HCFG_BUSY_IRPT_EN | HCFG_SLOW_CARD | HCFG_WIDE_INT_BUS;
        r.write32(SDHCFG, self.hcfg);
        self.set_clock(INIT_HZ);
    }

    /// Sends command `idx` and returns its response (`[0]` = bits 31..0 of a long one).
    fn cmd(&self, idx: u32, arg: u32, rsp: Rsp, data: u32) -> Result<[u32; 4], SdError> {
        let r = &self.regs;
        if !wait(CMD_TIMEOUT, || r.read32(SDCMD) & CMD_NEW == 0) {
            return Err(SdError::Stuck);
        }
        r.write32(SDHSTS, HSTS_CLEAR);
        r.write32(SDARG, arg);
        let flags = match rsp {
            Rsp::None => CMD_NO_RESPONSE,
            Rsp::Long => CMD_LONG_RESPONSE,
            Rsp::Busy => CMD_BUSYWAIT,
            Rsp::Short { .. } => 0,
        };
        r.write32(SDCMD, (idx & 0x3f) | flags | data | CMD_NEW);
        if !wait(CMD_TIMEOUT, || r.read32(SDCMD) & CMD_NEW == 0) {
            return Err(SdError::Stuck);
        }
        if r.read32(SDCMD) & CMD_FAIL != 0 {
            let st = r.read32(SDHSTS);
            r.write32(SDHSTS, HSTS_CLEAR);
            let ignore = if rsp == (Rsp::Short { crc: false }) {
                HSTS_CRC7
            } else {
                0
            };
            if st & HSTS_CMD_TIME_OUT != 0 {
                return Err(SdError::Timeout);
            }
            if st & HSTS_ERRORS & !ignore != 0 {
                return Err(SdError::Transfer(st));
            }
        }
        if rsp == Rsp::Busy {
            // The card holds DAT0 low while busy; the controller flags the end.
            let ok = wait(DATA_TIMEOUT, || r.read32(SDHSTS) & HSTS_BUSY_IRPT != 0);
            r.write32(SDHSTS, HSTS_BUSY_IRPT);
            if !ok {
                return Err(SdError::BusyTimeout);
            }
        }
        let v = |i: usize| r.read32(SDRSP0 + 4 * i);
        Ok([v(0), v(1), v(2), v(3)])
    }

    /// Moves the buffer's bytes through the FIFO after a read or write command.
    fn pio(&self, mut buf: Pio<'_>) -> Result<(), SdError> {
        let r = &self.regs;
        let (write, len) = match &buf {
            Pio::Read(b) => (false, b.len()),
            Pio::Write(b) => (true, b.len()),
        };
        let words = len / 4;
        let mut i = 0;
        while i < words {
            let st = r.read32(SDHSTS);
            if st & HSTS_ERRORS != 0 {
                r.write32(SDHSTS, HSTS_CLEAR);
                return Err(SdError::Transfer(st));
            }
            let level = (r.read32(SDEDM) >> EDM_FIFO_LEVEL_SHIFT) & 0x1f;
            let n = if write {
                FIFO_WORDS.saturating_sub(level)
            } else {
                level
            } as usize;
            if n == 0 {
                let ok = wait(DATA_TIMEOUT, || {
                    let l = (r.read32(SDEDM) >> EDM_FIFO_LEVEL_SHIFT) & 0x1f;
                    (if write { l < FIFO_WORDS } else { l > 0 })
                        || r.read32(SDHSTS) & (HSTS_ERRORS | HSTS_DATA_FLAG) != 0
                });
                if !ok {
                    return Err(SdError::DataTimeout);
                }
                if write || (r.read32(SDEDM) >> EDM_FIFO_LEVEL_SHIFT) & 0x1f > 0 {
                    continue;
                }
                // DATA_FLAG with an empty FIFO level (some revisions): take one word.
            }
            for _ in 0..n.clamp(1, words - i) {
                match &mut buf {
                    Pio::Write(b) => {
                        let b = &b[i * 4..i * 4 + 4];
                        r.write32(SDDATA, u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                    }
                    Pio::Read(b) => {
                        b[i * 4..i * 4 + 4].copy_from_slice(&r.read32(SDDATA).to_le_bytes());
                    }
                }
                i += 1;
            }
        }
        Ok(())
    }

    /// A data command, its FIFO transfer and its stop, as one request.
    fn transfer(
        &self,
        cmd: vibe_mmc::Command,
        data: vibe_mmc::Data<'_>,
        stop: Option<vibe_mmc::Command>,
    ) -> Result<[u32; 4], Error> {
        let r = &self.regs;
        let n = data.blocks();
        let write = data.is_write();
        r.write32(SDHBCT, data.block_size);
        r.write32(SDHBLC, n);
        let dir = if write { CMD_WRITE } else { CMD_READ };
        let buf = match data.buf {
            Buf::Read(b) => Pio::Read(b),
            Buf::Write(b) => Pio::Write(b),
        };
        let mut res = self
            .cmd(cmd.index as u32, cmd.arg, cmd.resp.into(), dir)
            .and_then(|resp| self.pio(buf).map(|_| resp));
        // A multi-block write: the FIFO filled is not the blocks sent. The stop must wait
        // until the controller has sent the last block (its FIFO empty, the card's CRC
        // status in, the state machine waiting for a next block, or idle), as Linux's
        // driver waits for the last block's interrupt: a stop sent earlier makes the card
        // drop the block in flight, silently. QEMU's controller is idle at once.
        if write && n > 1 && res.is_ok() {
            let sent = wait(DATA_TIMEOUT, || {
                let edm = r.read32(SDEDM);
                let fsm = edm & EDM_FSM_MASK;
                ((edm >> EDM_FIFO_LEVEL_SHIFT) & 0x1f == 0
                    && (fsm == EDM_FSM_WRITESTART1 || fsm == EDM_FSM_DATAMODE))
                    || r.read32(SDHSTS) & HSTS_ERRORS != 0
            });
            let st = r.read32(SDHSTS);
            if st & HSTS_ERRORS != 0 {
                r.write32(SDHSTS, HSTS_CLEAR);
                res = Err(SdError::Transfer(st));
            } else if !sent {
                warn!(
                    "sd: write of {} blocks not sent (state {:#x})",
                    n,
                    r.read32(SDEDM) & EDM_FSM_MASK
                );
                res = Err(SdError::Stuck);
            }
        }
        // A multi-block transfer goes on until the card is told to stop (CMD12): stop, then
        // wait for the controller to settle. (On a real Pi 3 the controller stays in its read
        // state until the stop; QEMU's goes idle once the count is done.)
        let stopped = match stop {
            Some(s) => self
                .cmd(s.index as u32, s.arg, s.resp.into(), 0)
                .map(|_| ()),
            None => Ok(()),
        };
        // Data end: the controller back in data mode (the last CRC / busy done). A write
        // can leave it waiting for a next block: Linux forces data mode then, as here.
        let done = wait(DATA_TIMEOUT, || {
            let edm = r.read32(SDEDM);
            match edm & EDM_FSM_MASK {
                EDM_FSM_DATAMODE => true,
                EDM_FSM_WRITESTART1 if write => {
                    r.write32(SDEDM, edm | EDM_FORCE_DATA_MODE);
                    true
                }
                _ => false,
            }
        });
        let resp = res.and_then(|resp| stopped.map(|_| resp))?;
        if !done {
            warn!("sd: transfer of {} blocks did not finish", n);
            return Err(Error::Controller(r.read32(SDEDM)));
        }
        Ok(resp)
    }
}

impl vibe_mmc::Host for Host {
    fn request(&mut self, req: Request<'_>) -> Result<[u32; 4], Error> {
        let Request { cmd, data, stop } = req;
        match data {
            Some(d) => self.transfer(cmd, d, stop),
            None => {
                let r = self.cmd(cmd.index as u32, cmd.arg, cmd.resp.into(), 0)?;
                if let Some(s) = stop {
                    self.cmd(s.index as u32, s.arg, s.resp.into(), 0)?;
                }
                Ok(r)
            }
        }
    }

    fn set_clock(&mut self, hz: u32) -> u32 {
        Host::set_clock(self, hz)
    }

    fn set_bus_width(&mut self, bits: u8) {
        if bits >= 4 {
            self.hcfg |= HCFG_WIDE_EXT_BUS;
        } else {
            self.hcfg &= !HCFG_WIDE_EXT_BUS;
        }
        self.regs.write32(SDHCFG, self.hcfg);
    }

    fn delay_us(&mut self, us: u32) {
        sched::sleep(Duration::from_micros(us as u64));
    }

    fn now_us(&mut self) -> u64 {
        Instant::now().as_nanos() / 1000
    }

    fn max_blocks(&self) -> u32 {
        MAX_BLOCKS
    }
}

/// No write fence beyond the block devices' own (see [`super::mmc`]).
impl CardHost for Host {}

/// Finds the controller, brings up the card and registers it (late init, after the mailbox:
/// the clock divider needs the core clock). Thread context.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_available("brcm,bcm2835-sdhost").next() else {
        return;
    };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("sd: controller without a translatable reg");
        return;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x100) else {
        warn!("sd: cannot map {:#x}", pa);
        return;
    };
    // The card's pins (GPIO 48-53) to SDHOST: ALT0.
    if !bcm2835_gpio::set_function(48..=53, Function::Alt0) {
        warn!("sd: no GPIO controller to route the card's pins");
    }
    let core_hz = super::bcm2835_clk::core_clock_hz().unwrap_or(250_000_000);
    let mut host = Host {
        regs,
        core_hz,
        hcfg: 0,
    };
    let t = Instant::now();
    host.reset();
    let card = match vibe_mmc::init::init_sd(&mut host, &CONFIG, &mut |_| {}) {
        Ok(c) => c,
        Err(e) if e.no_card() => {
            info!("sd: no card");
            return;
        }
        Err(e) => {
            warn!("sd: card not usable: {}", e);
            return;
        }
    };
    let blocks = card.blocks;
    crate::hwinfo::set(
        "storage.sd_card",
        &alloc::format!("{} MiB ({})", blocks / 2048, card.kind_name()),
    );
    info!(
        "sd: card of {} MiB ({}), ready in {} ms",
        blocks / 2048,
        card.kind_name(),
        t.elapsed().as_millis()
    );
    let card = Arc::new(MmcCard::new(host, card, "mmc0", "sd", 0));
    mmc::register(
        card,
        Policy {
            writes: true,
            grow: true,
            retries: 0,
        },
    );
}
