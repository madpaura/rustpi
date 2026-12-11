//! Amlogic G12A/SM1 USB glue (`amlogic,meson-g12a-usb-ctrl`, 0xFFE0_9000 on the Banana Pi
//! BPI-M5 / M2 Pro) and its two USB2 PHYs (`amlogic,g12a-usb2-phy`), brought up for a USB
//! 2.0-only xHCI host: everything Linux's `dwc3-meson-g12a.c`, `phy-meson-g12a-usb2.c`,
//! `meson-ee-pwrc.c` and the hub's fixed regulator do before the DWC3 core probes. The DWC3 core
//! and the stage entry point are [`super::dwc3`]; the specification is `docs/bpi-m5-usb.md`
//! (section 2.3, whose step numbers the code below cites).
//!
//! What it does, in Linux's order: the USB power domain on ([`super::meson_pwrc`]), the glue's
//! clock gate ([`super::meson_clk::USB`]), the reset lines released ([`super::meson_reset`]) and
//! `RESET_USB` pulsed, both U2P ports forced to host (never following the ID pin; the glue's
//! interrupt is never requested), the glue's FLADJ and ID filter, the OTG port routed to the
//! host, each USB2 PHY's PLL and tuning written exactly as Linux writes them, then the hub on
//! PHY1: its power (the PHY's `phy-supply`, a `regulator-fixed` on a GPIO) and a clean reset
//! pulse on its `gpio-hog` reset line ([`super::meson_gpio`]). The USB3 PHY and the PCIe PLL are
//! left alone (USB 2.0 speeds only: the glue's SuperSpeed setup is skipped, as Linux does when
//! no USB3 PHY is listed).
//!
//! # How it is checked without the hardware
//!
//! Every register access of the bring-up goes through [`Io`], by physical address. On the
//! board that is [`Windows`] (the blocks the device tree names, mapped once); in the
//! self-tests it is a recorder, and the recorded writes and delays are compared, step by step,
//! with the fact sheet's list for a device tree shaped like the M5's. The addresses themselves
//! come from the device tree ([`Fdt::translate_reg`]), never from constants.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use vibe_fdt::{Fdt, Node};

use crate::drivers::meson_clk::{self, ClkError, Gate};
use crate::drivers::meson_gpio::{self, Hog, Supply};
use crate::drivers::meson_pwrc::{self, Domain};
use crate::drivers::meson_reset::{self, Line};
use crate::mm;
use crate::mm::mmio::MmioRegion;
use crate::time::Instant;

// ---------------------------------------------------------------------------------------------
// Register access shared by the Amlogic bring-up drivers.

/// Register access by physical address. The bring-up sequences are written against this so
/// that the self-tests can record them; on the board it is [`Windows`].
pub trait Io {
    fn read(&mut self, pa: u64) -> u32;
    fn write(&mut self, pa: u64, v: u32);
    /// Sleeps (thread context; never a busy wait).
    fn delay_us(&mut self, us: u32);
    /// Sets a clock gate; whether it was already on.
    fn gate(&mut self, g: Gate) -> Result<bool, ClkError>;
    /// The first address accessed outside every mapped window (such reads give 0, such writes
    /// are dropped): a layout bug, checked after each step.
    fn fault(&self) -> Option<u64>;
    /// Whether to log what is read back (the hardware: yes; the recorder: no).
    fn verbose(&self) -> bool;
}

/// Read-modify-write: clears `clear`, sets `set`, writes (always, even when unchanged: the
/// registers touched here have no write side effects, and a fixed sequence is checkable).
/// Returns the value written.
pub fn update(io: &mut dyn Io, pa: u64, clear: u32, set: u32) -> u32 {
    let v = (io.read(pa) & !clear) | set;
    io.write(pa, v);
    v
}

/// `info!` when the [`Io`] is the hardware.
macro_rules! note {
    ($io:expr, $($arg:tt)*) => {
        if $io.verbose() {
            $crate::info!($($arg)*)
        }
    };
}

/// The mapped register blocks, looked up by physical address.
pub struct Windows {
    list: Vec<(u64, MmioRegion)>,
    fault: Option<u64>,
}

impl Windows {
    pub fn new() -> Windows {
        Windows {
            list: Vec::new(),
            fault: None,
        }
    }

    /// Maps `[pa, pa + len)` (once: a range inside an already mapped window reuses it).
    pub fn map(&mut self, pa: u64, len: u64) -> Result<MmioRegion, Fail> {
        if let Some(r) = self.list.iter().find_map(|&(base, r)| {
            let off = pa.checked_sub(base)?;
            (off.checked_add(len)? <= r.len() as u64)
                .then(|| r.subregion(off as usize, len as usize))
        }) {
            return Ok(r);
        }
        let r = mm::ioremap(pa as usize, len as usize)
            .map_err(|_| Fail::new("map", format!("cannot map {:#x} (+{:#x})", pa, len)))?;
        self.list.push((pa, r));
        Ok(r)
    }

    fn at(&self, pa: u64) -> Option<(MmioRegion, usize)> {
        self.list.iter().find_map(|&(base, r)| {
            let off = pa.checked_sub(base)? as usize;
            (off.checked_add(4)? <= r.len() && off.is_multiple_of(4)).then_some((r, off))
        })
    }
}

impl Io for Windows {
    fn read(&mut self, pa: u64) -> u32 {
        match self.at(pa) {
            Some((r, off)) => r.read32(off),
            None => {
                self.fault.get_or_insert(pa);
                0
            }
        }
    }

    fn write(&mut self, pa: u64, v: u32) {
        match self.at(pa) {
            Some((r, off)) => r.write32(off, v),
            None => {
                self.fault.get_or_insert(pa);
            }
        }
    }

    fn delay_us(&mut self, us: u32) {
        crate::sched::sleep(Duration::from_micros(us as u64));
    }

    fn gate(&mut self, g: Gate) -> Result<bool, ClkError> {
        meson_clk::enable(g)
    }

    fn fault(&self) -> Option<u64> {
        self.fault
    }

    fn verbose(&self) -> bool {
        true
    }
}

/// Why the bring-up stopped: the step (as the boot log names it) and what was found.
#[derive(Debug)]
pub struct Fail {
    pub step: &'static str,
    pub why: String,
}

impl Fail {
    pub fn new(step: &'static str, why: impl fmt::Display) -> Fail {
        Fail {
            step,
            why: format!("{}", why),
        }
    }
}

/// Fails `step` if an access of it fell outside the mapped windows.
pub fn check(io: &dyn Io, step: &'static str) -> Result<(), Fail> {
    match io.fault() {
        Some(pa) => Err(Fail::new(
            step,
            format!("access to {:#x} outside the mapped blocks", pa),
        )),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// Device tree specifiers shared by the Amlogic drivers.

/// One `<&phandle arg...>` entry of a property like `resets`, `phys` or `power-domains`.
#[derive(Clone, Copy, Debug)]
pub struct Spec<'a> {
    /// The node the phandle names (the provider).
    pub node: Node<'a>,
    cells: [u32; 4],
    len: usize,
}

impl Spec<'_> {
    pub fn cells(&self) -> &[u32] {
        &self.cells[..self.len]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecError {
    /// The property is absent, or has fewer entries than asked for.
    Missing,
    /// The property ends inside an entry.
    Truncated,
    /// No node has this phandle.
    UnknownPhandle(u32),
    /// The provider has no cell count property.
    NoCellCount,
    /// The provider declares more argument cells than any binding used here (4).
    TooManyCells(u32),
}

fn cell(v: &[u8], i: usize) -> Option<u32> {
    let b = v.get(4 * i..4 * i + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// The `index`th entry of `prop` on `node`: a phandle followed by as many cells as the
/// provider's `cells_prop` (`#reset-cells`, `#phy-cells`...) says.
pub fn phandle_args<'a>(
    fdt: &'a Fdt<'a>,
    node: &Node<'a>,
    prop: &str,
    cells_prop: &str,
    index: usize,
) -> Result<Spec<'a>, SpecError> {
    let v = node.prop(prop).ok_or(SpecError::Missing)?;
    let total = v.len() / 4;
    if v.len() % 4 != 0 {
        return Err(SpecError::Truncated);
    }
    let mut i = 0;
    let mut entry = 0;
    while i < total {
        let ph = cell(v, i).ok_or(SpecError::Truncated)?;
        let provider = fdt.find_phandle(ph).ok_or(SpecError::UnknownPhandle(ph))?;
        let n = provider
            .prop_u32(cells_prop)
            .ok_or(SpecError::NoCellCount)?;
        if n > 4 {
            return Err(SpecError::TooManyCells(n));
        }
        let n = n as usize;
        if i + 1 + n > total {
            return Err(SpecError::Truncated);
        }
        if entry == index {
            let mut cells = [0u32; 4];
            for (k, c) in cells.iter_mut().enumerate().take(n) {
                *c = cell(v, i + 1 + k).ok_or(SpecError::Truncated)?;
            }
            return Ok(Spec {
                node: provider,
                cells,
                len: n,
            });
        }
        i += 1 + n;
        entry += 1;
    }
    Err(SpecError::Missing)
}

// ---------------------------------------------------------------------------------------------
// The glue and its USB2 PHYs.

pub const COMPATIBLE: &str = "amlogic,meson-g12a-usb-ctrl";
const PHY_COMPATIBLE: &str = "amlogic,g12a-usb2-phy";
/// The hub's reset line: the `gpio-hog` with this `line-name` or node name.
const HUB_RESET_NAMES: &[&str] = &["usb-hub-reset", "usb-hub-hog"];
/// How long the hub's reset is held (Banana Pi's own kernel: 100 ms; the VL817 needs 10 us).
pub const HUB_RESET_US: u32 = 100_000;

/// Glue register block: one U2P block per USB2 port, then USB_R0..R5.
const GLUE_LEN: u64 = 0xA0;
const U2P_STRIDE: u64 = 0x20;
const U2P_R0: u64 = 0x0;
const U2P_R1: u64 = 0x4;
const U2P_R0_HOST_DEVICE: u32 = 1 << 0;
const U2P_R0_POWER_ON_RESET: u32 = 1 << 3;
const U2P_R0_ID_PULLUP: u32 = 1 << 4;
const U2P_R0_DRV_VBUS: u32 = 1 << 5;
const USB_R0: u64 = 0x80;
const USB_R1: u64 = 0x84;
const USB_R4: u64 = 0x90;
const USB_R5: u64 = 0x94;
const USB_R0_U2D_ACT: u32 = 1 << 31;
const USB_R1_FLADJ_SHIFT: u32 = 19;
const USB_R1_FLADJ_MASK: u32 = 0x3F << USB_R1_FLADJ_SHIFT;
const USB_R1_FLADJ: u32 = 0x20;
const USB_R4_P21_SLEEP_M0: u32 = 1 << 1;
const USB_R5_ID_DIG_EN_0: u32 = 1 << 4;
const USB_R5_ID_DIG_EN_1: u32 = 1 << 5;
const USB_R5_ID_DIG_TH_MASK: u32 = 0xFF << 8;
/// The glue's port on the OTG-capable PHY (Linux `USB2_OTG_PHY`): PHY1, the hub's port.
const OTG_PORT: u32 = 1;

// USB2 PHY registers (offsets in the PHY's block) and the values Linux writes (fact sheet step
// 11). Built from the fields, checked against the fact sheet's literals.
const PHY_LEN: u64 = 0x58;
const PHY_R3: u64 = 0x0C;
const PHY_R4: u64 = 0x10;
const PHY_R13: u64 = 0x34;
const PHY_R14: u64 = 0x38;
const PHY_R16: u64 = 0x40;
const PHY_R17: u64 = 0x44;
const PHY_R18: u64 = 0x48;
const PHY_R20: u64 = 0x50;
const PHY_R21: u64 = 0x54;
const R21_OTG_ACA_EN: u32 = 1 << 2;
/// MPLL_M 20, MPLL_N 1 (24 MHz x 20 = 480 MHz), LOAD, LOCK_LONG 1, FAST_LOCK, EN, RESET.
const R16_RESET: u32 = 20 | 1 << 10 | 1 << 22 | 1 << 24 | 1 << 27 | 1 << 28 | 1 << 29;
const R16_RUN: u32 = R16_RESET & !(1 << 29);
/// LAMBDA1 7, LAMBDA0 7, FILTER_PVT2 2, FILTER_PVT1 9.
const R17: u32 = 7 << 17 | 7 << 20 | 2 << 24 | 9 << 28;
/// LKW_SEL 1, LK_W 9, LK_S 0x27, PFD_GAIN 1, ROU 7, DATA_SEL 3, BIAS_ADJ 1, ALPHA 3, ADJ_LDO 1,
/// ACG_RANGE.
const R18: u32 =
    1 | 9 << 2 | 0x27 << 6 | 1 << 14 | 7 << 16 | 3 << 19 | 1 << 22 | 3 << 26 | 1 << 29 | 1 << 31;
/// VBUS_TRIM 4, VBUSDET_EN, DMON_SEL 15, EDGE_DRV_EN, EDGE_DRV_TRIM 3.
const R20: u32 = 4 << 1 | 1 << 4 | 15 << 9 | 1 << 13 | 3 << 14;
/// CALIB_CODE 0x0F x3, TEST_BYPASS_MODE_EN.
const R4: u32 = 0x0F | 0x0F << 8 | 0x0F << 16 | 1 << 27;
/// HSDIC_REF 1, DISC_THRESH 3.
const R3: u32 = 1 << 2 | 3 << 4;
const R14: u32 = 0;
/// UPDATE_PMA_SIGNALS, MIN_COUNT_FOR_SYNC_DET 7.
const R13: u32 = 1 << 15 | 7 << 16;
const _: () = assert!(R16_RESET == 0x3940_0414 && R16_RUN == 0x1940_0414);
const _: () = assert!(R17 == 0x927E_0000 && R18 == 0xAC5F_49E5 && R20 == 0x0000_FE18);
const _: () = assert!(R4 == 0x080F_0F0F && R3 == 0x34 && R13 == 0x0007_8000);
/// Wait after a PHY's reset pulse (Linux `RESET_COMPLETE_TIME`).
const PHY_RESET_US: u32 = 1000;
/// Wait with the PLL held in reset (Linux `PLL_RESET_COMPLETE_TIME`).
const PLL_RESET_US: u32 = 100;

/// One USB2 port of the glue: U2P block `index`, its PHY and what the PHY needs.
pub struct Usb2Port<'a> {
    pub index: u32,
    pub phy: u64,
    pub phy_len: u64,
    pub reset: Line,
    /// The PHY's `phy-supply`, when it is switched by a GPIO (PHY1: the hub's power).
    pub supply: Option<Supply<'a>>,
}

/// Everything the glue's bring-up touches, from the device tree.
pub struct Glue<'a> {
    pub base: u64,
    pub len: u64,
    pub domain: Domain,
    pub reset: Line,
    /// In U2P index order.
    pub ports: Vec<Usb2Port<'a>>,
    /// The hub's reset line, when the tree has one.
    pub hub_reset: Option<Hog<'a>>,
    /// The tree lists a USB3 PHY (left alone: USB 2.0 only).
    pub usb3_phy: bool,
}

impl Glue<'_> {
    /// The register blocks the bring-up accesses, to map before it starts.
    pub fn windows(&self) -> Vec<(u64, u64)> {
        let mut w = Vec::new();
        w.push((self.base, self.len));
        w.extend_from_slice(&self.domain.windows);
        w.push(self.reset.window);
        for p in &self.ports {
            w.push((p.phy, p.phy_len));
            w.push(p.reset.window);
            if let Some(s) = &p.supply {
                w.extend_from_slice(&s.out.windows);
            }
        }
        if let Some(h) = &self.hub_reset {
            w.extend_from_slice(&h.out.windows);
        }
        w
    }
}

/// Reads the glue node `glue` and everything it names.
pub fn parse<'a>(fdt: &'a Fdt<'a>, glue: &Node<'a>) -> Result<Glue<'a>, Fail> {
    let (base, len) = fdt
        .translate_reg(glue)
        .next()
        .ok_or_else(|| Fail::new("glue", "no translatable reg"))?;
    if len < GLUE_LEN {
        return Err(Fail::new("glue", format!("reg too small ({:#x})", len)));
    }
    let domain = meson_pwrc::resolve(fdt, glue)
        .map_err(|e| Fail::new("power domain", format!("{:?}", e)))?;
    let reset = meson_reset::resolve(fdt, glue, None)
        .map_err(|e| Fail::new("glue reset", format!("{:?}", e)))?;
    let mut ports: Vec<Usb2Port<'a>> = Vec::new();
    let mut usb3_phy = false;
    for (i, name) in glue.prop_strs("phy-names").enumerate() {
        let index = match name {
            "usb2-phy0" => 0,
            "usb2-phy1" => 1,
            n if n.starts_with("usb3") => {
                usb3_phy = true;
                continue;
            }
            _ => continue,
        };
        let spec = phandle_args(fdt, glue, "phys", "#phy-cells", i)
            .map_err(|e| Fail::new("phys", format!("{}: {:?}", name, e)))?;
        let phy = spec.node;
        if !phy.is_compatible(PHY_COMPATIBLE) || !fdt.is_available(&phy) {
            return Err(Fail::new(
                "phys",
                format!(
                    "{} ({}) is not an available {}",
                    name,
                    phy.name(),
                    PHY_COMPATIBLE
                ),
            ));
        }
        let (phy_pa, phy_len) = fdt
            .translate_reg(&phy)
            .next()
            .ok_or_else(|| Fail::new("phys", format!("{}: no translatable reg", name)))?;
        if phy_len < PHY_LEN {
            return Err(Fail::new("phys", format!("{}: reg too small", name)));
        }
        let reset = meson_reset::resolve(fdt, &phy, Some("phy"))
            .map_err(|e| Fail::new("phy reset", format!("{}: {:?}", name, e)))?;
        let supply = meson_gpio::phy_supply(fdt, &phy)
            .map_err(|e| Fail::new("phy supply", format!("{}: {:?}", name, e)))?;
        if ports.iter().any(|p| p.index == index) {
            return Err(Fail::new("phys", format!("{} listed twice", name)));
        }
        ports.push(Usb2Port {
            index,
            phy: phy_pa,
            phy_len,
            reset,
            supply,
        });
    }
    if ports.is_empty() {
        return Err(Fail::new(
            "phys",
            "no usb2-phy0/usb2-phy1 in phys/phy-names",
        ));
    }
    ports.sort_by_key(|p| p.index);
    let hub_reset = meson_gpio::find_hog(fdt, HUB_RESET_NAMES)
        .map_err(|e| Fail::new("hub reset", format!("{:?}", e)))?;
    Ok(Glue {
        base,
        len,
        domain,
        reset,
        ports,
        hub_reset,
        usb3_phy,
    })
}

/// Fact sheet step 5/6: one U2P port forced to host (`index` = [`OTG_PORT`] also gets the ID
/// pull-up and VBUS drive Linux gives the OTG port). Never follows the ID pin.
fn u2p_host(io: &mut dyn Io, glue: u64, index: u32) {
    let r0 = glue + index as u64 * U2P_STRIDE + U2P_R0;
    update(io, r0, 0, U2P_R0_POWER_ON_RESET);
    if index == OTG_PORT {
        update(io, r0, 0, U2P_R0_ID_PULLUP | U2P_R0_DRV_VBUS);
    }
    update(io, r0, 0, U2P_R0_HOST_DEVICE);
    update(io, r0, U2P_R0_POWER_ON_RESET, 0);
}

/// Fact sheet step 11: `phy_meson_g12a_usb2_init`, G12A variant, exactly.
fn phy_init(io: &mut dyn Io, p: &Usb2Port<'_>) {
    let b = p.phy;
    p.reset.pulse(io);
    io.delay_us(PHY_RESET_US);
    update(io, b + PHY_R21, R21_OTG_ACA_EN, 0);
    io.write(b + PHY_R16, R16_RESET);
    io.write(b + PHY_R17, R17);
    io.write(b + PHY_R18, R18);
    io.delay_us(PLL_RESET_US);
    io.write(b + PHY_R16, R16_RUN);
    io.write(b + PHY_R20, R20);
    io.write(b + PHY_R4, R4);
    io.write(b + PHY_R3, R3);
    io.write(b + PHY_R14, R14);
    io.write(b + PHY_R13, R13);
}

/// The whole glue-side bring-up, fact sheet section 2.3 steps 1 to 12, in Linux's order.
/// Returns when the hub's reset was released (or the end, when there is no reset line).
pub fn bring_up(io: &mut dyn Io, g: &Glue<'_>) -> Result<Instant, Fail> {
    // Step 1: the USB power domain.
    let d = &g.domain;
    match d.power_on(io) {
        Ok((before, after)) => {
            if d.is_on(&before) {
                note!(
                    io,
                    "meson-pwrc: {} domain ({}) was on (SLEEP0 {:#010x} ISO0 {:#010x} MEM_PD0 {:#010x}), left as is",
                    d.name,
                    d.id,
                    before.sleep,
                    before.iso,
                    before.mem
                );
            } else {
                note!(
                    io,
                    "meson-pwrc: {} domain ({}) was off (SLEEP0 {:#010x} ISO0 {:#010x} MEM_PD0 {:#010x}), now on (SLEEP0 {:#010x} ISO0 {:#010x} MEM_PD0 {:#010x})",
                    d.name,
                    d.id,
                    before.sleep,
                    before.iso,
                    before.mem,
                    after.sleep,
                    after.iso,
                    after.mem
                );
            }
        }
        Err(e) => return Err(Fail::new("power domain", format!("{:?}", e))),
    }
    check(io, "power domain")?;

    // Step 2: the glue's clock.
    let was_on = io
        .gate(meson_clk::USB)
        .map_err(|e| Fail::new("clock gate", format!("{:?}", e)))?;
    note!(
        io,
        "meson-clk: USB gate (HHI_GCLK_MPEG1 bit 26) was {}",
        if was_on { "on" } else { "off, enabled" }
    );

    // Step 3: the reset lines' levels released (active low); then step 4: pulse RESET_USB.
    let level_before = io.read(g.reset.level);
    let mut lines: Vec<&Line> = Vec::new();
    lines.push(&g.reset);
    lines.extend(g.ports.iter().map(|p| &p.reset));
    for l in &lines {
        l.deassert(io);
    }
    let level_after = io.read(g.reset.level);
    g.reset.pulse(io);
    note!(
        io,
        "meson-reset: level register {:#x}: {:#010x} -> {:#010x} (lines {} released), RESET_USB ({}) pulsed",
        g.reset.level,
        level_before,
        level_after,
        Ids(&lines),
        g.reset.id
    );
    check(io, "resets")?;

    // Steps 5 and 6: both U2P ports to host.
    for p in &g.ports {
        u2p_host(io, g.base, p.index);
    }
    // Step 7: FLADJ in the glue; step 8: the ID filter (no interrupt is ever enabled).
    update(
        io,
        g.base + USB_R1,
        USB_R1_FLADJ_MASK,
        USB_R1_FLADJ << USB_R1_FLADJ_SHIFT,
    );
    update(io, g.base + USB_R5, 0, USB_R5_ID_DIG_EN_0);
    update(io, g.base + USB_R5, 0, USB_R5_ID_DIG_EN_1);
    update(
        io,
        g.base + USB_R5,
        USB_R5_ID_DIG_TH_MASK,
        USB_R5_ID_DIG_TH_MASK,
    );
    // Step 9 (SuperSpeed) skipped. Step 10: the OTG port to the host controller.
    update(io, g.base + USB_R0, USB_R0_U2D_ACT, 0);
    update(io, g.base + USB_R4, USB_R4_P21_SLEEP_M0, 0);
    check(io, "glue")?;
    if io.verbose() {
        for p in &g.ports {
            let u2p = g.base + p.index as u64 * U2P_STRIDE;
            let (r0, r1) = (io.read(u2p + U2P_R0), io.read(u2p + U2P_R1));
            note!(
                io,
                "meson-usb: U2P{} R0 {:#010x} ({}) R1 {:#010x} (PHY_READY {}, ID_DIG {}, VBUS_VALID {})",
                p.index,
                r0,
                if r0 & U2P_R0_HOST_DEVICE != 0 {
                    "host"
                } else {
                    "DEVICE"
                },
                r1,
                r1 & 1,
                (r1 >> 1) & 1,
                (r1 >> 3) & 1
            );
        }
        let r = |io: &mut dyn Io, off| io.read(g.base + off);
        let (r0, r1, r4, r5) = (r(io, USB_R0), r(io, USB_R1), r(io, USB_R4), r(io, USB_R5));
        note!(
            io,
            "meson-usb: glue USB_R0 {:#010x} (U2D_ACT {}) USB_R1 {:#010x} (FLADJ {:#x}, port power control {}) USB_R4 {:#010x} USB_R5 {:#010x} (ID pin reads {}, interrupt not used){}",
            r0,
            r0 >> 31,
            r1,
            (r1 & USB_R1_FLADJ_MASK) >> USB_R1_FLADJ_SHIFT,
            (r1 >> 17) & 1,
            r4,
            r5,
            if r5 & 0b11 != 0 { "device" } else { "host" },
            if g.usb3_phy {
                "; USB3 PHY left alone (USB 2.0 only)"
            } else {
                ""
            }
        );
    }

    // Step 11: PHY0 then PHY1.
    for p in &g.ports {
        phy_init(io, p);
        check(io, "phy init")?;
        if io.verbose() {
            let b = p.phy;
            let v: [u32; 9] = [
                PHY_R16, PHY_R17, PHY_R18, PHY_R20, PHY_R4, PHY_R3, PHY_R14, PHY_R13, PHY_R21,
            ]
            .map(|o| io.read(b + o));
            note!(
                io,
                "meson-usb: phy{} at {:#x}: R16 {:#010x} (PLL lock bits {}{}) R17 {:#010x} R18 {:#010x} R20 {:#010x} R4 {:#010x} R3 {:#010x} R14 {:#010x} R13 {:#010x} R21 {:#010x}",
                p.index,
                b,
                v[0],
                (v[0] >> 31) & 1,
                (v[0] >> 30) & 1,
                v[1],
                v[2],
                v[3],
                v[4],
                v[5],
                v[6],
                v[7],
                v[8]
            );
        }
    }

    // Step 12: the hub's power (PHY1's supply, as Linux's phy_power_on) inside a reset pulse.
    let released = hub(io, g)?;
    Ok(released)
}

/// Fact sheet step 12 with the reset pulse the brief asks for: the hub's reset asserted, its
/// power on, [`HUB_RESET_US`] later the reset released.
fn hub(io: &mut dyn Io, g: &Glue<'_>) -> Result<Instant, Fail> {
    let supplies: Vec<&Supply<'_>> = g.ports.iter().filter_map(|p| p.supply.as_ref()).collect();
    if let Some(h) = &g.hub_reset {
        h.out.configure(io, !h.value);
    }
    for s in &supplies {
        s.out.configure(io, true);
        if s.startup_us != 0 {
            io.delay_us(s.startup_us);
        }
    }
    if let Some(h) = &g.hub_reset {
        io.delay_us(HUB_RESET_US);
        h.out.set(io, h.value);
    }
    let released = Instant::now();
    check(io, "hub")?;
    for s in &supplies {
        let st = s.out.read_back(io);
        note!(
            io,
            "meson-gpio: hub power {} ({}, active {}): switched on; {}",
            meson_gpio::PinName(s.out.regs.pin),
            s.name,
            if s.out.active_low { "low" } else { "high" },
            st
        );
    }
    if supplies.is_empty() {
        note!(
            io,
            "meson-gpio: no PHY supply is switched by a GPIO (no hub power line)"
        );
    }
    match &g.hub_reset {
        Some(h) => {
            let st = h.out.read_back(io);
            note!(
                io,
                "meson-gpio: hub reset {} ({}): held {} for {} ms, released to {}; {}",
                meson_gpio::PinName(h.out.regs.pin),
                h.name,
                level(!h.value ^ h.out.active_low),
                HUB_RESET_US / 1000,
                level(h.value ^ h.out.active_low),
                st
            );
        }
        None => note!(
            io,
            "meson-gpio: no hub reset line (usb-hub gpio-hog) in the device tree"
        ),
    }
    Ok(released)
}

fn level(high: bool) -> &'static str {
    if high { "high" } else { "low" }
}

/// Reset ids for the log: `34/48/49`.
struct Ids<'a>(&'a [&'a Line]);

impl fmt::Display for Ids<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, l) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("/")?;
            }
            write!(f, "{}", l.id)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Self-tests: a device tree shaped like the M5's, and a recorder in place of the hardware.

#[cfg(feature = "selftest")]
pub mod testing {
    use alloc::vec::Vec;

    use vibe_fdt::tree::{Tree, TreeNode, cells, reg};

    use super::Io;
    use crate::drivers::meson_clk::{ClkError, Gate};

    /// One recorded access (reads are not recorded: the checks are about what is written).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Op {
        W(u64, u32),
        D(u32),
        Gate(usize, u32),
    }

    /// Memory-backed [`Io`] that records writes, delays and gates. `self_clearing` bits read
    /// back as 0 after a write (hardware that completes at once).
    pub struct Recorder {
        pub ops: Vec<Op>,
        mem: Vec<(u64, u32)>,
        pub self_clearing: Vec<(u64, u32)>,
    }

    impl Recorder {
        pub fn new(mem: &[(u64, u32)]) -> Recorder {
            Recorder {
                ops: Vec::new(),
                mem: mem.to_vec(),
                self_clearing: Vec::new(),
            }
        }

        pub fn value(&self, pa: u64) -> u32 {
            self.mem
                .iter()
                .find(|(a, _)| *a == pa)
                .map_or(0, |&(_, v)| v)
        }

        fn store(&mut self, pa: u64, v: u32) {
            match self.mem.iter_mut().find(|(a, _)| *a == pa) {
                Some(e) => e.1 = v,
                None => self.mem.push((pa, v)),
            }
        }
    }

    impl Io for Recorder {
        fn read(&mut self, pa: u64) -> u32 {
            self.value(pa)
        }
        fn write(&mut self, pa: u64, v: u32) {
            self.ops.push(Op::W(pa, v));
            let clear = self
                .self_clearing
                .iter()
                .filter(|(a, _)| *a == pa)
                .fold(0, |m, &(_, b)| m | b);
            self.store(pa, v & !clear);
        }
        fn delay_us(&mut self, us: u32) {
            self.ops.push(Op::D(us));
        }
        fn gate(&mut self, g: Gate) -> Result<bool, ClkError> {
            self.ops.push(Op::Gate(g.offset, g.bit));
            Ok(false)
        }
        fn fault(&self) -> Option<u64> {
            None
        }
        fn verbose(&self) -> bool {
            false
        }
    }

    fn strs(list: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for s in list {
            v.extend_from_slice(s.as_bytes());
            v.push(0);
        }
        v
    }

    fn bus(n: &mut TreeNode, child_base: u64, parent_base: u64, size: u64) {
        n.set_str("compatible", "simple-bus");
        n.set_u32("#address-cells", 2);
        n.set_u32("#size-cells", 2);
        let mut r = reg(2, 2, &[(child_base, 0)]);
        r.truncate(8);
        r.extend_from_slice(&reg(2, 2, &[(parent_base, size)]));
        n.set_prop("ranges", &r);
    }

    pub const PH_GIC: u32 = 1;
    pub const PH_PINCTRL: u32 = 2;
    pub const PH_GPIO: u32 = 3;
    pub const PH_RESET: u32 = 4;
    pub const PH_PHY0: u32 = 5;
    pub const PH_PHY1: u32 = 6;
    pub const PH_PHY3: u32 = 7;
    pub const PH_DC_IN: u32 = 8;
    pub const PH_VL_PWR: u32 = 9;
    pub const PH_RTI: u32 = 10;
    pub const PH_PWRC: u32 = 11;
    pub const PH_GPIO_AO: u32 = 12;

    /// The USB-related part of the BPI-M5's tree (Linux `meson-g12-common.dtsi`,
    /// `meson-sm1.dtsi`, `meson-sm1-bananapi.dtsi`), nested buses included; `edit` changes it.
    pub fn m5_tree(edit: impl FnOnce(&mut Tree)) -> Vec<u8> {
        let mut t = Tree::new();
        t.root.set_u32("interrupt-parent", PH_GIC);
        let gic = t.ensure("/soc/interrupt-controller@ffc01000");
        gic.set_str("compatible", "arm,gic-400");
        gic.set_u32("#interrupt-cells", 3);
        gic.set_prop("interrupt-controller", &[]);
        gic.set_u32("phandle", PH_GIC);
        let soc = t.ensure("/soc");
        soc.set_str("compatible", "simple-bus");
        soc.set_u32("#address-cells", 2);
        soc.set_u32("#size-cells", 2);
        soc.set_prop("ranges", &[]);

        let apb = t.ensure("/soc/bus@ff600000");
        bus(apb, 0, 0xFF60_0000, 0x20_0000);
        let periphs = t.ensure("/soc/bus@ff600000/bus@34400");
        bus(periphs, 0, 0x3_4400, 0x400);
        let pinctrl = t.ensure("/soc/bus@ff600000/bus@34400/pinctrl@40");
        pinctrl.set_str("compatible", "amlogic,meson-g12a-periphs-pinctrl");
        pinctrl.set_u32("#address-cells", 2);
        pinctrl.set_u32("#size-cells", 2);
        pinctrl.set_prop("ranges", &[]);
        pinctrl.set_u32("phandle", PH_PINCTRL);
        let bank = t.ensure("/soc/bus@ff600000/bus@34400/pinctrl@40/bank@40");
        bank.set_prop(
            "reg",
            &reg(
                2,
                2,
                &[
                    (0x40, 0x4C),
                    (0xE8, 0x18),
                    (0x120, 0x18),
                    (0x2C0, 0x40),
                    (0x340, 0x1C),
                ],
            ),
        );
        bank.set_prop(
            "reg-names",
            &strs(&["gpio", "pull", "pull-enable", "mux", "ds"]),
        );
        bank.set_prop("gpio-controller", &[]);
        bank.set_u32("#gpio-cells", 2);
        bank.set_prop("gpio-ranges", &cells(&[PH_PINCTRL, 0, 0, 86]));
        bank.set_u32("phandle", PH_GPIO);
        let hog = bank.child_or_insert("usb-hub-hog");
        hog.set_prop("gpio-hog", &[]);
        hog.set_prop("gpios", &cells(&[20, 0]));
        hog.set_prop("output-high", &[]);
        hog.set_str("line-name", "usb-hub-reset");

        for (name, pa, ph, rst) in [
            ("phy@36000", 0x3_6000u64, PH_PHY0, 48u32),
            ("phy@3a000", 0x3_A000, PH_PHY1, 49),
        ] {
            let p = t.ensure("/soc/bus@ff600000").child_or_insert(name);
            p.set_str("compatible", "amlogic,g12a-usb2-phy");
            p.set_prop("reg", &reg(2, 2, &[(pa, 0x2000)]));
            p.set_prop("resets", &cells(&[PH_RESET, rst]));
            p.set_str("reset-names", "phy");
            p.set_u32("#phy-cells", 0);
            p.set_u32("phandle", ph);
            p.set_u32(
                "phy-supply",
                if ph == PH_PHY0 { PH_DC_IN } else { PH_VL_PWR },
            );
        }
        let p3 = t.ensure("/soc/bus@ff600000/phy@46000");
        p3.set_str("compatible", "amlogic,g12a-usb3-pcie-phy");
        p3.set_prop("reg", &reg(2, 2, &[(0x4_6000, 0x2000)]));
        p3.set_u32("#phy-cells", 1);
        p3.set_u32("phandle", PH_PHY3);

        let hiu = t.ensure("/soc/bus@ff600000/bus@3c000");
        bus(hiu, 0, 0x3_C000, 0x1400);
        let hhi = t.ensure("/soc/bus@ff600000/bus@3c000/system-controller@0");
        hhi.set_prop(
            "compatible",
            &strs(&["amlogic,meson-gx-hhi-sysctrl", "simple-mfd", "syscon"]),
        );
        hhi.set_prop("reg", &reg(2, 2, &[(0, 0x400)]));
        let pwrc = hhi.child_or_insert("power-controller");
        pwrc.set_str("compatible", "amlogic,meson-sm1-pwrc");
        pwrc.set_u32("#power-domain-cells", 1);
        pwrc.set_u32("amlogic,ao-sysctrl", PH_RTI);
        pwrc.set_u32("phandle", PH_PWRC);

        let ao = t.ensure("/soc/bus@ff800000");
        bus(ao, 0, 0xFF80_0000, 0x10_0000);
        let rti = ao.child_or_insert("sys-ctrl@0");
        rti.set_prop(
            "compatible",
            &strs(&["amlogic,meson-gx-ao-sysctrl", "simple-mfd", "syscon"]),
        );
        rti.set_prop("reg", &reg(2, 2, &[(0, 0x100)]));
        rti.set_u32("phandle", PH_RTI);
        let aopin = ao.child_or_insert("pinctrl@14");
        aopin.set_str("compatible", "amlogic,meson-g12a-aobus-pinctrl");
        aopin.set_u32("#address-cells", 2);
        aopin.set_u32("#size-cells", 2);
        aopin.set_prop("ranges", &[]);
        let aobank = aopin.child_or_insert("bank@14");
        aobank.set_prop("reg", &reg(2, 2, &[(0x14, 0x8), (0x1C, 0x8), (0x24, 0x14)]));
        aobank.set_prop("reg-names", &strs(&["mux", "ds", "gpio"]));
        aobank.set_prop("gpio-controller", &[]);
        aobank.set_u32("#gpio-cells", 2);
        aobank.set_u32("phandle", PH_GPIO_AO);

        let cbus = t.ensure("/soc/bus@ffd00000");
        bus(cbus, 0, 0xFFD0_0000, 0x10_0000);
        let rst = cbus.child_or_insert("reset-controller@1004");
        rst.set_str("compatible", "amlogic,meson-axg-reset");
        rst.set_prop("reg", &reg(2, 2, &[(0x1004, 0x9C)]));
        rst.set_u32("#reset-cells", 1);
        rst.set_u32("phandle", PH_RESET);

        let usb = t.ensure("/soc/usb@ffe09000");
        usb.set_str("compatible", "amlogic,meson-g12a-usb-ctrl");
        usb.set_prop("reg", &reg(2, 2, &[(0xFFE0_9000, 0xA0)]));
        usb.set_prop("interrupts", &cells(&[0, 16, 4]));
        usb.set_u32("#address-cells", 2);
        usb.set_u32("#size-cells", 2);
        usb.set_prop("ranges", &[]);
        usb.set_prop("resets", &cells(&[PH_RESET, 34]));
        usb.set_str("dr_mode", "otg");
        usb.set_prop("phys", &cells(&[PH_PHY0, PH_PHY1, PH_PHY3, 4]));
        usb.set_prop("phy-names", &strs(&["usb2-phy0", "usb2-phy1", "usb3-phy0"]));
        usb.set_prop("power-domains", &cells(&[PH_PWRC, 2]));
        let dwc2 = usb.child_or_insert("usb@ff400000");
        dwc2.set_prop(
            "compatible",
            &strs(&["amlogic,meson-g12a-usb", "snps,dwc2"]),
        );
        dwc2.set_prop("reg", &reg(2, 2, &[(0xFF40_0000, 0x4_0000)]));
        dwc2.set_str("dr_mode", "peripheral");
        let dwc3 = usb.child_or_insert("usb@ff500000");
        dwc3.set_str("compatible", "snps,dwc3");
        dwc3.set_prop("reg", &reg(2, 2, &[(0xFF50_0000, 0x10_0000)]));
        dwc3.set_prop("interrupts", &cells(&[0, 30, 4]));
        dwc3.set_str("dr_mode", "host");
        dwc3.set_prop("snps,dis_u2_susphy_quirk", &[]);
        dwc3.set_u32("snps,quirk-frame-length-adjustment", 0x20);
        dwc3.set_prop("snps,parkmode-disable-ss-quirk", &[]);

        let dc = t.ensure("/regulator-dc_in");
        dc.set_str("compatible", "regulator-fixed");
        dc.set_str("regulator-name", "DC_IN");
        dc.set_prop("regulator-always-on", &[]);
        dc.set_u32("phandle", PH_DC_IN);
        let vl = t.ensure("/regulator-vl_pwr_en");
        vl.set_str("compatible", "regulator-fixed");
        vl.set_str("regulator-name", "VL_PWR_EN");
        vl.set_prop("gpio", &cells(&[PH_GPIO, 22, 0]));
        vl.set_prop("enable-active-high", &[]);
        vl.set_u32("vin-supply", PH_DC_IN);
        vl.set_u32("phandle", PH_VL_PWR);
        edit(&mut t);
        t.to_blob()
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::vec::Vec;

    use super::testing::{Op, Recorder, m5_tree};
    use super::*;

    fn glue_of<'a>(f: &'a Fdt<'a>) -> Node<'a> {
        f.find_compatible(COMPATIBLE).next().unwrap()
    }

    crate::ktest!(
        fn meson_usb_glue_parsed_from_an_m5_tree() {
            let b = m5_tree(|_| {});
            let f = Fdt::new(&b).unwrap();
            let g = parse(&f, &glue_of(&f)).unwrap();
            assert_eq!((g.base, g.len, g.usb3_phy), (0xFFE0_9000, 0xA0, true));
            assert_eq!(
                (g.reset.id, g.reset.pulse, g.reset.level, g.reset.mask),
                (34, 0xFFD0_1008, 0xFFD0_1084, 1 << 2)
            );
            assert_eq!(g.ports.len(), 2);
            let p0 = &g.ports[0];
            assert_eq!((p0.index, p0.phy, p0.reset.id), (0, 0xFF63_6000, 48));
            assert!(p0.supply.is_none(), "dc_in has no GPIO");
            let p1 = &g.ports[1];
            assert_eq!((p1.index, p1.phy, p1.reset.id), (1, 0xFF63_A000, 49));
            let s = p1.supply.as_ref().unwrap();
            assert_eq!(
                (s.name, s.out.regs.pin, s.out.active_low),
                ("VL_PWR_EN", 22, false)
            );
            let h = g.hub_reset.as_ref().unwrap();
            assert_eq!(
                (h.name, h.out.regs.pin, h.out.active_low, h.value),
                ("usb-hub-reset", 20, false, true)
            );
            let w = g.windows();
            for want in [
                (0xFFE0_9000, 0xA0),
                (0xFF80_0000, 0x100),
                (0xFF63_C000, 0x400),
                (0xFFD0_1004, 0x9C),
                (0xFF63_6000, 0x2000),
                (0xFF63_A000, 0x2000),
                (0xFF63_4440, 0x4C),
                (0xFF63_46C0, 0x40),
            ] {
                assert!(w.contains(&want), "window {:x?}", want);
            }
            // Without the USB3 PHY (an HC4-style tree), and without the hog: still a glue.
            let b = m5_tree(|t| {
                let u = t.node_mut("/soc/usb@ffe09000").unwrap();
                u.set_prop("phys", &vibe_fdt::tree::cells(&[5, 6]));
                u.set_prop("phy-names", b"usb2-phy0\0usb2-phy1\0");
                let bank = t
                    .node_mut("/soc/bus@ff600000/bus@34400/pinctrl@40/bank@40")
                    .unwrap();
                bank.remove_children("usb-hub-hog");
            });
            let f = Fdt::new(&b).unwrap();
            let g = parse(&f, &glue_of(&f)).unwrap();
            assert!(!g.usb3_phy && g.hub_reset.is_none() && g.ports.len() == 2);
            // A PHY of another kind is refused, as is a glue without USB2 PHYs.
            let b = m5_tree(|t| {
                let u = t.node_mut("/soc/usb@ffe09000").unwrap();
                u.set_prop("phy-names", b"usb2-phy0\0usb2-phy1\0usb3-phy0\0");
                u.set_prop("phys", &vibe_fdt::tree::cells(&[5, 7, 4, 7, 4]));
            });
            let f = Fdt::new(&b).unwrap();
            assert_eq!(parse(&f, &glue_of(&f)).err().unwrap().step, "phys");
            let b = m5_tree(|t| {
                let u = t.node_mut("/soc/usb@ffe09000").unwrap();
                u.set_prop("phys", &vibe_fdt::tree::cells(&[7, 4]));
                u.set_prop("phy-names", b"usb3-phy0\0");
            });
            let f = Fdt::new(&b).unwrap();
            assert_eq!(parse(&f, &glue_of(&f)).err().unwrap().step, "phys");
        }
    );

    /// What the hardware holds before the bring-up in the test: the domain off, all three
    /// reset levels asserted, U-Boot's gadget routing left on PHY1, pads on other functions.
    const BEFORE: &[(u64, u32)] = &[
        (0xFF80_00E8, 0x000F_0100),
        (0xFF80_00EC, 0x000F_0100),
        (0xFF63_C100, 0xC000_000F),
        (0xFFD0_1084, 0xFFFC_FFFB),
        (0xFFE0_9080, 0x8000_0000),
        (0xFFE0_9084, 0x0002_0000),
        (0xFFE0_9090, 0x0000_0002),
        (0xFF63_46EC, 0x1111_1111),
        (0xFF63_4464, 0xFFFF_FFFF),
    ];

    /// The fact sheet's sequence (section 2.3 and checklist), every write and delay.
    fn fact_sheet_sequence() -> Vec<Op> {
        use Op::{D, Gate, W};
        let mut v = alloc::vec![
            // 1. Power domain.
            W(0xFF80_00E8, 0x000D_0100),
            D(20),
            W(0xFF63_C100, 0x0000_000F),
            D(20),
            W(0xFF80_00EC, 0x000D_0100),
            // 2. Clock gate HHI_GCLK_MPEG1 bit 26.
            Gate(0x144, 26),
            // 3. Levels of 34, 48, 49 released; 4. RESET_USB pulsed.
            W(0xFFD0_1084, 0xFFFC_FFFF),
            W(0xFFD0_1084, 0xFFFD_FFFF),
            W(0xFFD0_1084, 0xFFFF_FFFF),
            W(0xFFD0_1008, 0x0000_0004),
            // 5. U2P0: set POWER_ON_RESET, set HOST_DEVICE, clear POWER_ON_RESET.
            W(0xFFE0_9000, 0x8),
            W(0xFFE0_9000, 0x9),
            W(0xFFE0_9000, 0x1),
            // 6. U2P1: + ID_PULLUP and DRV_VBUS.
            W(0xFFE0_9020, 0x08),
            W(0xFFE0_9020, 0x38),
            W(0xFFE0_9020, 0x39),
            W(0xFFE0_9020, 0x31),
            // 7. USB_R1 FLADJ 0x20 (bit 17 left by U-Boot kept).
            W(0xFFE0_9084, 0x0102_0000),
            // 8. USB_R5 ID_DIG_EN_0, ID_DIG_EN_1, ID_DIG_TH 0xFF.
            W(0xFFE0_9094, 0x10),
            W(0xFFE0_9094, 0x30),
            W(0xFFE0_9094, 0xFF30),
            // 10. USB_R0 U2D_ACT cleared, USB_R4 P21_SLEEP_M0 cleared.
            W(0xFFE0_9080, 0),
            W(0xFFE0_9090, 0),
        ];
        // 11. PHY0 then PHY1.
        for (b, pulse) in [(0xFF63_6000u64, 0x1_0000u32), (0xFF63_A000, 0x2_0000)] {
            v.extend_from_slice(&[
                W(0xFFD0_1008, pulse),
                D(1000),
                W(b + 0x54, 0),
                W(b + 0x40, 0x3940_0414),
                W(b + 0x44, 0x927E_0000),
                W(b + 0x48, 0xAC5F_49E5),
                D(100),
                W(b + 0x40, 0x1940_0414),
                W(b + 0x50, 0x0000_FE18),
                W(b + 0x10, 0x080F_0F0F),
                W(b + 0x0C, 0x0000_0034),
                W(b + 0x38, 0),
                W(b + 0x34, 0x0007_8000),
            ]);
        }
        // 12. Hub: GPIOH_4 (reset) to GPIO, low, output; GPIOH_6 (power) to GPIO, high,
        // output; 100 ms; GPIOH_4 high.
        v.extend_from_slice(&[
            W(0xFF63_46EC, 0x1110_1111),
            W(0xFF63_4468, 0),
            W(0xFF63_4464, 0xFFFF_FFEF),
            W(0xFF63_46EC, 0x1010_1111),
            W(0xFF63_4468, 0x40),
            W(0xFF63_4464, 0xFFFF_FFAF),
            D(100_000),
            W(0xFF63_4468, 0x50),
        ]);
        v
    }

    crate::ktest!(
        fn meson_usb_bring_up_writes_the_fact_sheet_sequence() {
            let b = m5_tree(|_| {});
            let f = Fdt::new(&b).unwrap();
            let g = parse(&f, &glue_of(&f)).unwrap();
            let mut io = Recorder::new(BEFORE);
            bring_up(&mut io, &g).unwrap();
            let want = fact_sheet_sequence();
            for (i, (got, want)) in io.ops.iter().zip(&want).enumerate() {
                assert_eq!(got, want, "access {}", i);
            }
            assert_eq!(io.ops.len(), want.len());
            // The hub pins end as outputs driving high, muxed to GPIO.
            assert_eq!(io.value(0xFF63_4468) & 0x50, 0x50);
            assert_eq!(io.value(0xFF63_4464) & 0x50, 0);
            assert_eq!(io.value(0xFF63_46EC) & 0x0F0F_0000, 0);
        }
    );

    crate::ktest!(
        fn meson_usb_bring_up_skips_a_powered_domain() {
            let b = m5_tree(|_| {});
            let f = Fdt::new(&b).unwrap();
            let g = parse(&f, &glue_of(&f)).unwrap();
            // The domain on (as U-Boot leaves it after `usb start`): no power-domain writes.
            let mut io = Recorder::new(&[(0xFF80_00E8, 0), (0xFF80_00EC, 0)]);
            bring_up(&mut io, &g).unwrap();
            assert_eq!(io.ops[0], Op::Gate(0x144, 26));
            // An active-low regulator (no enable-active-high) is switched on by driving low.
            let b = m5_tree(|t| {
                t.node_mut("/regulator-vl_pwr_en")
                    .unwrap()
                    .remove_prop("enable-active-high");
            });
            let f = Fdt::new(&b).unwrap();
            let g = parse(&f, &glue_of(&f)).unwrap();
            let mut io = Recorder::new(&[(0xFF63_4468, 0xFFFF_FFFF)]);
            bring_up(&mut io, &g).unwrap();
            assert_eq!(io.value(0xFF63_4468) & 0x50, 0x10);
        }
    );

    crate::ktest!(
        fn meson_usb_phandle_args_follow_cell_counts() {
            let b = m5_tree(|_| {});
            let f = Fdt::new(&b).unwrap();
            let g = glue_of(&f);
            let s = phandle_args(&f, &g, "phys", "#phy-cells", 2).unwrap();
            assert_eq!((s.node.name(), s.cells()), ("phy@46000", &[4u32][..]));
            let s = phandle_args(&f, &g, "phys", "#phy-cells", 1).unwrap();
            assert_eq!((s.node.name(), s.cells().len()), ("phy@3a000", 0));
            assert_eq!(
                phandle_args(&f, &g, "phys", "#phy-cells", 3).err(),
                Some(SpecError::Missing)
            );
            assert_eq!(
                phandle_args(&f, &g, "clocks", "#clock-cells", 0).err(),
                Some(SpecError::Missing)
            );
            let b = m5_tree(|t| {
                let u = t.node_mut("/soc/usb@ffe09000").unwrap();
                u.set_prop("phys", &vibe_fdt::tree::cells(&[5, 6, 7]));
                u.set_prop("resets", &vibe_fdt::tree::cells(&[99, 34]));
            });
            let f = Fdt::new(&b).unwrap();
            let g = glue_of(&f);
            assert_eq!(
                phandle_args(&f, &g, "phys", "#phy-cells", 2).err(),
                Some(SpecError::Truncated)
            );
            assert_eq!(
                phandle_args(&f, &g, "resets", "#reset-cells", 0).err(),
                Some(SpecError::UnknownPhandle(99))
            );
        }
    );
}
