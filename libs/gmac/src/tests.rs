//! Host tests: every value against the fact sheet's literal (`docs/bpi-m5-net-mmc.md` Part A),
//! the rings against a simulated DMA, the PHY set-up and link reading against a paged PHY model.

extern crate std;

use std::collections::BTreeMap;
use std::vec::Vec;

use crate::desc::{self, OWN, Rx, RxError, TxError};
use crate::phy::{self, LinkStatus, Mdio, MdioOp, Source};
use crate::regs::{self, Speed, dma, mac};
use crate::ring::{DescMem, RxRing, TxRing};

// ---------------------------------------------------------------------------------------------
// Register values (A.2, A.5, A.6, A.8, A.9, A.13)

#[test]
fn mac_configuration_per_speed_matches_the_fact_sheet() {
    assert_eq!(regs::mac_config(Speed::M1000, true), 0x0061_0800);
    assert_eq!(regs::mac_config(Speed::M100, true), 0x0061_C800);
    assert_eq!(regs::mac_config(Speed::M10, true), 0x0061_8800);
    // Half duplex: DM clear.
    assert_eq!(regs::mac_config(Speed::M1000, false), 0x0061_0000);
    assert_eq!(regs::mac_config(Speed::M100, false), 0x0061_C000);
    // RE | TE at 1000 full (A.8 step 10).
    assert_eq!(
        regs::mac_enabled(regs::mac_config(Speed::M1000, true)),
        0x0061_080C
    );
    // Linux's core init value.
    assert_eq!(mac::CORE_INIT, 0x0061_8000);
    // Never IPC, loopback, jumbo or 2K frames.
    for s in [Speed::M10, Speed::M100, Speed::M1000] {
        for d in [false, true] {
            let v = regs::mac_config(s, d);
            assert_eq!(v & (mac::IPC | mac::LM | mac::JE | mac::TWOKPE | mac::RE | mac::TE), 0);
        }
    }
}

#[test]
fn dma_values_match_the_fact_sheet() {
    assert_eq!(regs::BUS_MODE, 0x0190_0800);
    assert_eq!(regs::BUS_MODE & dma::BUS_ATDS, 0, "normal descriptors");
    assert_eq!(regs::BUS_MODE & dma::BUS_SWR, 0);
    assert_eq!(regs::OP_MODE, 0x0220_0004);
    assert_eq!(regs::OP_MODE_RUNNING, 0x0220_2006);
    assert_eq!(dma::IE_DEFAULT, 0x0001_A061);
    assert_eq!(mac::INT_MASK_ALL, 0x0000_020F);
    assert_eq!(dma::ST_W1C, 0x1_FFFF);
}

#[test]
fn glue_values_match_the_fact_sheet() {
    assert_eq!(regs::prg_eth0_rgmii(0), 0x0000_1601);
    let p = regs::PrgEth0(0x1601);
    assert_eq!(
        (p.mode_name(), p.tx_delay_ps(), p.divider(), p.tx_clk_en(), p.ref_clk_en()),
        ("RGMII", 0, 4, true, true)
    );
    assert!(!p.mpll2() && !p.adj());
    // A TX delay of 2 ns lands in bits 6:5.
    assert_eq!(regs::prg_eth0_rgmii(1), 0x1621);
    // PRG_ETH1: only bits 19:16 change.
    assert_eq!(regs::prg_eth1(0xFFFF_FFFF, 0), 0xFFF0_FFFF);
    assert_eq!(regs::prg_eth1(0, 400), 2 << 16);
    assert_eq!(regs::prg_eth1(0, 99_999), 15 << 16);
    assert_eq!(regs::prg_eth1_rx_delay_ps(3 << 16), 600);
    let other = regs::PrgEth0(0x0000_2004);
    assert_eq!(other.mode_name(), "RMII");
    assert!(other.adj());
    assert_eq!(regs::mux::CNTL2_EXTERNAL, 0);
}

#[test]
fn mdio_words_match_the_fact_sheet() {
    // PHY 0, register 2, CR 4: read word 0x91 (A.9).
    assert_eq!(regs::mdio_addr(0, 2, regs::CSR_RANGE_150_250, false), 0x0000_0091);
    // PHY 0, register 31, write: 0x7D3.
    assert_eq!(regs::mdio_addr(0, 31, 4, true), 0x0000_07D3);
    // Fields are masked.
    assert_eq!(regs::mdio_addr(33, 33, 0x14, false), 1 << 11 | 1 << 6 | 4 << 2 | 1);
    // Clock ranges (Linux stmmac_clk_csr_set): clk81 at 166.67 MHz is CR 4.
    assert_eq!(regs::csr_clock_range(166_666_667), Some(4));
    assert_eq!(regs::csr_clock_range(150_000_000), Some(4));
    assert_eq!(regs::csr_clock_range(249_999_999), Some(4));
    assert_eq!(regs::csr_clock_range(250_000_000), Some(5));
    assert_eq!(regs::csr_clock_range(125_000_000), Some(1));
    assert_eq!(regs::csr_clock_range(75_000_000), Some(0));
    assert_eq!(regs::csr_clock_range(50_000_000), Some(3));
    assert_eq!(regs::csr_clock_range(25_000_000), Some(2));
    assert_eq!(regs::csr_clock_range(10_000_000), None);
    assert_eq!(regs::csr_clock_range(400_000_000), None);
    assert_eq!(regs::csr_divider(4), 102);
}

#[test]
fn mac_address_registers() {
    let a = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    let (h, l) = regs::mac_addr_regs(a);
    assert_eq!((h, l), (0x8000_5544, 0x3322_1102));
    assert_eq!(regs::mac_from_regs(h, l), Some(a));
    // Reset value (broadcast), zeros, multicast: not usable.
    assert_eq!(regs::mac_from_regs(0x0000_FFFF, 0xFFFF_FFFF), None);
    assert_eq!(regs::mac_from_regs(0x8000_0000, 0), None);
    assert_eq!(regs::mac_from_regs(0, 0x0000_0001), None);
    // Locally administered from random bytes: unicast, bit 1 set.
    let m = regs::local_mac([0xFF; 6]);
    assert_eq!(m[0], 0xFE);
    assert!(regs::usable_mac(&m));
    let z = regs::local_mac([0; 6]);
    assert_eq!(z, [0x02, 0, 0, 0, 0, 1]);
}

#[test]
fn version_and_feature_decoding() {
    let v = regs::Version(0x0000_1137);
    assert_eq!((v.synopsys(), v.user()), (0x37, 0x11));
    assert!(v.at_least_350());
    let f = regs::HwFeature(1 << 24 | 1 << 18 | 1 << 1 | 1 << 28);
    assert!(f.present() && f.enhanced_desc() && f.rx_coe_type2() && f.gmii());
    assert_eq!(f.phy_interface(), 1);
    assert!(!regs::HwFeature(0).present());
    assert!(!regs::HwFeature(0x00FF_FFFF & !(1 << 24)).enhanced_desc());
}

#[test]
fn dma_status_classification() {
    let e = regs::status_events(dma::ST_NIS | dma::ST_RI | 3 << 17);
    assert!(e.rx && !e.tx && !e.fatal);
    assert_eq!(e.clear, dma::ST_NIS | dma::ST_RI);
    let e = regs::status_events(dma::ST_AIS | dma::ST_FBI | dma::ST_GMI);
    assert!(e.fatal && e.mac);
    assert_eq!(e.clear, dma::ST_AIS | dma::ST_FBI, "GMI is not write-1-to-clear");
    let e = regs::status_events(dma::ST_RU | dma::ST_OVF | dma::ST_UNF | dma::ST_TI);
    assert!(e.rx_suspended && e.rx_overflow && e.tx_underflow && e.tx);
    assert_eq!(regs::rx_state_name(4 << 17), "suspended (no buffer)");
    assert_eq!(regs::tx_state_name(6 << 20), "suspended");
    assert!(regs::dma_stopped(dma::ST_NIS));
    assert!(!regs::dma_stopped(3 << 17));
}

// ---------------------------------------------------------------------------------------------
// Descriptors (A.7)

#[test]
fn descriptor_control_words() {
    // One frame, first and last segment, length in TBS1.
    assert_eq!(desc::tx_control(60, false, false), 0x6000_003C);
    assert_eq!(desc::tx_control(1514, true, true), 0xE200_05EA);
    assert_eq!(desc::tx_control(5000, false, false) & 0x7FF, 2047);
    // RX: 1536-byte buffer, RER on the last.
    assert_eq!(desc::rx_control(1536, false), 1536);
    assert_eq!(desc::rx_control(1536, true), 0x0200_0600);
    // The enhanced layout's FS/LS/IC positions (TDES0 bits 28..30) are never used.
    assert_eq!(desc::tx_control(100, true, true) & 0x7000_0000, 0x6000_0000);
}

fn rdes0(len: usize, extra: u32) -> u32 {
    (len as u32) << 16 | desc::RX_FS | desc::RX_LS | extra
}

#[test]
fn rx_status_classification() {
    // A 64-byte frame on the wire is 60 bytes of frame plus FCS.
    assert_eq!(desc::rx_classify(rdes0(64, 0), 1536), Rx::Frame { len: 60 });
    assert_eq!(desc::rx_classify(rdes0(1518, 0), 1536), Rx::Frame { len: 1514 });
    let err = |bits| desc::rx_classify(rdes0(100, desc::RX_ES | bits), 1536);
    assert_eq!(err(desc::RX_CE), Rx::Error(RxError::Crc));
    assert_eq!(err(desc::RX_OE | desc::RX_CE), Rx::Error(RxError::Overflow));
    assert_eq!(err(desc::RX_MII_ERR), Rx::Error(RxError::Mii));
    assert_eq!(err(desc::RX_LE), Rx::Error(RxError::Length));
    assert_eq!(err(desc::RX_GIANT), Rx::Error(RxError::Giant));
    assert_eq!(err(desc::RX_RWT), Rx::Error(RxError::Watchdog));
    assert_eq!(err(desc::RX_LATE_COLL), Rx::Error(RxError::LateCollision));
    assert_eq!(err(desc::RX_DESC_ERR), Rx::Error(RxError::Descriptor));
    assert_eq!(err(0), Rx::Error(RxError::Other));
    // Dribble bit alone, without ES, is not an error.
    assert_eq!(
        desc::rx_classify(rdes0(80, desc::RX_DRIBBLE), 1536),
        Rx::Frame { len: 76 }
    );
    // Runt and a length beyond the buffer.
    assert_eq!(desc::rx_classify(rdes0(17, 0), 1536), Rx::Error(RxError::Runt));
    assert_eq!(desc::rx_classify(rdes0(1600, 0), 1536), Rx::Error(RxError::TooLong));
    // Pieces of a frame larger than one buffer.
    assert_eq!(
        desc::rx_classify(desc::RX_FS, 1536),
        Rx::Fragment { last: false }
    );
    assert_eq!(
        desc::rx_classify(desc::RX_LS | 2000 << 16, 1536),
        Rx::Fragment { last: true }
    );
    assert_eq!(desc::rx_classify(0, 1536), Rx::Fragment { last: false });
}

#[test]
fn tx_status_classification() {
    assert_eq!(desc::tx_result(0), Ok(()));
    assert_eq!(desc::tx_result(desc::TX_UF), Ok(()), "only with ES");
    assert_eq!(
        desc::tx_result(desc::TX_ES | desc::TX_UF),
        Err(TxError::Underflow)
    );
    assert_eq!(
        desc::tx_result(desc::TX_ES | desc::TX_NO_CARRIER | desc::TX_LOSS_CARRIER),
        Err(TxError::NoCarrier)
    );
    assert_eq!(
        desc::tx_result(desc::TX_ES | desc::TX_LATE_COLL),
        Err(TxError::LateCollision)
    );
    assert_eq!(desc::tx_result(desc::TX_ES), Err(TxError::Other));
}

// ---------------------------------------------------------------------------------------------
// A simulated DMA (ring mode, normal descriptors)

const SIM_BASE: u32 = 0x1000_0000;

/// Descriptor memory with a DMA that walks it as the databook describes: TX takes descriptors
/// with OWN, "sends" them and clears OWN with a status; RX writes frames into descriptors with
/// OWN and suspends (RU) on one the CPU owns. Records the order of writes to check that OWN is
/// written last.
struct Sim {
    desc: Vec<[u32; 4]>,
    /// Log of (descriptor, word) writes since the last barrier, and whether a barrier separated
    /// each OWN write from the descriptor's other words.
    pending: Vec<(usize, usize)>,
    own_after_barrier: bool,
    tx_pos: usize,
    rx_pos: usize,
    rx_suspended: bool,
    rx_missed: usize,
    sent: Vec<(u32, usize)>,
    /// TDES0 status the next transmitted frames get.
    tx_status: u32,
    /// Frames written to RX buffers: (descriptor, length on the wire).
    rx_written: Vec<(usize, usize)>,
}

impl Sim {
    fn new(n: usize) -> Sim {
        Sim {
            desc: std::vec![[0xDEAD_BEEF; 4]; n],
            pending: Vec::new(),
            own_after_barrier: true,
            tx_pos: 0,
            rx_pos: 0,
            rx_suspended: false,
            rx_missed: 0,
            sent: Vec::new(),
            tx_status: 0,
            rx_written: Vec::new(),
        }
    }

    /// TX DMA: everything with OWN from the current position, following TER.
    fn transmit(&mut self, max: usize) -> usize {
        let mut n = 0;
        while n < max {
            let d = self.desc[self.tx_pos];
            if d[0] & OWN == 0 {
                break;
            }
            assert_ne!(d[1] & desc::TX_FS, 0);
            assert_ne!(d[1] & desc::TX_LS, 0);
            self.sent.push((d[2], (d[1] & 0x7FF) as usize));
            self.desc[self.tx_pos][0] = self.tx_status;
            let end = d[1] & desc::TX_TER != 0;
            self.tx_pos = if end { 0 } else { self.tx_pos + 1 };
            n += 1;
        }
        n
    }

    /// RX DMA: one frame of `wire_len` bytes (FCS included) with `extra` status bits.
    fn receive(&mut self, wire_len: usize, extra: u32) -> bool {
        let d = self.desc[self.rx_pos];
        if d[0] & OWN == 0 {
            self.rx_suspended = true;
            self.rx_missed += 1;
            return false;
        }
        self.rx_suspended = false;
        assert!(wire_len <= (d[1] & 0x7FF) as usize, "test frames fit one buffer");
        self.desc[self.rx_pos][0] = rdes0(wire_len, extra);
        self.rx_written.push((self.rx_pos, wire_len));
        let end = d[1] & desc::RX_RER != 0;
        self.rx_pos = if end { 0 } else { self.rx_pos + 1 };
        true
    }
}

impl DescMem for Sim {
    fn read(&mut self, idx: usize, word: usize) -> u32 {
        self.desc[idx][word]
    }
    fn write(&mut self, idx: usize, word: usize, v: u32) {
        if word == 0 && v & OWN != 0 && self.pending.iter().any(|&(i, _)| i == idx) {
            self.own_after_barrier = false;
        }
        if word != 0 {
            self.pending.push((idx, word));
        }
        self.desc[idx][word] = v;
    }
    fn barrier(&mut self) {
        self.pending.clear();
    }
}

#[test]
fn tx_ring_wraps_fills_and_reclaims() {
    let mut m = Sim::new(4);
    let mut tx = TxRing::new(4);
    tx.init(&mut m);
    assert_eq!(m.desc[3][1], desc::TX_TER);
    assert!(m.desc.iter().all(|d| d[0] & OWN == 0));
    // Fill the ring: the fifth frame finds no room.
    for i in 0..4 {
        assert_eq!(tx.post(&mut m, SIM_BASE + i * 2048, 60 + i as usize, false), Some(i as usize));
    }
    assert_eq!(tx.next(), None);
    assert_eq!(tx.post(&mut m, SIM_BASE, 60, false), None);
    assert!(m.own_after_barrier, "OWN written after a barrier");
    assert_eq!(m.desc[3][1] & desc::TX_TER, desc::TX_TER, "TER kept on the last");
    // Nothing completed yet: nothing reclaimed.
    let mut seen = Vec::new();
    assert_eq!(tx.reclaim(&mut m, &mut |i, s| seen.push((i, s))), 0);
    // The DMA sends two; they come back in order.
    assert_eq!(m.transmit(2), 2);
    assert_eq!(tx.reclaim(&mut m, &mut |i, s| seen.push((i, s))), 2);
    assert_eq!(seen, [(0, 0), (1, 0)]);
    assert_eq!(tx.in_flight(), 2);
    // Two more posted wrap around to descriptors 0 and 1.
    assert_eq!(tx.post(&mut m, SIM_BASE + 0x10000, 100, true), Some(0));
    assert_eq!(tx.post(&mut m, SIM_BASE + 0x20000, 200, false), Some(1));
    assert_eq!(m.desc[0][1], desc::TX_IC | desc::TX_FS | desc::TX_LS | 100);
    // The DMA follows TER: 2, 3, then 0, 1.
    m.tx_status = desc::TX_ES | desc::TX_NO_CARRIER;
    assert_eq!(m.transmit(10), 4);
    assert_eq!(
        m.sent.iter().map(|s| s.1).collect::<Vec<_>>(),
        [60, 61, 62, 63, 100, 200]
    );
    let mut errors = 0;
    assert_eq!(
        tx.reclaim(&mut m, &mut |_, s| errors += desc::tx_result(s).is_err() as usize),
        4
    );
    assert_eq!(errors, 4);
    assert_eq!(tx.in_flight(), 0);
    assert_eq!(tx.next(), Some(2));
    // Many rounds: indices keep wrapping, never more than the ring in flight.
    for round in 0..50u32 {
        let k = (round % 4) as usize + 1;
        for _ in 0..k {
            assert!(tx.post(&mut m, SIM_BASE, 64, false).is_some());
        }
        assert!(tx.in_flight() <= 4);
        m.transmit(k);
        assert_eq!(tx.reclaim(&mut m, &mut |_, _| {}), k);
    }
    assert!(m.own_after_barrier);
}

#[test]
fn rx_ring_receives_wraps_and_survives_overflow() {
    let n = 4;
    let mut m = Sim::new(n);
    let mut rx = RxRing::new(n, 1536);
    let addr = |i: usize| SIM_BASE + 2048 * i as u32;
    rx.init(&mut m, &addr);
    assert!(m.desc.iter().all(|d| d[0] == OWN));
    assert_eq!(m.desc[3][1], 0x0200_0600);
    assert_eq!(m.desc[2][2], SIM_BASE + 4096);
    assert!(m.own_after_barrier);
    // Nothing yet.
    assert_eq!(rx.peek(&mut m), None);
    // Three frames arrive; the CPU takes two.
    for len in [64, 1518, 100] {
        assert!(m.receive(len, 0));
    }
    let mut got = Vec::new();
    for _ in 0..2 {
        let (i, r) = rx.peek(&mut m).unwrap();
        got.push((i, r));
        rx.give_back(&mut m, addr(i));
    }
    assert_eq!(
        got,
        [(0, Rx::Frame { len: 60 }), (1, Rx::Frame { len: 1514 })]
    );
    // Overflow: the DMA fills the last free descriptor, then finds CPU-owned ones and
    // suspends (RU); frames are missed, not written over unread ones.
    assert!(m.receive(200, 0)); // descriptor 3
    assert!(m.receive(300, 0)); // descriptor 0 (wrapped, given back)
    assert!(m.receive(400, 0)); // descriptor 1
    assert!(!m.receive(500, 0)); // descriptor 2 is still the CPU's
    assert!(m.rx_suspended);
    assert_eq!(m.rx_missed, 1);
    // The CPU drains everything in order, wrapping, and gives the buffers back.
    let mut lens = Vec::new();
    while let Some((i, r)) = rx.peek(&mut m) {
        match r {
            Rx::Frame { len } => lens.push((i, len)),
            other => panic!("{:?}", other),
        }
        rx.give_back(&mut m, addr(i));
    }
    assert_eq!(lens, [(2, 96), (3, 196), (0, 296), (1, 396)]);
    // After the poll demand the DMA resumes at the descriptor where it stopped.
    assert!(m.receive(600, 0));
    assert_eq!(m.rx_written.last(), Some(&(2, 600)));
    assert_eq!(rx.peek(&mut m), Some((2, Rx::Frame { len: 596 })));
    rx.give_back(&mut m, addr(2));
    assert!(m.own_after_barrier);
    assert_eq!(m.desc[2][2], addr(2));
}

#[test]
fn rx_ring_reports_error_frames_and_keeps_going() {
    let mut m = Sim::new(8);
    let mut rx = RxRing::new(8, 1536);
    let addr = |i: usize| SIM_BASE + 2048 * i as u32;
    rx.init(&mut m, &addr);
    m.receive(100, desc::RX_ES | desc::RX_CE);
    m.receive(100, 0);
    m.receive(10, 0);
    m.receive(100, desc::RX_ES | desc::RX_OE);
    m.receive(70, 0);
    let mut out = Vec::new();
    while let Some((i, r)) = rx.peek(&mut m) {
        out.push(r);
        rx.give_back(&mut m, addr(i));
    }
    assert_eq!(
        out,
        [
            Rx::Error(RxError::Crc),
            Rx::Frame { len: 96 },
            Rx::Error(RxError::Runt),
            Rx::Error(RxError::Overflow),
            Rx::Frame { len: 66 },
        ]
    );
    assert_eq!(rx.next(), 5);
    // A frame spread over two descriptors (as the DMA would write a jumbo frame).
    m.desc[5][0] = desc::RX_FS | 1536 << 16;
    m.desc[6][0] = desc::RX_LS | 2000 << 16;
    assert_eq!(rx.peek(&mut m), Some((5, Rx::Fragment { last: false })));
    rx.give_back(&mut m, addr(5));
    assert_eq!(rx.peek(&mut m), Some((6, Rx::Fragment { last: true })));
    rx.give_back(&mut m, addr(6));
    assert_eq!(rx.peek(&mut m), None);
}

#[test]
fn rings_clamp_sizes() {
    assert_eq!(TxRing::new(0).size(), 2);
    assert_eq!(RxRing::new(1, 4096).size(), 2);
    assert_eq!(RxRing::new(4, 4096).buf_size(), 2047);
}

// ---------------------------------------------------------------------------------------------
// PHY model: an RTL8211F with pages

struct PhyModel {
    page: u16,
    /// Registers 0..15 and 0x1F are page-independent; 0x10..0x1E are per page. Page 0 and
    /// 0xA43 share PHYSR (the fact sheet's inference).
    common: [u16; 16],
    paged: BTreeMap<(u16, u8), u16>,
    link: bool,
    /// BMSR's link bit latched low since the last read.
    latched_down: bool,
    physr: u16,
    log: Vec<(bool, u8, u16, u16)>,
}

impl PhyModel {
    fn new() -> PhyModel {
        let mut common = [0u16; 16];
        common[phy::BMCR as usize] = phy::BMCR_ANENABLE;
        common[phy::BMSR as usize] = 0x7949;
        common[phy::PHYID1 as usize] = 0x001C;
        common[phy::PHYID2 as usize] = 0xC916;
        common[phy::GBCR as usize] = 0x1300; // master/slave config bits set + 1000 both
        let mut paged = BTreeMap::new();
        paged.insert((phy::PAGE_MII, phy::TXCR), 0x0009);
        paged.insert((phy::PAGE_MII, phy::RXCR), 0x0049);
        paged.insert((phy::PAGE_WOL, phy::WOL_REG), 0x1234);
        PhyModel {
            page: 0xA43,
            common,
            paged,
            link: false,
            latched_down: true,
            physr: 0,
            log: Vec::new(),
        }
    }

    fn key(&self, reg: u8) -> (u16, u8) {
        let page = if self.page == 0xA43 { 0 } else { self.page };
        (page, reg)
    }

    fn reg(&self, reg: u8) -> u16 {
        if reg < 16 {
            self.common[reg as usize]
        } else if reg == phy::PHYSR && self.key(reg).0 == 0 {
            self.physr
        } else {
            *self.paged.get(&self.key(reg)).unwrap_or(&0)
        }
    }
}

impl Mdio for PhyModel {
    type Error = ();
    fn read(&mut self, reg: u8) -> Result<u16, ()> {
        let v = match reg {
            phy::PAGE => self.page,
            phy::BMSR => {
                let base = self.common[1] & !phy::BMSR_LSTATUS;
                let up = self.link && !self.latched_down;
                self.latched_down = false;
                base | if up { phy::BMSR_LSTATUS } else { 0 }
            }
            r => self.reg(r),
        };
        self.log.push((false, reg, self.page, v));
        Ok(v)
    }
    fn write(&mut self, reg: u8, v: u16) -> Result<(), ()> {
        self.log.push((true, reg, self.page, v));
        if reg == phy::PAGE {
            self.page = v;
        } else if reg < 16 {
            self.common[reg as usize] = v;
        } else {
            let k = self.key(reg);
            self.paged.insert(k, v);
        }
        Ok(())
    }
}

#[test]
fn rtl8211f_setup_from_any_page() {
    let mut p = PhyModel::new();
    // U-Boot used the network: page 0xA43 left selected.
    assert_eq!(phy::identify(&mut p), Ok(phy::RTL8211F_ID));
    assert_eq!(p.log[0], (true, phy::PAGE, 0xA43, 0), "page 0 first");
    assert!(phy::is_rtl8211f(phy::RTL8211F_ID) && phy::is_rtl8211f(phy::RTL8211FVD_ID));
    assert!(!phy::id_present(0xFFFF_FFFF) && !phy::id_present(0));
    p.page = 0xA43;
    p.log.clear();
    phy::apply(&mut p, &phy::rtl8211f_setup(true, false)).unwrap();
    assert_eq!(p.log[0], (true, phy::PAGE, 0xA43, 0));
    assert_eq!(p.page, 0, "ends on page 0");
    assert_eq!(p.paged[&(phy::PAGE_WOL, phy::WOL_REG)], 0, "PME events off");
    assert_eq!(p.paged[&(phy::PAGE_MII, phy::TXCR)], 0x0109, "TX delay on, rest kept");
    assert_eq!(p.paged[&(phy::PAGE_MII, phy::RXCR)], 0x0041, "RX delay off, rest kept");
    assert_eq!(p.paged[&(phy::PAGE_LED, phy::LEDCR)], 0x617F);
    assert_eq!(p.paged[&(phy::PAGE_INTR, phy::INER)], 0);
    assert_eq!(p.common[phy::ANAR as usize], 0x01E1);
    assert_eq!(p.common[phy::GBCR as usize], 0x1200, "1000 full only, master bits kept");
    assert_eq!(p.common[phy::BMCR as usize], 0x1200);
    // The delay registers were written with their page selected.
    assert!(
        p.log
            .iter()
            .any(|&(w, r, pg, _)| w && r == phy::TXCR && pg == phy::PAGE_MII)
    );
    // The opposite delays.
    let mut p = PhyModel::new();
    phy::apply(&mut p, &phy::rtl8211f_setup(false, true)).unwrap();
    assert_eq!(p.paged[&(phy::PAGE_MII, phy::TXCR)], 0x0009);
    assert_eq!(p.paged[&(phy::PAGE_MII, phy::RXCR)], 0x0049);
}

#[test]
fn link_from_physr_and_generic_registers() {
    let mut p = PhyModel::new();
    // Down: BMSR latched low on the first read.
    let st = phy::read_link(&mut p, true).unwrap();
    assert!(!st.up && st.mode.is_none());
    assert_eq!(p.log[0], (true, phy::PAGE, 0xA43, 0));
    // Up at gigabit full duplex, both sources agree.
    p.link = true;
    p.latched_down = true; // the first read still says down: the second is used
    p.common[phy::ANAR as usize] = 0x01E1;
    p.common[phy::ANLPAR as usize] = 0xC5E1;
    p.common[phy::GBCR as usize] = 0x0200;
    p.common[phy::GBSR as usize] = 0x3800;
    p.common[1] |= phy::BMSR_ANEGCOMPLETE;
    p.physr = 2 << 4 | phy::PHYSR_DUPLEX | phy::PHYSR_LINK;
    p.page = 0xD08;
    let st = phy::read_link(&mut p, true).unwrap();
    assert!(st.up && st.an_complete);
    assert_eq!(st.mode, Some((Speed::M1000, true)));
    assert_eq!(st.source, Source::Physr);
    assert!(!st.mismatch());
    // PHYSR says 100 full while the generic registers say 1000: PHYSR wins, mismatch noted.
    p.physr = 1 << 4 | phy::PHYSR_DUPLEX;
    let st = phy::read_link(&mut p, true).unwrap();
    assert_eq!(st.mode, Some((Speed::M100, true)));
    assert!(st.mismatch());
    // PHYSR's reserved speed code: the generic resolution is used.
    p.physr = 3 << 4;
    let st: LinkStatus = phy::read_link(&mut p, true).unwrap();
    assert_eq!((st.mode, st.source), (Some((Speed::M1000, true)), Source::Generic));
    // Not an RTL8211F: generic only, PHYSR never read.
    p.log.clear();
    let st = phy::read_link(&mut p, false).unwrap();
    assert_eq!(st.mode, Some((Speed::M1000, true)));
    assert!(!p.log.iter().any(|&(_, r, _, _)| r == phy::PHYSR));
    // Forced 100 half without autonegotiation.
    p.common[0] = phy::BMCR_SPEED100;
    let st = phy::read_link(&mut p, true).unwrap();
    assert_eq!((st.mode, st.source), (Some((Speed::M100, false)), Source::Forced));
}

#[test]
fn bench_link_at_100_full_after_the_gigabit_fallback() {
    // Read on the BPI-M2 Pro bench: the PHY dropped its own gigabit advertisement (GBCR 0)
    // although the partner offers 1000 full (GBSR 0x0800).
    let mut p = PhyModel::new();
    p.link = true;
    p.latched_down = false;
    p.common[phy::BMSR as usize] = 0x79AD;
    p.common[phy::ANAR as usize] = 0x01E1;
    p.common[phy::ANLPAR as usize] = 0xC1E1;
    p.common[phy::GBCR as usize] = 0x0000;
    p.common[phy::GBSR as usize] = 0x0800;
    p.physr = 0x301E;
    let st = phy::read_link(&mut p, true).unwrap();
    assert!(st.up && st.an_complete);
    assert_eq!((st.mode, st.source), (Some((Speed::M100, true)), Source::Physr));
    assert!(!st.mismatch());
    assert_eq!((st.gbcr, st.gbsr), (0, 0x0800));
    assert_eq!(p.page, 0, "back on page 0");
    // PHYSR was read with page 0xA43 selected.
    assert!(
        p.log
            .iter()
            .any(|&(w, r, pg, _)| !w && r == phy::PHYSR && pg == phy::PAGE_PHYSR)
    );
    // The MAC configuration for it: PS and FES set, DM set.
    assert_eq!(regs::mac_config(Speed::M100, true), 0x0061_C800);
}

#[test]
fn generic_resolution_prefers_the_best_common_mode() {
    use phy::*;
    assert_eq!(
        generic_mode(ANAR_VALUE, ADV_100FULL | ADV_10FULL, GBCR_1000FULL, 0),
        Some((Speed::M100, true))
    );
    assert_eq!(
        generic_mode(ANAR_VALUE, ADV_10HALF, 0, GBSR_LP_1000FULL),
        Some((Speed::M10, false))
    );
    assert_eq!(
        generic_mode(ANAR_VALUE, ADV_100HALF, GBCR_1000HALF, GBSR_LP_1000HALF),
        Some((Speed::M1000, false))
    );
    assert_eq!(generic_mode(ANAR_VALUE, 0, GBCR_1000FULL, 0), None);
    assert_eq!(physr_mode(0x0008), Some((Speed::M10, true)));
    assert_eq!(physr_mode(0x0010), Some((Speed::M100, false)));
    assert_eq!(physr_mode(0x0030), None);
}

#[test]
fn setup_ops_are_what_the_fact_sheet_lists() {
    let ops = phy::rtl8211f_setup(true, false);
    assert_eq!(ops[0], MdioOp::Page(0));
    assert_eq!(ops[1], MdioOp::Page(0xD8A));
    assert_eq!(ops[2], MdioOp::Write(0x10, 0));
    assert_eq!(ops[3], MdioOp::Page(0xD08));
    assert_eq!(ops[4], MdioOp::Modify(0x11, 1 << 8, 1 << 8));
    assert_eq!(ops[5], MdioOp::Modify(0x15, 1 << 3, 0));
    assert_eq!(*ops.last().unwrap(), MdioOp::Page(0));
    // Autonegotiation is restarted after the advertisements are written.
    let restart = ops
        .iter()
        .position(|o| *o == MdioOp::Write(phy::BMCR, 0x1200))
        .unwrap();
    let anar = ops
        .iter()
        .position(|o| matches!(o, MdioOp::Write(phy::ANAR, _)))
        .unwrap();
    let gbcr = ops
        .iter()
        .position(|o| matches!(o, MdioOp::Modify(phy::GBCR, _, _)))
        .unwrap();
    assert!(anar < restart && gbcr < restart);
    let g = phy::GENERIC_SETUP;
    assert_eq!(g[2], MdioOp::Write(phy::BMCR, 0x1200));
}
