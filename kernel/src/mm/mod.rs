//! Memory management: physical frames (buddy), kernel heap, page tables, address spaces.
//!
//! Public entry points for other subsystems:
//! * frames: [`frame::alloc_pages`], [`frame::free_pages`], [`frame::alloc_order`],
//!   [`frame::PhysPages`] (RAII, DMA-friendly)
//! * MMIO: [`ioremap`] -> [`mmio::MmioRegion`]
//! * large contiguous device buffers (the video decoder's): [`media`]
//! * kernel mappings: [`kernel_space`] (+ [`vm::vmap_reserve`] for VA)
//! * user address spaces: [`AddressSpace`] (TTBR0 + ASID)
//! * page tables: [`PageTable`], [`MapFlags`]

pub mod addr;
pub mod asid;
pub mod buddy;
pub mod dma;
pub mod frame;
pub mod heap;
pub mod kpage;
pub mod kstack;
pub mod layout;
pub mod media;
pub mod mmio;
pub mod vm;

use core::sync::atomic::{AtomicUsize, Ordering};

#[allow(unused_imports)]
pub use crate::arch::mmu::{MapError, MapFlags, PAGE_SIZE, PageTable};
pub use addr::{PhysAddr, VirtAddr};
#[allow(unused_imports)]
pub use vm::{AddressSpace, ioremap, kernel_space, virt_to_phys};

use crate::arch::mmu;
use crate::dtb::Fdt;
use layout::{DIRECT_MAP_BASE, KERNEL_VBASE};

mod sym {
    unsafe extern "C" {
        pub safe static __kernel_start: u8;
        pub safe static __text_end: u8;
        pub safe static __rodata_end: u8;
        pub safe static __kernel_end: u8;
    }
}

static KERNEL_PA: AtomicUsize = AtomicUsize::new(0);
/// The early bump area and the frame metadata (start, end of each), reserved at boot.
static BOOT_RANGES: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

/// Physical ranges the boot took for itself and reserved from the buddy: the early bump area
/// (the kernel's first page tables) and the frame metadata (buddy state, page descriptors).
pub fn boot_reservations() -> [(usize, usize); 2] {
    let r = |i: usize| BOOT_RANGES[i].load(Ordering::Relaxed);
    [(r(0), r(1)), (r(2), r(3))]
}

fn kstart() -> usize {
    &raw const sym::__kernel_start as usize
}
fn text_end() -> usize {
    &raw const sym::__text_end as usize
}
fn rodata_end() -> usize {
    &raw const sym::__rodata_end as usize
}
fn kend() -> usize {
    &raw const sym::__kernel_end as usize
}

/// Self-test builds: `fragment=K` on the command line leaves no free block of order `K` or
/// more for the whole run (one page held in every 2^K, `frame::fragment`), as a long-running
/// machine can be: everything from the first framebuffer on must cope (e2e display phase).
#[cfg(feature = "selftest")]
fn fragment_at_boot() {
    let Some(k) = crate::bootargs::value("fragment").and_then(|v| v.parse::<usize>().ok()) else {
        return;
    };
    let held = frame::fragment(k.clamp(1, buddy::MAX_ORDER));
    core::mem::forget(held);
    crate::info!(
        "mm: free memory fragmented for the run: no free block of order {} or more ({} KiB free)",
        k,
        frame::stats().free_pages * 4
    );
}

/// Self-tests of the boot-time placement arithmetic.
#[cfg(feature = "selftest")]
pub fn place_top_for_test(
    ram: &[(usize, usize)],
    holes: &[(usize, usize)],
    need: usize,
) -> Option<usize> {
    place_top(ram, holes, need)
}

/// Free pages in the buddy plus free inside kernel arenas (those are available to kernel
/// allocations only; user pages come from the buddy), as one consistent snapshot.
pub fn free_pages() -> usize {
    let (buddy, arenas) = kpage::free_pages();
    buddy + arenas
}

/// Size of the loaded kernel image in memory (including .bss).
pub fn kernel_image_size() -> usize {
    kend() - kstart()
}

/// Physical address of a kernel image virtual address.
pub fn kernel_virt_to_phys(va: usize) -> usize {
    va - KERNEL_VBASE + KERNEL_PA.load(Ordering::Relaxed)
}

/// Small fixed-capacity list of physical ranges (no heap during early boot).
struct Ranges<const N: usize> {
    items: [(usize, usize); N],
    len: usize,
}

impl<const N: usize> Ranges<N> {
    const fn new() -> Self {
        Self {
            items: [(0, 0); N],
            len: 0,
        }
    }
    /// Adds a range (empty ones are ignored); `false` when the list is full.
    fn try_push(&mut self, start: usize, end: usize) -> bool {
        if start >= end {
            return true;
        }
        if self.len == N {
            return false;
        }
        self.items[self.len] = (start, end);
        self.len += 1;
        true
    }

    /// Adds a RAM bank. Dropping one when the list is full is safe (that RAM is just not
    /// used), so it only warns.
    fn push_ram(&mut self, start: usize, end: usize) {
        if !self.try_push(start, end) {
            crate::warn!(
                "mm: more than {} RAM ranges, ignoring {:#x}..{:#x}",
                N,
                start,
                end
            );
        }
    }

    /// Adds a reserved range. Dropping one would hand memory that is not free (firmware's, the
    /// kernel's, the frame metadata) to the buddy: a full list stops the boot.
    fn push_reserved(&mut self, start: usize, end: usize) {
        if !self.try_push(start, end) {
            panic!("mm: more than {N} reserved ranges, cannot reserve {start:#x}..{end:#x}");
        }
    }
    fn as_slice(&self) -> &[(usize, usize)] {
        &self.items[..self.len]
    }
    fn sort(&mut self) {
        self.items[..self.len].sort_unstable();
    }
}

/// Calls `f` for every piece of `[start, end)` not covered by `holes` (sorted).
fn subtract(start: usize, end: usize, holes: &[(usize, usize)], mut f: impl FnMut(usize, usize)) {
    let mut cur = start;
    for &(hs, he) in holes {
        if he <= cur {
            continue;
        }
        if hs >= end {
            break;
        }
        if hs > cur {
            f(cur, hs);
        }
        cur = cur.max(he);
    }
    if cur < end {
        f(cur, end);
    }
}

/// Where to put `need` bytes (a page multiple) of boot-time metadata: the top of the highest
/// gap of `ram` (sorted ranges) not covered by `holes` (sorted) that holds it, so the metadata
/// stays clear of the low addresses where kernel arenas pack. `None` if no gap is large enough.
fn place_top(ram: &[(usize, usize)], holes: &[(usize, usize)], need: usize) -> Option<usize> {
    let mut best = None;
    for &(s, e) in ram {
        subtract(s, e, holes, |a, b| {
            if b - a >= need {
                best = Some(b - need);
            }
        });
    }
    best
}

/// The direct map's pieces: every RAM range (`ram`, sorted) less the `no-map` reserved ranges
/// (`no_map`, sorted, page aligned), with the kernel's text and rodata `[kernel_pa, ro_end_pa)`
/// read-only (W^X across aliases) and the rest read-write. `f(start, end, flags)` per piece.
fn direct_map_plan(
    ram: &[(usize, usize)],
    no_map: &[(usize, usize)],
    kernel_pa: usize,
    ro_end_pa: usize,
    mut f: impl FnMut(usize, usize, MapFlags),
) {
    for &(s, e) in ram {
        subtract(s, e, no_map, |s, e| {
            let mut map = |s: usize, e: usize, flags| {
                if s < e {
                    f(s, e, flags);
                }
            };
            map(s, e.min(kernel_pa), MapFlags::RW);
            map(s.max(kernel_pa), e.min(ro_end_pa), MapFlags::READ);
            map(s.max(ro_end_pa), e, MapFlags::RW);
        });
    }
}

/// Self-tests of the direct map's plan: `(start, end, read_only)` per piece.
#[cfg(feature = "selftest")]
pub fn direct_map_plan_for_test(
    ram: &[(usize, usize)],
    no_map: &[(usize, usize)],
    kernel_pa: usize,
    ro_end_pa: usize,
) -> alloc::vec::Vec<(usize, usize, bool)> {
    let mut v = alloc::vec::Vec::new();
    direct_map_plan(ram, no_map, kernel_pa, ro_end_pa, |s, e, f| {
        v.push((s, e, f == MapFlags::READ))
    });
    v
}

const fn align_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}
const fn align_down(v: usize, a: usize) -> usize {
    v & !(a - 1)
}

/// Builds the final kernel page tables, switches to them, and brings up the frame allocator
/// (the heap works as soon as this returns).
pub fn init(fdt: &Fdt, kernel_pa: usize) {
    KERNEL_PA.store(kernel_pa, Ordering::Relaxed);
    let kernel_end_pa = kernel_pa + kernel_image_size();

    let mut ram = Ranges::<16>::new();
    for (base, size) in fdt.memory_regions() {
        ram.push_ram(
            align_up(base as usize, PAGE_SIZE),
            align_down((base + size) as usize, PAGE_SIZE),
        );
    }
    ram.sort();
    assert!(ram.len > 0, "no RAM in device tree");

    let mut reserved = Ranges::<64>::new();
    let page_out = |s: u64, e: u64| {
        (
            align_down(s as usize, PAGE_SIZE),
            align_up(e as usize, PAGE_SIZE),
        )
    };
    reserved.push_reserved(kernel_pa, kernel_end_pa);
    let dtb_pa = fdt.as_ptr() as usize - DIRECT_MAP_BASE;
    let (s, e) = page_out(dtb_pa as u64, (dtb_pa + fdt.total_size()) as u64);
    reserved.push_reserved(s, e);
    if let Some((is, ie)) = fdt.initrd() {
        let (s, e) = page_out(is, ie);
        reserved.push_reserved(s, e);
    }
    // Firmware framebuffers too: they may sit in RAM without a reservation of their own.
    let fbs = fdt
        .find_compatible("simple-framebuffer")
        .flat_map(|n| n.reg().take(1));
    for (b, sz) in fdt
        .mem_reservations()
        .chain(fdt.reserved_memory())
        .chain(fbs)
    {
        let (s, e) = page_out(b, b.saturating_add(sz));
        reserved.push_reserved(s, e);
    }
    reserved.sort();
    // `no-map` reserved memory (the secure monitor's RAM on Amlogic boards): reserved above
    // like any other, and also left out of the direct map, so the CPU never reaches it, not
    // even speculatively (a normal-world access to secure RAM can raise an SError).
    let mut no_map = Ranges::<16>::new();
    for r in fdt.reserved_regions().filter(|r| r.no_map) {
        let (s, e) = page_out(r.base, r.base.saturating_add(r.size));
        no_map.push_reserved(s, e);
    }
    no_map.sort();
    let dtb_end = dtb_pa + fdt.total_size();
    for &(s, e) in no_map.as_slice() {
        let hit = |a: usize, b: usize| a < e && s < b;
        assert!(
            !hit(kernel_pa, kernel_end_pa) && !hit(dtb_pa, dtb_end),
            "mm: the kernel or the device tree was loaded inside no-map reserved memory {s:#x}..{e:#x}"
        );
        if let Some((is, ie)) = fdt.initrd() {
            assert!(
                !hit(is as usize, ie as usize),
                "mm: the initrd was loaded inside no-map reserved memory {s:#x}..{e:#x}"
            );
        }
        crate::info!(
            "mm: {:#x}..{:#x} is no-map reserved memory: not mapped",
            s,
            e
        );
    }

    // Early bump allocator: right after the image, inside the boot-mapped 1 GiB block, below
    // the next reserved range and inside the RAM region holding the kernel.
    let early_start = align_up(kernel_end_pa, PAGE_SIZE);
    let mut early_limit = align_down(kernel_pa, 1 << 30) + (1 << 30);
    if let Some(&(_, e)) = ram
        .as_slice()
        .iter()
        .find(|&&(s, e)| (s..e).contains(&kernel_pa))
    {
        early_limit = early_limit.min(e);
    }
    for &(s, _) in reserved.as_slice() {
        if s >= early_start {
            early_limit = early_limit.min(s);
        }
    }
    frame::early_init(early_start, early_limit);

    // Final kernel page tables.
    let mut kpt = PageTable::new_kernel().expect("mm: no memory for kernel page table");
    let ro_end_pa = kernel_pa + (rodata_end() - kstart());
    direct_map_plan(
        ram.as_slice(),
        no_map.as_slice(),
        kernel_pa,
        ro_end_pa,
        |s, e, flags| {
            kpt.map_huge(PhysAddr::new(s).to_virt(), PhysAddr::new(s), e - s, flags)
                .expect("mm: direct map");
        },
    );
    let sections = [
        (kstart(), text_end(), MapFlags::RX),
        (text_end(), rodata_end(), MapFlags::READ),
        (rodata_end(), kend(), MapFlags::RW),
    ];
    for (vs, ve, flags) in sections {
        let pa = PhysAddr::new(kernel_virt_to_phys(vs));
        kpt.map(VirtAddr::new(vs), pa, ve - vs, flags)
            .expect("mm: kernel image map");
    }
    let kernel_ttbr = kpt.ttbr();
    vm::set_kernel_space(kpt);

    // Translated through the buses' `ranges` (the Pi describes its UART at a bus address).
    // No console UART the console drives: none is mapped (output goes to the log history).
    let uart = crate::console::uart_from_dtb(fdt).map(|u| {
        let regs = vm::ioremap(u.pa, u.len.max(0x1000)).expect("mm: ioremap console");
        (u.kind, regs)
    });
    let empty = frame::alloc_zeroed_frame().expect("mm: no memory for empty TTBR0");
    vm::set_empty_ttbr0(empty.as_u64());
    crate::console::swap_uart(uart, || {
        // SAFETY: the new table maps the kernel image, the direct map (stacks, per-CPU data)
        // and the console at the addresses in use; TTBR0 identity mapping is no longer needed.
        unsafe { mmu::set_ttbr1(kernel_ttbr) };
        mmu::leave_identity_map(empty.as_u64());
    });

    // Buddy allocator over the whole RAM span. Its metadata (a byte per page) and the kernel
    // page descriptors (`kpage`, ~16 bytes per page) grow with RAM: they are carved out of the
    // highest free RAM gap that holds them, not from the early bump area (bounded by the next
    // reservation above the kernel, e.g. the initrd ~128 MiB up).
    let lo = ram.as_slice()[0].0 / PAGE_SIZE;
    let hi = ram.as_slice().iter().map(|r| r.1).max().unwrap_or(0) / PAGE_SIZE;
    let (es, ee) = frame::early_finish();
    reserved.push_reserved(es, ee);
    reserved.sort();
    let meta_bytes = align_up(hi - lo, PAGE_SIZE);
    let kmeta_bytes = align_up(kpage::table_bytes(lo, hi), PAGE_SIZE);
    let meta_pa = place_top(
        ram.as_slice(),
        reserved.as_slice(),
        meta_bytes + kmeta_bytes,
    )
    .expect("mm: no free RAM range holds the frame metadata");
    reserved.push_reserved(meta_pa, meta_pa + meta_bytes + kmeta_bytes);
    BOOT_RANGES[0].store(es, Ordering::Relaxed);
    BOOT_RANGES[1].store(ee, Ordering::Relaxed);
    BOOT_RANGES[2].store(meta_pa, Ordering::Relaxed);
    BOOT_RANGES[3].store(meta_pa + meta_bytes + kmeta_bytes, Ordering::Relaxed);
    reserved.sort();
    let kmeta = PhysAddr::new(meta_pa + meta_bytes);
    // SAFETY: the range was just reserved from RAM (direct-mapped by the tables above), so
    // nothing else uses it; the kernel page tables are zeroed as `kpage::init` requires.
    unsafe { core::ptr::write_bytes(kmeta.to_virt().as_mut_ptr::<u8>(), 0, kmeta_bytes) };
    // SAFETY: `meta_pa` starts a permanent reservation of (hi - lo) bytes or more; RAM pages
    // added below are unused by anything else (reserved ranges are excluded) and direct-mapped.
    let mut buddy =
        unsafe { buddy::Buddy::new(lo, hi, PhysAddr::new(meta_pa).to_virt().as_mut_ptr()) };
    for &(s, e) in ram.as_slice() {
        subtract(s, e, reserved.as_slice(), |a, b| {
            buddy.add_range(a / PAGE_SIZE, b / PAGE_SIZE)
        });
    }
    let (free, managed) = (buddy.free_count(), buddy.managed_count());
    frame::install(buddy);
    // SAFETY: `kmeta` starts a permanent, zeroed reservation of `table_bytes(lo, hi)` bytes
    // (page aligned), direct-mapped.
    unsafe { kpage::init(lo, hi, kmeta) };

    #[cfg(feature = "selftest")]
    fragment_at_boot();

    let total: usize = ram.as_slice().iter().map(|r| r.1 - r.0).sum();
    crate::info!(
        "mm: {} MiB RAM, {} KiB free in buddy ({} pages managed), kernel {:#x}..{:#x} ({} KiB), early tables {} KiB, frame metadata {} KiB at {:#x}",
        total >> 20,
        free * 4,
        managed,
        kernel_pa,
        kernel_end_pa,
        kernel_image_size() >> 10,
        (ee - es) >> 10,
        (meta_bytes + kmeta_bytes) >> 10,
        meta_pa
    );
}
