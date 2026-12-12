//! The boot device tree. The parser itself is `vibe-fdt` (shared with the UEFI loader and host
//! tests): zero-allocation, bounds-checked; a malformed blob ends iteration instead of
//! panicking. This module owns the global instance.
//!
//! Typical driver use:
//! ```ignore
//! for node in dtb::get().find_compatible("virtio,mmio") {
//!     let (pa, len) = node.reg().next().unwrap();
//!     let irq = dtb::irq_spec(dtb::get(), &node, 0).unwrap(); // IrqSpec { intid, trigger }
//! }
//! ```

use crate::sync::Once;

pub use vibe_fdt::{DtbError, IrqSpec, Node, Trigger};

/// The boot device tree (it lives as long as the kernel).
pub type Fdt = vibe_fdt::Fdt<'static>;

static FDT: Once<Fdt> = Once::new();

/// The boot device tree; panics if called before [`init`].
pub fn get() -> &'static Fdt {
    FDT.get().expect("device tree not initialised")
}

/// Parses the blob at `virt` and publishes it as the global device tree.
///
/// # Safety
/// `virt` must point to a device tree blob that stays mapped and unmodified forever.
pub unsafe fn init(virt: *const u8) -> Result<&'static Fdt, DtbError> {
    // SAFETY: forwarded from the caller.
    let fdt = unsafe { from_ptr(virt)? };
    FDT.set(fdt).map_err(|_| DtbError::BadVersion)
}

/// Validates the blob at `ptr`.
///
/// # Safety
/// `ptr` must point to readable memory holding a DTB (at least its header, and then
/// `totalsize` bytes) that stays valid and unmodified forever.
pub unsafe fn from_ptr(ptr: *const u8) -> Result<Fdt, DtbError> {
    // SAFETY: the caller guarantees the header is readable.
    let hdr = unsafe { core::slice::from_raw_parts(ptr, vibe_fdt::HEADER_SIZE) };
    let total = vibe_fdt::total_size(hdr)?.max(vibe_fdt::HEADER_SIZE);
    // SAFETY: the caller guarantees `totalsize` bytes are readable for the kernel's lifetime.
    let data = unsafe { core::slice::from_raw_parts(ptr, total) };
    vibe_fdt::Fdt::new(data)
}

/// Compatibles of GIC interrupt parents (3-cell specifiers).
const GIC_COMPATS: &[&str] = &[
    "arm,gic-v3",
    "arm,cortex-a15-gic",
    "arm,gic-400",
    "arm,cortex-a9-gic",
    "arm,cortex-a7-gic",
];

/// Decodes one raw specifier (`cells`) of controller `parent` into a flat interrupt number.
///
/// * GIC (and no parent at all, the pre-Pi assumption): `<type num flags>`, SPI -> +32,
///   PPI -> +16, flags & 3 means edge.
/// * `brcm,bcm2836-l1-intc`: `<source flags>` -> `16 + source`, level.
/// * `brcm,bcm2836-armctrl-ic`: `<bank irq>` -> `32 + 32 * bank + irq`, level.
fn decode_irq(parent: Option<&Node>, cells: &[u32]) -> Option<IrqSpec> {
    if let Some(p) = parent {
        if p.is_compatible("brcm,bcm2836-l1-intc") {
            return Some(IrqSpec {
                intid: 16u32.wrapping_add(*cells.first()?),
                trigger: Trigger::Level,
            });
        }
        if p.is_compatible("brcm,bcm2836-armctrl-ic") {
            let (bank, irq) = (*cells.first()?, *cells.get(1)?);
            return Some(IrqSpec {
                intid: 32u32.wrapping_add(bank.wrapping_mul(32)).wrapping_add(irq),
                trigger: Trigger::Level,
            });
        }
        // Unknown parent: only GICs are understood.
        if !GIC_COMPATS.iter().any(|c| p.is_compatible(c)) {
            return None;
        }
    }
    let [kind, num, flags] = *cells else {
        return None;
    };
    let intid = match kind {
        0 => num.wrapping_add(32),
        1 => num.wrapping_add(16),
        _ => num,
    };
    let trigger = if flags & 0x3 != 0 {
        Trigger::Edge
    } else {
        Trigger::Level
    };
    Some(IrqSpec { intid, trigger })
}

/// The `index`th interrupt of `node`, decoded through its interrupt parent (see [`decode_irq`]).
pub fn irq_spec(fdt: &vibe_fdt::Fdt<'_>, node: &Node, index: usize) -> Option<IrqSpec> {
    fdt.interrupt_specs(node)
        .nth(index)
        .and_then(|raw| decode_irq(raw.parent.as_ref(), raw.cells()))
}

/// One `dma-ranges` window: (bus address, CPU physical address, size).
pub type DmaWindow = (u64, u64, u64);

/// The `dma-ranges` of `bus` as (bus address, CPU physical address, size) windows.
/// `Ok(None)`: no property, or an empty one (bus address = physical address, the device tree's
/// rule). `Err(())`: values of more than two cells, which this code does not read (a PCI bus).
pub fn dma_windows(
    fdt: &vibe_fdt::Fdt<'_>,
    bus: &Node,
) -> Result<Option<alloc::vec::Vec<DmaWindow>>, ()> {
    let ranges = match bus.prop("dma-ranges") {
        None | Some([]) => return Ok(None),
        Some(r) => r,
    };
    let (cac, csc) = bus.child_cells();
    let pac = fdt.parent_of(bus).map_or(2, |p| p.child_cells().0);
    let (cac, pac, csc) = (cac as usize, pac as usize, csc as usize);
    let stride = 4 * (cac + pac + csc);
    if stride == 0 || cac > 2 || pac > 2 || csc > 2 {
        return Err(());
    }
    let cells = |off: usize, n: usize| -> Option<u64> {
        (0..n).try_fold(0u64, |acc, i| {
            let b = ranges.get(off + 4 * i..off + 4 * i + 4)?;
            Some(acc << 32 | u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64)
        })
    };
    let mut v = alloc::vec::Vec::new();
    let mut off = 0;
    while off + stride <= ranges.len() {
        let child = cells(off, cac).ok_or(())?;
        let parent = cells(off + 4 * cac, pac).ok_or(())?;
        let size = cells(off + 4 * (cac + pac), csc).ok_or(())?;
        v.push((child, parent, size));
        off += stride;
    }
    Ok(Some(v))
}

/// The address a DMA master on `node`'s bus uses for physical address `pa`: the parent bus's
/// `dma-ranges` ([`dma_windows`]). Without `dma-ranges`, or with an empty one, the bus address
/// is the physical address (the device tree's rule). The Raspberry Pi's 0xc000_0000 alias (the
/// uncached view the VideoCore and its USB controller use) comes from its `/soc` `dma-ranges`,
/// in the firmware's tree and in xtask's (`rpi3::tree`).
pub fn dma_address(fdt: &vibe_fdt::Fdt<'_>, node: &Node, pa: u64) -> Option<u64> {
    let bus = fdt.parent_of(node)?;
    let Some(windows) = dma_windows(fdt, &bus).ok()? else {
        return Some(pa);
    };
    windows
        .iter()
        .find(|&&(_, parent, size)| pa >= parent && pa - parent < size)
        .and_then(|&(child, parent, _)| child.checked_add(pa - parent))
}
