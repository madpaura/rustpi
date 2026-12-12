//! Arasan SDHCI (SD Host Controller 3.0) of the BCM2835/7 (`brcm,bcm2835-sdhci`, the firmware's
//! `brcm,bcm2835-mmc`): on a Raspberry Pi 3 it is wired to the WiFi chip (GPIO 34-39), as an
//! SDIO host. (The card slot is on SDHOST, `super::sdhost`.)
//!
//! Only what an SDIO function driver needs: bring the card up (CMD5 until the I/O is ready, CMD3
//! address, CMD7 select, 4-bit bus), single-byte register access (CMD52) and, for data, CMD53
//! by programmed I/O through the buffer port.
//!
//! Quirk (BCM2835): the controller can lose a register write that follows another too closely
//! (it needs a couple of SD clock cycles between them), so every write is followed by a pause
//! of two SD clock periods (5 us at the 400 kHz identification clock). All accesses are 32-bit
//! (the 16-bit transfer-mode and command registers are written together).
//!
//! Waiting: like the SD card driver, controller handshakes are polled (short spin, then 1 ms
//! sleeps); no interrupt is used.

use core::time::Duration;

use crate::mm::mmio::MmioRegion;
use crate::sched;
use crate::time::Instant;

const BLKSIZECNT: usize = 0x04;
const ARG1: usize = 0x08;
const CMDTM: usize = 0x0c;
const RESP0: usize = 0x10;
const DATA: usize = 0x20;
const STATUS: usize = 0x24;
const CONTROL0: usize = 0x28;
const CONTROL1: usize = 0x2c;
const INTERRUPT: usize = 0x30;
const IRPT_MASK: usize = 0x34;
const IRPT_EN: usize = 0x38;
const SLOTISR_VER: usize = 0xfc;

const STATUS_CMD_INHIBIT: u32 = 1 << 0;
const STATUS_DAT_INHIBIT: u32 = 1 << 1;

const C0_4BIT: u32 = 1 << 1;
const C0_HIGH_SPEED: u32 = 1 << 2;
const C0_POWER_33V: u32 = (7 << 9) | (1 << 8);

const C1_CLK_INTLEN: u32 = 1 << 0;
const C1_CLK_STABLE: u32 = 1 << 1;
const C1_CLK_EN: u32 = 1 << 2;
const C1_DATA_TIMEOUT_MAX: u32 = 0xe << 16;
const C1_SRST_HC: u32 = 1 << 24;

const INT_CMD_DONE: u32 = 1 << 0;
const INT_DATA_DONE: u32 = 1 << 1;
const INT_WRITE_RDY: u32 = 1 << 4;
const INT_READ_RDY: u32 = 1 << 5;
/// The card's own interrupt (SDIO: DAT1 low). Level: follows the card, not cleared by writing.
const INT_CARD: u32 = 1 << 8;
const INT_ERROR: u32 = 1 << 15;
const INT_CMD_TIMEOUT: u32 = 1 << 16;
const INT_ALL: u32 = 0xffff_ffff;

// CMDTM: transfer mode (low half) and command (high half).
const TM_BLKCNT_EN: u32 = 1 << 1;
const TM_DAT_DIR_READ: u32 = 1 << 4;
const TM_MULTI_BLOCK: u32 = 1 << 5;
const CMD_RSP_NONE: u32 = 0 << 16;
const CMD_RSP_136: u32 = 1 << 16;
const CMD_RSP_48: u32 = 2 << 16;
const CMD_RSP_48_BUSY: u32 = 3 << 16;
const CMD_CRC_CHECK: u32 = 1 << 19;
const CMD_INDEX_CHECK: u32 = 1 << 20;
const CMD_DATA: u32 = 1 << 21;

const CMD_TIMEOUT: Duration = Duration::from_millis(500);
const DATA_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdioError {
    /// No answer (no card / not this command).
    Timeout,
    /// An error bit in INTERRUPT (CRC, end bit, data timeout ...).
    Controller(u32),
    /// The controller never got ready (inhibit stuck, clock never stable).
    Stuck,
    /// An R5 response with an error flag.
    Response(u8),
    Unsupported,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rsp {
    None,
    /// R4 (CMD5): no CRC, no index.
    R4,
    /// R1/R5/R6 with CRC and index checks.
    Short,
    ShortBusy,
}

pub struct Sdhci {
    regs: MmioRegion,
    base_hz: u32,
    /// Pause after each register write: two periods of the current SD clock.
    gap: Duration,
    control0: u32,
    rca: u32,
}

/// Spins (no sleep: these are microseconds) for `d`.
fn pause(d: Duration) {
    let t = Instant::now();
    while t.elapsed() < d {
        core::hint::spin_loop();
    }
}

/// Polls `cond`: spin up to 200 us, then 1 ms sleeps, until `timeout`.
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

impl Sdhci {
    pub fn new(regs: MmioRegion, base_hz: u32) -> Sdhci {
        Sdhci {
            regs,
            base_hz,
            gap: Duration::from_micros(5),
            control0: 0,
            rca: 0,
        }
    }

    fn rd(&self, off: usize) -> u32 {
        self.regs.read32(off)
    }

    fn wr(&self, off: usize, v: u32) {
        self.regs.write32(off, v);
        pause(self.gap);
    }

    /// The registers, for an interrupt handler ([`mask_card_irq`]).
    pub fn regs(&self) -> MmioRegion {
        self.regs
    }

    /// Lets the card's interrupt reach the interrupt line (or not).
    ///
    /// Both the status enable and the line enable move: this controller latches the card
    /// interrupt's status, and only clearing its status enable clears it (as Linux's SDHCI
    /// driver does); masking the line alone left it asserted (an interrupt storm).
    pub fn set_card_irq(&self, on: bool) {
        if on {
            self.wr(IRPT_MASK, INT_ALL);
            self.wr(IRPT_EN, INT_CARD);
        } else {
            self.wr(IRPT_EN, 0);
            self.wr(IRPT_MASK, INT_ALL & !INT_CARD);
        }
    }

    pub fn version(&self) -> u32 {
        (self.rd(SLOTISR_VER) >> 16) & 0xff
    }

    /// Sets the SD clock to at most `hz` (10-bit divided clock: base / 2N).
    fn set_clock(&mut self, hz: u32) -> Result<(), SdioError> {
        let c1 = self.rd(CONTROL1) & !(C1_CLK_EN);
        self.wr(CONTROL1, c1);
        let mut n = self.base_hz.div_ceil(2 * hz.max(1));
        n = n.clamp(1, 0x3ff);
        let actual = self.base_hz / (2 * n);
        let div = ((n & 0xff) << 8) | ((n >> 8) & 0x3) << 6;
        let c1 = (c1 & !0xffff) | div | C1_CLK_INTLEN | C1_DATA_TIMEOUT_MAX;
        self.wr(CONTROL1, c1);
        if !wait(Duration::from_millis(100), || {
            self.rd(CONTROL1) & C1_CLK_STABLE != 0
        }) {
            return Err(SdioError::Stuck);
        }
        self.wr(CONTROL1, c1 | C1_CLK_EN);
        // Two SD clock periods, at least 1 us.
        self.gap = Duration::from_nanos((2_000_000_000 / actual.max(1) as u64).max(1000));
        pause(Duration::from_millis(1));
        Ok(())
    }

    fn reset(&mut self) -> Result<(), SdioError> {
        self.wr(CONTROL0, 0);
        self.wr(CONTROL1, C1_SRST_HC);
        if !wait(Duration::from_millis(100), || {
            self.rd(CONTROL1) & C1_SRST_HC == 0
        }) {
            return Err(SdioError::Stuck);
        }
        self.control0 = C0_POWER_33V;
        self.wr(CONTROL0, self.control0);
        sched::sleep(Duration::from_millis(5));
        self.set_clock(400_000)?;
        self.wr(IRPT_EN, 0);
        self.wr(IRPT_MASK, INT_ALL);
        self.wr(INTERRUPT, INT_ALL);
        Ok(())
    }

    /// Sends a command; returns RESP0 (all four for a long response are not needed here).
    fn cmd(&self, idx: u32, arg: u32, rsp: Rsp, tm: u32) -> Result<u32, SdioError> {
        let inhibit = if tm & 0xffff != 0 || rsp == Rsp::ShortBusy {
            STATUS_CMD_INHIBIT | STATUS_DAT_INHIBIT
        } else {
            STATUS_CMD_INHIBIT
        };
        if !wait(CMD_TIMEOUT, || self.rd(STATUS) & inhibit == 0) {
            return Err(SdioError::Stuck);
        }
        self.wr(INTERRUPT, INT_ALL);
        self.wr(ARG1, arg);
        let flags = match rsp {
            Rsp::None => CMD_RSP_NONE,
            Rsp::R4 => CMD_RSP_48,
            Rsp::Short => CMD_RSP_48 | CMD_CRC_CHECK | CMD_INDEX_CHECK,
            Rsp::ShortBusy => CMD_RSP_48_BUSY | CMD_CRC_CHECK | CMD_INDEX_CHECK,
        };
        self.wr(CMDTM, (idx & 0x3f) << 24 | flags | tm);
        let mut st = 0;
        if !wait(CMD_TIMEOUT, || {
            st = self.rd(INTERRUPT);
            st & (INT_CMD_DONE | INT_ERROR) != 0
        }) {
            return Err(SdioError::Timeout);
        }
        if st & INT_ERROR != 0 {
            self.wr(INTERRUPT, INT_ALL);
            // Reset the command (and data) lines after an error.
            let c1 = self.rd(CONTROL1);
            self.wr(CONTROL1, c1 | (3 << 25));
            wait(Duration::from_millis(10), || {
                self.rd(CONTROL1) & (3 << 25) == 0
            });
            return Err(if st & INT_CMD_TIMEOUT != 0 {
                SdioError::Timeout
            } else {
                SdioError::Controller(st)
            });
        }
        self.wr(INTERRUPT, INT_CMD_DONE);
        if rsp == Rsp::ShortBusy {
            wait(DATA_TIMEOUT, || {
                self.rd(INTERRUPT) & (INT_DATA_DONE | INT_ERROR) != 0
            });
            self.wr(INTERRUPT, INT_DATA_DONE);
        }
        Ok(self.rd(RESP0))
    }

    /// Brings an SDIO card up: returns the number of I/O functions.
    pub fn init_sdio(&mut self) -> Result<u32, SdioError> {
        self.reset()?;
        // CMD0 resets any memory part of a combo card; SDIO-only cards ignore it.
        let _ = self.cmd(0, 0, Rsp::None, 0);
        sched::sleep(Duration::from_millis(2));
        let ocr = self.cmd(5, 0, Rsp::R4, 0)?;
        let functions = (ocr >> 28) & 7;
        // 3.2-3.4 V, until the card reports its I/O ready (bit 31).
        let mut ready = false;
        for _ in 0..100 {
            let r = self.cmd(5, 0x0030_0000, Rsp::R4, 0)?;
            if r & (1 << 31) != 0 {
                ready = true;
                break;
            }
            sched::sleep(Duration::from_millis(10));
        }
        if !ready {
            return Err(SdioError::Timeout);
        }
        self.rca = self.cmd(3, 0, Rsp::Short, 0)? >> 16;
        self.cmd(7, self.rca << 16, Rsp::ShortBusy, 0)?;
        // 4-bit bus: CCCR bus interface control, then the host.
        let bic = self.cmd52_read(0, 0x07)?;
        self.cmd52_write(0, 0x07, (bic & !3) | 2)?;
        self.control0 |= C0_4BIT;
        self.wr(CONTROL0, self.control0);
        Ok(functions)
    }

    /// Raises the SD clock (after the card is set up): `high_speed` also switches the bus timing.
    pub fn set_speed(&mut self, hz: u32, high_speed: bool) -> Result<(), SdioError> {
        if high_speed {
            self.control0 |= C0_HIGH_SPEED;
            self.wr(CONTROL0, self.control0);
        }
        self.set_clock(hz)
    }

    /// CMD52 read of one register byte of function `func` at `addr`.
    pub fn cmd52_read(&self, func: u32, addr: u32) -> Result<u8, SdioError> {
        let arg = (func & 7) << 28 | (addr & 0x1ffff) << 9;
        let r = self.cmd(52, arg, Rsp::Short, 0)?;
        // R5 flags: COM_CRC_ERROR, ILLEGAL_COMMAND, ERROR, FUNCTION_NUMBER, OUT_OF_RANGE.
        let flags = (r >> 8) as u8 & 0xcb;
        if flags != 0 {
            return Err(SdioError::Response(flags));
        }
        Ok(r as u8)
    }

    /// CMD52 write (with read-after-write: returns the value now in the register).
    pub fn cmd52_write(&self, func: u32, addr: u32, v: u8) -> Result<u8, SdioError> {
        let arg = 1 << 31 | (func & 7) << 28 | 1 << 27 | (addr & 0x1ffff) << 9 | v as u32;
        let r = self.cmd(52, arg, Rsp::Short, 0)?;
        let flags = (r >> 8) as u8 & 0xcb;
        if flags != 0 {
            return Err(SdioError::Response(flags));
        }
        Ok(r as u8)
    }

    /// CMD53: `buf.len()` bytes to/from function `func` at `addr` (incrementing address).
    /// Byte mode up to 512 bytes, else block mode with `block` bytes per block (the function's
    /// block size); `buf.len()` must then be a multiple of it.
    pub fn cmd53(
        &self,
        write: bool,
        func: u32,
        addr: u32,
        buf: &mut [u8],
        block: usize,
        fifo: bool,
    ) -> Result<(), SdioError> {
        let len = buf.len();
        if len == 0 || !len.is_multiple_of(4) {
            return Err(SdioError::Unsupported);
        }
        // Byte mode up to 512 bytes (count field 0 = 512); block mode above.
        let (block_mode, bsize, count) = if len <= 512 {
            (false, len, 1)
        } else if block > 0 && len.is_multiple_of(block) {
            (true, block, len / block)
        } else {
            return Err(SdioError::Unsupported);
        };
        let n_field = if block_mode { count } else { len % 512 } as u32;
        let arg = (write as u32) << 31
            | (func & 7) << 28
            | (block_mode as u32) << 27
            | (!fifo as u32) << 26
            | (addr & 0x1ffff) << 9
            | (n_field & 0x1ff);
        self.wr(BLKSIZECNT, (count as u32) << 16 | bsize as u32);
        let mut tm = TM_BLKCNT_EN | CMD_DATA;
        if !write {
            tm |= TM_DAT_DIR_READ;
        }
        if count > 1 {
            tm |= TM_MULTI_BLOCK;
        }
        self.cmd(53, arg, Rsp::Short, tm)?;
        for chunk in buf.chunks_mut(bsize) {
            let rdy = if write { INT_WRITE_RDY } else { INT_READ_RDY };
            let mut st = 0;
            if !wait(DATA_TIMEOUT, || {
                st = self.rd(INTERRUPT);
                st & (rdy | INT_ERROR) != 0
            }) {
                return Err(SdioError::Timeout);
            }
            if st & INT_ERROR != 0 {
                self.wr(INTERRUPT, INT_ALL);
                return Err(SdioError::Controller(st));
            }
            self.wr(INTERRUPT, rdy);
            for w in chunk.chunks_mut(4) {
                if write {
                    self.wr(DATA, u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
                } else {
                    w.copy_from_slice(&self.regs.read32(DATA).to_le_bytes());
                }
            }
        }
        let mut st = 0;
        if !wait(DATA_TIMEOUT, || {
            st = self.rd(INTERRUPT);
            st & (INT_DATA_DONE | INT_ERROR) != 0
        }) {
            return Err(SdioError::Timeout);
        }
        self.wr(INTERRUPT, INT_ALL);
        if st & INT_ERROR != 0 {
            return Err(SdioError::Controller(st));
        }
        Ok(())
    }
}

/// From the interrupt handler: whether the card's interrupt is what raised the line (its status
/// enabled and set).
pub fn card_irq_pending(regs: &MmioRegion) -> bool {
    regs.read32(INTERRUPT) & INT_CARD != 0
}

/// From the interrupt handler: stops the card's interrupt reaching the line until the driver
/// has serviced the card and calls [`Sdhci::set_card_irq`] again (the line is level).
pub fn mask_card_irq(regs: &MmioRegion) {
    regs.write32(IRPT_EN, 0);
    // The BCM2835's gap between register writes (two SD clocks; 1 us covers 2 MHz and up).
    pause(Duration::from_micros(1));
    regs.write32(IRPT_MASK, INT_ALL & !INT_CARD);
}
