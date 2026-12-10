//! Register words of the Amlogic `meson-gx-mmc` controller, v3 layout (AXG, G12A, SM1: the
//! Banana Pi BPI-M5 / M2 Pro's `mmc@ffe05000` SD slot and `mmc@ffe07000` eMMC), from the field
//! definitions in `docs/bpi-m5-net-mmc.md` Part B (B.2 to B.4). The kernel driver
//! (`kernel/src/drivers/meson_mmc.rs`) writes these words; the tests compare them with the
//! fact sheet's computed tables.

use core::fmt;

use crate::cmd::{Command, Error, Resp};

/// Register offsets from the controller's base.
pub mod reg {
    pub const CLOCK: usize = 0x00;
    pub const DELAY1: usize = 0x04;
    pub const DELAY2: usize = 0x08;
    pub const ADJUST: usize = 0x0C;
    pub const START: usize = 0x40;
    pub const CFG: usize = 0x44;
    pub const STATUS: usize = 0x48;
    pub const IRQ_EN: usize = 0x4C;
    pub const CMD_CFG: usize = 0x50;
    pub const CMD_ARG: usize = 0x54;
    pub const CMD_DAT: usize = 0x58;
    pub const CMD_RSP: usize = 0x5C;
    pub const CMD_RSP1: usize = 0x60;
    pub const CMD_RSP2: usize = 0x64;
    pub const CMD_RSP3: usize = 0x68;
    /// The block a driver maps (`reg` is 0x800; the SRAM at 0x200 is not used).
    pub const LEN: usize = 0x800;
}

/// START bit 1: descriptor engine busy (written 0 to stop a chain).
pub const START_DESC_BUSY: u32 = 1 << 1;

/// CLOCK fields.
pub mod clock {
    pub const DIV_MASK: u32 = 0x3F;
    pub const SRC_SHIFT: u32 = 6;
    pub const CORE_PHASE_SHIFT: u32 = 8;
    pub const TX_PHASE_SHIFT: u32 = 10;
    pub const RX_PHASE_SHIFT: u32 = 12;
    /// v3 ALWAYS_ON (Linux sets it).
    pub const ALWAYS_ON: u32 = 1 << 28;
    /// `clkin0`: the HHI clk0 at 24 MHz (crystal).
    pub const CLKIN0_HZ: u32 = 24_000_000;
    /// `clkin1`: fclk_div2, 1 GHz.
    pub const CLKIN1_HZ: u32 = 1_000_000_000;
}

/// CFG fields.
pub mod cfg {
    pub const BUS_WIDTH_MASK: u32 = 3;
    pub const DDR: u32 = 1 << 2;
    pub const BLK_LEN_SHIFT: u32 = 4;
    pub const BLK_LEN_MASK: u32 = 0xF << 4;
    pub const RESP_TIMEOUT_SHIFT: u32 = 8;
    pub const RC_CC_SHIFT: u32 = 12;
    pub const CLK_ALWAYS_ON: u32 = 1 << 18;
    pub const CHK_DS: u32 = 1 << 20;
    pub const STOP_CLOCK: u32 = 1 << 22;
    pub const AUTO_CLK: u32 = 1 << 23;
    pub const ERR_ABORT: u32 = 1 << 27;
}

/// ADJUST bit 13: resampling (tuning only; cleared for every timing used here).
pub const ADJUST_ADJ_EN: u32 = 1 << 13;

/// STATUS bits (15..0 write-1-to-clear; also the interrupt status).
pub mod status {
    pub const RXD_ERR: u32 = 0xFF;
    pub const TXD_ERR: u32 = 1 << 8;
    pub const DESC_ERR: u32 = 1 << 9;
    pub const RESP_ERR: u32 = 1 << 10;
    pub const RESP_TIMEOUT: u32 = 1 << 11;
    pub const DESC_TIMEOUT: u32 = 1 << 12;
    pub const END_OF_CHAIN: u32 = 1 << 13;
    pub const RESP_STATUS: u32 = 1 << 14;
    pub const SDIO: u32 = 1 << 15;
    /// Every error bit (12..0).
    pub const ERRORS: u32 = 0x1FFF;
    /// Written to clear the interrupt status.
    pub const CLEAR: u32 = 0xFFFF;
    /// What IRQ_EN enables (Linux's `IRQ_EN_MASK`): the errors and END_OF_CHAIN.
    pub const IRQ_MASK: u32 = 0x3FFF;
    /// DAT0's level (0: the card is busy).
    pub const DAT0: u32 = 1 << 16;
    pub const DESC_BUSY: u32 = 1 << 30;
    pub const BUSY: u32 = 1 << 31;
}

/// CMD_CFG fields.
pub mod cmd_cfg {
    pub const LENGTH_MASK: u32 = 0x1FF;
    pub const BLOCK_MODE: u32 = 1 << 9;
    pub const R1B: u32 = 1 << 10;
    pub const END_OF_CHAIN: u32 = 1 << 11;
    pub const TIMEOUT_SHIFT: u32 = 12;
    pub const NO_RESP: u32 = 1 << 16;
    pub const NO_CMD: u32 = 1 << 17;
    pub const DATA_IO: u32 = 1 << 18;
    pub const DATA_WR: u32 = 1 << 19;
    pub const RESP_NOCRC: u32 = 1 << 20;
    pub const RESP_128: u32 = 1 << 21;
    pub const CMD_INDEX_SHIFT: u32 = 24;
    pub const ERROR: u32 = 1 << 30;
    pub const OWNER: u32 = 1 << 31;
    /// Most blocks one descriptor moves (9-bit LENGTH).
    pub const MAX_BLOCKS: u32 = 511;
    /// TIMEOUT for commands without data (2^10 = 1024 ms) and with data (2^12 = 4096 ms).
    pub const TIMEOUT_CMD: u32 = 10;
    pub const TIMEOUT_DATA: u32 = 12;
}

/// The CLOCK word's phases and ALWAYS_ON: Linux's (core 180°, ALWAYS_ON) or U-Boot's for SM1
/// (core 270°, no ALWAYS_ON; U-Boot found 180° unstable above 50 MHz on SM1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Linux,
    UBootSm1,
}

/// A CLOCK word and what it gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    pub word: u32,
    pub hz: u32,
    /// 0 = clkin0 (24 MHz), 1 = clkin1 (1 GHz).
    pub src: u32,
    pub div: u32,
}

/// The CLOCK word for at most `target_hz`: for each source the smallest divisor (1..=63) not
/// exceeding the target, then the source giving the higher rate (the clock framework's
/// "closest without going over"). `None` when even divisor 63 of 24 MHz is too fast (below
/// 381 kHz).
pub fn clock(target_hz: u32, style: Style) -> Option<Clock> {
    let pick = |src_hz: u32| -> Option<(u32, u32)> {
        let div = src_hz.div_ceil(target_hz.max(1));
        (div <= clock::DIV_MASK).then_some((div.max(1), src_hz / div.max(1)))
    };
    let options = [pick(clock::CLKIN0_HZ), pick(clock::CLKIN1_HZ)];
    let (src, (div, hz)) = options
        .iter()
        .enumerate()
        .filter_map(|(i, o)| o.map(|o| (i as u32, o)))
        .max_by_key(|&(i, (_, hz))| (hz, core::cmp::Reverse(i)))?;
    let (phase, always) = match style {
        Style::Linux => (2, clock::ALWAYS_ON),
        Style::UBootSm1 => (3, 0),
    };
    Some(Clock {
        word: div | src << clock::SRC_SHIFT | phase << clock::CORE_PHASE_SHIFT | always,
        hz,
        src,
        div,
    })
}

/// CFG as Linux's `meson_mmc_cfg_init` writes it: response timeout 2^8 cycles, 16 cycles
/// between commands, ERR_ABORT, block length 2^`blk_len_log2`, bus `width` (no AUTO_CLK, no
/// DDR, clock not stopped).
pub fn cfg_word(width: u8, blk_len_log2: u32) -> u32 {
    width_bits(width)
        | (blk_len_log2 & 0xF) << cfg::BLK_LEN_SHIFT
        | 8 << cfg::RESP_TIMEOUT_SHIFT
        | 4 << cfg::RC_CC_SHIFT
        | cfg::ERR_ABORT
}

/// CFG BUS_WIDTH for 1, 4, 8 lines.
pub fn width_bits(width: u8) -> u32 {
    match width {
        8 => 2,
        4 => 1,
        _ => 0,
    }
}

/// log2 of a data block size (a power of two, 1..=512): CFG.BLK_LEN.
pub fn blk_len_log2(block_size: u32) -> Option<u32> {
    (block_size.is_power_of_two() && block_size <= 512).then(|| block_size.trailing_zeros())
}

/// The CMD_CFG word for `c` with an optional data phase of `blocks` blocks: OWNER,
/// END_OF_CHAIN, the index, the response flags, the timeout (1 s without data, 4 s with) and the
/// data flags (always block mode, LENGTH = block count: U-Boot's form; RESP_NUM never set).
pub fn cmd_cfg(c: &Command, data: Option<(u32, bool)>) -> u32 {
    use cmd_cfg::*;
    let mut w = OWNER | END_OF_CHAIN | ((c.index as u32) & 0x3F) << CMD_INDEX_SHIFT;
    match c.resp {
        Resp::None => w |= NO_RESP,
        Resp::R2 => w |= RESP_128,
        Resp::R3 => w |= RESP_NOCRC,
        Resp::R1b => w |= R1B,
        Resp::R1 | Resp::R6 | Resp::R7 => {}
    }
    match data {
        Some((blocks, write)) => {
            w |= DATA_IO | BLOCK_MODE | (blocks & LENGTH_MASK) | TIMEOUT_DATA << TIMEOUT_SHIFT;
            if write {
                w |= DATA_WR;
            }
        }
        None => w |= TIMEOUT_CMD << TIMEOUT_SHIFT,
    }
    w
}

/// The response from CMD_RSP0..3 as the [`crate::Host`] trait wants it: a 48-bit response's
/// payload in `[0]`; a 136-bit one with RSP3 = bits 127..96 in `[3]` and RSP0 in `[0]`
/// (no shift).
pub fn response(rsp: [u32; 4], resp: Resp) -> [u32; 4] {
    match resp {
        Resp::None => [0; 4],
        Resp::R2 => rsp,
        _ => [rsp[0], 0, 0, 0],
    }
}

/// What a final STATUS means for a command (`None`: success). The response errors first (no
/// response at all is what an empty slot gives), then data CRC, then timeouts.
pub fn status_error(st: u32, c: &Command, has_data: bool) -> Option<Error> {
    use status::*;
    if st & RESP_TIMEOUT != 0 {
        return Some(Error::NoResponse);
    }
    if st & RESP_ERR != 0 && c.resp.crc() {
        return Some(Error::ResponseCrc);
    }
    if st & (RXD_ERR | TXD_ERR) != 0 {
        return Some(Error::DataCrc);
    }
    if st & DESC_TIMEOUT != 0 {
        return Some(if has_data {
            Error::DataTimeout
        } else {
            Error::Busy
        });
    }
    if st & DESC_ERR != 0 {
        return Some(Error::Controller(st));
    }
    if st & END_OF_CHAIN == 0 {
        return Some(Error::Controller(st));
    }
    None
}

/// STATUS with its set bits named, for the log: `0x00012800 (END_OF_CHAIN RESP_TIMEOUT DAT0=1)`.
pub struct StatusBits(pub u32);

impl fmt::Display for StatusBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use status::*;
        let st = self.0;
        write!(f, "{:#010x} (", st)?;
        let names: [(u32, &str); 9] = [
            (TXD_ERR, "TXD_CRC"),
            (DESC_ERR, "DESC_ERR"),
            (RESP_ERR, "RESP_CRC"),
            (RESP_TIMEOUT, "RESP_TIMEOUT"),
            (DESC_TIMEOUT, "DESC_TIMEOUT"),
            (END_OF_CHAIN, "END_OF_CHAIN"),
            (RESP_STATUS, "RESP_STATUS"),
            (DESC_BUSY, "DESC_BUSY"),
            (BUSY, "BUSY"),
        ];
        if st & RXD_ERR != 0 {
            write!(f, "RXD_CRC lines {:#04x} ", st & RXD_ERR)?;
        }
        for (bit, name) in names {
            if st & bit != 0 {
                write!(f, "{} ", name)?;
            }
        }
        write!(f, "DAT0={})", (st & DAT0 != 0) as u8)
    }
}

/// The HHI clk0 register fields of one controller (`HHI_SD_EMMC_CLK_CNTL` 0x264 for the SD
/// slot, `HHI_NAND_CLK_CNTL` 0x25C for the eMMC: B.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clk0 {
    /// Offset in the HHI block.
    pub offset: usize,
    pub mux_shift: u32,
    pub div_shift: u32,
    pub gate_bit: u32,
}

/// SD slot (controller B): mux 27..25, divider 22..16, gate 23.
pub const CLK0_B: Clk0 = Clk0 {
    offset: 0x264,
    mux_shift: 25,
    div_shift: 16,
    gate_bit: 23,
};
/// eMMC (controller C): mux 11..9, divider 6..0, gate 7.
pub const CLK0_C: Clk0 = Clk0 {
    offset: 0x25C,
    mux_shift: 9,
    div_shift: 0,
    gate_bit: 7,
};

impl Clk0 {
    fn field_mask(&self) -> u32 {
        7 << self.mux_shift | 0x7F << self.div_shift | 1 << self.gate_bit
    }

    /// `v` with this clock at 24 MHz: mux 0 (crystal), divider field 0 (/1), gate on. Other
    /// bits (the other controller's clock in the same register) kept.
    pub fn at_24mhz(&self, v: u32) -> u32 {
        (v & !self.field_mask()) | 1 << self.gate_bit
    }

    /// Whether `v` already has this clock at 24 MHz and running.
    pub fn is_24mhz(&self, v: u32) -> bool {
        v & self.field_mask() == 1 << self.gate_bit
    }

    /// The clock's rate from crystal and fixed-PLL parents (mux 0..=4: 24 MHz, 1 GHz, 666.7,
    /// 400, 285.7 MHz) and divider; `None` for another mux value or a stopped gate.
    pub fn rate(&self, v: u32) -> Option<u32> {
        const PARENTS: [u32; 5] = [
            24_000_000,
            1_000_000_000,
            666_666_666,
            400_000_000,
            285_714_285,
        ];
        if v & 1 << self.gate_bit == 0 {
            return None;
        }
        let mux = (v >> self.mux_shift) & 7;
        let div = ((v >> self.div_shift) & 0x7F) + 1;
        PARENTS.get(mux as usize).map(|p| p / div)
    }
}
