//! The Raspberry Pi 4's PCIe root complex (BCM2711, `brcm,bcm2711-pcie`), whose one link
//! carries the VL805 USB 3 controller.
//!
//! Not ECAM: the root port's own configuration space is the first 4 KiB of the controller's
//! registers, and a function below it is reached by writing its bus/device/function to
//! `EXT_CFG_INDEX` and then accessing `EXT_CFG_DATA` (a lock keeps the pair together).
//!
//! Bring-up (the controller's documented sequence, as Linux's `pcie-brcmstb` does it): hold the
//! bridge in reset and the link in PERST#, release the bridge, power the SerDes, enable the bus
//! interface, open the inbound window (PCIe address 0 = RAM, from `dma-ranges`) and the outbound
//! one (`ranges`: CPU 0x6_0000_0000 = PCIe 0xc000_0000), make the root port a bridge, then
//! release PERST# and wait for the link. Interrupts: INTx through the GIC (`interrupt-map`);
//! the controller's own MSI block is not used. DMA is not cache-coherent (no `dma-coherent`).

use crate::dtb::{Fdt, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::sched;
use crate::sync::SpinLock;
use core::time::Duration;

use crate::time::Instant;
use crate::{info, warn};

use super::Address;
use super::config::ConfigAccess;

const RC_CFG_VENDOR_SPECIFIC_REG1: usize = 0x0188;
const ENDIAN_MODE_BAR2_MASK: u32 = 0xc;
const RC_CFG_PRIV1_ID_VAL3: usize = 0x043c;
const CLASS_CODE_MASK: u32 = 0x00ff_ffff;
/// PCI-to-PCI bridge: the root port then appears as one to the scan.
const CLASS_BRIDGE: u32 = 0x06_04_00;

const MISC_CTRL: usize = 0x4008;
const MISC_CTRL_SCB_ACCESS_EN: u32 = 1 << 12;
const MISC_CTRL_CFG_READ_UR_MODE: u32 = 1 << 13;
const MISC_CTRL_MAX_BURST_MASK: u32 = 0x3 << 20;
const MISC_CTRL_SCB0_SIZE_SHIFT: u32 = 27;
const MISC_CTRL_SCB0_SIZE_MASK: u32 = 0x1f << 27;
const MEM_WIN0_LO: usize = 0x400c;
const MEM_WIN0_HI: usize = 0x4010;
const RC_BAR1_CONFIG_LO: usize = 0x402c;
const RC_BAR2_CONFIG_LO: usize = 0x4034;
const RC_BAR2_CONFIG_HI: usize = 0x4038;
const RC_BAR3_CONFIG_LO: usize = 0x403c;
const RC_BAR_SIZE_MASK: u32 = 0x1f;
const PCIE_STATUS: usize = 0x4068;
const STATUS_PORT_RC: u32 = 1 << 7;
const STATUS_DL_ACTIVE: u32 = 1 << 5;
const STATUS_PHYLINKUP: u32 = 1 << 4;
const MISC_REVISION: usize = 0x406c;
const MEM_WIN0_BASE_LIMIT: usize = 0x4070;
const MEM_WIN0_BASE_HI: usize = 0x4080;
const MEM_WIN0_LIMIT_HI: usize = 0x4084;
const HARD_DEBUG: usize = 0x4204;
const HARD_DEBUG_CLKREQ_DEBUG_ENABLE: u32 = 1 << 1;
const HARD_DEBUG_SERDES_IDDQ: u32 = 1 << 27;
const EXT_CFG_DATA: usize = 0x8000;
const EXT_CFG_INDEX: usize = 0x9000;
const RGR1_SW_INIT_1: usize = 0x9210;
const SW_INIT_PERST: u32 = 1 << 0;
const SW_INIT_BRIDGE: u32 = 1 << 1;

/// How long the link may take to come up after PERST# is released (PCIe allows 100 ms before
/// the first configuration request; the VL805 is typically up in tens of ms).
const LINK_TIMEOUT: Duration = Duration::from_millis(200);

/// Configuration access of a BCM2711 root complex.
pub struct BrcmCfg {
    regs: MmioRegion,
    /// The root port's bus (0) and the buses below it.
    root_bus: u8,
    /// `EXT_CFG_INDEX` then `EXT_CFG_DATA`: one access at a time.
    lock: SpinLock<()>,
}

impl BrcmCfg {
    /// The register window of function `a`'s configuration space, selecting it first.
    fn with<R>(&self, a: Address, off: u16, f: impl FnOnce(&MmioRegion, usize) -> R) -> Option<R> {
        if off >= 4096 || a.func >= 8 || a.dev >= 32 {
            return None;
        }
        if a.bus == self.root_bus {
            // The root port only.
            return (a.dev == 0 && a.func == 0).then(|| f(&self.regs, off as usize));
        }
        // One link: only device 0 is behind the root port (no switch on the Pi 4).
        if a.dev != 0 {
            return None;
        }
        let _g = self.lock.lock();
        let idx = (a.bus as u32) << 20 | (a.dev as u32) << 15 | (a.func as u32) << 12;
        self.regs.write32(EXT_CFG_INDEX, idx);
        Some(f(&self.regs, EXT_CFG_DATA + off as usize))
    }
}

impl ConfigAccess for BrcmCfg {
    fn read32(&self, a: Address, off: u16) -> u32 {
        self.with(a, off & !3, |r, o| r.read32(o))
            .unwrap_or(u32::MAX)
    }

    fn write32(&self, a: Address, off: u16, v: u32) {
        self.with(a, off & !3, |r, o| r.write32(o, v));
    }

    fn write16(&self, a: Address, off: u16, v: u16) {
        self.with(a, off & !1, |r, o| r.write16(o, v));
    }
}

/// The size field of an inbound BAR: log2 of the size, encoded (64 KiB .. 64 GiB: log2 - 15).
fn encode_bar_size(size: u64) -> Option<u32> {
    let log2 = 63 - size.leading_zeros();
    (16..=35).contains(&log2).then_some(log2 - 15)
}

/// Brings up the controller of `node` and returns its configuration access, or `None` (logged)
/// when the link does not come up.
pub fn bring_up(fdt: &Fdt, node: &Node) -> Option<BrcmCfg> {
    let (pa, len) = fdt.translate_reg(node).next()?;
    let regs = mm::ioremap(pa as usize, len as usize).ok()?;
    // Inbound: RAM as the device sees it (`dma-ranges`: PCIe 0 = CPU 0, 3 GiB on the Pi 4),
    // rounded up to the power of two the BAR needs.
    let (in_pci, in_size) = inbound(node).unwrap_or((0, 0xc000_0000));
    let in_size = in_size.next_power_of_two();
    let Some(size_code) = encode_bar_size(in_size) else {
        warn!(
            "pcie: {}: inbound window of {in_size:#x} not encodable",
            node.name()
        );
        return None;
    };
    let windows = super::host::parse_ranges(
        &node
            .prop("ranges")
            .unwrap_or(&[])
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
            .collect::<alloc::vec::Vec<u32>>(),
        node.parent_cells().0,
        node.child_cells().1,
    );
    let Some(out) = windows.mem32.or(windows.mem64) else {
        warn!("pcie: {}: no memory window in ranges", node.name());
        return None;
    };

    // Reset: bridge in reset, PERST# asserted, then the bridge released.
    let rmw = |off: usize, clear: u32, set: u32| {
        let v = regs.read32(off);
        regs.write32(off, (v & !clear) | set);
    };
    rmw(RGR1_SW_INIT_1, 0, SW_INIT_BRIDGE | SW_INIT_PERST);
    sched::sleep(Duration::from_micros(200));
    rmw(RGR1_SW_INIT_1, SW_INIT_BRIDGE, 0);
    // SerDes out of IDDQ (power down).
    rmw(HARD_DEBUG, HARD_DEBUG_SERDES_IDDQ, 0);
    sched::sleep(Duration::from_micros(200));
    let rev = regs.read32(MISC_REVISION) & 0xffff;

    // Bus interface: SCB access, unsupported-request config reads return all-ones (an absent
    // function), 128-byte bursts (field 0 on the BCM2711), inbound window size.
    rmw(
        MISC_CTRL,
        MISC_CTRL_MAX_BURST_MASK | MISC_CTRL_SCB0_SIZE_MASK,
        MISC_CTRL_SCB_ACCESS_EN
            | MISC_CTRL_CFG_READ_UR_MODE
            | ((64 - in_size.leading_zeros() - 1 - 15) << MISC_CTRL_SCB0_SIZE_SHIFT),
    );
    // Inbound BAR2 = RAM; BAR1 and BAR3 off.
    regs.write32(RC_BAR2_CONFIG_LO, (in_pci as u32 & !0xfff) | size_code);
    regs.write32(RC_BAR2_CONFIG_HI, (in_pci >> 32) as u32);
    rmw(RC_BAR1_CONFIG_LO, RC_BAR_SIZE_MASK, 0);
    rmw(RC_BAR3_CONFIG_LO, RC_BAR_SIZE_MASK, 0);
    // The root port as a PCI-PCI bridge, little-endian through BAR2.
    rmw(RC_CFG_PRIV1_ID_VAL3, CLASS_CODE_MASK, CLASS_BRIDGE);
    rmw(RC_CFG_VENDOR_SPECIFIC_REG1, ENDIAN_MODE_BAR2_MASK, 0);
    // Outbound window 0: CPU [cpu, cpu + size) -> PCIe [pci, ...), in MiB in BASE_LIMIT.
    regs.write32(MEM_WIN0_LO, out.pci as u32);
    regs.write32(MEM_WIN0_HI, (out.pci >> 32) as u32);
    let base_mb = out.cpu >> 20;
    let limit_mb = (out.cpu + out.size - 1) >> 20;
    regs.write32(
        MEM_WIN0_BASE_LIMIT,
        ((limit_mb as u32 & 0xfff) << 20) | ((base_mb as u32 & 0xfff) << 4),
    );
    regs.write32(MEM_WIN0_BASE_HI, (base_mb >> 12) as u32 & 0xff);
    regs.write32(MEM_WIN0_LIMIT_HI, (limit_mb >> 12) as u32 & 0xff);
    // The reference clock stays on (no L1 substates).
    rmw(HARD_DEBUG, 0, HARD_DEBUG_CLKREQ_DEBUG_ENABLE);

    // Release PERST# and wait for the link.
    rmw(RGR1_SW_INIT_1, SW_INIT_PERST, 0);
    sched::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    let up = |s: u32| s & STATUS_PHYLINKUP != 0 && s & STATUS_DL_ACTIVE != 0;
    let mut status = regs.read32(PCIE_STATUS);
    while !up(status) && t0.elapsed() < LINK_TIMEOUT {
        sched::sleep(Duration::from_millis(5));
        status = regs.read32(PCIE_STATUS);
    }
    if !up(status) {
        warn!(
            "pcie: {}: link down (status {status:#x}, revision {rev:#x})",
            node.name()
        );
        return None;
    }
    if status & STATUS_PORT_RC == 0 {
        warn!(
            "pcie: {}: controller is not in root complex mode",
            node.name()
        );
        return None;
    }
    let lnksta = regs.read32(0xbc) >> 16; // root port: PCIe capability's Link Status
    info!(
        "pcie: {} at {pa:#x}: link up, gen {} x{} (revision {rev:#x}); memory {:#x}..{:#x} -> PCIe {:#x}; RAM ({in_size:#x}) at PCIe {in_pci:#x}",
        node.name(),
        lnksta & 0xf,
        (lnksta >> 4) & 0x3f,
        out.cpu,
        out.cpu + out.size,
        out.pci,
    );
    Some(BrcmCfg {
        regs,
        root_bus: 0,
        lock: SpinLock::new(()),
    })
}

/// The inbound window from `dma-ranges` (`<flags pci-hi pci-lo cpu-hi cpu-lo size-hi size-lo>`):
/// its PCIe address, CPU address and size. The Raspberry Pi 4's firmware puts RAM at PCIe
/// 0x4_0000_0000 (`<0x02000000 0x4 0x0 0x0 0x0 0x1 0x0>`, 4 GiB), not at 0.
fn inbound_window(node: &Node) -> Option<(u64, u64, u64)> {
    let d = node.prop("dma-ranges")?;
    let c: alloc::vec::Vec<u32> = d
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_be_bytes(*c))
        .collect();
    let r = c.get(..7)?;
    let pci = (r[1] as u64) << 32 | r[2] as u64;
    let cpu = (r[3] as u64) << 32 | r[4] as u64;
    let size = (r[5] as u64) << 32 | r[6] as u64;
    (size > 0).then_some((pci, cpu, size))
}

fn inbound(node: &Node) -> Option<(u64, u64)> {
    inbound_window(node).map(|(pci, _, size)| (pci, size))
}

/// What to add to a CPU physical address to get the address a device behind this root complex
/// uses for it (the inbound window's PCIe address minus its CPU address).
pub fn dma_offset(node: &Node) -> u64 {
    inbound_window(node).map_or(0, |(pci, cpu, _)| pci.wrapping_sub(cpu))
}
