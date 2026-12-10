//! Card initialisation: the SD sequence ([`init_sd`]) and the eMMC one ([`init_mmc`]), each
//! from CMD0 to a selected card in the transfer state with its bus width and clock set.
//!
//! SD (Physical Layer Simplified Specification 4.2): CMD0; CMD8 with 2.7..3.6 V and check
//! pattern 0xAA (no answer: a version 1 card); ACMD41 until the card is ready, HCS asked for on
//! version 2 cards (the answer's CCS says block addressing); CMD2 (CID), CMD3 (the card's
//! RCA), CMD9 (CSD: capacity), CMD7 (select); optionally ACMD51 (SCR); ACMD6 for 4 bits; CMD16
//! 512 on byte-addressed cards; optionally CMD6 high speed; then the data clock.
//!
//! eMMC (JEDEC 6.4): CMD0, CMD1 with 0 (the device's OCR), CMD0 again, CMD1 with the voltage
//! window and sector addressing until ready; CMD2; CMD3 with an RCA the host picks; CMD9;
//! CMD7; CMD8 SEND_EXT_CSD (capacity, speeds); CMD6 HS_TIMING = 1 and the faster clock;
//! CMD6 BUS_WIDTH, checked by reading EXT_CSD again on the new width (else a narrower one).
//! Never HS200/HS400/DDR, never a boot partition: a device with one selected is refused.

use core::fmt;

use crate::card::{self, Cid, ExtCsd, OCR_BUSY, OCR_CCS, OCR_VDD_27_36, Scr, ext, r1};
use crate::cmd::{Buf, Command, Data, Error, Host, Request, Resp, acmd, cmd, poll};

/// What the board allows and how patient to be.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Highest card clock (the board's limit for the slot).
    pub max_hz: u32,
    /// Widest bus the board wires: 1, 4 or 8.
    pub bus_width: u8,
    /// Use high-speed timing (SD CMD6 function 1, eMMC HS_TIMING) when the card offers it.
    pub high_speed: bool,
    /// Read the SD SCR (ACMD51) and follow it (4-bit support, CMD6 support).
    pub read_scr: bool,
    /// How long ACMD41/CMD1 may keep answering "busy", and the pause between tries.
    pub op_cond_timeout_ms: u32,
    pub op_cond_period_us: u32,
    /// The RCA the host gives an eMMC device (CMD3).
    pub mmc_rca: u16,
}

/// What kind of card answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An SD card; `v2`: it answered CMD8; `high_capacity`: SDHC/SDXC (block addressed).
    Sd {
        v2: bool,
        high_capacity: bool,
    },
    Mmc,
}

/// An initialised card.
#[derive(Clone, Copy, Debug)]
pub struct Card {
    pub kind: Kind,
    pub rca: u16,
    pub ocr: u32,
    pub cid: [u32; 4],
    pub csd: [u32; 4],
    /// Capacity in 512-byte blocks.
    pub blocks: u64,
    /// Data commands take block numbers (else byte offsets).
    pub block_addressed: bool,
    pub bus_width: u8,
    pub clock_hz: u32,
    pub high_speed: bool,
    pub scr: Option<Scr>,
    pub ext_csd: Option<ExtCsd>,
}

impl Card {
    pub fn cid(&self) -> Cid {
        match self.kind {
            Kind::Mmc => {
                let mut c = Cid::mmc(&self.cid);
                if self.ext_csd.is_some_and(|e| e.rev > 4) {
                    c.mmc_year_2013();
                }
                c
            }
            Kind::Sd { .. } => Cid::sd(&self.cid),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            Kind::Sd {
                high_capacity: true,
                ..
            } => "SDHC/SDXC",
            Kind::Sd { .. } => "SDSC",
            Kind::Mmc => "eMMC",
        }
    }

    /// The argument a data command takes for block `lba` (`None` beyond 32 bits).
    pub fn address(&self, lba: u64) -> Option<u32> {
        let a = if self.block_addressed {
            lba
        } else {
            lba.checked_mul(crate::BLOCK as u64)?
        };
        u32::try_from(a).ok()
    }

    pub fn is_mmc(&self) -> bool {
        self.kind == Kind::Mmc
    }
}

/// An initialisation step and the card's answer, for the driver's log.
#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// SD CMD8: answered (a version 2 card) or not.
    IfCond {
        v2: bool,
    },
    /// ACMD41/CMD1 done: the OCR, how many tries, how long.
    OpCond {
        ocr: u32,
        tries: u32,
        ms: u32,
    },
    Cid([u32; 4]),
    Rca(u16),
    Csd {
        blocks: u64,
        structure: u8,
    },
    Selected,
    Scr(Scr),
    ExtCsd(ExtCsd),
    HighSpeed(bool),
    /// A bus width tried on an eMMC device and whether EXT_CSD read back the same on it.
    BusTest {
        width: u8,
        ok: bool,
    },
    BusWidth(u8),
    Clock {
        asked: u32,
        got: u32,
    },
}

/// Where initialisation stopped and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitError {
    pub step: &'static str,
    pub error: Error,
}

impl InitError {
    /// Nothing answered: no card in the slot (or nothing of this kind on the bus).
    pub fn no_card(&self) -> bool {
        self.error == Error::NoResponse
    }
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {:?}", self.step, self.error)
    }
}

fn at(step: &'static str) -> impl Fn(Error) -> InitError {
    move |error| InitError { step, error }
}

/// SD initialisation (see the module docs). The host must be at the identification clock with
/// a 1-bit bus.
pub fn init_sd<H: Host + ?Sized>(
    h: &mut H,
    cfg: &Config,
    log: &mut dyn FnMut(Step),
) -> Result<Card, InitError> {
    cmd(h, 0, 0, Resp::None).map_err(at("CMD0"))?;
    h.delay_us(2000);
    // CMD8: 2.7-3.6 V (bits 11..8 = 1), check pattern 0xAA. No answer: a version 1 card.
    let v2 = match cmd(h, 8, 0x1AA, Resp::R7) {
        Ok(r) if r[0] & 0xFFF == 0x1AA => true,
        Ok(r) => return Err(at("CMD8")(Error::BadResponse(r[0]))),
        Err(Error::NoResponse) => false,
        Err(e) => return Err(at("CMD8")(e)),
    };
    log(Step::IfCond { v2 });
    let hcs = if v2 { OCR_CCS } else { 0 };
    let mut ocr = 0;
    let mut answered = false;
    let mut tries = 0u32;
    let t0 = h.now_us();
    let ready = poll(
        h,
        cfg.op_cond_timeout_ms as u64 * 1000,
        cfg.op_cond_period_us,
        |h| {
            tries += 1;
            match acmd(h, 0, 41, hcs | OCR_VDD_27_36, Resp::R3) {
                Ok(r) => {
                    answered = true;
                    ocr = r[0];
                    (ocr & OCR_BUSY != 0).then_some(())
                }
                Err(_) => None,
            }
        },
    );
    if ready.is_none() {
        // Nothing answered at all: an empty slot (or not an SD card).
        return Err(at("ACMD41")(if answered {
            Error::Busy
        } else {
            Error::NoResponse
        }));
    }
    let ms = (h.now_us().saturating_sub(t0) / 1000) as u32;
    log(Step::OpCond { ocr, tries, ms });
    let high_capacity = ocr & OCR_CCS != 0;
    let cid = cmd(h, 2, 0, Resp::R2).map_err(at("CMD2"))?;
    log(Step::Cid(cid));
    let rca = (cmd(h, 3, 0, Resp::R6).map_err(at("CMD3"))?[0] >> 16) as u16;
    log(Step::Rca(rca));
    let csd = cmd(h, 9, (rca as u32) << 16, Resp::R2).map_err(at("CMD9"))?;
    let blocks = card::sd_csd_blocks(&csd)
        .ok_or_else(|| at("CMD9")(Error::Unsupported("an SD CSD structure other than 1.0/2.0")))?;
    log(Step::Csd {
        blocks,
        structure: card::csd_structure(&csd),
    });
    cmd(h, 7, (rca as u32) << 16, Resp::R1b).map_err(at("CMD7"))?;
    log(Step::Selected);
    let scr = if cfg.read_scr {
        let s = read_scr(h, rca).map_err(at("ACMD51"))?;
        log(Step::Scr(s));
        Some(s)
    } else {
        None
    };
    let mut width = 1;
    if cfg.bus_width >= 4 && scr.is_none_or(|s| s.four_bit()) {
        acmd(h, rca, 6, 2, Resp::R1).map_err(at("ACMD6"))?;
        h.set_bus_width(4);
        width = 4;
    }
    log(Step::BusWidth(width));
    if !high_capacity {
        cmd(h, 16, crate::BLOCK as u32, Resp::R1).map_err(at("CMD16"))?;
    }
    // CMD6 needs SD 1.10 (SCR) and command class 10 (CSD).
    let mut top = 25_000_000;
    let mut hs = false;
    if cfg.high_speed && scr.is_some_and(|s| s.spec >= 1) && card::csd_ccc(&csd) & (1 << 10) != 0 {
        hs = sd_high_speed(h).map_err(at("CMD6"))?;
        if hs {
            top = 50_000_000;
        }
        log(Step::HighSpeed(hs));
    }
    let asked = top.min(cfg.max_hz);
    let got = h.set_clock(asked);
    log(Step::Clock { asked, got });
    Ok(Card {
        kind: Kind::Sd { v2, high_capacity },
        rca,
        ocr,
        cid,
        csd,
        blocks,
        block_addressed: high_capacity,
        bus_width: width,
        clock_hz: got,
        high_speed: hs,
        scr,
        ext_csd: None,
    })
}

/// ACMD51: the 8-byte SCR.
fn read_scr<H: Host + ?Sized>(h: &mut H, rca: u16) -> Result<Scr, Error> {
    let mut b = [0u8; 8];
    cmd(h, 55, (rca as u32) << 16, Resp::R1)?;
    h.request(Request {
        cmd: Command::new(51, 0, Resp::R1),
        data: Some(Data {
            buf: Buf::Read(&mut b),
            block_size: 8,
        }),
        stop: None,
    })?;
    Scr::parse(&b).ok_or(Error::BadResponse(u32::from_be_bytes([
        b[0], b[1], b[2], b[3],
    ])))
}

/// SD CMD6: checks for function 1 of group 1 (high speed), then switches to it. Whether the
/// card is now in high-speed timing.
fn sd_high_speed<H: Host + ?Sized>(h: &mut H) -> Result<bool, Error> {
    let mut st = [0u8; 64];
    let switch = |h: &mut H, arg: u32, st: &mut [u8; 64]| {
        h.request(Request {
            cmd: Command::new(6, arg, Resp::R1),
            data: Some(Data {
                buf: Buf::Read(st),
                block_size: 64,
            }),
            stop: None,
        })
    };
    // Mode 0 (check), every group "no change" but group 1 = function 1.
    switch(h, 0x00FF_FFF1, &mut st)?;
    // Group 1 support bits 415..400: function 1 = bit 401 = byte 13 bit 1.
    if st[13] & 0x02 == 0 {
        return Ok(false);
    }
    switch(h, 0x80FF_FFF1, &mut st)?;
    // Group 1 selection bits 379..376 = byte 16 bits 3..0.
    Ok(st[16] & 0xF == 1)
}

/// eMMC initialisation (see the module docs). The host must be at the identification clock
/// with a 1-bit bus; a device with a reset line should have had its reset pulse.
pub fn init_mmc<H: Host + ?Sized>(
    h: &mut H,
    cfg: &Config,
    log: &mut dyn FnMut(Step),
) -> Result<Card, InitError> {
    cmd(h, 0, 0, Resp::None).map_err(at("CMD0"))?;
    h.delay_us(1000);
    // CMD1 with no voltage window: the device's OCR, for the window to ask for.
    let first = cmd(h, 1, 0, Resp::R3).map_err(at("CMD1"))?[0];
    let mut window = first & OCR_VDD_27_36;
    if window == 0 {
        window = OCR_VDD_27_36;
    }
    cmd(h, 0, 0, Resp::None).map_err(at("CMD0"))?;
    h.delay_us(1000);
    let mut ocr = 0;
    let mut tries = 0u32;
    let t0 = h.now_us();
    let ready = poll(
        h,
        cfg.op_cond_timeout_ms as u64 * 1000,
        cfg.op_cond_period_us,
        |h| {
            tries += 1;
            match cmd(h, 1, OCR_CCS | window, Resp::R3) {
                Ok(r) => {
                    ocr = r[0];
                    (ocr & OCR_BUSY != 0).then_some(())
                }
                Err(_) => None,
            }
        },
    );
    if ready.is_none() {
        return Err(at("CMD1")(Error::Busy));
    }
    let ms = (h.now_us().saturating_sub(t0) / 1000) as u32;
    log(Step::OpCond { ocr, tries, ms });
    let sector = ocr & card::OCR_ACCESS_MASK == OCR_CCS;
    let cid = cmd(h, 2, 0, Resp::R2).map_err(at("CMD2"))?;
    log(Step::Cid(cid));
    let rca = cfg.mmc_rca.max(1);
    cmd(h, 3, (rca as u32) << 16, Resp::R1).map_err(at("CMD3"))?;
    log(Step::Rca(rca));
    let csd = cmd(h, 9, (rca as u32) << 16, Resp::R2).map_err(at("CMD9"))?;
    cmd(h, 7, (rca as u32) << 16, Resp::R1b).map_err(at("CMD7"))?;
    log(Step::Selected);
    if card::mmc_spec_vers(&csd) < 4 {
        return Err(at("CMD9")(Error::Unsupported(
            "an MMC older than version 4 (no EXT_CSD)",
        )));
    }
    let mut raw = [0u8; 512];
    read_ext_csd(h, &mut raw).map_err(at("CMD8"))?;
    let ext = ExtCsd::parse(&raw).ok_or(at("CMD8")(Error::BadResponse(0)))?;
    log(Step::ExtCsd(ext));
    if ext.partition_access() != 0 {
        return Err(at("EXT_CSD")(Error::Unsupported(
            "a boot or general purpose partition is selected, not the user area",
        )));
    }
    let blocks = if sector {
        ext.sectors as u64
    } else {
        card::csd_v1_blocks(&csd)
    };
    if blocks == 0 {
        return Err(at("EXT_CSD")(Error::BadResponse(0)));
    }
    let switch_ms = (ext.cmd6_time as u32 * 10).max(1000);
    let mut hs = false;
    let mut top = card::csd_tran_speed(&csd).clamp(400_000, 26_000_000);
    if cfg.high_speed && (ext.hs52() || ext.hs26()) {
        switch(h, rca, ext::HS_TIMING, 1, switch_ms).map_err(at("CMD6 HS_TIMING"))?;
        hs = true;
        top = if ext.hs52() { 52_000_000 } else { 26_000_000 };
        log(Step::HighSpeed(true));
    }
    let asked = top.min(cfg.max_hz);
    let mut got = h.set_clock(asked);
    log(Step::Clock { asked, got });
    let mut width = 1;
    for (w, code) in [(8u8, 2u8), (4, 1)] {
        if w > cfg.bus_width {
            continue;
        }
        if switch(h, rca, ext::BUS_WIDTH, code, switch_ms).is_err() {
            log(Step::BusTest {
                width: w,
                ok: false,
            });
            continue;
        }
        h.set_bus_width(w);
        let mut again = [0u8; 512];
        let ok = read_ext_csd(h, &mut again).is_ok() && ExtCsd::same_device(&raw, &again);
        log(Step::BusTest { width: w, ok });
        if ok {
            width = w;
            break;
        }
        // Back to 1 bit: CMD6 travels on CMD alone, whatever the data lines do.
        let _ = switch(h, rca, ext::BUS_WIDTH, 0, switch_ms);
        h.set_bus_width(1);
    }
    if width == 1 {
        let mut again = [0u8; 512];
        let ok = read_ext_csd(h, &mut again).is_ok() && ExtCsd::same_device(&raw, &again);
        log(Step::BusTest { width: 1, ok });
        if !ok && hs {
            // Not even one data line at high speed: back to the legacy timing and clock.
            let _ = switch(h, rca, ext::HS_TIMING, 0, switch_ms);
            hs = false;
            log(Step::HighSpeed(false));
            let asked = card::csd_tran_speed(&csd)
                .clamp(400_000, 26_000_000)
                .min(cfg.max_hz);
            got = h.set_clock(asked);
            log(Step::Clock { asked, got });
            let ok = read_ext_csd(h, &mut again).is_ok() && ExtCsd::same_device(&raw, &again);
            log(Step::BusTest { width: 1, ok });
            if !ok {
                return Err(at("bus check")(Error::DataCrc));
            }
        } else if !ok {
            return Err(at("bus check")(Error::DataCrc));
        }
    }
    log(Step::BusWidth(width));
    if !sector {
        cmd(h, 16, crate::BLOCK as u32, Resp::R1).map_err(at("CMD16"))?;
    }
    Ok(Card {
        kind: Kind::Mmc,
        rca,
        ocr,
        cid,
        csd,
        blocks,
        block_addressed: sector,
        bus_width: width,
        clock_hz: got,
        high_speed: hs,
        scr: None,
        ext_csd: Some(ext),
    })
}

/// eMMC CMD8 SEND_EXT_CSD: 512 bytes.
fn read_ext_csd<H: Host + ?Sized>(h: &mut H, out: &mut [u8; 512]) -> Result<(), Error> {
    h.request(Request {
        cmd: Command::new(8, 0, Resp::R1),
        data: Some(Data {
            buf: Buf::Read(out),
            block_size: 512,
        }),
        stop: None,
    })
    .map(|_| ())
}

/// eMMC CMD6 SWITCH (access 3 = write byte) of EXT_CSD byte `index` to `value`, then CMD13
/// until the device is out of the programming state, and its SWITCH_ERROR checked.
pub fn switch<H: Host + ?Sized>(
    h: &mut H,
    rca: u16,
    index: usize,
    value: u8,
    timeout_ms: u32,
) -> Result<(), Error> {
    let arg = 3 << 24 | (index as u32 & 0xFF) << 16 | (value as u32) << 8;
    cmd(h, 6, arg, Resp::R1b)?;
    let status = poll(h, timeout_ms as u64 * 1000, 1000, |h| {
        match cmd(h, 13, (rca as u32) << 16, Resp::R1) {
            Ok(r) if r1::state(r[0]) != r1::PRG => Some(Ok(r[0])),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        }
    })
    .ok_or(Error::Busy)??;
    if status & r1::SWITCH_ERROR != 0 {
        return Err(Error::CardStatus(status));
    }
    Ok(())
}
