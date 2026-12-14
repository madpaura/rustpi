//! What the transmit path and the link look like, for the log: the MAC, DMA and MMC counters,
//! the glue, and the PHY's status, advertisement and EEE registers; and the bench options
//! (`dwmac=` takes a comma-separated list).
//!
//! The MMC counter offsets are Linux's (`stmmac/mmc.h`, dwmac1000 layout, MMC block at 0x100).
//! They count frames as the MAC put them on the RGMII interface: a frame counted good there
//! that the far end never sees was lost between the MAC's pins and the cable (clock, delays,
//! the PHY).

use alloc::format;
use alloc::string::String;

use vibe_gmac::phy::{self, Mdio};
use vibe_gmac::regs::{self, dma, mac as macreg};

use crate::bootargs;
use crate::drivers::meson_usb::{Fail, Io};
use crate::mm::mmio::MmioRegion;

use super::mac;

/// `dwmac=` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opts {
    /// Receive every frame (a test of the address filter).
    pub promisc: bool,
    /// Restart autonegotiation once, 10 s after the first link-up (bench).
    pub flap: bool,
    /// Advertise 10/100 only (no gigabit attempt; bench).
    pub fast: bool,
    /// Advertise 10 Mbit/s only (bench: a marginal cable pair shows less at 10BASE-T).
    pub slow: bool,
    /// Turn the RTL8211F's EEE off: no EEE advertisement, no PHY-mode EEE (bench).
    pub noeee: bool,
}

impl Opts {
    pub fn from_bootargs() -> Opts {
        let mut o = Opts::default();
        if let Some(v) = bootargs::value("dwmac") {
            for w in v.split(',') {
                match w {
                    "promisc" => o.promisc = true,
                    "flap" => o.flap = true,
                    "fast" => o.fast = true,
                    "slow" => o.slow = true,
                    "noeee" => o.noeee = true,
                    _ => {}
                }
            }
        }
        o
    }
}

// MMC counters (offsets from the MAC base).
const MMC_TX_FRAMES_GB: usize = 0x118;
const MMC_TX_UNDERFLOW: usize = 0x148;
const MMC_TX_SINGLE_COL: usize = 0x14C;
const MMC_TX_MULTI_COL: usize = 0x150;
const MMC_TX_DEFERRED: usize = 0x154;
const MMC_TX_LATE_COL: usize = 0x158;
const MMC_TX_EXCESS_COL: usize = 0x15C;
const MMC_TX_CARRIER: usize = 0x160;
const MMC_TX_FRAMES_G: usize = 0x168;
const MMC_TX_EXCESS_DEF: usize = 0x16C;
const MMC_RX_FRAMES_GB: usize = 0x180;
const MMC_RX_CRC: usize = 0x194;

/// The MAC, DMA and MMC side, and the glue (PRG_ETH0/1).
pub fn mac_report(r: &MmioRegion, io: &mut dyn Io, glue: u64) -> String {
    let g = |o: usize| r.read32(o);
    let st = g(dma::STATUS);
    format!(
        "MAC configuration {:#010x}, MAC debug {:#010x}, interrupt status {:#06x}, RGMII status {:#06x}; DMA status {:#010x} (receive {}, transmit {}), operation mode {:#010x}, missed {:#010x}, current TX descriptor {:#010x}; MMC tx frames {} (good {}), underflow {}, collisions {}/{}/late {}/excessive {}, deferred {}/excessive {}, carrier errors {}; rx frames {}, CRC errors {}; glue PRG_ETH0 {:#010x} PRG_ETH1 {:#010x}",
        g(macreg::CONFIG),
        g(macreg::DEBUG),
        g(macreg::INT_STATUS),
        g(macreg::RGSMIIIS),
        st,
        regs::rx_state_name(st),
        regs::tx_state_name(st),
        g(dma::OP_MODE),
        g(dma::MISSED),
        g(dma::CUR_TX_DESC),
        g(MMC_TX_FRAMES_GB),
        g(MMC_TX_FRAMES_G),
        g(MMC_TX_UNDERFLOW),
        g(MMC_TX_SINGLE_COL),
        g(MMC_TX_MULTI_COL),
        g(MMC_TX_LATE_COL),
        g(MMC_TX_EXCESS_COL),
        g(MMC_TX_DEFERRED),
        g(MMC_TX_EXCESS_DEF),
        g(MMC_TX_CARRIER),
        g(MMC_RX_FRAMES_GB),
        g(MMC_RX_CRC),
        io.read(glue),
        io.read(glue + 4),
    )
}

/// RTL8211F registers on page 0xA43 (Linux `RTL8211F_PHYCR_PAGE`).
const PAGE_PHYCR: u16 = 0xA43;
const PHYCR1: u8 = 0x18;
const PHYCR2: u8 = 0x19;
/// PHYCR2 bit 5: PHY-mode ("autonomous") EEE; Linux turns it off so LPI is the MAC's call.
const PHYCR2_PHY_EEE: u16 = 1 << 5;
/// Clause-45 registers through clause 22 (MMD access control / data).
const MMD_CTRL: u8 = 13;
const MMD_DATA: u8 = 14;
const MMD_AN: u16 = 7;
const MMD_EEE_ADV: u16 = 60;
const MMD_EEE_LP: u16 = 61;
/// EEE advertisement bits: 100BASE-TX (1), 1000BASE-T (2).
const EEE_100_1000: u16 = 0b110;

fn mmd_read(b: &mut mac::Bus<'_>, dev: u16, reg: u16) -> Result<u16, Fail> {
    b.write(MMD_CTRL, dev)?;
    b.write(MMD_DATA, reg)?;
    b.write(MMD_CTRL, 0x4000 | dev)?;
    b.read(MMD_DATA)
}

fn mmd_write(b: &mut mac::Bus<'_>, dev: u16, reg: u16, v: u16) -> Result<(), Fail> {
    b.write(MMD_CTRL, dev)?;
    b.write(MMD_DATA, reg)?;
    b.write(MMD_CTRL, 0x4000 | dev)?;
    b.write(MMD_DATA, v)
}

/// The PHY's view: control/status, both advertisements, PHYSR, PHYCR1/2, EEE (ours and the
/// partner's). Ends on page 0.
pub fn phy_report(b: &mut mac::Bus<'_>) -> Result<String, Fail> {
    b.write(phy::PAGE, 0)?;
    let bmcr = b.read(phy::BMCR)?;
    let bmsr = b.read(phy::BMSR)?;
    let anar = b.read(phy::ANAR)?;
    let anlpar = b.read(phy::ANLPAR)?;
    let gbcr = b.read(phy::GBCR)?;
    let gbsr = b.read(phy::GBSR)?;
    let eee_adv = mmd_read(b, MMD_AN, MMD_EEE_ADV)?;
    let eee_lp = mmd_read(b, MMD_AN, MMD_EEE_LP)?;
    b.write(phy::PAGE, PAGE_PHYCR)?;
    let physr = b.read(phy::PHYSR);
    let cr1 = b.read(PHYCR1);
    let cr2 = b.read(PHYCR2);
    b.write(phy::PAGE, 0)?;
    let (physr, cr1, cr2) = (physr?, cr1?, cr2?);
    Ok(format!(
        "PHY BMCR {:#06x} BMSR {:#06x} ANAR {:#06x} ANLPAR {:#06x} GBCR {:#06x} GBSR {:#06x} PHYSR {:#06x} PHYCR1 {:#06x} PHYCR2 {:#06x} (PHY-mode EEE {}), EEE advertised {:#06x} partner {:#06x}{}",
        bmcr,
        bmsr,
        anar,
        anlpar,
        gbcr,
        gbsr,
        physr,
        cr1,
        cr2,
        if cr2 & PHYCR2_PHY_EEE != 0 { "on" } else { "off" },
        eee_adv,
        eee_lp,
        if eee_adv & eee_lp & EEE_100_1000 != 0 {
            " (EEE in use)"
        } else {
            ""
        }
    ))
}

/// `dwmac=fast` / `noeee`, after the regular set-up: GBCR without gigabit; EEE advertisement
/// cleared and PHY-mode EEE off; then autonegotiation restarted. Ends on page 0.
pub fn apply_opts(b: &mut mac::Bus<'_>, o: Opts) -> Result<(), Fail> {
    if !o.fast && !o.slow && !o.noeee {
        return Ok(());
    }
    b.write(phy::PAGE, 0)?;
    if o.slow {
        b.write(phy::ANAR, phy::ADV_CSMA | phy::ADV_10HALF | phy::ADV_10FULL)?;
    }
    if o.fast || o.slow {
        let v = b.read(phy::GBCR)?;
        b.write(phy::GBCR, v & !(phy::GBCR_1000FULL | phy::GBCR_1000HALF))?;
    }
    if o.noeee {
        mmd_write(b, MMD_AN, MMD_EEE_ADV, 0)?;
        b.write(phy::PAGE, PAGE_PHYCR)?;
        let v = b.read(PHYCR2)?;
        b.write(PHYCR2, v & !PHYCR2_PHY_EEE)?;
        b.write(phy::PAGE, 0)?;
    }
    b.write(phy::BMCR, phy::BMCR_ANENABLE | phy::BMCR_ANRESTART)?;
    Ok(())
}

/// A completed transmit descriptor's TDES0 in words.
pub fn tdes0_text(s: u32) -> String {
    use vibe_gmac::desc::*;
    let mut t = String::new();
    for (bit, name) in [
        (TX_JT, " jabber"),
        (TX_FF, " flushed"),
        (TX_LOSS_CARRIER, " loss-of-carrier"),
        (TX_NO_CARRIER, " no-carrier"),
        (TX_LATE_COLL, " late-collision"),
        (TX_EXC_COLL, " excessive-collisions"),
        (TX_EXC_DEFER, " excessive-deferral"),
        (TX_UF, " underflow"),
    ] {
        if s & bit != 0 {
            t.push_str(name);
        }
    }
    format!(
        "TDES0 {:#010x}:{}, collisions {}",
        s,
        if t.is_empty() { " (no error bit)" } else { &t },
        (s >> 3) & 0xF
    )
}
