//! SD card on the BCM2835 "SDHOST" controller (`brcm,bcm2835-sdhost`): the Raspberry Pi 3's
//! card slot. (The other SD controller, the Arasan SDHCI, is wired to the WiFi chip.)
//!
//! Protocol (SD Physical Layer Simplified Specification): reset (CMD0), interface condition
//! (CMD8), power-up with ACMD41 until the card is ready (and says whether it is SDHC/SDXC: block
//! addressing), card ID (CMD2), relative address (CMD3), capacity from the CSD (CMD9), select
//! (CMD7), 4-bit bus (ACMD6), then 512-byte block reads (CMD17/18) and writes (CMD24/25), multi-
//! block transfers ended with CMD12. Data moves between the controller's 16-word FIFO and RAM by
//! the DMA controller ([`super::bcm2835_dma`], paced by the controller's DREQ 13) through a
//! 64 KiB bounce buffer, the transfer's end taken as the channel's interrupt: the CPU sleeps
//! while blocks move. Without a free DMA channel the CPU moves them (programmed I/O). A
//! multi-block read leaves its last three words to the CPU, as Linux's driver does: the
//! controller does not raise DREQ for the FIFO's tail.
//!
//! Waiting: the controller's handshakes (command accepted, write busy) are polled — a spin of
//! at most 200 us, then 1 ms sleeps — rather than taken as interrupts: a command takes
//! microseconds at 25 MHz, so the spin almost always wins, and a slow card costs sleeps, never
//! a spinning CPU.
//!
//! Safety of the card's contents: the whole card is registered **read-only** (`mmc0`), so
//! nothing generic (the data-disk probe, which formats blank devices) can write it. Only MBR
//! partitions of type 0xDA ("non-filesystem data", used by vibeOS for its data volume) are
//! registered writable (`mmc0pN`). A card without one is only ever read. One exception: a
//! flashed RustPi image's data partition, while still blank and last on the card, has its MBR
//! entry extended to the end of the card at first boot (`grow_data_partition`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::time::Duration;

use super::bcm2835_gpio::{self, Function};
use super::block::{self, BlockDevice, BlockError};
use crate::dtb;
use crate::mm::mmio::MmioRegion;
use crate::sync::Mutex;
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

const BLOCK: usize = 512;
/// Blocks per command (SDHBLC has 9 bits).
const MAX_BLOCKS: usize = 128;
const INIT_HZ: u32 = 400_000;
const DATA_HZ: u32 = 25_000_000;
const CMD_TIMEOUT: Duration = Duration::from_millis(500);
const DATA_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdError {
    /// The card did not answer (no card, or not this command).
    Timeout,
    /// CRC, FIFO or other transfer error (`SDHSTS` bits).
    Transfer(u32),
    /// The controller never accepted or finished the command.
    Stuck,
    /// The card is not one we can drive (no SD answer to ACMD41, bad CSD).
    Unsupported,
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

struct Host {
    regs: MmioRegion,
    core_hz: u32,
    hcfg: u32,
    dma: Option<Dma>,
}

/// The data path through the DMA controller.
struct Dma {
    ch: &'static super::bcm2835_dma::Channel,
    /// Contiguous, `MAX_BLOCKS` blocks.
    bounce: crate::drivers::virtio::dma::DmaBuf,
    /// `SDDATA`'s bus address, and the controller's DREQ line.
    data_bus: u32,
    dreq: u32,
}

/// Words of a multi-block read the CPU takes after the DMA (the FIFO's read threshold less
/// one, as Linux's `bcm2835` driver).
const DRAIN_WORDS: usize = 3;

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
    fn set_clock(&self, hz: u32) {
        // f = core / (div + 2)
        let div = (self.core_hz.div_ceil(hz.max(1)))
            .saturating_sub(2)
            .min(0x7ff);
        self.regs.write32(SDCDIV, div);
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
                return Err(SdError::Timeout);
            }
        }
        let v = |i: usize| r.read32(SDRSP0 + 4 * i);
        Ok([v(0), v(1), v(2), v(3)])
    }

    /// An application command (CMD55 first).
    fn acmd(&self, rca: u32, idx: u32, arg: u32, rsp: Rsp) -> Result<[u32; 4], SdError> {
        self.cmd(55, rca << 16, Rsp::Short { crc: true }, 0)?;
        self.cmd(idx, arg, rsp, 0)
    }

    /// Moves `buf.len()` bytes after a read or write command of `blocks` blocks: by DMA when
    /// there is a channel, else by the CPU.
    fn data(&self, buf: &mut [u8], write: bool, blocks: usize) -> Result<(), SdError> {
        // Writes stay with the CPU until DMA writes have been checked on a card with a vibeOS
        // data partition (`sddmawrite` turns them on for that check).
        let Some(d) = self.dma.as_ref().filter(|_| !write || dma_writes()) else {
            return self.pio(buf, write);
        };
        use super::bcm2835_dma::{Transfer, ti};
        let len = buf.len();
        let va = d.bounce.va(0);
        let bus = d.ch.bus(d.bounce.pa(0).as_u64());
        let r = if write {
            d.bounce.write_bytes(0, buf);
            crate::arch::cpu::dcache_clean_poc(va, len);
            d.ch.run(
                Transfer {
                    ti: ti::SRC_INC | ti::DEST_DREQ | ti::WAIT_RESP | ti::permap(d.dreq),
                    src: bus,
                    dst: d.data_bus,
                    len: len as u32,
                },
                DATA_TIMEOUT,
            )
        } else {
            let drain = if blocks > 1 { (DRAIN_WORDS * 4).min(len) } else { 0 };
            // No dirty line of ours may be written back over what the controller puts there.
            crate::arch::cpu::dcache_clean_inval_poc(va, len);
            let r = d.ch.run(
                Transfer {
                    ti: ti::SRC_DREQ | ti::DEST_INC | ti::WAIT_RESP | ti::permap(d.dreq),
                    src: d.data_bus,
                    dst: bus,
                    len: (len - drain) as u32,
                },
                DATA_TIMEOUT,
            );
            if r.is_ok() {
                // Lines the CPU may have fetched speculatively meanwhile: drop them.
                crate::arch::cpu::dcache_clean_inval_poc(va, len);
                d.bounce.read_bytes(0, &mut buf[..len - drain]);
                if drain > 0 {
                    return self.pio(&mut buf[len - drain..], false);
                }
            }
            r
        };
        r.map_err(|e| {
            let st = self.regs.read32(SDHSTS);
            self.regs.write32(SDHSTS, HSTS_CLEAR);
            if st & HSTS_ERRORS != 0 {
                SdError::Transfer(st)
            } else {
                warn!("sd: DMA {:?}", e);
                SdError::Timeout
            }
        })
    }

    /// Moves `buf.len()` bytes through the FIFO after a read or write command.
    fn pio(&self, buf: &mut [u8], write: bool) -> Result<(), SdError> {
        let r = &self.regs;
        let words = buf.len() / 4;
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
                    return Err(SdError::Timeout);
                }
                if write || (r.read32(SDEDM) >> EDM_FIFO_LEVEL_SHIFT) & 0x1f > 0 {
                    continue;
                }
                // DATA_FLAG with an empty FIFO level (some revisions): take one word.
            }
            for _ in 0..n.clamp(1, words - i) {
                let b = &mut buf[i * 4..i * 4 + 4];
                if write {
                    r.write32(SDDATA, u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                } else {
                    b.copy_from_slice(&r.read32(SDDATA).to_le_bytes());
                }
                i += 1;
            }
        }
        Ok(())
    }
}

pub struct SdCard {
    host: Mutex<Host>,
    rca: u32,
    /// SDHC/SDXC: block addresses (else byte addresses).
    block_addressed: bool,
    blocks: u64,
}

impl SdCard {
    fn transfer(&self, lba: u64, buf: &mut [u8], write: bool) -> Result<(), BlockError> {
        super::leds::activity();
        // The core clock at its highest while blocks move: the SD clock is divided from it.
        super::bcm2835_clk::hold_max();
        let r = self.transfer_held(lba, buf, write);
        super::bcm2835_clk::release_max();
        r
    }

    fn transfer_held(&self, lba: u64, buf: &mut [u8], write: bool) -> Result<(), BlockError> {
        let host = self.host.lock();
        for (k, chunk) in buf.chunks_mut(MAX_BLOCKS * BLOCK).enumerate() {
            let at = lba + (k * MAX_BLOCKS) as u64;
            let n = chunk.len() / BLOCK;
            let arg = if self.block_addressed {
                at
            } else {
                at * BLOCK as u64
            };
            let arg = u32::try_from(arg).map_err(|_| BlockError::OutOfRange)?;
            let r = &host.regs;
            r.write32(SDHBCT, BLOCK as u32);
            r.write32(SDHBLC, n as u32);
            let (idx, dir) = match (write, n > 1) {
                (false, false) => (17, CMD_READ),
                (false, true) => (18, CMD_READ),
                (true, false) => (24, CMD_WRITE),
                (true, true) => (25, CMD_WRITE),
            };
            let mut res = host
                .cmd(idx, arg, Rsp::Short { crc: true }, dir)
                .and_then(|_| host.data(chunk, write, n));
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
                    warn!("sd: write at {} not sent (state {:#x})", at, r.read32(SDEDM) & EDM_FSM_MASK);
                    res = Err(SdError::Stuck);
                }
            }
            // A multi-block transfer goes on until the card is told to stop (CMD12): stop, then
            // wait for the controller to settle. (On a real Pi 3 the controller stays in its read
            // state until the stop; QEMU's goes idle once the count is done.)
            let stop = if n > 1 {
                host.cmd(12, 0, Rsp::Busy, 0).map(|_| ())
            } else {
                Ok(())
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
            if write {
                // Until the card has programmed the blocks (CMD13: ready for data).
                wait(DATA_TIMEOUT, || {
                    host.cmd(13, self.rca << 16, Rsp::Short { crc: true }, 0)
                        .is_ok_and(|s| s[0] & (1 << 8) != 0)
                });
            }
            if let Err(e) = res.and(stop) {
                warn!(
                    "sd: {} {} block(s) at {}: {:?}",
                    if write { "write" } else { "read" },
                    n,
                    at,
                    e
                );
                return Err(BlockError::Io);
            }
            if !done {
                warn!("sd: transfer at {} did not finish", at);
                return Err(BlockError::Io);
            }
        }
        Ok(())
    }
}

/// The whole card, read-only (see the module docs).
struct Whole(Arc<SdCard>);

impl BlockDevice for Whole {
    fn name(&self) -> &str {
        "mmc0"
    }
    fn block_size(&self) -> usize {
        BLOCK
    }
    fn num_blocks(&self) -> u64 {
        self.0.blocks
    }
    fn read_only(&self) -> bool {
        true
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.0.transfer(lba, buf, false)
    }
    fn write_blocks(&self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::ReadOnly)
    }
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// A vibeOS data partition (MBR type 0xDA), writable.
struct DataPart {
    card: Arc<SdCard>,
    name: String,
    start: u64,
    blocks: u64,
}

impl BlockDevice for DataPart {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        BLOCK
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_only(&self) -> bool {
        false
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.card.transfer(self.start + lba, buf, false)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        // The transfer engine wants a mutable buffer for both directions.
        let mut copy = buf.to_vec();
        self.card.transfer(self.start + lba, &mut copy, true)
    }
    fn flush(&self) -> Result<(), BlockError> {
        // Writes return once the card reports the blocks programmed (CMD13).
        Ok(())
    }
}

/// MBR type vibeOS uses for its data volume on an SD card ("non-filesystem data").
pub const MBR_VIBE_DATA: u8 = 0xda;

fn init_card(host: &mut Host) -> Result<(u32, bool, u64), SdError> {
    host.reset();
    host.cmd(0, 0, Rsp::None, 0)?;
    sched::sleep(Duration::from_millis(2));
    // CMD8: 2.7-3.6 V, check pattern 0xaa. No answer: a version 1 card.
    let v2 = match host.cmd(8, 0x1aa, Rsp::Short { crc: true }, 0) {
        Ok(r) if r[0] & 0xfff == 0x1aa => true,
        Ok(_) => return Err(SdError::Unsupported),
        Err(SdError::Timeout) => false,
        Err(e) => return Err(e),
    };
    let hcs = if v2 { 1 << 30 } else { 0 };
    let mut ocr = 0;
    let mut answered = false;
    let ready = wait(Duration::from_secs(1), || {
        match host.acmd(0, 41, hcs | 0x00ff_8000, Rsp::Short { crc: false }) {
            Ok(r) => {
                answered = true;
                ocr = r[0];
                ocr & (1 << 31) != 0
            }
            Err(_) => false,
        }
    });
    if !ready {
        // Nothing answered at all: an empty slot (or not an SD card).
        return Err(if answered {
            SdError::Unsupported
        } else {
            SdError::Timeout
        });
    }
    let block_addressed = ocr & (1 << 30) != 0;
    host.cmd(2, 0, Rsp::Long, 0)?;
    let rca = host.cmd(3, 0, Rsp::Short { crc: true }, 0)?[0] >> 16;
    let csd = host.cmd(9, rca << 16, Rsp::Long, 0)?;
    let blocks = csd_blocks(&csd).ok_or(SdError::Unsupported)?;
    host.cmd(7, rca << 16, Rsp::Busy, 0)?;
    // 4-bit bus.
    host.acmd(rca, 6, 2, Rsp::Short { crc: true })?;
    host.hcfg |= HCFG_WIDE_EXT_BUS;
    host.regs.write32(SDHCFG, host.hcfg);
    if !block_addressed {
        host.cmd(16, BLOCK as u32, Rsp::Short { crc: true }, 0)?;
    }
    host.set_clock(DATA_HZ);
    Ok((rca, block_addressed, blocks))
}

/// Capacity in 512-byte blocks from a CSD (`r[3]` = bits 127..96).
fn csd_blocks(r: &[u32; 4]) -> Option<u64> {
    let csd = (r[3] as u128) << 96 | (r[2] as u128) << 64 | (r[1] as u128) << 32 | r[0] as u128;
    let bits = |hi: u32, lo: u32| ((csd >> lo) & ((1u128 << (hi - lo + 1)) - 1)) as u64;
    match bits(127, 126) {
        // CSD 2.0 (SDHC/SDXC): (C_SIZE + 1) * 512 KiB.
        1 => Some((bits(69, 48) + 1) * 1024),
        // CSD 1.0: (C_SIZE + 1) * 2^(C_SIZE_MULT + 2) blocks of 2^READ_BL_LEN bytes.
        0 => {
            let bytes = (bits(73, 62) + 1) << (bits(49, 47) + 2) << bits(83, 80);
            Some(bytes / BLOCK as u64)
        }
        _ => None,
    }
}

/// `(type, first block, blocks)` of MBR entry `i`.
fn mbr_entry(mbr: &[u8], i: usize) -> (u8, u64, u64) {
    let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
    let w = |o: usize| u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]) as u64;
    (e[4], w(8), w(12))
}

/// First boot of a flashed card image: its vibeOS data partition is small (images stay small)
/// and blank. When it is the last partition, still blank (both vibe-fs superblock slots, the
/// first 8 KiB, all zeros: never formatted) and the card has room after it, its MBR entry is
/// extended to the end of the card (at most 2 TiB, the MBR limit) before it is registered, so
/// the volume formatted on it fills the card. The only write the driver makes outside a data
/// partition, and only to that entry.
fn grow_data_partition(card: &SdCard, mbr: &mut [u8], blocks: u64) {
    let used: alloc::vec::Vec<(usize, u8, u64, u64)> = (0..4)
        .map(|i| {
            let (ty, start, len) = mbr_entry(mbr, i);
            (i, ty, start, len)
        })
        .filter(|&(_, ty, _, len)| ty != 0 && len != 0)
        .collect();
    let Some(&(i, ty, start, len)) = used.iter().max_by_key(|&&(_, _, start, _)| start) else {
        return;
    };
    let end = start.saturating_add(len);
    let new_len = blocks.saturating_sub(start).min(u32::MAX as u64);
    // Not worth a write for less than 1 MiB; never shrink, never overlap another partition.
    if ty != MBR_VIBE_DATA || end > blocks || new_len < len + 2048 {
        return;
    }
    let mut head = vec![0u8; 16 * BLOCK];
    if card.transfer(start, &mut head, false).is_err() || head.iter().any(|&b| b != 0) {
        return;
    }
    let off = 446 + 16 * i;
    let mut grown = mbr.to_vec();
    grown[off + 12..off + 16].copy_from_slice(&(new_len as u32).to_le_bytes());
    // CHS end: "beyond CHS", LBA only.
    grown[off + 5..off + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    let mut write = grown.clone();
    match card.transfer(0, &mut write, true) {
        Ok(()) => {
            mbr.copy_from_slice(&grown);
            info!(
                "sd: data partition {} grown from {} MiB to {} MiB to fill the card",
                i + 1,
                len / 2048,
                new_len / 2048
            );
        }
        // Registered at its old size.
        Err(err) => warn!("sd: cannot grow data partition {}: {:?}", i + 1, err),
    }
}

/// Finds the controller, brings up the card and registers it (late init, after the mailbox:
/// the clock divider needs the core clock). Thread context.
fn dma_writes() -> bool {
    crate::bootargs::has("sddmawrite")
}

impl SdCard {
    /// `sdbench`: reads the same 32 MiB of the card by DMA and by the CPU, and logs both
    /// speeds and whether the data matched (read-only: safe on any card).
    fn bench(&self, at: u64) {
        let mut buf = vec![0u8; MAX_BLOCKS * BLOCK];
        let chunks = (32usize << 20) / buf.len();
        let mut run = |dma: bool| -> Option<(u64, u64)> {
            let saved = if dma { None } else { self.host.lock().dma.take() };
            let t = Instant::now();
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            let mut ok = true;
            for k in 0..chunks {
                if self.transfer(at + (k * MAX_BLOCKS) as u64, &mut buf, false).is_err() {
                    ok = false;
                    break;
                }
                for &b in buf.iter() {
                    h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
                }
            }
            let us = t.elapsed().as_micros() as u64;
            if let Some(d) = saved {
                self.host.lock().dma = Some(d);
            }
            ok.then_some((us, h))
        };
        let dma = run(true);
        let pio = run(false);
        let rate = |r: Option<(u64, u64)>| r.map_or(0, |(us, _)| (32u64 << 20) / us.max(1));
        info!(
            "sd: bench 32 MiB at block {}: DMA {} MB/s, CPU {} MB/s (both with checksum), data {}",
            at,
            rate(dma),
            rate(pio),
            match (dma, pio) {
                (Some((_, a)), Some((_, b))) if a == b => "identical",
                (Some(_), Some(_)) => "DIFFERENT",
                _ => "unread (an error)",
            }
        );
    }
}

/// A DMA channel and bounce buffer for the controller described by `node` (its `reg` is the
/// bus address the DMA controller uses; `dmas` names its DREQ line).
fn dma_path(node: &crate::dtb::Node<'_>) -> Option<Dma> {
    if crate::bootargs::has("sdpio") {
        info!("sd: programmed I/O (sdpio)");
        return None;
    }
    let (bus, _) = node.reg().next()?;
    let dreq = node
        .prop("dmas")
        .and_then(|d| d.get(4..8))
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0x1f)
        .unwrap_or(13);
    let bounce = crate::drivers::virtio::dma::DmaBuf::new(MAX_BLOCKS * BLOCK)?;
    let ch = super::bcm2835_dma::claim("the SD card")?;
    info!("sd: blocks by DMA (channel {}, DREQ {})", ch.number, dreq);
    Some(Dma {
        ch,
        bounce,
        data_bus: (bus + SDDATA as u64) as u32,
        dreq,
    })
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("brcm,bcm2835-sdhost").next() else {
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
    // The SD clock divides the core clock, which follows ARM turbo: divide its highest rate,
    // so the card never sees more than asked, and hold that rate while blocks move
    // (`SdCard::transfer`).
    let core_hz = super::bcm2835_clk::core_clock_max_hz().unwrap_or(250_000_000);
    let mut host = Host {
        regs,
        core_hz,
        hcfg: 0,
        dma: None,
    };
    let t = Instant::now();
    let (rca, block_addressed, blocks) = match init_card(&mut host) {
        Ok(v) => v,
        Err(SdError::Timeout) => {
            info!("sd: no card");
            return;
        }
        Err(e) => {
            warn!("sd: card not usable: {:?}", e);
            return;
        }
    };
    // Blocks by DMA from here on (the card's setup above moves no data).
    host.dma = dma_path(&node);
    let card = Arc::new(SdCard {
        host: Mutex::new(host),
        rca,
        block_addressed,
        blocks,
    });
    crate::hwinfo::set(
        "storage.sd_card",
        &alloc::format!(
            "{} MiB ({})",
            blocks / 2048,
            if block_addressed { "SDHC/SDXC" } else { "SDSC" }
        ),
    );
    info!(
        "sd: card of {} MiB ({}), ready in {} ms",
        blocks / 2048,
        if block_addressed { "SDHC/SDXC" } else { "SDSC" },
        t.elapsed().as_millis()
    );
    block::register(Arc::new(Whole(card.clone())));
    if crate::bootargs::has("sdbench") {
        let c = card.clone();
        let _ = sched::spawn("sd-bench", move || {
            let at = 1 << 20; // 512 MiB in: past the boot partition's start on most cards
            let at = if at + (64 << 11) < c.blocks { at } else { 0 };
            c.bench(at);
        });
    }
    let mut mbr = vec![0u8; BLOCK];
    if card.transfer(0, &mut mbr, false).is_err() || mbr[510..512] != [0x55, 0xaa] {
        info!("sd: no MBR partition table");
        return;
    }
    grow_data_partition(&card, &mut mbr, blocks);
    for i in 0..4 {
        let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
        let ty = e[4];
        let start = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
        let len = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64;
        if ty == 0 || len == 0 {
            continue;
        }
        let kind = match ty {
            0x0b | 0x0c => "FAT32",
            0x0e | 0x06 => "FAT16",
            0x83 => "Linux",
            0xee => "GPT protective",
            MBR_VIBE_DATA => "vibeOS data",
            _ => "other",
        };
        info!(
            "sd: partition {}: type {:#04x} ({}), {} MiB at block {}",
            i + 1,
            ty,
            kind,
            len / 2048,
            start
        );
        if ty == MBR_VIBE_DATA && start.checked_add(len).is_some_and(|e| e <= blocks) {
            block::register(Arc::new(DataPart {
                card: card.clone(),
                name: format!("mmc0p{}", i + 1),
                start,
                blocks: len,
            }));
        }
    }
}
