//! The Amlogic G12A/SM1 side of the Ethernet (`amlogic,meson-g12a-dwmac`): what the device
//! tree says ([`parse`]) and the platform bring-up in front of the MAC (`docs/bpi-m5-net-mmc.md`
//! A.2, whose step numbers the code cites): the ETH memory power domain, the clock gates, the
//! glue's PRG_ETH0/1, the MDIO multiplexer, the pins and the PHY's hardware reset.
//!
//! Every access goes through [`Io`] by physical address, so the self-tests record the sequence
//! and compare it with the fact sheet's checklist (A.13); addresses come from the device tree.

use alloc::format;
use alloc::string::String;

use vibe_fdt::{Fdt, IrqSpec, Node};
use vibe_gmac::regs::{self, PrgEth0, glue, mux};

use crate::drivers::meson_clk::{self, Gate};
use crate::drivers::meson_gpio::{self, PinName, PinRegs, ResetLine};
use crate::drivers::meson_pwrc::{self, Domain};
use crate::drivers::meson_usb::{Fail, Io, check, update};
use crate::dtb;

pub const COMPATIBLE: &str = "amlogic,meson-g12a-dwmac";
/// Any DesignWare MAC 3.70a node (a tree without the Amlogic compatible, for the record only:
/// the platform steps here are the Amlogic glue's).
pub const SNPS_COMPATIBLE: &str = "snps,dwmac-3.70a";
const MUX_COMPATIBLE: &str = "amlogic,g12a-mdio-mux";
/// The least GMAC `reg` size holding the MAC and DMA registers used.
const MIN_LEN: u64 = 0x1100;
/// HHI_FIX_PLL_CNTL1 (FCLK_DIV2's gate, bit 24), offset in the HHI block.
const HHI_FIX_PLL_CNTL1: u64 = 0x2A4;
const FCLK_DIV2_EN: u32 = 1 << 24;
/// Longest reset delay honoured from `snps,reset-delays-us`.
const MAX_RESET_DELAY_US: u32 = 2_000_000;
/// U-Boot's delays: released, asserted for 10 ms, then 1 s before the first MDIO access.
pub const DEFAULT_RESET_DELAYS_US: [u32; 3] = [0, 10_000, 1_000_000];
/// After releasing an open-drain reset line, how long before its pad is read back.
const RELEASE_CHECK_US: u32 = 1000;

// Bank Z (A.3): register index in the bank's regions; Z_0..Z_13 carry the MAC's RGMII and
// MDIO signals on function 1.
const ETH_PINS: u32 = 14;
const PIN_FUNCTION: u32 = 1;
/// Mux register 6 holds Z_0..Z_7, register 7 Z_8..Z_15.
const MUX_REG_Z0: u64 = 6;
const MUX_REG_Z8: u64 = 7;
/// Drive strength register 5, 2 bits per pin; code 3 = 4 mA.
const DS_REG_Z: u64 = 5;
const DS_CODE: u32 = 3;
/// Pull-enable register 4, one bit per pin.
const PULL_EN_REG_Z: u64 = 4;
/// The PHY's interrupt line, kept a GPIO input.
const PHY_IRQ_PIN: u32 = 14;

/// What the PHY and the MAC each add to the RGMII clocks, from `phy-mode` and the delay
/// properties (Linux `dwmac-meson8b` rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delays {
    pub mode: &'static str,
    /// The PHY adds 2 ns to the TX clock (`rgmii-id`, `rgmii-txid`).
    pub phy_tx: bool,
    /// The PHY adds 2 ns to the RX clock (`rgmii-id`, `rgmii-rxid`).
    pub phy_rx: bool,
    /// PRG_ETH0 TX delay in 2 ns steps.
    pub mac_tx_steps: u32,
    /// PRG_ETH1 RX delay in ps.
    pub mac_rx_ps: u32,
}

/// The bank Z regions the pins use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pins {
    pub gpio: (u64, u64),
    pub mux: (u64, u64),
    pub ds: (u64, u64),
    pub pull_en: (u64, u64),
    pub irq: PinRegs,
}

impl Pins {
    fn windows(&self) -> [(u64, u64); 4] {
        [self.gpio, self.mux, self.ds, self.pull_en]
    }
}

/// Where the MAC address comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacSource {
    /// `mac-address` or `local-mac-address` in the node (U-Boot writes the latter).
    Tree(&'static str),
    /// MAC address 0 as the firmware programmed it (read before the DMA reset clears it).
    Registers,
    /// Generated: locally administered, from the kernel's randomness.
    Random,
}

/// Everything the bring-up touches, from the device tree.
pub struct Layout {
    pub name: String,
    /// GMAC registers (MAC at +0, DMA at +0x1000).
    pub mac: (u64, u64),
    /// PRG_ETH0/1.
    pub glue: (u64, u64),
    pub irq: IrqSpec,
    pub domain: Option<Domain>,
    /// The MDIO multiplexer's block.
    pub mux: Option<(u64, u64)>,
    pub pins: Option<Pins>,
    pub reset: Option<ResetLine>,
    pub reset_delays_us: [u32; 3],
    pub phy_addr: u8,
    /// The PHY's address came from `phy-handle` (else 0 was assumed).
    pub phy_from_tree: bool,
    pub delays: Delays,
    pub tree_mac: Option<([u8; 6], &'static str)>,
    pub dma_delta: u64,
    pub dma_coherent: bool,
}

impl Layout {
    /// The register blocks to map before the bring-up starts.
    pub fn windows(&self) -> alloc::vec::Vec<(u64, u64)> {
        let mut w = alloc::vec::Vec::new();
        w.push(self.mac);
        w.push(self.glue);
        if let Some(d) = &self.domain {
            w.extend_from_slice(&d.windows);
        }
        if let Some(m) = self.mux {
            w.push(m);
        }
        if let Some(p) = &self.pins {
            w.extend_from_slice(&p.windows());
        }
        w
    }

    /// The HHI block (from the power domain), for the FCLK_DIV2 check.
    fn hhi(&self) -> Option<(u64, u64)> {
        self.domain.as_ref().map(|d| d.windows[1])
    }
}

/// The available Amlogic DWMAC node, if any.
pub fn find<'a>(fdt: &'a Fdt<'a>) -> Option<Node<'a>> {
    fdt.find_available(COMPATIBLE).next()
}

fn mac_prop(node: &Node<'_>) -> Option<([u8; 6], &'static str)> {
    for name in ["mac-address", "local-mac-address"] {
        if let Some(v) = node.prop(name)
            && let Ok(a) = <[u8; 6]>::try_from(v)
            && regs::usable_mac(&a)
        {
            return Some((a, name));
        }
    }
    None
}

fn delays(node: &Node<'_>) -> Result<Delays, Fail> {
    let mode = node.prop_str("phy-mode").or(node.prop_str("phy-connection-type"));
    let (mode, phy_tx, phy_rx): (&'static str, bool, bool) = match mode {
        Some("rgmii") => ("rgmii", false, false),
        Some("rgmii-id") => ("rgmii-id", true, true),
        Some("rgmii-txid") => ("rgmii-txid", true, false),
        Some("rgmii-rxid") => ("rgmii-rxid", false, true),
        Some(other) => {
            return Err(Fail::new(
                "ethernet node",
                format!("phy-mode \"{}\" is not RGMII (only RGMII is supported)", other),
            ));
        }
        None => return Err(Fail::new("ethernet node", "no phy-mode")),
    };
    // MAC-side TX delay only when the PHY adds none (default 2 ns, `amlogic,tx-delay-ns`).
    let mac_tx_steps = if phy_tx {
        0
    } else {
        node.prop_u32("amlogic,tx-delay-ns").unwrap_or(2).min(6) / 2
    };
    let mac_rx_ps = if phy_rx {
        0
    } else {
        node.prop_u32("rx-internal-delay-ps")
            .or(node.prop_u32("amlogic,rx-delay-ns").map(|n| n.saturating_mul(1000)))
            .unwrap_or(0)
            .min(3000)
    };
    Ok(Delays {
        mode,
        phy_tx,
        phy_rx,
        mac_tx_steps,
        mac_rx_ps,
    })
}

/// The PHY's address from `phy-handle`, refusing one on the multiplexer's internal bus.
fn phy_address<'a>(fdt: &'a Fdt<'a>, node: &Node<'a>) -> Result<(u8, bool), Fail> {
    let Some(ph) = node.prop_u32("phy-handle") else {
        return Ok((0, false));
    };
    let phy = fdt
        .find_phandle(ph)
        .ok_or_else(|| Fail::new("ethernet node", "phy-handle names no node"))?;
    let addr = phy
        .prop_u32("reg")
        .filter(|&a| a < 32)
        .ok_or_else(|| Fail::new("ethernet node", "the PHY node has no usable reg"))?;
    if let Some(bus) = fdt.parent_of(&phy)
        && fdt
            .parent_of(&bus)
            .is_some_and(|m| m.is_compatible(MUX_COMPATIBLE))
        && bus.prop_u32("reg") != Some(0)
    {
        return Err(Fail::new(
            "ethernet node",
            format!(
                "the PHY ({}) is on the multiplexer's internal bus: not supported",
                phy.name()
            ),
        ));
    }
    Ok((addr as u8, true))
}

/// The bank holding the pins: the reset line's controller, else the peripherals pin
/// controller's GPIO bank.
fn pins<'a>(fdt: &'a Fdt<'a>, reset: Option<&Node<'a>>) -> Result<Option<Pins>, Fail> {
    let bank = match reset {
        Some(b) => Some(*b),
        None => fdt
            .find_available(meson_gpio::PINCTRL_COMPATIBLE)
            .next()
            .and_then(|p| p.children().find(|c| c.prop("gpio-controller").is_some())),
    };
    let Some(bank) = bank else {
        return Ok(None);
    };
    let mut r = [None; 4];
    if fdt.translate_reg(&bank).count() != bank.reg().count() {
        return Err(Fail::new("pins", "the GPIO bank's reg does not translate"));
    }
    for (name, w) in bank.prop_strs("reg-names").zip(fdt.translate_reg(&bank)) {
        let i = match name {
            "gpio" => 0,
            "mux" => 1,
            "ds" => 2,
            "pull-enable" => 3,
            _ => continue,
        };
        r[i] = Some(w);
    }
    let need = |i: usize, name: &str, last_reg: u64| {
        r[i].filter(|w| 4 * last_reg + 4 <= w.1).ok_or_else(|| {
            Fail::new(
                "pins",
                format!("the GPIO bank has no usable \"{}\" region", name),
            )
        })
    };
    let gpio = need(0, "gpio", 14)?;
    let mux = need(1, "mux", MUX_REG_Z8)?;
    let ds = need(2, "ds", DS_REG_Z)?;
    let pull_en = need(3, "pull-enable", PULL_EN_REG_Z)?;
    let irq = meson_gpio::pin_regs(gpio, mux, PHY_IRQ_PIN)
        .map_err(|e| Fail::new("pins", format!("GPIOZ_14: {:?}", e)))?;
    Ok(Some(Pins {
        gpio,
        mux,
        ds,
        pull_en,
        irq,
    }))
}

/// Reads the `ethmac` node and everything it names.
pub fn parse<'a>(fdt: &'a Fdt<'a>, node: &Node<'a>) -> Result<Layout, Fail> {
    let mut reg = fdt.translate_reg(node);
    let mac = reg
        .next()
        .ok_or_else(|| Fail::new("ethernet node", "no translatable reg"))?;
    let glue_w = reg
        .next()
        .ok_or_else(|| Fail::new("ethernet node", "no second reg (PRG_ETH glue)"))?;
    if mac.1 < MIN_LEN || glue_w.1 < glue::LEN as u64 {
        return Err(Fail::new(
            "ethernet node",
            format!("reg too small ({:#x} / {:#x})", mac.1, glue_w.1),
        ));
    }
    let irq = dtb::irq_spec(fdt, node, 0)
        .ok_or_else(|| Fail::new("ethernet node", "no decodable interrupt"))?;
    let domain = match node.prop("power-domains") {
        None => None,
        Some(_) => Some(
            meson_pwrc::resolve(fdt, node)
                .map_err(|e| Fail::new("power domain", format!("{:?}", e)))?,
        ),
    };
    let mux = match fdt.find_available(MUX_COMPATIBLE).next() {
        None => None,
        Some(m) => {
            let w = fdt
                .translate_reg(&m)
                .next()
                .filter(|w| w.1 >= mux::LEN as u64)
                .ok_or_else(|| Fail::new("mdio mux", "no usable reg"))?;
            Some(w)
        }
    };
    let reset = meson_gpio::reset_line(fdt, node, "snps,reset-gpio")
        .map_err(|e| Fail::new("phy reset gpio", format!("{:?}", e)))?;
    let reset_bank = match node.prop("snps,reset-gpio") {
        Some(_) => crate::drivers::meson_usb::phandle_args(
            fdt,
            node,
            "snps,reset-gpio",
            "#gpio-cells",
            0,
        )
        .ok()
        .map(|s| s.node),
        None => None,
    };
    let reset = reset.map(|mut r| {
        // The PHY's reset input is active low; the property says so where the flag may not.
        if node.prop("snps,reset-active-low").is_some() {
            r.out.active_low = true;
        }
        r
    });
    let mut reset_delays_us = DEFAULT_RESET_DELAYS_US;
    if let Some(v) = node.prop("snps,reset-delays-us")
        && v.len() == 12
    {
        for (i, d) in reset_delays_us.iter_mut().enumerate() {
            let b = &v[4 * i..4 * i + 4];
            *d = u32::from_be_bytes([b[0], b[1], b[2], b[3]]).min(MAX_RESET_DELAY_US);
        }
    }
    let (phy_addr, phy_from_tree) = phy_address(fdt, node)?;
    let dma_delta = dtb::dma_address(fdt, node, 0)
        .ok_or_else(|| Fail::new("ethernet node", "no DMA address translation"))?;
    Ok(Layout {
        name: String::from(node.name()),
        mac,
        glue: glue_w,
        irq,
        domain,
        mux,
        pins: pins(fdt, reset_bank.as_ref())?,
        reset,
        reset_delays_us,
        phy_addr,
        phy_from_tree,
        delays: delays(node)?,
        tree_mac: mac_prop(node),
        dma_delta,
        dma_coherent: node.prop("dma-coherent").is_some(),
    })
}

/// `info!` when the [`Io`] is the hardware.
macro_rules! note {
    ($io:expr, $($arg:tt)*) => {
        if $io.verbose() {
            $crate::info!($($arg)*)
        }
    };
}

fn gate(io: &mut dyn Io, g: Gate, name: &str, reg: &str, bit: u32) -> Result<(), Fail> {
    let was_on = io
        .gate(g)
        .map_err(|e| Fail::new("clock gate", format!("{}: {:?}", name, e)))?;
    note!(
        io,
        "meson-clk: {} gate ({} bit {}) was {}",
        name,
        reg,
        bit,
        if was_on { "on" } else { "off, enabled" }
    );
    Ok(())
}

/// A.2 steps 1 and 2: the ETH memory power domain and the clock gates. Run before any MAC
/// register is read.
pub fn power_and_clocks(io: &mut dyn Io, l: &Layout) -> Result<(), Fail> {
    if let Some(d) = &l.domain {
        let (before, after) = d
            .power_on(io)
            .map_err(|e| Fail::new("power domain", format!("{:?}", e)))?;
        if before == after {
            note!(
                io,
                "meson-pwrc: {} domain ({}) was on (MEM_PD0 {:#010x}), left as is",
                d.name,
                d.id,
                before.mem
            );
        } else {
            note!(
                io,
                "meson-pwrc: {} domain ({}) was off (MEM_PD0 {:#010x}), now on (MEM_PD0 {:#010x})",
                d.name,
                d.id,
                before.mem,
                after.mem
            );
        }
        check(io, "power domain")?;
    } else {
        note!(io, "dwmac: no power-domains in the node: none switched");
    }
    gate(io, meson_clk::ETH, "ETH", "HHI_GCLK_MPEG1", 3)?;
    gate(io, meson_clk::ETH_PHY, "ETH_PHY", "HHI_GCLK_MPEG0", 4)?;
    if let Some(hhi) = l.hhi()
        && hhi.1 >= HHI_FIX_PLL_CNTL1 + 4
    {
        let v = io.read(hhi.0 + HHI_FIX_PLL_CNTL1);
        if v & FCLK_DIV2_EN != 0 {
            note!(
                io,
                "meson-clk: FCLK_DIV2 on (HHI_FIX_PLL_CNTL1 {:#010x})",
                v
            );
        } else if io.verbose() {
            crate::warn!(
                "meson-clk: FCLK_DIV2 reads OFF (HHI_FIX_PLL_CNTL1 {:#010x}): no 125 MHz RGMII TX clock; nothing will be sent",
                v
            );
        }
    }
    check(io, "clock gates")
}

/// What [`platform`] found, for the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub prg0: (u32, u32),
    pub prg1: (u32, u32),
    pub cntl2: Option<(u32, u32)>,
    pub pll: u32,
    /// The reset line read low after being released as open drain (no pull-up): driven high.
    pub drove_high: bool,
    pub reset_done: bool,
}

/// A.2 steps 4 to 8: PRG_ETH0/1, the multiplexer on the external bus, the pins, the PHY's
/// hardware reset (with its full wait before the first MDIO access).
pub fn platform(io: &mut dyn Io, l: &Layout) -> Result<Report, Fail> {
    let mut rep = Report::default();
    // Step 4: PRG_ETH0, the whole word (neither Linux's RMW nor U-Boot's OR keeps stale bits).
    let g0 = l.glue.0 + glue::PRG_ETH0 as u64;
    let g1 = l.glue.0 + glue::PRG_ETH1 as u64;
    let before0 = io.read(g0);
    io.write(g0, regs::prg_eth0_rgmii(l.delays.mac_tx_steps));
    rep.prg0 = (before0, io.read(g0));
    // Step 5: PRG_ETH1 RX delay.
    let before1 = io.read(g1);
    io.write(g1, regs::prg_eth1(before1, l.delays.mac_rx_ps));
    rep.prg1 = (before1, io.read(g1));
    check(io, "glue")?;
    let p0 = PrgEth0(rep.prg0.1);
    note!(
        io,
        "dwmac: PRG_ETH0 {:#010x} -> {:#010x} ({}, MAC TX delay {} ps, 250 MHz clock from {} / {}, TX clock {}, PHY reference clock {}{}), PRG_ETH1 {:#010x} -> {:#010x} (MAC RX delay {} ps)",
        rep.prg0.0,
        rep.prg0.1,
        p0.mode_name(),
        p0.tx_delay_ps(),
        if p0.mpll2() { "MPLL2" } else { "FCLK_DIV2" },
        p0.divider(),
        if p0.tx_clk_en() { "on" } else { "OFF" },
        if p0.ref_clk_en() { "on" } else { "OFF" },
        if p0.adj() { ", RX re-timing ON" } else { "" },
        rep.prg1.0,
        rep.prg1.1,
        regs::prg_eth1_rx_delay_ps(rep.prg1.1)
    );
    // Step 6: the multiplexer to the external bus (the internal PHY's PLL is left as found).
    if let Some((m, _)) = l.mux {
        let c2 = m + mux::ETH_PHY_CNTL2 as u64;
        let before = io.read(c2);
        io.write(c2, mux::CNTL2_EXTERNAL);
        rep.cntl2 = Some((before, io.read(c2)));
        rep.pll = io.read(m + mux::ETH_PLL_CTL0 as u64);
        check(io, "mdio mux")?;
        note!(
            io,
            "dwmac: MDIO mux ETH_PHY_CNTL2 {:#010x} -> {:#010x} (external bus{}), ETH_PLL_CTL0 {:#010x} (internal PHY PLL {}, left as is)",
            before,
            rep.cntl2.map_or(0, |c| c.1),
            if rep.cntl2.is_some_and(|c| c.1 != 0) {
                ": DID NOT READ BACK 0"
            } else {
                ""
            },
            rep.pll,
            if rep.pll & mux::PLL_EN != 0 {
                "running"
            } else {
                "off"
            }
        );
    } else {
        note!(io, "dwmac: no amlogic,g12a-mdio-mux in the tree: MDIO goes straight to the MAC");
    }
    // Step 7: the pins.
    if let Some(p) = &l.pins {
        let m0 = p.mux.0 + 4 * MUX_REG_Z0;
        let m1 = p.mux.0 + 4 * MUX_REG_Z8;
        let ds = p.ds.0 + 4 * DS_REG_Z;
        let pe = p.pull_en.0 + 4 * PULL_EN_REG_Z;
        let func = |n: u32| (0..n).fold(0u32, |v, i| v | PIN_FUNCTION << (4 * i));
        // Z_0..Z_7 function 1; Z_8..Z_13 function 1 and Z_14 GPIO (Z_15: the reset line's).
        update(io, m0, 0xFFFF_FFFF, func(8));
        update(io, m1, 0x0FFF_FFFF, func(ETH_PINS - 8));
        let ds_mask = (1u32 << (2 * ETH_PINS)) - 1;
        let ds_val = (0..ETH_PINS).fold(0u32, |v, i| v | DS_CODE << (2 * i));
        update(io, ds, ds_mask, ds_val);
        update(io, pe, (1 << ETH_PINS) - 1, 0);
        update(io, p.irq.dir, 0, p.irq.mask);
        check(io, "pins")?;
        let level = io.read(p.irq.input) & p.irq.mask != 0;
        let (a, b, c, d) = (io.read(m0), io.read(m1), io.read(ds), io.read(pe));
        note!(
            io,
            "dwmac: pins GPIOZ_0..13 on function 1 (mux {:#010x} {:#010x}, drive {:#010x}, pull-enable {:#010x}); {} input (PHY interrupt line, reads {})",
            a,
            b,
            c,
            d,
            PinName(PHY_IRQ_PIN),
            if level { "high" } else { "low: interrupt pending" }
        );
    } else {
        note!(io, "dwmac: no GPIO bank found: pins left as the firmware set them");
    }
    // Step 8: the PHY's reset.
    if let Some(r) = &l.reset {
        let [d0, d1, d2] = l.reset_delays_us;
        r.take(io);
        r.set(io, false);
        if d0 > 0 {
            io.delay_us(d0);
        }
        r.set(io, true);
        if d1 > 0 {
            io.delay_us(d1);
        }
        r.set(io, false);
        let first = d2.min(RELEASE_CHECK_US);
        if first > 0 {
            io.delay_us(first);
        }
        // An active-low open-drain line is released to an input: the pull-up must take it
        // high. If the pad reads low there is no pull-up (unverified on this board): drive it.
        let st = r.out.read_back(io);
        if r.open_drain && r.out.active_low && !st.level_high {
            r.drive_high(io);
            rep.drove_high = true;
        }
        if d2 > first {
            io.delay_us(d2 - first);
        }
        check(io, "phy reset")?;
        rep.reset_done = true;
        let st = r.out.read_back(io);
        note!(
            io,
            "dwmac: PHY reset on {} (active {}, {}): {} us released, {} us asserted, released, {} us before MDIO{}; {}",
            PinName(r.out.regs.pin),
            if r.out.active_low { "low" } else { "high" },
            if r.open_drain {
                "open drain"
            } else {
                "push-pull"
            },
            d0,
            d1,
            d2,
            if rep.drove_high {
                "; the released line read LOW (no pull-up?): now driven high"
            } else {
                ""
            },
            st
        );
    } else {
        note!(
            io,
            "dwmac: no snps,reset-gpio in the node: no hardware PHY reset (a BMCR soft reset instead)"
        );
    }
    Ok(rep)
}
