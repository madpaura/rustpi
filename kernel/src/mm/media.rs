//! The media pool: physically contiguous RAM below 4 GiB for devices that need large
//! contiguous buffers (the Amlogic video decoder's stream ring, workspace and pictures), taken
//! from the buddy allocator once, at late-init, only on machines with such a device
//! ([`reserve`]), and handed out by a first-fit allocator ([`alloc`], [`free`]).
//!
//! It is taken whole blocks at a time (at most 64 MiB each: the buddy's largest order), so a
//! decoder never fails for fragmentation after boot. The cost is the pool's size, taken from
//! applications whether a video plays or not; `vdec=off` takes nothing, `vdec=mem:N` sets the
//! size in MiB. At reserve time every line of it is cleaned and invalidated from the CPU's
//! caches: the devices that use it do not snoop them, and no dirty line of a former owner may be
//! written back over what a device writes later.

use alloc::vec::Vec;

use crate::arch::cpu;
use crate::mm::{PhysAddr, frame};
use crate::sync::SpinLock;

/// Largest block taken from the buddy (order 14: 64 MiB).
const CHUNK_ORDER: usize = frame::MAX_ORDER;
const CHUNK: u64 = (crate::mm::PAGE_SIZE as u64) << CHUNK_ORDER;
const LIMIT_4G: u64 = 1 << 32;

struct Pool {
    /// Blocks taken from the buddy.
    chunks: Vec<(u64, u64)>,
    /// Free ranges, sorted, merged.
    free: Vec<(u64, u64)>,
}

static POOL: SpinLock<Option<Pool>> = SpinLock::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// Already reserved.
    Exists,
    /// The buddy has no such block (or none below 4 GiB) for part of it.
    NoMemory { got: u64 },
}

/// Takes `bytes` (rounded up to 4 KiB) from the buddy, in blocks of at most 64 MiB below 4 GiB.
/// All or nothing.
pub fn reserve(bytes: u64) -> Result<u64, PoolError> {
    let mut g = POOL.lock();
    if g.is_some() {
        return Err(PoolError::Exists);
    }
    drop(g);
    let mut chunks: Vec<(u64, u64)> = Vec::new();
    let mut left = bytes.div_ceil(crate::mm::PAGE_SIZE as u64) * crate::mm::PAGE_SIZE as u64;
    // Blocks above 4 GiB are kept aside until the end (taken again they would be offered again).
    let mut high = Vec::new();
    let mut failed = false;
    while left > 0 {
        let size = left.min(CHUNK);
        let order = frame::order_for((size / crate::mm::PAGE_SIZE as u64) as usize);
        let Some(pa) = frame::alloc_order(order) else {
            failed = true;
            break;
        };
        let block = (crate::mm::PAGE_SIZE as u64) << order;
        if pa.as_u64() + block > LIMIT_4G {
            high.push((pa, order));
            if high.len() > 64 {
                failed = true;
                break;
            }
            continue;
        }
        // Only `size` of a block rounded up to its order is used; the rest goes back.
        let used = size.div_ceil(crate::mm::PAGE_SIZE as u64) * crate::mm::PAGE_SIZE as u64;
        if used < block {
            frame::free_pages(
                PhysAddr::new((pa.as_u64() + used) as usize),
                ((block - used) / crate::mm::PAGE_SIZE as u64) as usize,
            );
        }
        chunks.push((pa.as_u64(), used));
        left -= used;
    }
    for (pa, order) in high {
        frame::free_order(pa, order);
    }
    if failed {
        let got = chunks.iter().map(|c| c.1).sum();
        for (pa, size) in chunks {
            frame::free_pages(
                PhysAddr::new(pa as usize),
                (size / crate::mm::PAGE_SIZE as u64) as usize,
            );
        }
        return Err(PoolError::NoMemory { got });
    }
    for &(pa, size) in &chunks {
        cpu::dcache_clean_inval_poc(
            PhysAddr::new(pa as usize).to_virt().as_usize(),
            size as usize,
        );
    }
    let mut free = chunks.clone();
    free.sort_unstable();
    let total = chunks.iter().map(|c| c.1).sum();
    g = POOL.lock();
    *g = Some(Pool { chunks, free });
    Ok(total)
}

/// Whether the pool exists.
pub fn available() -> bool {
    POOL.lock().is_some()
}

/// `size` bytes aligned to `align` (a power of two); the physical address. `None` when no free
/// range holds it (or there is no pool).
pub fn alloc(size: u64, align: u64) -> Option<u64> {
    if size == 0 || !align.is_power_of_two() {
        return None;
    }
    let mut g = POOL.lock();
    let p = g.as_mut()?;
    for i in 0..p.free.len() {
        let (s, len) = p.free[i];
        let a = s.div_ceil(align) * align;
        if a + size > s + len {
            continue;
        }
        p.free.remove(i);
        if a > s {
            p.free.push((s, a - s));
        }
        if a + size < s + len {
            p.free.push((a + size, s + len - a - size));
        }
        p.free.sort_unstable();
        return Some(a);
    }
    None
}

/// Gives back what [`alloc`] gave (`size` as asked).
pub fn free(pa: u64, size: u64) {
    let mut g = POOL.lock();
    let Some(p) = g.as_mut() else {
        return;
    };
    let inside = p.chunks.iter().any(|&(c, l)| pa >= c && pa + size <= c + l);
    let overlaps = p.free.iter().any(|&(s, l)| pa < s + l && s < pa + size);
    if !inside || overlaps {
        crate::warn!(
            "media pool: free({:#x}, {:#x}) of memory not handed out",
            pa,
            size
        );
        return;
    }
    p.free.push((pa, size));
    p.free.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(p.free.len());
    for &(s, l) in &p.free {
        match merged.last_mut() {
            Some(m) if m.0 + m.1 == s => m.1 += l,
            _ => merged.push((s, l)),
        }
    }
    p.free = merged;
}

/// A block of the pool owned by reference count: it goes back to the pool when the last `Arc`
/// goes (the session that allocated it, and every VMO made over it: a picture a process still
/// maps, or a display still shows, is never handed out again). Pages follow each other.
#[derive(Debug)]
pub struct Block {
    pa: u64,
    size: u64,
}

impl Block {
    /// `size` bytes (whole pages) aligned to `align`, or `None` (see [`alloc`]).
    pub fn alloc(size: u64, align: u64) -> Option<alloc::sync::Arc<Block>> {
        let pa = alloc(size, align)?;
        Some(alloc::sync::Arc::new(Block { pa, size }))
    }

    pub fn pa(&self) -> u64 {
        self.pa
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The physical address of page `idx` (below `size / PAGE_SIZE`).
    pub fn page(&self, idx: usize) -> PhysAddr {
        PhysAddr::new(self.pa as usize + idx * crate::mm::PAGE_SIZE)
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        free(self.pa, self.size);
    }
}

/// (total, free, largest free range) in bytes.
pub fn stats() -> (u64, u64, u64) {
    match POOL.lock().as_ref() {
        Some(p) => (
            p.chunks.iter().map(|c| c.1).sum(),
            p.free.iter().map(|c| c.1).sum(),
            p.free.iter().map(|c| c.1).max().unwrap_or(0),
        ),
        None => (0, 0, 0),
    }
}

/// The pool's blocks (for the log).
pub fn chunks() -> Vec<(u64, u64)> {
    POOL.lock()
        .as_ref()
        .map_or(Vec::new(), |p| p.chunks.clone())
}
