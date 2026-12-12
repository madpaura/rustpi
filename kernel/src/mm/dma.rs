//! How far into RAM every DMA master can reach.
//!
//! A bus's `dma-ranges` say which physical memory its masters see. On the Raspberry Pi 4
//! (BCM2711) the `/soc` bus maps only the first GiB, so the VideoCore (the firmware mailbox,
//! VCHIQ) and the legacy DMA controller cannot reach RAM above it, while the board has up to
//! 8 GiB. Memory handed to devices (`PhysPages::zeroed_dma`, `DmaBuf`) is then taken below the
//! lowest such limit. On the Pi 3 the window covers all RAM and QEMU `virt` has no
//! `dma-ranges`: no limit, and allocations are as before.
//!
//! One limit for every device keeps this simple; a device with a wider window (the BCM2711's
//! PCIe: 3 GiB) merely gets lower memory than it needs.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{dtb, info, warn};

/// The limit (exclusive physical address), or `usize::MAX` for none.
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Reads every bus's `dma-ranges` and keeps the lowest limit below the end of RAM. Called once,
/// after `mm::init`, before any driver allocates device memory.
pub fn init(fdt: &dtb::Fdt) {
    let ram: alloc::vec::Vec<(u64, u64)> = fdt.memory_regions().collect();
    let (Some(base), Some(end)) = (
        ram.iter().map(|&(b, _)| b).min(),
        ram.iter().map(|&(b, l)| b + l).max(),
    ) else {
        return;
    };
    let mut limit = end;
    for bus in fdt.nodes() {
        let Ok(Some(windows)) = dtb::dma_windows(fdt, &bus) else {
            continue;
        };
        match reach(&windows, base) {
            Some(r) => limit = limit.min(r),
            None => warn!(
                "dma: {}: its dma-ranges do not map the start of RAM ({base:#x}); ignored",
                bus.name()
            ),
        }
    }
    if limit < end {
        LIMIT.store(limit as usize, Ordering::Relaxed);
        info!(
            "dma: device memory below {:#x} ({} MiB of {} MiB of RAM reachable by every bus)",
            limit,
            (limit - base) >> 20,
            ram.iter().map(|&(_, l)| l).sum::<u64>() >> 20
        );
    }
}

/// The end of the memory the windows map contiguously from `base`, or `None` if no window maps
/// `base` itself.
pub fn reach(windows: &[(u64, u64, u64)], base: u64) -> Option<u64> {
    let mut at = base;
    loop {
        let next = windows
            .iter()
            .filter(|&&(_, parent, size)| at >= parent && at - parent < size)
            .map(|&(_, parent, size)| parent + size)
            .max();
        match next {
            Some(n) if n > at => at = n,
            _ => break,
        }
    }
    (at > base).then_some(at)
}

/// The physical address device memory must end below, if the machine has such a limit.
pub fn limit() -> Option<usize> {
    match LIMIT.load(Ordering::Relaxed) {
        usize::MAX => None,
        l => Some(l),
    }
}
