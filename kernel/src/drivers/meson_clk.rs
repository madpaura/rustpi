//! Amlogic G12/SM1 (Banana Pi BPI-M5) peripheral clock gates in the HHI register block.
//!
//! Each peripheral on the SoC's "EE" bus has a gate bit in one of the HHI_GCLK_* registers
//! (HHI_GCLK_MPEG0 at HHI + 0x140, MPEG1 + 0x144, MPEG2 + 0x148, OTHER + 0x150; the block is
//! the device-tree node `compatible = "amlogic,meson-gx-hhi-sysctrl"`, 0xFF63_C000 on the M5).
//! A bit set means the peripheral's bus clock runs. The firmware may leave any of them off, so
//! a driver enables its own gate before touching its registers.
//!
//! This module is deliberately only that: map the block once (on first use, from the device
//! tree) and set, clear or read one bit at a time under a lock. It is not a clock tree: no
//! parents, rates, dividers or reference counts. A gate is owned by the one driver that names
//! it; the registers are shared by many gates, so every change is a read-modify-write under
//! [`LOCK`], never a whole-register write.
//!
//! Other M5 drivers add their gate as one constant next to [`RNG0`], with the bit Linux's
//! `drivers/clk/meson/g12a.c` gives it (e.g. SD_EMMC_B: MPEG0 bit 25, SD_EMMC_C: MPEG0 bit 26,
//! ETH: MPEG1 bit 3, USB: MPEG1 bit 26, USB1_DDR_BRIDGE: MPEG2 bit 8).

use crate::dtb::Fdt;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Once, SpinLock};
use crate::{mm, warn};

pub const HHI_GCLK_MPEG0: usize = 0x140;
pub const HHI_GCLK_MPEG1: usize = 0x144;
#[allow(dead_code)] // for the other M5 drivers' gates
pub const HHI_GCLK_MPEG2: usize = 0x148;
#[allow(dead_code)] // for the other M5 drivers' gates
pub const HHI_GCLK_OTHER: usize = 0x150;

const COMPATIBLE: &str = "amlogic,meson-gx-hhi-sysctrl";

/// One gate bit: `bit` of the register at `offset` in the HHI block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub offset: usize,
    pub bit: u32,
}

impl Gate {
    pub const fn new(offset: usize, bit: u32) -> Gate {
        assert!(bit < 32 && offset.is_multiple_of(4));
        Gate { offset, bit }
    }

    const fn mask(self) -> u32 {
        1 << self.bit
    }
}

/// The hardware RNG's bus clock (Linux `CLKID_RNG0`, `g12a_rng0`).
pub const RNG0: Gate = Gate::new(HHI_GCLK_MPEG0, 12);

/// The USB glue's bus clock (Linux `CLKID_USB`, `g12a_usb_general`; the glue node's only
/// clock): the `amlogic,meson-g12a-usb-ctrl` block and the DWC3 behind it. The USB2 PHYs run
/// from the always-on 24 MHz crystal and have no gate. Linux marks it `CLK_IGNORE_UNUSED`.
pub const USB: Gate = Gate::new(HHI_GCLK_MPEG1, 26);

/// The SD/eMMC controllers' bus clocks (Linux `CLKID_SD_EMMC_B`/`_C`): the microSD slot at
/// 0xFFE0_5000 and the eMMC at 0xFFE0_7000 (`docs/bpi-m5-net-mmc.md` B.1).
pub const SD_EMMC_B: Gate = Gate::new(HHI_GCLK_MPEG0, 25);
pub const SD_EMMC_C: Gate = Gate::new(HHI_GCLK_MPEG0, 26);

/// The Ethernet MAC's bus clock (Linux `CLKID_ETH`, `eth_core`; the `ethmac` node's
/// `stmmaceth` clock, also the MDIO CSR clock).
pub const ETH: Gate = Gate::new(HHI_GCLK_MPEG1, 3);

/// The MDIO multiplexer's `pclk` (Linux `CLKID_ETH_PHY`, `eth_phy`).
pub const ETH_PHY: Gate = Gate::new(HHI_GCLK_MPEG0, 4);

/// The video decoder's ES parser and DOS block bus clocks (Linux `CLKID_PARSER`, `CLKID_DOS`:
/// the `vdec` node's "dos_parser" and "dos" clocks).
pub const PARSER: Gate = Gate::new(HHI_GCLK_MPEG1, 25);
pub const DOS: Gate = Gate::new(HHI_GCLK_MPEG0, 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClkError {
    /// No enabled, mappable `amlogic,meson-gx-hhi-sysctrl` node (not an Amlogic board).
    NoHhi,
    /// The gate's register lies outside the node's `reg`.
    OutOfRange,
    /// The bit did not read back as written.
    Stuck,
}

/// The mapped HHI block, or `None` when the machine has none. Resolved on first use.
static HHI: Once<Option<MmioRegion>> = Once::new();
/// Serializes read-modify-writes of the shared gate registers.
static LOCK: SpinLock<()> = SpinLock::new(());

fn probe(fdt: &Fdt) -> Option<MmioRegion> {
    let node = fdt.find_available(COMPATIBLE).next()?;
    let Some((pa, len)) = fdt.translate_reg(&node).next() else {
        warn!("meson-clk: HHI node without a translatable reg");
        return None;
    };
    match mm::ioremap(pa as usize, len as usize) {
        Ok(r) => Some(r),
        Err(_) => {
            warn!("meson-clk: cannot map HHI at {:#x}", pa);
            None
        }
    }
}

fn hhi() -> Result<&'static MmioRegion, ClkError> {
    HHI.call_once(|| probe(crate::dtb::get()))
        .as_ref()
        .ok_or(ClkError::NoHhi)
}

fn reg_of(g: Gate) -> Result<&'static MmioRegion, ClkError> {
    let r = hhi()?;
    if g.offset + 4 > r.len() {
        return Err(ClkError::OutOfRange);
    }
    Ok(r)
}

/// Whether the machine has an HHI block (an Amlogic G12/SM1 SoC described by its tree).
#[allow(dead_code)] // for the other M5 drivers
pub fn available() -> bool {
    hhi().is_ok()
}

/// Whether gate `g` is on.
#[allow(dead_code)] // for the other M5 drivers
pub fn is_enabled(g: Gate) -> Result<bool, ClkError> {
    Ok(reg_of(g)?.read32(g.offset) & g.mask() != 0)
}

/// Sets gate `g` (read-modify-write under the lock) and checks that it reads back set.
/// Returns whether it was already on before the call.
pub fn enable(g: Gate) -> Result<bool, ClkError> {
    let r = reg_of(g)?;
    let _l = LOCK.lock();
    let v = r.read32(g.offset);
    let was_on = v & g.mask() != 0;
    if !was_on {
        r.write32(g.offset, v | g.mask());
    }
    if r.read32(g.offset) & g.mask() == 0 {
        return Err(ClkError::Stuck);
    }
    Ok(was_on)
}

/// Read-modify-write of a whole HHI register under the lock (a clock control word one driver
/// owns, such as the video decoder's HHI_VDEC_CLK_CNTL bits 11:0); returns the value written.
/// Like the gates: no parents, rates or reference counts.
pub fn update(offset: usize, clear: u32, set: u32) -> Result<u32, ClkError> {
    let r = hhi()?;
    if offset + 4 > r.len() || !offset.is_multiple_of(4) {
        return Err(ClkError::OutOfRange);
    }
    let _l = LOCK.lock();
    let v = (r.read32(offset) & !clear) | set;
    r.write32(offset, v);
    Ok(v)
}

/// Reads an HHI register.
pub fn read(offset: usize) -> Result<u32, ClkError> {
    let r = hhi()?;
    if offset + 4 > r.len() || !offset.is_multiple_of(4) {
        return Err(ClkError::OutOfRange);
    }
    Ok(r.read32(offset))
}

/// Clears gate `g` and checks that it reads back clear.
#[allow(dead_code)] // for the other M5 drivers
pub fn disable(g: Gate) -> Result<(), ClkError> {
    let r = reg_of(g)?;
    let _l = LOCK.lock();
    let v = r.read32(g.offset);
    if v & g.mask() != 0 {
        r.write32(g.offset, v & !g.mask());
    }
    if r.read32(g.offset) & g.mask() != 0 {
        return Err(ClkError::Stuck);
    }
    Ok(())
}
