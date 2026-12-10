//! The PHY over MDIO: clause-22 registers (IEEE 802.3) and the Realtek RTL8211F (fact sheet
//! A.10).
//!
//! The RTL8211F has pages selected through register 0x1F; registers 0x10..0x1E mean different
//! things on different pages. Every sequence here starts by selecting the page it needs and ends
//! on page 0, so it does not depend on what the firmware left selected (U-Boot leaves 0xA43 after
//! using the network).

use crate::regs::Speed;

pub const BMCR: u8 = 0;
pub const BMSR: u8 = 1;
pub const PHYID1: u8 = 2;
pub const PHYID2: u8 = 3;
pub const ANAR: u8 = 4;
pub const ANLPAR: u8 = 5;
pub const GBCR: u8 = 9;
pub const GBSR: u8 = 10;
/// RTL8211F page select.
pub const PAGE: u8 = 0x1F;

pub const BMCR_RESET: u16 = 1 << 15;
pub const BMCR_SPEED100: u16 = 1 << 13;
pub const BMCR_ANENABLE: u16 = 1 << 12;
pub const BMCR_PDOWN: u16 = 1 << 11;
pub const BMCR_ISOLATE: u16 = 1 << 10;
pub const BMCR_ANRESTART: u16 = 1 << 9;
pub const BMCR_FULLDPLX: u16 = 1 << 8;
pub const BMCR_SPEED1000: u16 = 1 << 6;

pub const BMSR_LSTATUS: u16 = 1 << 2;
pub const BMSR_ANEGCOMPLETE: u16 = 1 << 5;

pub const ADV_CSMA: u16 = 0x0001;
pub const ADV_10HALF: u16 = 1 << 5;
pub const ADV_10FULL: u16 = 1 << 6;
pub const ADV_100HALF: u16 = 1 << 7;
pub const ADV_100FULL: u16 = 1 << 8;
pub const ADV_PAUSE: u16 = 1 << 10;
pub const ADV_ASYM_PAUSE: u16 = 1 << 11;
/// 10/100, half and full duplex, 802.3 (no pause: the MAC's flow control stays off).
pub const ANAR_VALUE: u16 = ADV_CSMA | ADV_10HALF | ADV_10FULL | ADV_100HALF | ADV_100FULL;

pub const GBCR_1000FULL: u16 = 1 << 9;
pub const GBCR_1000HALF: u16 = 1 << 8;
pub const GBSR_LP_1000FULL: u16 = 1 << 11;
pub const GBSR_LP_1000HALF: u16 = 1 << 10;

/// RTL8211F, `PHY_ID_MATCH_EXACT(0x001cc916)`.
pub const RTL8211F_ID: u32 = 0x001C_C916;
/// RTL8211F-VD (different CLKOUT register; the rest of the set-up is the same).
pub const RTL8211FVD_ID: u32 = 0x001C_C878;

// RTL8211F pages and registers (A.10).
/// PHY-specific status (Linux `RTL_PHYSR` on page 0; U-Boot, and the bench, on page 0xA43).
pub const PHYSR: u8 = 0x1A;
pub const PAGE_PHYSR: u16 = 0xA43;
pub const PHYSR_DUPLEX: u16 = 1 << 3;
pub const PHYSR_LINK: u16 = 1 << 2;
pub const PHYSR_SPEED_SHIFT: u16 = 4;
pub const PHYSR_MASTER: u16 = 1 << 11;
pub const PAGE_WOL: u16 = 0xD8A;
pub const WOL_REG: u8 = 0x10;
pub const PAGE_MII: u16 = 0xD08;
pub const TXCR: u8 = 0x11;
pub const TXCR_TX_DELAY: u16 = 1 << 8;
pub const RXCR: u8 = 0x15;
pub const RXCR_RX_DELAY: u16 = 1 << 3;
pub const PAGE_LED: u16 = 0xD04;
pub const LEDCR: u8 = 0x10;
/// U-Boot's "green LED for link, yellow LED for activity".
pub const LEDCR_VALUE: u16 = 0x617F;
pub const PAGE_INTR: u16 = 0xA42;
pub const INER: u8 = 0x12;
pub const INER_LINK: u16 = 1 << 4;
pub const INSR: u8 = 0x1D;

/// Clause-22 access to one PHY.
pub trait Mdio {
    type Error;
    fn read(&mut self, reg: u8) -> Result<u16, Self::Error>;
    fn write(&mut self, reg: u8, v: u16) -> Result<(), Self::Error>;
}

/// One step of a PHY set-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MdioOp {
    /// Select a page (register 0x1F).
    Page(u16),
    Write(u8, u16),
    /// Read, clear `clear`, set `set`, write.
    Modify(u8, u16, u16),
}

/// Runs `ops` in order.
pub fn apply<M: Mdio>(m: &mut M, ops: &[MdioOp]) -> Result<(), M::Error> {
    for op in ops {
        match *op {
            MdioOp::Page(p) => m.write(PAGE, p)?,
            MdioOp::Write(r, v) => m.write(r, v)?,
            MdioOp::Modify(r, clear, set) => {
                let v = m.read(r)?;
                m.write(r, (v & !clear) | set)?;
            }
        }
    }
    Ok(())
}

/// The 32-bit PHY identifier from registers 2 and 3.
pub fn phy_id(id1: u16, id2: u16) -> u32 {
    (id1 as u32) << 16 | id2 as u32
}

/// The PHY's identifier (page 0 selected first). All ones or zeros means nobody answered.
pub fn identify<M: Mdio>(m: &mut M) -> Result<u32, M::Error> {
    m.write(PAGE, 0)?;
    let a = m.read(PHYID1)?;
    let b = m.read(PHYID2)?;
    Ok(phy_id(a, b))
}

/// Whether an identifier read back means a PHY answered.
pub fn id_present(id: u32) -> bool {
    id != 0 && id != 0xFFFF_FFFF
}

pub fn is_rtl8211f(id: u32) -> bool {
    id == RTL8211F_ID || id == RTL8211FVD_ID
}

/// The RTL8211F set-up for this board (A.10; the union of Linux's probe/config_init and
/// U-Boot's `rtl8211f_config`): page 0, all PME (wake-up) events off, the PHY's TX clock
/// delay `tx_delay` and RX clock delay `rx_delay` (`rgmii-txid`: on, off), U-Boot's LED
/// assignment, the PHY interrupt off (the link is read, not signalled), page 0, advertise
/// 10/100/1000 (gigabit full duplex only; no pause), restart autonegotiation (which also clears
/// power-down and isolate).
pub const fn rtl8211f_setup(tx_delay: bool, rx_delay: bool) -> [MdioOp; 15] {
    [
        MdioOp::Page(0),
        MdioOp::Page(PAGE_WOL),
        MdioOp::Write(WOL_REG, 0),
        MdioOp::Page(PAGE_MII),
        MdioOp::Modify(TXCR, TXCR_TX_DELAY, if tx_delay { TXCR_TX_DELAY } else { 0 }),
        MdioOp::Modify(RXCR, RXCR_RX_DELAY, if rx_delay { RXCR_RX_DELAY } else { 0 }),
        MdioOp::Page(PAGE_LED),
        MdioOp::Write(LEDCR, LEDCR_VALUE),
        MdioOp::Page(PAGE_INTR),
        MdioOp::Write(INER, 0),
        MdioOp::Page(0),
        MdioOp::Write(ANAR, ANAR_VALUE),
        MdioOp::Modify(GBCR, GBCR_1000FULL | GBCR_1000HALF, GBCR_1000FULL),
        MdioOp::Write(BMCR, BMCR_ANENABLE | BMCR_ANRESTART),
        MdioOp::Page(0),
    ]
}

/// The generic set-up for any other clause-22 PHY: advertise, restart autonegotiation.
pub const GENERIC_SETUP: [MdioOp; 3] = [
    MdioOp::Write(ANAR, ANAR_VALUE),
    MdioOp::Modify(GBCR, GBCR_1000FULL | GBCR_1000HALF, GBCR_1000FULL),
    MdioOp::Write(BMCR, BMCR_ANENABLE | BMCR_ANRESTART),
];

/// Speed and duplex from PHYSR (only meaningful with the link up): bits 5:4 speed (0 = 10,
/// 1 = 100, 2 = 1000), bit 3 full duplex. `None` for the reserved speed code 3.
pub fn physr_mode(v: u16) -> Option<(Speed, bool)> {
    let speed = match (v >> PHYSR_SPEED_SHIFT) & 3 {
        0 => Speed::M10,
        1 => Speed::M100,
        2 => Speed::M1000,
        _ => return None,
    };
    Some((speed, v & PHYSR_DUPLEX != 0))
}

/// Speed and duplex from what both sides advertise (Linux `genphy_read_status` resolution):
/// the best common mode, gigabit first. `None` without a common mode.
pub fn generic_mode(anar: u16, anlpar: u16, gbcr: u16, gbsr: u16) -> Option<(Speed, bool)> {
    if gbcr & GBCR_1000FULL != 0 && gbsr & GBSR_LP_1000FULL != 0 {
        return Some((Speed::M1000, true));
    }
    if gbcr & GBCR_1000HALF != 0 && gbsr & GBSR_LP_1000HALF != 0 {
        return Some((Speed::M1000, false));
    }
    let common = anar & anlpar;
    if common & ADV_100FULL != 0 {
        Some((Speed::M100, true))
    } else if common & ADV_100HALF != 0 {
        Some((Speed::M100, false))
    } else if common & ADV_10FULL != 0 {
        Some((Speed::M10, true))
    } else if common & ADV_10HALF != 0 {
        Some((Speed::M10, false))
    } else {
        None
    }
}

/// Where the speed and duplex came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// RTL8211F PHYSR (what Linux uses for this PHY).
    Physr,
    /// The clause-22 advertisement registers.
    Generic,
    /// Autonegotiation off: BMCR's forced speed and duplex.
    Forced,
}

/// One reading of the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkStatus {
    pub up: bool,
    pub an_complete: bool,
    /// Speed and duplex in effect (`None` with the link down).
    pub mode: Option<(Speed, bool)>,
    pub source: Source,
    /// The generic resolution, for comparison with PHYSR (`None` when not computed or no
    /// common mode).
    pub generic: Option<(Speed, bool)>,
    pub bmcr: u16,
    /// BMSR as read the second time (the first read clears a latched link loss).
    pub bmsr: u16,
    /// PHYSR, 0 when not read (not an RTL8211F, or the link down).
    pub physr: u16,
    pub anlpar: u16,
    /// 1000BASE-T control as read (the RTL8211F drops its gigabit advertisement by itself when
    /// gigabit cannot be established, e.g. a two-pair cable: seen on the bench).
    pub gbcr: u16,
    pub gbsr: u16,
}

impl LinkStatus {
    /// PHYSR and the generic registers disagree (logged: one of the two facts is wrong).
    pub fn mismatch(&self) -> bool {
        self.source == Source::Physr && self.generic.is_some() && self.generic != self.mode
    }
}

/// Reads the link: page 0; BMSR twice (link loss latches low); with the link up, the
/// advertisement registers and (an RTL8211F) PHYSR. PHYSR wins when it decodes; else the
/// generic resolution; with autonegotiation off, BMCR's forced mode.
pub fn read_link<M: Mdio>(m: &mut M, rtl8211f: bool) -> Result<LinkStatus, M::Error> {
    m.write(PAGE, 0)?;
    let _ = m.read(BMSR)?;
    let bmsr = m.read(BMSR)?;
    let bmcr = m.read(BMCR)?;
    let mut st = LinkStatus {
        up: bmsr & BMSR_LSTATUS != 0,
        an_complete: bmsr & BMSR_ANEGCOMPLETE != 0,
        mode: None,
        source: Source::Generic,
        generic: None,
        bmcr,
        bmsr,
        physr: 0,
        anlpar: 0,
        gbcr: 0,
        gbsr: 0,
    };
    if !st.up {
        return Ok(st);
    }
    if bmcr & BMCR_ANENABLE == 0 {
        let speed = if bmcr & BMCR_SPEED1000 != 0 {
            Speed::M1000
        } else if bmcr & BMCR_SPEED100 != 0 {
            Speed::M100
        } else {
            Speed::M10
        };
        st.mode = Some((speed, bmcr & BMCR_FULLDPLX != 0));
        st.source = Source::Forced;
        return Ok(st);
    }
    let anar = m.read(ANAR)?;
    st.anlpar = m.read(ANLPAR)?;
    st.gbcr = m.read(GBCR)?;
    st.gbsr = m.read(GBSR)?;
    st.generic = generic_mode(anar, st.anlpar, st.gbcr, st.gbsr);
    st.mode = st.generic;
    if rtl8211f {
        // PHYSR on page 0xA43, where U-Boot reads it and where the bench read 0x301E (100 full,
        // link); then back to page 0.
        m.write(PAGE, PAGE_PHYSR)?;
        let v = m.read(PHYSR);
        m.write(PAGE, 0)?;
        st.physr = v?;
        if let Some(mode) = physr_mode(st.physr) {
            st.mode = Some(mode);
            st.source = Source::Physr;
        }
    }
    if st.mode.is_none() {
        // Linked without a mode either source can name: report it down rather than guess.
        st.up = false;
    }
    Ok(st)
}
