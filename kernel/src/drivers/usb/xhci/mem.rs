//! Memory the xHCI reads and writes, for coherent and non-coherent controllers.
//!
//! Two kinds, chosen per structure:
//!
//! * **Controller structures** (DCBAA, scratchpad array, ERST, command/event/transfer rings,
//!   input and output device contexts): [`Pool`] pages and 1 KiB chunks. The CPU and the
//!   controller both write them, a few bytes at a time, often concurrently (a TRB being
//!   written while the controller reads the one before it, events arriving while we read the
//!   last one), so cache maintenance by line would be wrong (a clean of a line we share with
//!   the controller writes stale bytes over its writes). On a non-coherent controller they are
//!   therefore mapped **Normal Non-cacheable** (a second mapping of the pages, in the vmap
//!   window; the pages are cleaned and invalidated from the cacheable direct map once, before
//!   the first use, and never touched through it again). Pages are never unmapped: freed ones
//!   go back to the pool's free lists, so the vmap window is used once per page ever needed.
//! * **Data buffers** ([`Bounce`]): ordinary cacheable pages from the direct map, owned whole
//!   (no line is shared with other data), with explicit maintenance around each transfer on a
//!   non-coherent controller: OUT data cleaned to the point of coherency before the TRB is
//!   published; IN buffers cleaned and invalidated before (no dirty line can later be written
//!   back over what the controller wrote) and invalidated again after the completion event
//!   (lines speculatively loaded during the transfer are dropped).
//! * **Scratchpad buffers**: the controller's private memory, never read or written by the
//!   CPU: zeroed, cleaned and invalidated once, then only handed to the controller.
//!
//! A coherent controller (`dma-coherent`, PCI on QEMU) gets the direct map for everything and
//! no maintenance. Bus addresses are physical addresses plus the platform's `dma_delta`.
//! Accesses to controller structures are volatile, never Rust references.

use alloc::vec::Vec;
use core::arch::asm;

use crate::arch::cpu;
use crate::mm::frame::{self, PhysPages};
use crate::mm::{MapFlags, PAGE_SIZE, PhysAddr, kernel_space, vm};
use crate::sync::SpinLock;

/// Size of a small piece of controller memory (a ring of 64 TRBs, the ERST).
pub const CHUNK: usize = 1024;

/// A write barrier for memory the controller reads, before a cycle bit or a doorbell: every
/// earlier store (Normal memory, cacheable or not) is complete before any later one, Device
/// memory included.
#[inline(always)]
pub fn wmb() {
    // SAFETY: a barrier only.
    unsafe { asm!("dsb st", options(nostack, preserves_flags)) };
}

/// A read barrier: loads after it see at least what the controller had written when the loads
/// before it (an event's cycle bit) were performed.
#[inline(always)]
pub fn rmb() {
    // SAFETY: a barrier only.
    unsafe { asm!("dsb ld", options(nostack, preserves_flags)) };
}

/// A piece of controller memory: its CPU address (uncached or direct map) and bus address.
#[derive(Clone, Copy, Debug)]
pub struct Mem {
    va: usize,
    bus: u64,
    len: usize,
}

impl Mem {
    pub fn bus(&self) -> u64 {
        self.bus
    }

    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn ptr<T>(&self, off: usize) -> *mut T {
        assert!(
            off + core::mem::size_of::<T>() <= self.len
                && off.is_multiple_of(core::mem::align_of::<T>()),
            "xhci memory access out of bounds"
        );
        (self.va + off) as *mut T
    }

    #[inline]
    pub fn read32(&self, off: usize) -> u32 {
        // SAFETY: in bounds and aligned (checked); the memory is owned by the pool entry this
        // `Mem` came from and stays mapped for the kernel's lifetime.
        unsafe { self.ptr::<u32>(off).read_volatile() }
    }

    #[inline]
    pub fn write32(&self, off: usize, v: u32) {
        // SAFETY: as in `read32`.
        unsafe { self.ptr::<u32>(off).write_volatile(v) }
    }

    #[inline]
    pub fn write64(&self, off: usize, v: u64) {
        // SAFETY: as in `read32`.
        unsafe { self.ptr::<u64>(off).write_volatile(v) }
    }

    /// Fills the whole piece with zeros (volatile, so never `dc zva` on whatever mapping).
    pub fn zero(&self) {
        for off in (0..self.len).step_by(8) {
            self.write64(off, 0);
        }
    }

    /// Copies `words.len()` dwords in from `off`.
    pub fn write_words(&self, off: usize, words: &[u32]) {
        for (i, w) in words.iter().enumerate() {
            self.write32(off + 4 * i, *w);
        }
    }

    /// Reads `out.len()` dwords from `off`.
    pub fn read_words(&self, off: usize, out: &mut [u32]) {
        for (i, w) in out.iter_mut().enumerate() {
            *w = self.read32(off + 4 * i);
        }
    }

    /// The sub-piece `[off, off + len)`.
    pub fn sub(&self, off: usize, len: usize) -> Mem {
        assert!(off + len <= self.len, "xhci memory sub-range out of bounds");
        Mem {
            va: self.va + off,
            bus: self.bus + off as u64,
            len,
        }
    }
}

struct Free {
    pages: Vec<Mem>,
    chunks: Vec<Mem>,
}

/// Controller memory of one controller.
pub struct Pool {
    coherent: bool,
    delta: u64,
    /// The controller cannot address above 4 GiB (HCCPARAMS1.AC64 clear).
    low32: bool,
    free: SpinLock<Free>,
}

impl Pool {
    pub fn new(coherent: bool, delta: u64, low32: bool) -> Pool {
        Pool {
            coherent,
            delta,
            low32,
            free: SpinLock::new(Free {
                pages: Vec::new(),
                chunks: Vec::new(),
            }),
        }
    }

    pub fn coherent(&self) -> bool {
        self.coherent
    }

    /// The bus address of physical address `pa`, `None` if the controller cannot reach it.
    pub fn bus_of(&self, pa: PhysAddr) -> Option<u64> {
        let b = pa.as_u64().checked_add(self.delta)?;
        (!self.low32 || b < 1 << 32).then_some(b)
    }

    /// A new page, mapped as the controller's memory must be (never freed: see the module).
    fn new_page(&self) -> Option<Mem> {
        let pages = PhysPages::zeroed_dma(1)?;
        let bus = self.bus_of(pages.pa())?;
        let va = if self.coherent {
            pages.as_mut_ptr() as usize
        } else {
            // No dirty line of these pages may stay in a cache (written back over the
            // controller's writes later), and no clean one may be hit through the alias.
            cpu::dcache_clean_inval_poc(pages.as_mut_ptr() as usize, PAGE_SIZE);
            let va = vm::vmap_reserve(PAGE_SIZE)?;
            kernel_space()
                .map(va, pages.pa(), PAGE_SIZE, MapFlags::RW | MapFlags::UNCACHED)
                .ok()?;
            va.as_usize()
        };
        let _ = pages.leak();
        Some(Mem {
            va,
            bus,
            len: PAGE_SIZE,
        })
    }

    /// A zeroed page of controller memory (page aligned).
    pub fn page(&self) -> Option<Mem> {
        let reused = self.free.lock().pages.pop();
        let m = match reused {
            Some(m) => m,
            None => self.new_page()?,
        };
        m.zero();
        Some(m)
    }

    /// A zeroed [`CHUNK`] of controller memory (aligned to its size, inside one page).
    pub fn chunk(&self) -> Option<Mem> {
        let reused = self.free.lock().chunks.pop();
        let m = match reused {
            Some(m) => m,
            None => {
                let p = self.page()?;
                let mut f = self.free.lock();
                // Never grown with the spinlock held beyond the few entries reserved here.
                for i in 1..PAGE_SIZE / CHUNK {
                    f.chunks.push(p.sub(i * CHUNK, CHUNK));
                }
                p.sub(0, CHUNK)
            }
        };
        m.zero();
        Some(m)
    }

    /// Gives back a page from [`Pool::page`] once the controller no longer uses it.
    pub fn put_page(&self, m: Mem) {
        self.free.lock().pages.push(m);
    }

    /// Gives back a chunk from [`Pool::chunk`] once the controller no longer uses it.
    pub fn put_chunk(&self, m: Mem) {
        self.free.lock().chunks.push(m);
    }

    /// Cleans `[va, va + len)` before the controller reads it (non-coherent only).
    pub fn to_device(&self, va: usize, len: usize) {
        if !self.coherent && len > 0 {
            cpu::dcache_clean_poc(va, len);
        }
    }

    /// Cleans and invalidates `[va, va + len)`: before the controller writes it (no dirty
    /// line left to be written back over its data) and after (no stale line left to read).
    pub fn for_device_write(&self, va: usize, len: usize) {
        if !self.coherent && len > 0 {
            cpu::dcache_clean_inval_poc(va, len);
        }
    }
}

/// Order of the largest bounce buffer: 16 pages, 64 KiB, aligned to its size so that one TRB
/// covers it (a TRB's buffer may not cross a 64 KiB boundary).
pub const BIG_ORDER: usize = 4;
pub const BIG: usize = PAGE_SIZE << BIG_ORDER;

/// A data buffer: one page, or 64 KiB aligned to 64 KiB, in cacheable memory.
pub struct Bounce {
    pa: PhysAddr,
    order: usize,
    bus: u64,
}

impl Bounce {
    pub fn new(pool: &Pool, order: usize) -> Option<Bounce> {
        let pa = match crate::mm::dma::limit() {
            Some(limit) => frame::alloc_order_below(order, limit)?,
            None => frame::alloc_order(order)?,
        };
        match pool.bus_of(pa) {
            Some(bus) => Some(Bounce { pa, order, bus }),
            None => {
                frame::free_order(pa, order);
                None
            }
        }
    }

    pub fn cap(&self) -> usize {
        PAGE_SIZE << self.order
    }

    pub fn bus(&self) -> u64 {
        self.bus
    }

    pub fn va(&self) -> usize {
        self.pa.to_virt().as_usize()
    }

    /// Copies `src` to the start of the buffer.
    pub fn fill(&self, src: &[u8]) {
        assert!(src.len() <= self.cap());
        // SAFETY: the buffer is owned by `self`, mapped through the direct map, at least
        // `src.len()` bytes long, and cannot overlap `src` (a caller's memory).
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), self.va() as *mut u8, src.len()) };
    }

    /// Copies the start of the buffer to `dst`.
    pub fn copy_out(&self, dst: &mut [u8]) {
        assert!(dst.len() <= self.cap());
        // SAFETY: as in `fill`, reversed.
        unsafe { core::ptr::copy_nonoverlapping(self.va() as *const u8, dst.as_mut_ptr(), dst.len()) };
    }

    /// The first `len` bytes, read in place (interrupt context, for report callbacks).
    pub fn bytes(&self, len: usize) -> &[u8] {
        assert!(len <= self.cap());
        // SAFETY: owned and mapped as above; the controller has finished writing these bytes
        // (the caller saw the completion event and invalidated them) and writes nothing more
        // until the caller queues the next transfer, after the slice is dropped.
        unsafe { core::slice::from_raw_parts(self.va() as *const u8, len) }
    }
}

impl Drop for Bounce {
    fn drop(&mut self) {
        frame::free_order(self.pa, self.order);
    }
}

/// Pages the controller owns outright (scratchpad buffers): never touched by the CPU again.
pub fn scratch_page(pool: &Pool) -> Option<u64> {
    let p = PhysPages::zeroed_dma(1)?;
    let bus = pool.bus_of(p.pa())?;
    // Zeroes written through the cache must reach memory before the controller uses the
    // page, and no dirty line may be evicted over its writes later.
    cpu::dcache_clean_inval_poc(p.as_mut_ptr() as usize, PAGE_SIZE);
    let _ = p.leak();
    Some(bus)
}
