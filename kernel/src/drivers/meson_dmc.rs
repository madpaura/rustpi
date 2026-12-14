//! The Amlogic G12/SM1 DDR memory controller's register block (DMC, 0xFF63_8000 on the BPI-M5 /
//! M2 Pro): only its request-enable word, DMC_REQ_CTRL at offset 0, one bit per client port. The
//! video decoder closes its port before its power domain is isolated and opens it after
//! (`vibe_vdec::regs::DMC_REQ_CTRL`); other bits belong to other clients, so every change is a
//! read-modify-write under one lock. (The canvas table at DMC + 0x48 is `meson_canvas`'s.)
//!
//! Found from the device tree, never a constant: U-Boot's tree names the block as the `vpu`
//! node's "dmc" `reg`; Linux's tree has the canvas table node (`video-lut@48`, `amlogic,canvas`)
//! at DMC + 0x48 inside the DMC's bus.

use vibe_fdt::Fdt;

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};

/// Bytes mapped: DMC_REQ_CTRL only.
const SPAN: usize = 4;
/// Where Linux's canvas node lies in the DMC block.
const CANVAS_OFFSET: u64 = 0x48;

static DMC: Once<Option<MmioRegion>> = Once::new();
static LOCK: SpinLock<()> = SpinLock::new(());

/// The DMC block's physical address from the tree.
pub fn find(fdt: &Fdt<'_>) -> Option<u64> {
    if let Some(vpu) = fdt.find_available("amlogic,meson-g12a-vpu").next()
        && let Some(i) = vpu.prop_strs("reg-names").position(|n| n == "dmc")
        && let Some((pa, len)) = fdt.translate_reg(&vpu).nth(i)
        && len >= SPAN as u64
    {
        return Some(pa);
    }
    let canvas = fdt.find_available(super::meson_canvas::COMPATIBLE).next()?;
    let (pa, _) = fdt.translate_reg(&canvas).next()?;
    pa.checked_sub(CANVAS_OFFSET)
}

fn regs() -> Option<&'static MmioRegion> {
    DMC.call_once(|| {
        let pa = find(crate::dtb::get())?;
        mm::ioremap(pa as usize, SPAN).ok()
    })
    .as_ref()
}

/// Whether the machine has a DMC block in its tree.
pub fn available() -> bool {
    regs().is_some()
}

/// Reads the register at `off` (only DMC_REQ_CTRL, 0, is mapped).
pub fn read(off: usize) -> Option<u32> {
    let r = regs()?;
    (off + 4 <= SPAN).then(|| r.read32(off))
}

/// Read-modify-write of the register at `off` under the lock; the value written.
pub fn update(off: usize, clear: u32, set: u32) -> Option<u32> {
    let r = regs()?;
    if off + 4 > SPAN {
        return None;
    }
    let _g = LOCK.lock();
    let v = (r.read32(off) & !clear) | set;
    r.write32(off, v);
    // Read back: the port state has taken effect before the caller goes on (to the isolation).
    let _ = r.read32(off);
    Some(v)
}
