//! Self-tests: the device tree as the BPI-M5's U-Boot passes it, and every register access of
//! the bring-up recorded and compared with `docs/bpi-m5-net-mmc.md` A.2 / A.8 / A.9 / A.13.

use alloc::vec::Vec;

use vibe_fdt::Fdt;
use vibe_fdt::tree::{Tree, cells, reg};
use vibe_gmac::phy::{self, Mdio};
use vibe_gmac::regs::{self, Speed, dma, mac as macreg};

use super::glue::{self, Layout};
use super::mac::{self, Bus};
use crate::drivers::meson_clk::{ClkError, Gate};
use crate::drivers::meson_usb::Io;
use crate::drivers::meson_usb::testing::{Op, PH_GPIO, PH_PWRC, Recorder, m5_tree};

const PH_EXT_PHY: u32 = 20;
const PH_INT_PHY: u32 = 21;
const PH_MDIO0: u32 = 22;
const ETH: &str = "/soc/ethernet@ff3f0000";
const MAC_ADDR: [u8; 6] = [0x02, 0xAB, 0xCD, 0x01, 0x23, 0x45];
const B: u64 = 0xFF3F_0000;

fn strs(list: &[&str]) -> Vec<u8> {
    let mut v = Vec::new();
    for s in list {
        v.extend_from_slice(s.as_bytes());
        v.push(0);
    }
    v
}

/// The Ethernet part of the M5 tree as U-Boot hands it over (A.1), on top of the USB test
/// tree (pin controller, power controller, HHI, GIC).
fn add_eth(t: &mut Tree) {
    let e = t.ensure(ETH);
    e.set_prop(
        "compatible",
        &strs(&["amlogic,meson-g12a-dwmac", "snps,dwmac-3.70a", "snps,dwmac"]),
    );
    e.set_prop(
        "reg",
        &reg(2, 2, &[(0xFF3F_0000, 0x1_0000), (0xFF63_4540, 0x8)]),
    );
    e.set_prop("interrupts", &cells(&[0, 8, 4]));
    e.set_str("interrupt-names", "macirq");
    e.set_prop("power-domains", &cells(&[PH_PWRC, 6]));
    e.set_u32("rx-fifo-depth", 4096);
    e.set_u32("tx-fifo-depth", 2048);
    e.set_str("phy-mode", "rgmii-txid");
    e.set_u32("phy-handle", PH_EXT_PHY);
    e.set_prop("snps,reset-gpio", &cells(&[PH_GPIO, 15, 7]));
    e.set_prop("snps,reset-delays-us", &cells(&[0, 10_000, 1_000_000]));
    e.set_prop("snps,reset-active-low", &[]);
    e.set_prop("local-mac-address", &MAC_ADDR);
    let m = e.child_or_insert("mdio");
    m.set_str("compatible", "snps,dwmac-mdio");
    m.set_u32("#address-cells", 1);
    m.set_u32("#size-cells", 0);
    m.set_u32("phandle", PH_MDIO0);

    let mx = t.ensure("/soc/bus@ff600000/mdio-multiplexer@4c000");
    mx.set_str("compatible", "amlogic,g12a-mdio-mux");
    mx.set_prop("reg", &reg(2, 2, &[(0x4_C000, 0xA4)]));
    mx.set_u32("mdio-parent-bus", PH_MDIO0);
    mx.set_u32("#address-cells", 1);
    mx.set_u32("#size-cells", 0);
    let ext = mx.child_or_insert("mdio@0");
    ext.set_u32("reg", 0);
    ext.set_u32("#address-cells", 1);
    ext.set_u32("#size-cells", 0);
    let p = ext.child_or_insert("ethernet-phy@0");
    p.set_u32("reg", 0);
    p.set_u32("max-speed", 1000);
    p.set_u32("phandle", PH_EXT_PHY);
    let int = mx.child_or_insert("mdio@1");
    int.set_u32("reg", 1);
    int.set_u32("#address-cells", 1);
    int.set_u32("#size-cells", 0);
    let ip = int.child_or_insert("ethernet-phy@8");
    ip.set_u32("reg", 8);
    ip.set_u32("phandle", PH_INT_PHY);
}

fn blob(edit: impl FnOnce(&mut Tree)) -> Vec<u8> {
    m5_tree(|t| {
        add_eth(t);
        edit(t);
    })
}

fn layout(edit: impl FnOnce(&mut Tree)) -> Result<Layout, crate::drivers::meson_usb::Fail> {
    let b = blob(edit);
    let f = Fdt::new(&b).unwrap();
    let n = glue::find(&f).expect("ethernet node");
    glue::parse(&f, &n)
}

crate::ktest!(
    fn dwmac_node_parsed_from_an_m5_tree() {
        let l = layout(|_| {}).unwrap();
        assert_eq!(l.name, "ethernet@ff3f0000");
        assert_eq!((l.mac, l.glue), ((0xFF3F_0000, 0x1_0000), (0xFF63_4540, 8)));
        assert_eq!(l.irq.intid, 40, "SPI 8");
        assert_eq!(l.irq.trigger, vibe_fdt::Trigger::Level);
        let d = l.domain.unwrap();
        assert_eq!(
            (d.name, d.mem, d.mem_mask, d.mask),
            ("ETH", 0xFF63_C100, 0x0000_000C, 0)
        );
        assert_eq!(l.mux, Some((0xFF64_C000, 0xA4)));
        let p = l.pins.unwrap();
        assert_eq!(
            (p.gpio.0, p.mux.0, p.ds.0, p.pull_en.0),
            (0xFF63_4440, 0xFF63_46C0, 0xFF63_4740, 0xFF63_4520)
        );
        assert_eq!((p.irq.pin, p.irq.input, p.irq.mask), (14, 0xFF63_4478, 1 << 14));
        let r = l.reset.unwrap();
        assert!(r.open_drain && r.out.active_low);
        assert_eq!((r.out.regs.pin, r.out.regs.mux, r.out.regs.mux_shift), (15, 0xFF63_46DC, 28));
        assert_eq!(l.reset_delays_us, [0, 10_000, 1_000_000]);
        assert_eq!((l.phy_addr, l.phy_from_tree), (0, true));
        let dl = l.delays;
        assert_eq!(
            (dl.mode, dl.phy_tx, dl.phy_rx, dl.mac_tx_steps, dl.mac_rx_ps),
            ("rgmii-txid", true, false, 0, 0)
        );
        assert_eq!(l.tree_mac, Some((MAC_ADDR, "local-mac-address")));
        assert_eq!((l.dma_delta, l.dma_coherent), (0, false));
        // Every window the sequences touch is mapped.
        let w = l.windows();
        for want in [
            (0xFF3F_0000, 0x1_0000),
            (0xFF63_4540, 8),
            (0xFF63_C000, 0x400),
            (0xFF64_C000, 0xA4),
            (0xFF63_4440, 0x4C),
            (0xFF63_46C0, 0x40),
            (0xFF63_4740, 0x1C),
            (0xFF63_4520, 0x18),
        ] {
            assert!(w.contains(&want), "window {:x?}", want);
        }
    }
);

crate::ktest!(
    fn dwmac_node_variants() {
        // Not there, or disabled: not found (virt and the Pi have no such node).
        let b = m5_tree(|_| {});
        assert!(glue::find(&Fdt::new(&b).unwrap()).is_none());
        let b = blob(|t| t.node_mut(ETH).unwrap().set_str("status", "disabled"));
        assert!(glue::find(&Fdt::new(&b).unwrap()).is_none());
        // Linux's tree: no reset line, `mac-address` absent, the pins found through the pin
        // controller; plain `rgmii` makes the MAC add 2 ns on TX.
        let l = layout(|t| {
            let e = t.node_mut(ETH).unwrap();
            e.remove_prop("snps,reset-gpio");
            e.remove_prop("local-mac-address");
            e.set_str("phy-mode", "rgmii");
        })
        .unwrap();
        assert!(l.reset.is_none() && l.tree_mac.is_none() && l.pins.is_some());
        // No phy-handle: the address is found by scanning (not from the tree).
        let l2 = layout(|t| {
            t.node_mut(ETH).unwrap().remove_prop("phy-handle");
        })
        .unwrap();
        assert!(!l2.phy_from_tree);
        assert_eq!((l.delays.phy_tx, l.delays.mac_tx_steps), (false, 1));
        // rgmii-id: the PHY adds both delays, the MAC none (even with the properties).
        let l = layout(|t| {
            let e = t.node_mut(ETH).unwrap();
            e.set_str("phy-mode", "rgmii-id");
            e.set_u32("rx-internal-delay-ps", 800);
        })
        .unwrap();
        assert_eq!(
            (l.delays.phy_tx, l.delays.phy_rx, l.delays.mac_tx_steps, l.delays.mac_rx_ps),
            (true, true, 0, 0)
        );
        let l = layout(|t| t.node_mut(ETH).unwrap().set_u32("rx-internal-delay-ps", 800)).unwrap();
        assert_eq!(l.delays.mac_rx_ps, 800);
        // A multicast or wrong-length address is ignored.
        let l = layout(|t| {
            t.node_mut(ETH)
                .unwrap()
                .set_prop("local-mac-address", &[1, 2, 3, 4, 5, 6]);
        })
        .unwrap();
        assert!(l.tree_mac.is_none());
        // Refused: RMII, no phy-mode, a PHY on the internal bus, a missing glue reg.
        let e = |edit: fn(&mut Tree)| layout(edit).err().map(|f| f.step);
        assert_eq!(e(|t| t.node_mut(ETH).unwrap().set_str("phy-mode", "rmii")), Some("ethernet node"));
        assert_eq!(
            e(|t| {
                t.node_mut(ETH).unwrap().remove_prop("phy-mode");
            }),
            Some("ethernet node")
        );
        assert_eq!(
            e(|t| t.node_mut(ETH).unwrap().set_u32("phy-handle", PH_INT_PHY)),
            Some("ethernet node")
        );
        assert_eq!(
            e(|t| t
                .node_mut(ETH)
                .unwrap()
                .set_prop("reg", &reg(2, 2, &[(0xFF3F_0000, 0x1_0000)]))),
            Some("ethernet node")
        );
        // An unknown power domain id is refused rather than guessed.
        assert_eq!(
            e(|t| t
                .node_mut(ETH)
                .unwrap()
                .set_prop("power-domains", &cells(&[PH_PWRC, 7]))),
            Some("power domain")
        );
    }
);

/// What the hardware holds before the bring-up in the test: the ETH memory powered down,
/// FCLK_DIV2 on, PRG_ETH0 with stale bits, the multiplexer on the internal PHY, the pads on
/// other functions with pulls enabled, the reset line's pad pulled high.
const BEFORE: &[(u64, u32)] = &[
    (0xFF63_C100, 0x0000_000F),
    (0xFF63_C2A4, 1 << 24),
    (0xFF63_4540, 0x0000_2075),
    (0xFF63_4544, 0x1234_5678),
    (0xFF64_C088, 0x0000_0260),
    (0xFF63_46D8, 0x2222_2222),
    (0xFF63_46DC, 0x3333_3333),
    (0xFF63_4754, 0x5555_5555),
    (0xFF63_4530, 0xFFFF_FFFF),
    (0xFF63_4470, 0x0000_0000),
    (0xFF63_4474, 0xFFFF_FFFF),
    (0xFF63_4478, 1 << 15),
];

/// A.2 / A.13 items 1 to 6, every write and delay in order.
fn fact_sheet_sequence() -> Vec<Op> {
    use Op::{D, Gate, W};
    alloc::vec![
        // 1. ETH memory power domain: 20 us, MEM_PD0 bits 3:2 cleared, 20 us.
        D(20),
        W(0xFF63_C100, 0x0000_0003),
        D(20),
        // 2. Gates: HHI_GCLK_MPEG1 bit 3 (eth_core), HHI_GCLK_MPEG0 bit 4 (eth_phy).
        Gate(0x144, 3),
        Gate(0x140, 4),
        // 3. Glue: PRG_ETH0 = 0x1601 (whole word), PRG_ETH1 bits 19:16 = 0.
        W(0xFF63_4540, 0x0000_1601),
        W(0xFF63_4544, 0x1230_5678),
        // 4. MDIO multiplexer on the external bus.
        W(0xFF64_C088, 0),
        // 5. Pins: Z_0..7 function 1; Z_8..13 function 1, Z_14 GPIO (Z_15's nibble kept for
        // the reset line); drive code 3 on Z_0..13; pulls off on Z_0..13; Z_14 an input.
        W(0xFF63_46D8, 0x1111_1111),
        W(0xFF63_46DC, 0x3011_1111),
        W(0xFF63_4754, 0x5FFF_FFFF),
        W(0xFF63_4530, 0xFFFF_C000),
        W(0xFF63_4470, 0x0000_4000),
        // 6. PHY reset on Z_15 (active low, open drain): GPIO; released (input); asserted
        // (output low) for 10 ms; released; 1 ms; pad read back high; the rest of 1 s.
        W(0xFF63_46DC, 0x0011_1111),
        W(0xFF63_4470, 0x0000_C000),
        W(0xFF63_4474, 0xFFFF_7FFF),
        W(0xFF63_4470, 0x0000_4000),
        D(10_000),
        W(0xFF63_4470, 0x0000_C000),
        D(1000),
        D(999_000),
    ]
}

crate::ktest!(
    fn dwmac_glue_sequence_matches_the_fact_sheet() {
        let l = layout(|_| {}).unwrap();
        let mut io = Recorder::new(BEFORE);
        glue::power_and_clocks(&mut io, &l).unwrap();
        let rep = glue::platform(&mut io, &l).unwrap();
        let want = fact_sheet_sequence();
        for (i, (got, want)) in io.ops.iter().zip(&want).enumerate() {
            assert_eq!(got, want, "access {}", i);
        }
        assert_eq!(io.ops.len(), want.len());
        assert_eq!(rep.prg0, (0x2075, 0x1601));
        assert_eq!(rep.cntl2, Some((0x260, 0)));
        assert!(rep.reset_done && !rep.drove_high);
        // The checklist's end state.
        assert_eq!(io.value(0xFF63_46D8), 0x1111_1111);
        assert_eq!(io.value(0xFF63_46DC) & 0x00FF_FFFF, 0x0011_1111);
        assert_eq!(io.value(0xFF63_46DC) & 0xFF00_0000, 0);
        assert_eq!(io.value(0xFF63_4754) & 0x0FFF_FFFF, 0x0FFF_FFFF);
        assert_eq!(io.value(0xFF63_4530) & 0x3FFF, 0);
        // Powered already (as U-Boot leaves it): nothing written to MEM_PD0.
        let mut io = Recorder::new(&[(0xFF63_C100, 0)]);
        glue::power_and_clocks(&mut io, &l).unwrap();
        assert_eq!(io.ops, [Op::Gate(0x144, 3), Op::Gate(0x140, 4)]);
    }
);

crate::ktest!(
    fn dwmac_reset_line_without_pull_up_is_driven_high() {
        let l = layout(|_| {}).unwrap();
        // The released pad reads low: no pull-up, so the line is driven high instead.
        let mut io = Recorder::new(&[(0xFF63_4478, 0)]);
        let rep = glue::platform(&mut io, &l).unwrap();
        assert!(rep.drove_high);
        let i = io.ops.iter().position(|o| *o == Op::D(1000)).unwrap();
        assert_eq!(io.ops[i + 1], Op::W(0xFF63_4474, 1 << 15));
        assert_eq!(io.ops[i + 2], Op::W(0xFF63_4470, 1 << 14));
        assert_eq!(io.ops[i + 3], Op::D(999_000));
        // A push-pull line (no open-drain flag) is driven high, never released to an input.
        let l = layout(|t| {
            t.node_mut(ETH)
                .unwrap()
                .set_prop("snps,reset-gpio", &cells(&[PH_GPIO, 15, 1]))
        })
        .unwrap();
        let mut io = Recorder::new(&[]);
        let rep = glue::platform(&mut io, &l).unwrap();
        assert!(!rep.drove_high);
        let outs: Vec<u32> = io
            .ops
            .iter()
            .filter_map(|o| match *o {
                Op::W(0xFF63_4474, v) => Some(v & (1 << 15)),
                _ => None,
            })
            .collect();
        assert_eq!(outs, [1 << 15, 0, 1 << 15], "high, low, high");
        // Other flags on the reset line are refused.
        assert!(
            layout(|t| t
                .node_mut(ETH)
                .unwrap()
                .set_prop("snps,reset-gpio", &cells(&[PH_GPIO, 15, 8])))
            .is_err()
        );
    }
);

crate::ktest!(
    fn dwmac_program_matches_the_checklist() {
        use Op::W;
        let mut io = Recorder::new(&[]);
        let p = mac::Program {
            rx_list: 0x1234_0000,
            tx_list: 0x1234_0800,
            mac: MAC_ADDR,
            promiscuous: false,
            int_enable: dma::IE_DEFAULT & !dma::IE_TIE,
        };
        mac::program(&mut io, B, &p);
        assert_eq!(
            io.ops,
            [
                // A.13 12: bus mode, interrupts off.
                W(B + 0x1000, 0x0190_0800),
                W(B + 0x101C, 0),
                // 13: descriptor lists.
                W(B + 0x100C, 0x1234_0000),
                W(B + 0x1010, 0x1234_0800),
                // 14: MAC address 0 (AE | addr[5] << 8 | addr[4]; addr[3..0]).
                W(B + 0x40, 0x8000_4523),
                W(B + 0x44, 0x01CD_AB02),
                // 15: frame filter, MAC and MMC interrupt masks.
                W(B + 0x04, 0),
                W(B + 0x3C, 0x0000_020F),
                W(B + 0x10C, 0xFFFF_FFFF),
                W(B + 0x110, 0xFFFF_FFFF),
                W(B + 0x200, 0xFFFF_FFFF),
                // MAC configuration as Linux's core init (RE/TE off until the link).
                W(B + 0x00, 0x0061_8000),
                W(B + 0x18, 0),
                // 17: operation mode, stale status cleared, then SR, then ST.
                W(B + 0x1018, 0x0220_0004),
                W(B + 0x1014, 0x0001_FFFF),
                W(B + 0x1018, 0x0220_0006),
                W(B + 0x1018, 0x0220_2006),
                // Interrupts: NIE | AIE | FBE | UNE | RIE (TIE armed only when needed).
                W(B + 0x101C, 0x0001_A060),
            ]
        );
        let mut io = Recorder::new(&[]);
        mac::program(
            &mut io,
            B,
            &mac::Program {
                promiscuous: true,
                ..p
            },
        );
        assert!(io.ops.contains(&W(B + 0x04, 1)));
        // 16 / 18: the link applied: speed bits first with RE/TE off, then RE | TE.
        let mut io = Recorder::new(&[]);
        assert_eq!(mac::link_up(&mut io, B, Speed::M1000, true), 0x0061_080C);
        assert_eq!(io.ops, [W(B, 0x0061_0800), W(B, 0x0061_080C)]);
        let mut io = Recorder::new(&[]);
        mac::link_up(&mut io, B, Speed::M100, true);
        assert_eq!(io.ops, [W(B, 0x0061_C800), W(B, 0x0061_C80C)]);
        assert_eq!(mac::link_down(&mut io, B), 0x0061_C800);
    }
);

crate::ktest!(
    fn dwmac_dma_reset_is_bounded() {
        use Op::{D, W};
        // U-Boot left the network running: MAC RE/TE and PS, DMA SR/ST, both processes busy.
        let running = [
            (B + macreg::CONFIG as u64, 0x0061_880C),
            (B + dma::OP_MODE as u64, 0x0020_2002),
            (B + dma::BUS_MODE as u64, 0x0001_C800),
        ];
        let mut io = Recorder::new(&running);
        io.self_clearing.push((B + dma::BUS_MODE as u64, dma::BUS_SWR));
        let b = mac::stop_and_reset(&mut io, B).unwrap();
        assert!(b.stopped && b.reset_us == 0);
        assert_eq!(
            io.ops,
            [
                W(B + 0x101C, 0),
                W(B, 0x0061_0800),
                W(B + 0x1018, 0x0020_0000),
                W(B + 0x1000, 0x0001_C801),
            ]
        );
        // Processes that do not stop: bounded wait, the reset still tried.
        let mut io = Recorder::new(&[(B + dma::STATUS as u64, 3 << 17 | 6 << 20)]);
        io.self_clearing.push((B + dma::BUS_MODE as u64, dma::BUS_SWR));
        let b = mac::stop_and_reset(&mut io, B).unwrap();
        assert!(!b.stopped);
        let waits = io.ops.iter().filter(|o| **o == D(mac::STOP_STEP_US)).count();
        assert_eq!(waits as u32, mac::STOP_TRIES);
        // No RX clock: SWR never clears; the step fails after 200 ms of bounded waiting.
        let mut io = Recorder::new(&[]);
        let f = mac::stop_and_reset(&mut io, B).unwrap_err();
        assert_eq!(f.step, "dma reset");
        let waits = io.ops.iter().filter(|o| **o == D(mac::RESET_STEP_US)).count();
        assert_eq!(waits as u32, mac::RESET_TRIES);
        assert!(f.why.contains("SWR"), "{}", f.why);
    }
);

/// A GMAC whose MDIO reaches a paged PHY: a write of the GMII Address word with GB set does
/// the access at once (or never, `stuck`).
struct MdioSim {
    mem: Recorder,
    page: u16,
    regs: alloc::collections::BTreeMap<(u16, u8), u16>,
    words: Vec<(u32, u32)>,
    stuck: bool,
}

impl MdioSim {
    fn new() -> MdioSim {
        let mut regs = alloc::collections::BTreeMap::new();
        regs.insert((0, phy::PHYID1), 0x001C);
        regs.insert((0, phy::PHYID2), 0xC916);
        regs.insert((0, phy::BMCR), 0x1140);
        regs.insert((phy::PAGE_MII, phy::TXCR), 0x0009);
        regs.insert((phy::PAGE_MII, phy::RXCR), 0x0049);
        MdioSim {
            mem: Recorder::new(&[]),
            page: 0xA43,
            regs,
            words: Vec::new(),
            stuck: false,
        }
    }
    fn key(&self, reg: u8) -> (u16, u8) {
        (if reg < 0x10 { 0 } else { self.page }, reg)
    }
}

impl Io for MdioSim {
    fn read(&mut self, pa: u64) -> u32 {
        self.mem.read(pa)
    }
    fn write(&mut self, pa: u64, v: u32) {
        if pa != B + macreg::GMII_ADDR as u64 {
            self.mem.write(pa, v);
            return;
        }
        let data = self.mem.read(B + macreg::GMII_DATA as u64);
        self.words.push((v, data));
        if self.stuck {
            self.mem.write(pa, v);
            return;
        }
        let reg = ((v >> 6) & 0x1F) as u8;
        if v & macreg::GMII_WRITE != 0 {
            if reg == phy::PAGE {
                self.page = data as u16;
            } else {
                let k = self.key(reg);
                self.regs.insert(k, data as u16);
            }
        } else {
            let r = if reg == phy::PAGE {
                self.page
            } else {
                *self.regs.get(&self.key(reg)).unwrap_or(&0)
            };
            self.mem.write(B + macreg::GMII_DATA as u64, r as u32);
        }
        self.mem.write(pa, v & !macreg::GMII_BUSY);
    }
    fn delay_us(&mut self, us: u32) {
        self.mem.delay_us(us);
    }
    fn gate(&mut self, g: Gate) -> Result<bool, ClkError> {
        self.mem.gate(g)
    }
    fn fault(&self) -> Option<u64> {
        None
    }
    fn verbose(&self) -> bool {
        false
    }
}

crate::ktest!(
    fn dwmac_mdio_words_and_phy_setup() {
        let mut sim = MdioSim::new();
        let id = {
            let mut bus = Bus {
                io: &mut sim,
                base: B,
                phy: 0,
                cr: regs::CSR_RANGE_150_250,
                trace: false,
            };
            phy::identify(&mut bus).unwrap()
        };
        assert_eq!(id, phy::RTL8211F_ID);
        // A.9: page select first (write PHY 0 reg 31: 0x7D3, data 0), then reads of registers
        // 2 (0x91) and 3 (0xD1).
        assert_eq!(sim.words, [(0x7D3, 0), (0x91, 0), (0xD1, 0x001C)]);
        {
            let mut bus = Bus {
                io: &mut sim,
                base: B,
                phy: 0,
                cr: regs::CSR_RANGE_150_250,
                trace: false,
            };
            phy::apply(&mut bus, &phy::rtl8211f_setup(true, false)).unwrap();
        }
        assert_eq!(sim.regs[&(phy::PAGE_MII, phy::TXCR)], 0x0109);
        assert_eq!(sim.regs[&(phy::PAGE_MII, phy::RXCR)], 0x0041);
        assert_eq!(sim.regs[&(phy::PAGE_WOL, phy::WOL_REG)], 0);
        assert_eq!(sim.regs[&(0, phy::BMCR)], 0x1200);
        assert_eq!(sim.page, 0);
        // Every MDIO word carries CR = 4 and the busy bit.
        assert!(sim.words.iter().all(|&(w, _)| w & 0x3D == 0x11));
        // Busy never clears: the access fails within the bound, naming the register.
        let mut sim = MdioSim::new();
        sim.stuck = true;
        let mut bus = Bus {
            io: &mut sim,
            base: B,
            phy: 0,
            cr: 4,
            trace: false,
        };
        let f = bus.read(phy::BMSR).unwrap_err();
        assert_eq!(f.step, "mdio");
        assert!(f.why.contains("GMII Address"), "{}", f.why);
        let waits = sim
            .mem
            .ops
            .iter()
            .filter(|o| **o == Op::D(mac::MDIO_STEP_US))
            .count();
        assert_eq!(waits as u32, mac::MDIO_TRIES);
    }
);
