//! Register offsets, bits and the values a driver writes (fact sheet A.2, A.4, A.5, A.6, A.9).
//!
//! Offsets of the MAC and the DMA are from the GMAC base (the `ethmac` node's first `reg`): the
//! MAC at `+0x0000`, the DMA at `+0x1000`.

// ---------------------------------------------------------------------------------------------
// MAC (A.5)

pub mod mac {
    pub const CONFIG: usize = 0x00;
    pub const FRAME_FILTER: usize = 0x04;
    pub const HASH_HIGH: usize = 0x08;
    pub const HASH_LOW: usize = 0x0C;
    pub const GMII_ADDR: usize = 0x10;
    pub const GMII_DATA: usize = 0x14;
    pub const FLOW_CTRL: usize = 0x18;
    pub const VERSION: usize = 0x20;
    pub const DEBUG: usize = 0x24;
    pub const PMT: usize = 0x2C;
    pub const INT_STATUS: usize = 0x38;
    pub const INT_MASK: usize = 0x3C;
    pub const ADDR0_HIGH: usize = 0x40;
    pub const ADDR0_LOW: usize = 0x44;
    /// RGMII/SMII status: reading it clears interrupt status bit 0.
    pub const RGSMIIIS: usize = 0xD8;
    pub const MMC_CTRL: usize = 0x100;
    pub const MMC_RX_INT: usize = 0x104;
    pub const MMC_TX_INT: usize = 0x108;
    pub const MMC_RX_INT_MASK: usize = 0x10C;
    pub const MMC_TX_INT_MASK: usize = 0x110;
    pub const MMC_RX_IPC_INT_MASK: usize = 0x200;

    // MAC Configuration bits.
    pub const RE: u32 = 1 << 2;
    pub const TE: u32 = 1 << 3;
    pub const IPC: u32 = 1 << 10;
    pub const DM: u32 = 1 << 11;
    pub const LM: u32 = 1 << 12;
    pub const DO: u32 = 1 << 13;
    pub const FES: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
    pub const DCRS: u32 = 1 << 16;
    pub const JE: u32 = 1 << 20;
    pub const BE: u32 = 1 << 21;
    pub const JD: u32 = 1 << 22;
    pub const TWOKPE: u32 = 1 << 27;
    /// Linux `GMAC_CORE_INIT`: JD | BE | DCRS | PS (PS set until the link says gigabit).
    pub const CORE_INIT: u32 = JD | BE | DCRS | PS;

    // Frame filter bits.
    pub const FILTER_PR: u32 = 1 << 0;
    pub const FILTER_PM: u32 = 1 << 4;
    pub const FILTER_RA: u32 = 1 << 31;

    // Interrupt status / mask bits.
    pub const INT_RGMII: u32 = 1 << 0;
    pub const INT_PCS_LINK: u32 = 1 << 1;
    pub const INT_PCS_AN: u32 = 1 << 2;
    pub const INT_PMT: u32 = 1 << 3;
    pub const INT_TIMESTAMP: u32 = 1 << 9;
    /// Everything maskable at the MAC masked (A.5: "a fully polled driver can write 0x20F"):
    /// RGMII status, PCS link, PCS AN, PMT, timestamp.
    pub const INT_MASK_ALL: u32 = INT_RGMII | INT_PCS_LINK | INT_PCS_AN | INT_PMT | INT_TIMESTAMP;
    /// Linux masks the MMC counter interrupts with all ones (A.5).
    pub const MMC_MASK_ALL: u32 = 0xFFFF_FFFF;

    // GMII (MDIO) address word.
    pub const GMII_BUSY: u32 = 1 << 0;
    pub const GMII_WRITE: u32 = 1 << 1;

    /// MAC address 0 High: "address enable" (read-only 1 for address 0; written anyway).
    pub const ADDR_AE: u32 = 1 << 31;
}

/// Link speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    M10,
    M100,
    M1000,
}

impl Speed {
    pub fn mbps(self) -> u32 {
        match self {
            Speed::M10 => 10,
            Speed::M100 => 100,
            Speed::M1000 => 1000,
        }
    }
}

/// MAC Configuration for a link (A.5, A.8 "recommended" step 8): JD | BE | DCRS, PS/FES for the
/// speed (1000: both clear; 100: both set; 10: PS only), DM for full duplex; RE/TE not set.
pub const fn mac_config(speed: Speed, full_duplex: bool) -> u32 {
    let speed_bits = match speed {
        Speed::M1000 => 0,
        Speed::M100 => mac::PS | mac::FES,
        Speed::M10 => mac::PS,
    };
    mac::JD | mac::BE | mac::DCRS | speed_bits | if full_duplex { mac::DM } else { 0 }
}

/// `cfg` with the receiver and transmitter enabled.
pub const fn mac_enabled(cfg: u32) -> u32 {
    cfg | mac::RE | mac::TE
}

/// MAC address 0 High / Low register values for `a` (A.5, `stmmac_set_mac_addr`).
pub const fn mac_addr_regs(a: [u8; 6]) -> (u32, u32) {
    let high = mac::ADDR_AE | (a[5] as u32) << 8 | a[4] as u32;
    let low = (a[3] as u32) << 24 | (a[2] as u32) << 16 | (a[1] as u32) << 8 | a[0] as u32;
    (high, low)
}

/// The address in MAC address 0 High / Low, if it is a usable unicast address (not all zeros,
/// not multicast/broadcast: the reset value 0xFFFF/0xFFFF_FFFF reads as broadcast).
pub fn mac_from_regs(high: u32, low: u32) -> Option<[u8; 6]> {
    let l = low.to_le_bytes();
    let a = [l[0], l[1], l[2], l[3], high as u8, (high >> 8) as u8];
    usable_mac(&a).then_some(a)
}

/// A unicast address that is not all zeros.
pub fn usable_mac(a: &[u8; 6]) -> bool {
    a[0] & 1 == 0 && a.iter().any(|&b| b != 0)
}

/// Six random bytes made into a locally administered unicast address.
pub fn local_mac(mut random: [u8; 6]) -> [u8; 6] {
    random[0] = (random[0] & 0xFC) | 0x02;
    if random[1..].iter().all(|&b| b == 0) {
        random[5] = 1;
    }
    random
}

/// The Version register (0x20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version(pub u32);

impl Version {
    /// SNPSVER: 0x37 for core 3.70a.
    pub fn synopsys(self) -> u8 {
        self.0 as u8
    }
    /// USERVER (0x11 on the Amlogic integrations seen in Linux logs).
    pub fn user(self) -> u8 {
        (self.0 >> 8) as u8
    }
    /// 3.50a or later (the receive watchdog exists from there).
    pub fn at_least_350(self) -> bool {
        self.synopsys() >= 0x35
    }
}

/// The DMA HW Feature register (0x1058; A.6). Zero means "not implemented".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwFeature(pub u32);

impl HwFeature {
    fn bit(self, n: u32) -> bool {
        self.0 & (1 << n) != 0
    }
    pub fn present(self) -> bool {
        self.0 != 0
    }
    pub fn mii(self) -> bool {
        self.bit(0)
    }
    pub fn gmii(self) -> bool {
        self.bit(1)
    }
    pub fn half_duplex(self) -> bool {
        self.bit(2)
    }
    pub fn hash_filter(self) -> bool {
        self.bit(4)
    }
    pub fn mmc(self) -> bool {
        self.bit(11)
    }
    pub fn tx_coe(self) -> bool {
        self.bit(16)
    }
    pub fn rx_coe_type1(self) -> bool {
        self.bit(17)
    }
    pub fn rx_coe_type2(self) -> bool {
        self.bit(18)
    }
    pub fn rx_fifo_over_2k(self) -> bool {
        self.bit(19)
    }
    /// ENHDESSEL: the core uses the enhanced (alternate) descriptor layout. This driver
    /// supports the normal layout only and must refuse to run when this is set.
    pub fn enhanced_desc(self) -> bool {
        self.bit(24)
    }
    /// Bits 30:28, the active PHY interface selected at reset (1 = RGMII in the databook's
    /// encoding; reported, not relied on).
    pub fn phy_interface(self) -> u32 {
        (self.0 >> 28) & 7
    }
}

/// The CSR clock range field (GMII Address CR) for a CSR clock of `hz` (A.5, Linux
/// `stmmac_clk_csr_set`): MDC = clk_csr / 42, 62, 16, 26, 102 or 124.
pub fn csr_clock_range(hz: u32) -> Option<u32> {
    const M: u32 = 1_000_000;
    Some(match hz {
        h if h < 20 * M => return None,
        h if h < 35 * M => 2,
        h if h < 60 * M => 3,
        h if h < 100 * M => 0,
        h if h < 150 * M => 1,
        h if h < 250 * M => 4,
        h if h < 300 * M => 5,
        _ => return None,
    })
}

/// CR = 4 (clk_csr / 102): right for any clk81 between 150 and 250 MHz (expected 166.67 MHz;
/// U-Boot hard-codes it).
pub const CSR_RANGE_150_250: u32 = 4;

/// The divider a CSR clock range field stands for.
pub fn csr_divider(cr: u32) -> u32 {
    match cr {
        0 => 42,
        1 => 62,
        2 => 16,
        3 => 26,
        4 => 102,
        5 => 124,
        _ => 0,
    }
}

/// GMII Address word for one MDIO access (A.9): PA << 11 | GR << 6 | CR << 2 | GW << 1 | GB.
pub const fn mdio_addr(phy: u8, reg: u8, cr: u32, write: bool) -> u32 {
    (phy as u32 & 0x1F) << 11
        | (reg as u32 & 0x1F) << 6
        | (cr & 0xF) << 2
        | if write { mac::GMII_WRITE } else { 0 }
        | mac::GMII_BUSY
}

// ---------------------------------------------------------------------------------------------
// DMA (A.6)

pub mod dma {
    pub const BUS_MODE: usize = 0x1000;
    pub const TX_POLL: usize = 0x1004;
    pub const RX_POLL: usize = 0x1008;
    pub const RX_LIST: usize = 0x100C;
    pub const TX_LIST: usize = 0x1010;
    pub const STATUS: usize = 0x1014;
    pub const OP_MODE: usize = 0x1018;
    pub const INT_EN: usize = 0x101C;
    pub const MISSED: usize = 0x1020;
    pub const RIWT: usize = 0x1024;
    pub const AXI_BUS: usize = 0x1028;
    pub const CUR_TX_DESC: usize = 0x1048;
    pub const CUR_RX_DESC: usize = 0x104C;
    pub const CUR_TX_BUF: usize = 0x1050;
    pub const CUR_RX_BUF: usize = 0x1054;
    pub const HW_FEATURE: usize = 0x1058;
    /// End of the register block the driver uses.
    pub const END: usize = 0x105C;

    // Bus Mode.
    pub const BUS_SWR: u32 = 1 << 0;
    pub const BUS_ATDS: u32 = 1 << 7;
    pub const BUS_PBL_SHIFT: u32 = 8;
    pub const BUS_FB: u32 = 1 << 16;
    pub const BUS_RPBL_SHIFT: u32 = 17;
    pub const BUS_USP: u32 = 1 << 23;
    pub const BUS_PBLX8: u32 = 1 << 24;
    pub const BUS_AAL: u32 = 1 << 25;

    // Operation Mode (CSR6).
    pub const OP_SR: u32 = 1 << 1;
    pub const OP_OSF: u32 = 1 << 2;
    pub const OP_ST: u32 = 1 << 13;
    pub const OP_FTF: u32 = 1 << 20;
    pub const OP_TSF: u32 = 1 << 21;
    pub const OP_RSF: u32 = 1 << 25;

    // Status bits (and, for 0..16, the Interrupt Enable bit at the same position).
    pub const ST_TI: u32 = 1 << 0;
    pub const ST_TPS: u32 = 1 << 1;
    pub const ST_TU: u32 = 1 << 2;
    pub const ST_TJT: u32 = 1 << 3;
    pub const ST_OVF: u32 = 1 << 4;
    pub const ST_UNF: u32 = 1 << 5;
    pub const ST_RI: u32 = 1 << 6;
    pub const ST_RU: u32 = 1 << 7;
    pub const ST_RPS: u32 = 1 << 8;
    pub const ST_RWT: u32 = 1 << 9;
    pub const ST_ETI: u32 = 1 << 10;
    pub const ST_FBI: u32 = 1 << 13;
    pub const ST_ERI: u32 = 1 << 14;
    pub const ST_AIS: u32 = 1 << 15;
    pub const ST_NIS: u32 = 1 << 16;
    pub const ST_GLI: u32 = 1 << 26;
    pub const ST_GMI: u32 = 1 << 27;
    pub const ST_GPI: u32 = 1 << 28;
    /// The write-1-to-clear bits (Linux writes `status & 0x1FFFF`).
    pub const ST_W1C: u32 = 0x1_FFFF;
    /// Interrupts from the MAC block (not write-1-to-clear: cleared at their source).
    pub const ST_MAC: u32 = ST_GLI | ST_GMI | ST_GPI;

    // Interrupt Enable (Linux names).
    pub const IE_TIE: u32 = 1 << 0;
    pub const IE_UNE: u32 = 1 << 5;
    pub const IE_RIE: u32 = 1 << 6;
    pub const IE_FBE: u32 = 1 << 13;
    pub const IE_AIE: u32 = 1 << 15;
    pub const IE_NIE: u32 = 1 << 16;
    /// Linux `DMA_INTR_DEFAULT_MASK`: NIE | AIE | FBE | UNE | RIE | TIE.
    pub const IE_DEFAULT: u32 = IE_NIE | IE_AIE | IE_FBE | IE_UNE | IE_RIE | IE_TIE;
}

/// Bus Mode after the software reset (A.8, Linux `dwmac1000_dma_init_channel`): PBL and RPBL
/// `pbl` (8), separate PBLs, PBL x8, no fixed burst, no address-aligned beats, normal (4-word)
/// descriptors (ATDS clear), descriptor skip 0 (16-byte stride).
pub const fn bus_mode(pbl: u32) -> u32 {
    (pbl & 0x3F) << dma::BUS_PBL_SHIFT
        | (pbl & 0x3F) << dma::BUS_RPBL_SHIFT
        | dma::BUS_USP
        | dma::BUS_PBLX8
}

/// The bus mode this driver writes (Linux's).
pub const BUS_MODE: u32 = bus_mode(8);

/// Operation Mode before the DMA is started (A.8 "recommended" step 9): TX store-and-forward,
/// operate on second frame, RX store-and-forward; no hardware flow control, no checksum offload.
pub const OP_MODE: u32 = dma::OP_TSF | dma::OP_OSF | dma::OP_RSF;

/// [`OP_MODE`] with receive then transmit started.
pub const OP_MODE_RUNNING: u32 = OP_MODE | dma::OP_SR | dma::OP_ST;

/// The DMA receive process state (Status bits 19:17).
pub fn rx_state_name(status: u32) -> &'static str {
    match (status >> 17) & 7 {
        0 => "stopped",
        1 => "fetching descriptor",
        3 => "waiting for packet",
        4 => "suspended (no buffer)",
        5 => "closing descriptor",
        6 => "flushing frame",
        7 => "transferring to memory",
        _ => "reserved",
    }
}

/// The DMA transmit process state (Status bits 22:20).
pub fn tx_state_name(status: u32) -> &'static str {
    match (status >> 20) & 7 {
        0 => "stopped",
        1 => "fetching descriptor",
        2 => "waiting for status",
        3 => "reading data",
        6 => "suspended",
        7 => "closing descriptor",
        _ => "reserved",
    }
}

/// Both DMA processes stopped (the state to wait for before a software reset).
pub fn dma_stopped(status: u32) -> bool {
    (status >> 17) & 7 == 0 && (status >> 20) & 7 == 0
}

/// What one read of the DMA Status register calls for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusEvents {
    /// Bits to write back to clear them.
    pub clear: u32,
    pub rx: bool,
    pub tx: bool,
    /// Receive buffer unavailable: the RX DMA is suspended until a poll demand.
    pub rx_suspended: bool,
    pub rx_overflow: bool,
    pub tx_underflow: bool,
    /// Fatal bus error: the DMA stopped and needs a software reset.
    pub fatal: bool,
    /// A process stopped (RPS / TPS) or a watchdog/jabber timeout (RWT / TJT).
    pub stopped_or_timeout: bool,
    /// GLI / GMI / GPI: an interrupt from the MAC block, cleared at its source.
    pub mac: bool,
}

/// Classifies a DMA Status value.
pub fn status_events(s: u32) -> StatusEvents {
    use dma::*;
    StatusEvents {
        clear: s & ST_W1C,
        rx: s & (ST_RI | ST_ERI) != 0,
        tx: s & ST_TI != 0,
        rx_suspended: s & ST_RU != 0,
        rx_overflow: s & ST_OVF != 0,
        tx_underflow: s & ST_UNF != 0,
        fatal: s & ST_FBI != 0,
        stopped_or_timeout: s & (ST_RPS | ST_TPS | ST_RWT | ST_TJT) != 0,
        mac: s & ST_MAC != 0,
    }
}

// ---------------------------------------------------------------------------------------------
// Amlogic glue (A.2 steps 4 and 5)

pub mod glue {
    /// Offsets in the glue window (the `ethmac` node's second `reg`).
    pub const PRG_ETH0: usize = 0x0;
    pub const PRG_ETH1: usize = 0x4;
    pub const LEN: usize = 0x8;

    pub const ETH0_MODE_MASK: u32 = 7;
    pub const ETH0_MODE_RGMII: u32 = 1;
    pub const ETH0_MODE_RMII: u32 = 4;
    pub const ETH0_CLK_M250_SEL: u32 = 1 << 4;
    pub const ETH0_TXDLY_SHIFT: u32 = 5;
    pub const ETH0_TXDLY_MASK: u32 = 3 << 5;
    pub const ETH0_CLK_M250_DIV_SHIFT: u32 = 7;
    pub const ETH0_CLK_M250_DIV_MASK: u32 = 7 << 7;
    pub const ETH0_RGMII_TX_CLK_EN: u32 = 1 << 10;
    pub const ETH0_INVERTED_RMII_CLK: u32 = 1 << 11;
    pub const ETH0_TX_AND_PHY_REF_CLK: u32 = 1 << 12;
    pub const ETH0_ADJ_ENABLE: u32 = 1 << 13;
    pub const ETH0_ADJ_SETUP: u32 = 1 << 14;
    pub const ETH0_ADJ_DELAY_MASK: u32 = 0x1F << 15;
    pub const ETH0_ADJ_SKEW_MASK: u32 = 0x1F << 20;
    /// RX clock delay, 200 ps steps (bits 19:16).
    pub const ETH1_RXDLY_SHIFT: u32 = 16;
    pub const ETH1_RXDLY_MASK: u32 = 0xF << 16;
    pub const ETH1_RXDLY_STEP_PS: u32 = 200;
}

/// PRG_ETH0 for RGMII (A.2 step 4): interface RGMII, the 250 MHz clock from fclk_div2 divided
/// by 4 (then a fixed /2: 125 MHz), TX clock and PHY reference clock generators on, MAC-side TX
/// delay `tx_delay_steps` x 2 ns (0 for `rgmii-txid`, where the PHY adds it), no RX re-timing.
pub const fn prg_eth0_rgmii(tx_delay_steps: u32) -> u32 {
    glue::ETH0_MODE_RGMII
        | (tx_delay_steps & 3) << glue::ETH0_TXDLY_SHIFT
        | 4 << glue::ETH0_CLK_M250_DIV_SHIFT
        | glue::ETH0_RGMII_TX_CLK_EN
        | glue::ETH0_TX_AND_PHY_REF_CLK
}

/// PRG_ETH1 with the RX clock delay set to `ps` picoseconds (rounded down to the 200 ps step,
/// at most 3000 ps); every other bit of `old` kept (A.2 step 5: RMW of bits 19:16).
pub const fn prg_eth1(old: u32, ps: u32) -> u32 {
    let steps = if ps > 3000 { 15 } else { ps / glue::ETH1_RXDLY_STEP_PS };
    (old & !glue::ETH1_RXDLY_MASK) | steps << glue::ETH1_RXDLY_SHIFT
}

/// PRG_ETH0 decoded for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrgEth0(pub u32);

impl PrgEth0 {
    pub fn mode_name(self) -> &'static str {
        match self.0 & glue::ETH0_MODE_MASK {
            0 => "GMII/MII",
            1 => "RGMII",
            4 => "RMII",
            _ => "unknown",
        }
    }
    pub fn tx_delay_ps(self) -> u32 {
        ((self.0 & glue::ETH0_TXDLY_MASK) >> glue::ETH0_TXDLY_SHIFT) * 2000
    }
    pub fn divider(self) -> u32 {
        (self.0 & glue::ETH0_CLK_M250_DIV_MASK) >> glue::ETH0_CLK_M250_DIV_SHIFT
    }
    pub fn tx_clk_en(self) -> bool {
        self.0 & glue::ETH0_RGMII_TX_CLK_EN != 0
    }
    pub fn ref_clk_en(self) -> bool {
        self.0 & glue::ETH0_TX_AND_PHY_REF_CLK != 0
    }
    pub fn mpll2(self) -> bool {
        self.0 & glue::ETH0_CLK_M250_SEL != 0
    }
    pub fn adj(self) -> bool {
        self.0
            & (glue::ETH0_ADJ_ENABLE
                | glue::ETH0_ADJ_SETUP
                | glue::ETH0_ADJ_DELAY_MASK
                | glue::ETH0_ADJ_SKEW_MASK)
            != 0
    }
}

/// The RX clock delay PRG_ETH1 holds, in picoseconds.
pub fn prg_eth1_rx_delay_ps(v: u32) -> u32 {
    ((v & glue::ETH1_RXDLY_MASK) >> glue::ETH1_RXDLY_SHIFT) * glue::ETH1_RXDLY_STEP_PS
}

// ---------------------------------------------------------------------------------------------
// MDIO multiplexer (A.4)

pub mod mux {
    pub const ETH_PLL_CTL0: usize = 0x44;
    pub const ETH_PHY_CNTL0: usize = 0x80;
    pub const ETH_PHY_CNTL1: usize = 0x84;
    pub const ETH_PHY_CNTL2: usize = 0x88;
    pub const LEN: usize = 0xA4;
    /// ETH_PHY_CNTL2 selecting the external MDIO bus and the external PHY's RX clock.
    pub const CNTL2_EXTERNAL: u32 = 0;
    pub const CNTL2_USE_INTERNAL: u32 = 1 << 5;
    pub const CNTL2_SMI_SRC_MAC: u32 = 1 << 6;
    pub const CNTL2_RX_CLK_EPHY: u32 = 1 << 9;
    pub const PLL_EN: u32 = 1 << 28;
}
