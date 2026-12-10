//! The card's registers: OCR, R1 card status, CID, CSD, SCR (SD) and EXT_CSD (eMMC).
//!
//! 136-bit registers come as `[u32; 4]` with `[3]` = bits 127..96 and `[0]` = bits 31..0 (CRC7
//! in bits 7..1), the layout both controllers here deliver; bit numbers below are the
//! specifications'.

use core::fmt;

/// OCR bit 31: power-up done (the card is ready; 0 = still busy).
pub const OCR_BUSY: u32 = 1 << 31;
/// OCR bit 30. SD: CCS, card capacity status (1 = SDHC/SDXC, block addressed); in ACMD41's
/// argument, HCS (the host supports high capacity). eMMC: access mode bits 30..29 = 10b, sector
/// addressed (asked for in CMD1's argument).
pub const OCR_CCS: u32 = 1 << 30;
/// OCR bits 23..15: 2.7..3.6 V.
pub const OCR_VDD_27_36: u32 = 0x00FF_8000;
/// eMMC OCR access mode field (bits 30..29).
pub const OCR_ACCESS_MASK: u32 = 3 << 29;

/// R1 card status bits (SD 4.10.1, eMMC 6.13).
pub mod r1 {
    pub const OUT_OF_RANGE: u32 = 1 << 31;
    pub const ADDRESS_ERROR: u32 = 1 << 30;
    pub const BLOCK_LEN_ERROR: u32 = 1 << 29;
    pub const WP_VIOLATION: u32 = 1 << 26;
    pub const COM_CRC_ERROR: u32 = 1 << 23;
    pub const ILLEGAL_COMMAND: u32 = 1 << 22;
    pub const CARD_ECC_FAILED: u32 = 1 << 21;
    pub const CC_ERROR: u32 = 1 << 20;
    pub const ERROR: u32 = 1 << 19;
    pub const READY_FOR_DATA: u32 = 1 << 8;
    /// eMMC: the last CMD6 SWITCH was refused.
    pub const SWITCH_ERROR: u32 = 1 << 7;
    pub const APP_CMD: u32 = 1 << 5;
    /// Errors that refer to the data command they answer (not to the one before it, as
    /// ILLEGAL_COMMAND and COM_CRC_ERROR do).
    pub const DATA_ERRORS: u32 = OUT_OF_RANGE
        | ADDRESS_ERROR
        | BLOCK_LEN_ERROR
        | WP_VIOLATION
        | CARD_ECC_FAILED
        | CC_ERROR
        | ERROR;

    pub const IDLE: u32 = 0;
    pub const READY: u32 = 1;
    pub const IDENT: u32 = 2;
    pub const STBY: u32 = 3;
    pub const TRAN: u32 = 4;
    pub const DATA: u32 = 5;
    pub const RCV: u32 = 6;
    pub const PRG: u32 = 7;
    pub const DIS: u32 = 8;

    /// CURRENT_STATE (bits 12..9).
    pub fn state(status: u32) -> u32 {
        (status >> 9) & 0xF
    }

    pub fn state_name(state: u32) -> &'static str {
        match state {
            IDLE => "idle",
            READY => "ready",
            IDENT => "ident",
            STBY => "stby",
            TRAN => "tran",
            DATA => "data",
            RCV => "rcv",
            PRG => "prg",
            DIS => "dis",
            _ => "?",
        }
    }
}

/// Bits `hi..=lo` of a 128-bit register.
pub fn bits(r: &[u32; 4], hi: u32, lo: u32) -> u64 {
    let v = (r[3] as u128) << 96 | (r[2] as u128) << 64 | (r[1] as u128) << 32 | r[0] as u128;
    let width = hi - lo + 1;
    ((v >> lo) & ((1u128 << width) - 1)) as u64
}

/// The card identification register, decoded for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cid {
    pub mid: u8,
    /// OEM/application ID: two ASCII characters on SD; one byte on eMMC (in `oid[1]`).
    pub oid: [u8; 2],
    pub name: [u8; 6],
    pub name_len: usize,
    /// Product revision n.m as `n << 4 | m`.
    pub rev: u8,
    pub serial: u32,
    pub year: u16,
    pub month: u8,
    pub mmc: bool,
}

impl Cid {
    /// SD CID: MID 127..120, OID 119..104, PNM 103..64, PRV 63..56, PSN 55..24, MDT 19..8.
    pub fn sd(r: &[u32; 4]) -> Cid {
        let mut name = [0u8; 6];
        for (i, n) in name.iter_mut().take(5).enumerate() {
            let hi = 103 - 8 * i as u32;
            *n = bits(r, hi, hi - 7) as u8;
        }
        Cid {
            mid: bits(r, 127, 120) as u8,
            oid: [bits(r, 119, 112) as u8, bits(r, 111, 104) as u8],
            name,
            name_len: 5,
            rev: bits(r, 63, 56) as u8,
            serial: bits(r, 55, 24) as u32,
            year: 2000 + bits(r, 19, 12) as u16,
            month: bits(r, 11, 8) as u8,
            mmc: false,
        }
    }

    /// eMMC CID: MID 127..120, OID 111..104, PNM 103..56, PRV 55..48, PSN 47..16, MDT 15..8
    /// (month 15..12, year 11..8 counted from 1997; devices of EXT_CSD revision 5 and later
    /// count from 2013, which [`Cid::mmc_year_2013`] applies).
    pub fn mmc(r: &[u32; 4]) -> Cid {
        let mut name = [0u8; 6];
        for (i, n) in name.iter_mut().enumerate() {
            let hi = 103 - 8 * i as u32;
            *n = bits(r, hi, hi - 7) as u8;
        }
        Cid {
            mid: bits(r, 127, 120) as u8,
            oid: [0, bits(r, 111, 104) as u8],
            name,
            name_len: 6,
            rev: bits(r, 55, 48) as u8,
            serial: bits(r, 47, 16) as u32,
            year: 1997 + bits(r, 11, 8) as u16,
            month: bits(r, 15, 12) as u8,
            mmc: true,
        }
    }

    /// The eMMC year rule for EXT_CSD_REV > 4: years 0..=12 of the field mean 2013..=2025.
    pub fn mmc_year_2013(&mut self) {
        if self.mmc && self.year < 1997 + 13 {
            self.year += 16;
        }
    }
}

/// Printable ASCII, anything else as `?`.
struct Ascii<'a>(&'a [u8]);

impl fmt::Display for Ascii<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &b in self.0 {
            let c = if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '?'
            };
            write!(f, "{}", c)?;
        }
        Ok(())
    }
}

impl fmt::Display for Cid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "manufacturer {:#04x}, ", self.mid)?;
        if self.mmc {
            write!(f, "OEM {:#04x}", self.oid[1])?;
        } else {
            write!(f, "OEM \"{}\"", Ascii(&self.oid))?;
        }
        write!(
            f,
            ", product \"{}\" rev {}.{}, serial {:#010x}, made {}-{:02}",
            Ascii(&self.name[..self.name_len]),
            self.rev >> 4,
            self.rev & 0xF,
            self.serial,
            self.year,
            self.month
        )
    }
}

/// CSD_STRUCTURE (bits 127..126): SD 0 = 1.0 (SDSC), 1 = 2.0 (SDHC/SDXC), 2 = 3.0 (SDUC).
pub fn csd_structure(csd: &[u32; 4]) -> u8 {
    bits(csd, 127, 126) as u8
}

/// Capacity in 512-byte blocks of a CSD of version 1.0 layout (SDSC, and every eMMC CSD):
/// (C_SIZE + 1) * 2^(C_SIZE_MULT + 2) blocks of 2^READ_BL_LEN bytes.
pub fn csd_v1_blocks(csd: &[u32; 4]) -> u64 {
    let bytes = (bits(csd, 73, 62) + 1) << (bits(csd, 49, 47) + 2) << bits(csd, 83, 80);
    bytes / crate::BLOCK as u64
}

/// Capacity in 512-byte blocks from an SD CSD; `None` for an unknown structure (SDUC).
pub fn sd_csd_blocks(csd: &[u32; 4]) -> Option<u64> {
    match csd_structure(csd) {
        // CSD 2.0 (SDHC/SDXC): (C_SIZE + 1) * 512 KiB, C_SIZE in bits 69..48.
        1 => Some((bits(csd, 69, 48) + 1) * 1024),
        0 => Some(csd_v1_blocks(csd)),
        _ => None,
    }
}

/// The command classes the card supports (CCC, bits 95..84; class n = bit n).
pub fn csd_ccc(csd: &[u32; 4]) -> u16 {
    bits(csd, 95, 84) as u16
}

/// eMMC SPEC_VERS (bits 125..122): 4 = version 4.x and later (EXT_CSD exists).
pub fn mmc_spec_vers(csd: &[u32; 4]) -> u8 {
    bits(csd, 125, 122) as u8
}

/// TRAN_SPEED (bits 103..96): the card's top default-speed clock in Hz.
pub fn csd_tran_speed(csd: &[u32; 4]) -> u32 {
    const UNIT: [u32; 4] = [10_000, 100_000, 1_000_000, 10_000_000];
    // Tenths.
    const MULT: [u32; 16] = [
        0, 10, 12, 13, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 70, 80,
    ];
    let v = bits(csd, 103, 96) as usize;
    match UNIT.get(v & 7) {
        Some(u) => u * MULT[(v >> 3) & 0xF],
        None => 0,
    }
}

/// The SD configuration register (ACMD51, 8 bytes, most significant first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scr {
    /// SD_SPEC (bits 59..56): 0 = 1.0, 1 = 1.10, 2 = 2.00 (3.0x with SD_SPEC3).
    pub spec: u8,
    pub spec3: bool,
    /// SD_BUS_WIDTHS (bits 51..48): bit 0 = 1-bit, bit 2 = 4-bit.
    pub bus_widths: u8,
    /// CMD_SUPPORT bit 33: CMD23 SET_BLOCK_COUNT.
    pub cmd23: bool,
}

impl Scr {
    /// `None` unless SCR_STRUCTURE (bits 63..60) is 0, the only one defined.
    pub fn parse(b: &[u8; 8]) -> Option<Scr> {
        if b[0] >> 4 != 0 {
            return None;
        }
        Some(Scr {
            spec: b[0] & 0xF,
            spec3: b[2] & 0x80 != 0,
            bus_widths: b[1] & 0xF,
            cmd23: b[3] & 0x02 != 0,
        })
    }

    pub fn version(&self) -> &'static str {
        match (self.spec, self.spec3) {
            (0, _) => "1.0",
            (1, _) => "1.10",
            (2, false) => "2.00",
            (2, true) => "3.0x",
            _ => "later",
        }
    }

    pub fn four_bit(&self) -> bool {
        self.bus_widths & 4 != 0
    }
}

/// EXT_CSD byte offsets (eMMC 5.1, section 7.4).
pub mod ext {
    pub const PARTITION_SUPPORT: usize = 160;
    pub const RST_N_FUNCTION: usize = 162;
    pub const PARTITION_CONFIG: usize = 179;
    pub const ERASED_MEM_CONT: usize = 181;
    pub const BUS_WIDTH: usize = 183;
    pub const HS_TIMING: usize = 185;
    pub const REV: usize = 192;
    pub const STRUCTURE: usize = 194;
    pub const CARD_TYPE: usize = 196;
    pub const SEC_COUNT: usize = 212;
    pub const S_A_TIMEOUT: usize = 217;
    pub const HC_WP_GRP_SIZE: usize = 221;
    pub const ERASE_TIMEOUT_MULT: usize = 223;
    pub const HC_ERASE_GRP_SIZE: usize = 224;
    pub const BOOT_SIZE_MULT: usize = 226;
    pub const SEC_TRIM_MULT: usize = 229;
    pub const SEC_ERASE_MULT: usize = 230;
    pub const SEC_FEATURE_SUPPORT: usize = 231;
    pub const TRIM_MULT: usize = 232;
    pub const GENERIC_CMD6_TIME: usize = 248;

    /// Read-only fields compared to check a bus width (what Linux's bus check compares).
    pub const STABLE: [usize; 17] = [
        PARTITION_SUPPORT,
        ERASED_MEM_CONT,
        REV,
        STRUCTURE,
        CARD_TYPE,
        SEC_COUNT,
        SEC_COUNT + 1,
        SEC_COUNT + 2,
        SEC_COUNT + 3,
        S_A_TIMEOUT,
        HC_WP_GRP_SIZE,
        ERASE_TIMEOUT_MULT,
        HC_ERASE_GRP_SIZE,
        SEC_TRIM_MULT,
        SEC_ERASE_MULT,
        SEC_FEATURE_SUPPORT,
        TRIM_MULT,
    ];

    /// CARD_TYPE bits: high speed at 26 MHz, at 52 MHz.
    pub const TYPE_HS26: u8 = 1;
    pub const TYPE_HS52: u8 = 2;
}

/// The EXT_CSD fields the driver uses or logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtCsd {
    pub rev: u8,
    pub sectors: u32,
    pub card_type: u8,
    pub hs_timing: u8,
    pub partition_config: u8,
    pub rst_n_function: u8,
    /// Boot area size in 128 KiB units (each of the two).
    pub boot_size_mult: u8,
    /// Longest CMD6 switch in 10 ms units (0: not given).
    pub cmd6_time: u8,
}

impl ExtCsd {
    pub fn parse(b: &[u8]) -> Option<ExtCsd> {
        if b.len() != 512 {
            return None;
        }
        let s = ext::SEC_COUNT;
        Some(ExtCsd {
            rev: b[ext::REV],
            sectors: u32::from_le_bytes([b[s], b[s + 1], b[s + 2], b[s + 3]]),
            card_type: b[ext::CARD_TYPE],
            hs_timing: b[ext::HS_TIMING],
            partition_config: b[ext::PARTITION_CONFIG],
            rst_n_function: b[ext::RST_N_FUNCTION],
            boot_size_mult: b[ext::BOOT_SIZE_MULT],
            cmd6_time: b[ext::GENERIC_CMD6_TIME],
        })
    }

    pub fn hs52(&self) -> bool {
        self.card_type & ext::TYPE_HS52 != 0
    }

    pub fn hs26(&self) -> bool {
        self.card_type & ext::TYPE_HS26 != 0
    }

    /// PARTITION_ACCESS (bits 2..0): 0 = the user area.
    pub fn partition_access(&self) -> u8 {
        self.partition_config & 7
    }

    /// Whether two EXT_CSD reads agree on the read-only fields (a bus width check).
    pub fn same_device(a: &[u8], b: &[u8]) -> bool {
        a.len() == 512 && b.len() == 512 && ext::STABLE.iter().all(|&i| a[i] == b[i])
    }
}
