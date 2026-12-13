//! Kernel entry.
//!
//! The image starts with a Linux arm64 `Image` header so QEMU's `-kernel` loader treats it as a
//! Linux kernel: it is loaded at a 2 MiB aligned address, entered with the MMU off, `x0` = DTB
//! physical address, and `-initrd`/`-append` are described in `/chosen`.
//!
//! Boot flow (primary CPU):
//! 1. record the entry timestamp, drop from EL2 to EL1 if needed;
//! 2. build tiny early page tables in `.boot_pt` (MMU still off):
//!    * TTBR0: identity map of the 1 GiB blocks holding the kernel and the DTB (+ device block 0
//!      for the earliest console),
//!    * TTBR1: the same blocks through the direct map, and the kernel image at its link address
//!      (2 MiB blocks);
//! 3. enable the MMU, jump to the link address, clear `.bss`, switch to the boot stack;
//! 4. `kmain(dtb_pa, kernel_pa, entry_ticks, entry_el)`; Rust then builds the real page tables.
//!
//! Secondary CPUs enter at `secondary_entry` (PSCI CPU_ON) with `x0` = physical address of a
//! [`SecondaryBoot`] block, reuse the identity map, and switch straight to the final TTBR1.

use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU64;

use crate::arch::mmu;
use crate::mm::layout::DIRECT_MAP_BASE;

/// Boot stack of CPU 0 (becomes CPU 0's idle thread stack). 64 KiB aligned: the exception entry
/// stack-overflow check requires bit 15 of a valid SP to be 1, so only the upper 32 KiB is used.
#[repr(C, align(65536))]
pub struct BootStack(UnsafeCell<[u8; BOOT_STACK_SIZE]>);
pub const BOOT_STACK_SIZE: usize = 65536;

// SAFETY: only CPU 0 uses the boot stack, as its stack; it is never accessed as data.
unsafe impl Sync for BootStack {}

pub static BOOT_STACK: BootStack = BootStack(UnsafeCell::new([0; BOOT_STACK_SIZE]));

/// Four page-table pages: L0, shared L1 (identity + direct map), kernel L1, kernel L2.
#[repr(C, align(4096))]
pub struct BootPageTables(UnsafeCell<[u64; 4 * 512]>);

// SAFETY: written only by the boot CPU with the MMU off, read afterwards by the MMU only.
unsafe impl Sync for BootPageTables {}

#[unsafe(link_section = ".boot_pt")]
pub static BOOT_PT: BootPageTables = BootPageTables(UnsafeCell::new([0; 4 * 512]));

/// Physical address of the [`SecondaryBoot`] block for the one CPU being released through a
/// spin table (the Raspberry Pi firmware / QEMU `raspi3b` stub). `spin_entry` reads it with the
/// MMU off. The spin table passes no context (`x0` = 0), so the block travels in this slot.
///
/// There is exactly one slot: `smp::start_cpu` releases one CPU at a time and waits until it is
/// online before releasing the next, so the slot is never rewritten while a CPU may still read
/// it. Alone on its own cache line so cleaning it to the PoC touches nothing else.
#[repr(C, align(128))]
pub struct SpinSlot(pub AtomicU64);

pub static SPIN_SLOT: SpinSlot = SpinSlot(AtomicU64::new(0));

/// Handed to a secondary CPU through PSCI CPU_ON's context argument (physical address).
#[repr(C)]
pub struct SecondaryBoot {
    pub ttbr1: u64,
    pub stack_top: u64,
    pub percpu: u64,
    pub cpu_index: u64,
}

impl BootStack {
    pub fn top(&self) -> usize {
        self.0.get() as usize + BOOT_STACK_SIZE
    }
}

/// Tables that replace the early 1 GiB Normal blocks ([`restrict_early_map`]): one L2 per
/// restricted block, plus 4 KiB-granular L3 tables for 2 MiB chunks that RAM covers only partly.
const EARLY_L2: usize = 2;
const EARLY_L3: usize = 8;

#[repr(C, align(4096))]
struct EarlyTables(UnsafeCell<[[u64; 512]; EARLY_L2 + EARLY_L3]>);

// SAFETY: written only by the boot CPU in `restrict_early_map`, before any other CPU runs;
// afterwards read by the MMU only (secondaries switch on their MMU through these tables).
unsafe impl Sync for EarlyTables {}

static EARLY_TABLES: EarlyTables = EarlyTables(UnsafeCell::new([[0; 512]; EARLY_L2 + EARLY_L3]));

/// What [`restrict_early_map`] did, for the boot log.
#[derive(Clone, Copy, Debug, Default)]
pub struct EarlyMapReport {
    /// 1 GiB blocks replaced by RAM-only tables.
    pub restricted: usize,
    /// Blocks left whole: no table left for them (mapping unchanged from the boot assembly).
    pub kept_whole: usize,
    /// 2 MiB chunks mapped whole although RAM covers them only partly (no L3 table left).
    pub rounded_chunks: usize,
    /// 2 MiB chunks mapped whole although they hold `no-map` memory (no L3 table left).
    pub no_map_chunks: usize,
}

/// Narrows the boot assembly's 1 GiB Normal blocks (identity map == direct map) to the physical
/// ranges in `keep` (RAM, the kernel image, the device tree), in 2 MiB blocks and 4 KiB pages,
/// less the ranges in `avoid` (the device tree's `no-map` reserved memory, rounded out to pages:
/// e.g. the secure monitor's RAM, which lies in the kernel's 1 GiB block on Amlogic boards).
///
/// The assembly cannot know where RAM ends, so it maps the whole 1 GiB block holding the kernel
/// (and the one holding the DTB) as cacheable, executable memory. On the Raspberry Pi that block
/// also holds the peripherals (0x3f00_0000..): the CPU may then prefetch or speculatively read
/// device registers. QEMU never shows it; real hardware can. Runs first thing in `kmain`, once
/// the device tree is readable, with one CPU and IRQs masked. `kernel_pa` is the physical load
/// address of the image (the tables are found through it, before `mm` knows it).
///
/// The window before this runs (from the MMU switch-on in the assembly: clearing `.bss`,
/// validating the device tree, the earliest console) still has the whole block mapped, `no-map`
/// ranges included; the code there touches only the image, its stack and the device tree.
pub fn restrict_early_map(
    kernel_pa: usize,
    keep: &[(u64, u64)],
    avoid: &[(u64, u64)],
) -> EarlyMapReport {
    const GIB: u64 = 1 << 30;
    const MIB2: u64 = 2 << 20;
    const PAGE: u64 = 4096;
    let mut report = EarlyMapReport::default();
    let to_pa = |va: usize| (va - crate::mm::layout::KERNEL_VBASE + kernel_pa) as u64;
    let covered = |s: u64, e: u64| -> u64 {
        // Largest part of [s, e) inside a single `keep` range: a chunk covered only by several
        // ranges together is mapped page by page, which is still exact.
        keep.iter()
            .map(|&(b, len)| {
                let (b2, e2) = (b.max(s), b.saturating_add(len).min(e));
                e2.saturating_sub(b2)
            })
            .max()
            .unwrap_or(0)
    };
    let kept = |s: u64, e: u64| {
        keep.iter()
            .any(|&(b, len)| b < e && s < b.saturating_add(len))
    };
    let avoid_range = |b: u64, len: u64| {
        (
            b & !(PAGE - 1),
            b.saturating_add(len)
                .checked_next_multiple_of(PAGE)
                .unwrap_or(u64::MAX),
        )
    };
    let avoided = |s: u64, e: u64| {
        avoid.iter().any(|&(b, len)| {
            let (b, be) = avoid_range(b, len);
            b < e && s < be
        })
    };
    let inside_avoided = |s: u64, e: u64| {
        avoid.iter().any(|&(b, len)| {
            let (b, be) = avoid_range(b, len);
            b <= s && e <= be
        })
    };

    let l1 = (BOOT_PT.0.get() as *mut u64).wrapping_add(512);
    let tables = EARLY_TABLES.0.get() as *mut [u64; 512];
    let (mut next_l2, mut next_l3) = (0, EARLY_L2);
    for i in 0..512 {
        // SAFETY: `l1` is the shared L1 page of BOOT_PT (page 1 of 4), written by the boot
        // assembly and mapped read-write through the kernel image; only this CPU runs.
        let desc = unsafe { l1.add(i).read_volatile() };
        if !mmu::is_boot_normal_block(desc) {
            continue;
        }
        if next_l2 == EARLY_L2 {
            report.kept_whole += 1;
            continue;
        }
        // SAFETY: EARLY_TABLES is zeroed `.bss`; each table index is handed out once.
        let l2 = unsafe { &mut *tables.add(next_l2) };
        next_l2 += 1;
        let base = mmu::desc_addr(desc);
        debug_assert_eq!(base % GIB, 0);
        for (c, slot) in l2.iter_mut().enumerate() {
            let s = base + c as u64 * MIB2;
            let e = s + MIB2;
            if !kept(s, e) || inside_avoided(s, e) {
                continue;
            }
            let part_avoided = avoided(s, e);
            if (covered(s, e) == MIB2 && !part_avoided) || next_l3 == EARLY_L2 + EARLY_L3 {
                if covered(s, e) != MIB2 {
                    report.rounded_chunks += 1;
                }
                if part_avoided {
                    report.no_map_chunks += 1;
                }
                *slot = s | mmu::BOOT_NORMAL_BLOCK;
                continue;
            }
            // SAFETY: as above, one L3 table per partly covered chunk.
            let l3 = unsafe { &mut *tables.add(next_l3) };
            next_l3 += 1;
            for (p, page) in l3.iter_mut().enumerate() {
                let ps = s + p as u64 * PAGE;
                if kept(ps, ps + PAGE) && !avoided(ps, ps + PAGE) {
                    *page = ps | mmu::BOOT_NORMAL_PAGE;
                }
            }
            *slot = to_pa(l3.as_ptr() as usize) | mmu::BOOT_TABLE;
        }
        let new = to_pa(l2.as_ptr() as usize) | mmu::BOOT_TABLE;
        // Break-before-make: the code, stack and data in use here are reached through the
        // kernel image mapping (TTBR1 L0[511]), never through this block, and `keep` is a copy.
        // SAFETY: valid entry of the shared L1 page; barriers order the walker's view.
        unsafe {
            l1.add(i).write_volatile(0);
            core::arch::asm!(
                "dsb ishst",
                "tlbi vmalle1",
                "dsb ish",
                "isb",
                options(nostack, preserves_flags)
            );
            l1.add(i).write_volatile(new);
            core::arch::asm!("dsb ishst", "isb", options(nostack, preserves_flags));
        }
        report.restricted += 1;
    }
    report
}

/// Tables for the early console's device page ([`map_early_device`]): an L2 for a 1 GiB block
/// the boot tables do not map at all, and an L3 for the UART's 2 MiB chunk. Kept apart from
/// [`EARLY_TABLES`] so that narrowing the early map never runs out of tables because of the
/// console, nor the console because of it.
#[repr(C, align(4096))]
struct EarlyDeviceTables(UnsafeCell<[[u64; 512]; 2]>);

// SAFETY: written only by the boot CPU in `map_early_device`, before any other CPU runs (once:
// [`EARLY_DEVICE_USED`]); afterwards read by the MMU only.
unsafe impl Sync for EarlyDeviceTables {}

static EARLY_DEVICE_TABLES: EarlyDeviceTables = EarlyDeviceTables(UnsafeCell::new([[0; 512]; 2]));
static EARLY_DEVICE_USED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

// The direct map and the identity map share the boot L1 (`boot_build_tables`): the direct-map
// address of `pa` goes through the same L0 index as `pa` itself.
const _: () = assert!((DIRECT_MAP_BASE >> 39) & 511 == 0);

/// Maps the 4 KiB page at physical `pa` (page aligned) as device memory in the boot page
/// tables, through the direct map (and the identity map, which shares its tables); returns its
/// direct-map address. For the early console where the boot assembly has no device mapping for
/// the UART (RAM in the same 1 GiB block: the Raspberry Pi, the BPI-M5). Run after
/// [`restrict_early_map`], on the boot CPU with interrupts masked, once.
///
/// Only slots that map nothing are filled (no break-before-make, no TLB maintenance: an
/// invalid entry is never cached): `None` if the page lies in a block mapped whole (a 1 GiB
/// block left Normal because no table was free, a 2 MiB chunk rounded up to a Normal block)
/// or already mapped, if it is outside the kernel's 512 GiB L0 entry, or on a second call.
/// The tables used: those the boot code made (in the kernel image), else
/// [`EARLY_DEVICE_TABLES`].
pub fn map_early_device(kernel_pa: usize, pa: usize) -> Option<usize> {
    use crate::mm::layout::KERNEL_VBASE;
    if EARLY_DEVICE_USED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let pa = pa as u64;
    if !pa.is_multiple_of(4096) || pa >> 39 != kernel_pa as u64 >> 39 {
        return None;
    }
    let image = kernel_pa as u64..(kernel_pa + crate::mm::kernel_image_size()) as u64;
    let to_pa = |p: *mut u64| (p as usize - KERNEL_VBASE + kernel_pa) as u64;
    // A next-level table the boot code made (BOOT_PT, EARLY_TABLES): inside the kernel image,
    // reached through its link address.
    let table_at = |desc: u64| -> Option<*mut u64> {
        let t = mmu::desc_addr(desc);
        image
            .contains(&t)
            .then(|| (t - kernel_pa as u64) as usize + KERNEL_VBASE)
            .map(|va| va as *mut u64)
    };
    let tables = EARLY_DEVICE_TABLES.0.get() as *mut [u64; 512];
    let l1 = (BOOT_PT.0.get() as *mut u64).wrapping_add(512);
    let (i1, i2, i3) = (
        ((pa >> 30) & 511) as usize,
        ((pa >> 21) & 511) as usize,
        ((pa >> 12) & 511) as usize,
    );
    // SAFETY: `l1` is the shared L1 page of BOOT_PT, mapped read-write through the kernel
    // image; only this CPU runs.
    let d1 = unsafe { l1.add(i1).read_volatile() };
    let (l2, new_l2) = if mmu::is_invalid_desc(d1) {
        (tables.wrapping_add(0) as *mut u64, true)
    } else if mmu::is_table_desc(d1) {
        (table_at(d1)?, false)
    } else {
        // A 1 GiB block: Normal memory (never MMIO), or the device block (nothing to do).
        return None;
    };
    // SAFETY: `l2` is a table page in the kernel image (either kind above), mapped read-write.
    let d2 = unsafe { l2.add(i2).read_volatile() };
    let (l3, new_l3) = if mmu::is_invalid_desc(d2) {
        (tables.wrapping_add(1) as *mut u64, true)
    } else if mmu::is_table_desc(d2) {
        (table_at(d2)?, false)
    } else {
        return None;
    };
    // SAFETY: as above, for the L3 page.
    if !mmu::is_invalid_desc(unsafe { l3.add(i3).read_volatile() }) {
        return None;
    }
    // SAFETY: entries of table pages the MMU may walk, written from the bottom up: every table
    // is complete (and its writes ordered before the walker's view, `dsb ishst`) before an
    // upper entry points to it. Only invalid entries change, so no TLB entry is stale.
    unsafe {
        l3.add(i3).write_volatile(pa | mmu::BOOT_DEVICE_PAGE);
        if new_l3 {
            core::arch::asm!("dsb ishst", options(nostack, preserves_flags));
            l2.add(i2).write_volatile(to_pa(l3) | mmu::BOOT_TABLE);
        }
        if new_l2 {
            core::arch::asm!("dsb ishst", options(nostack, preserves_flags));
            l1.add(i1).write_volatile(to_pa(l2) | mmu::BOOT_TABLE);
        }
        core::arch::asm!("dsb ishst", "isb", options(nostack, preserves_flags));
    }
    Some(DIRECT_MAP_BASE + pa as usize)
}

/// Physical address of the boot identity-map L0 table (valid after the kernel PA is known).
pub fn boot_idmap_root_pa() -> usize {
    crate::mm::kernel_virt_to_phys(BOOT_PT.0.get() as usize)
}

global_asm!(
    r#"
.section .text.head, "ax"
.global _start
_start:
    b       primary_entry
    .long   0
    .quad   0                       // text_offset
    .quad   __kernel_size           // image_size (includes .bss)
    .quad   0xa                     // flags: little endian, 4 KiB pages, place anywhere
    .quad   0
    .quad   0
    .quad   0
    .ascii  "ARM\x64"
    .long   0

.section .text.boot, "ax"
primary_entry:
    mrs     x20, cntvct_el0
    mrs     x22, CurrentEL
    lsr     x22, x22, #2            // exception level at entry
    mov     x19, x0                 // DTB physical address
    adrp    x21, _start             // MMU off: this is the physical load address
    bl      el2_to_el1
    msr     daifset, #0xf
    tst     x21, #0x1fffff          // the early 2 MiB kernel mapping needs 2 MiB alignment
    b.ne    boot_hang
    bl      boot_build_tables
    adrp    x0, {boot_pt}
    mov     x1, x0
    bl      mmu_enable
    ldr     x9, =primary_high
    br      x9

// Drop from EL2 to EL1h if we were entered at EL2 (e.g. QEMU virtualization=on). Preserves
// x19-x30 apart from lr semantics; clobbers x9-x10.
el2_to_el1:
    mrs     x9, CurrentEL
    lsr     x9, x9, #2
    cmp     x9, #2
    b.ne    2f
    mov     x9, #(1 << 31)          // HCR_EL2.RW: EL1 is AArch64; everything else off
    msr     hcr_el2, x9
    mov     x9, #3                  // CNTHCTL_EL2: EL1 may use the physical counter/timer
    msr     cnthctl_el2, x9
    msr     cntvoff_el2, xzr
    mrs     x9, id_aa64pfr0_el1     // GICv3 system register interface present?
    ubfx    x9, x9, #24, #4
    cbz     x9, 1f
    mrs     x9, icc_sre_el2
    orr     x9, x9, #0x1            // SRE
    orr     x9, x9, #0x8            // Enable: let EL1 use ICC_* system registers
    msr     icc_sre_el2, x9
    isb
    msr     ich_hcr_el2, xzr
1:  mov     x9, #0x33ff             // CPTR_EL2: do not trap FP/SIMD
    msr     cptr_el2, x9
    msr     hstr_el2, xzr
    mrs     x9, midr_el1
    // Cortex-A72 (the Pi 4): let EL1 read its implementation-defined control registers
    // (CPUACTLR, CPUECTLR, L2CTLR, L2ECTLR, L2ACTLR: ACTLR_EL2 bits 0, 1, 4, 5, 6) for
    // diagnostics (`cpudiag`); the firmware's ACTLR_EL3 grants EL2 the same.
    ubfx    x10, x9, #4, #12
    cmp     x10, #0xd08
    b.ne    3f
    mov     x10, #0x73
    msr     actlr_el2, x10
3:  msr     vpidr_el2, x9
    mrs     x9, mpidr_el1
    msr     vmpidr_el2, x9
    msr     vttbr_el2, xzr
    ldr     x9, ={sctlr_mmu_off}
    msr     sctlr_el1, x9
    mov     x9, #0x3c5              // EL1h, DAIF masked
    msr     spsr_el2, x9
    adr     x9, 2f
    msr     elr_el2, x9
    eret
2:  ret

// Build the early tables in .boot_pt. Inputs: x19 = DTB PA, x21 = kernel PA. Clobbers x0-x15.
boot_build_tables:
    adrp    x0, {boot_pt}
    add     x3, x0, #(4 * 4096)
    mrs     x4, ctr_el0             // x5 = smallest D-cache line
    ubfx    x4, x4, #16, #4
    mov     x5, #4
    lsl     x5, x5, x4
    // Discard any stale (possibly dirty) lines before writing with the MMU off.
    mov     x2, x0
1:  dc      ivac, x2
    add     x2, x2, x5
    cmp     x2, x3
    b.lo    1b
    dsb     sy
    mov     x2, x0
2:  stp     xzr, xzr, [x2], #16
    cmp     x2, x3
    b.lo    2b
    add     x1, x0, #4096           // L1 shared: identity (TTBR0) == direct map (TTBR1)
    add     x2, x0, #(2 * 4096)     // L1 kernel
    add     x3, x0, #(3 * 4096)     // L2 kernel
    ldr     x6, ={normal_block}
    // L0[kpa >> 39] -> L1 shared
    ubfx    x4, x21, #39, #9
    orr     x7, x1, #3
    str     x7, [x0, x4, lsl #3]
    // L1 shared: 1 GiB blocks for the kernel and the DTB
    ubfx    x4, x21, #30, #9
    lsr     x7, x21, #30
    lsl     x7, x7, #30
    orr     x7, x7, x6
    str     x7, [x1, x4, lsl #3]
    ubfx    x4, x19, #30, #9
    lsr     x7, x19, #30
    lsl     x7, x7, #30
    orr     x7, x7, x6
    str     x7, [x1, x4, lsl #3]
    // L1 shared[0]: device block for the earliest console (only if RAM does not live there)
    lsr     x7, x21, #30
    cbz     x7, 3f
    ldr     x7, ={device_block}
    str     x7, [x1]
3:  // L0[511] -> L1 kernel; L1 kernel[510] -> L2 kernel
    orr     x7, x2, #3
    str     x7, [x0, #(511 * 8)]
    orr     x7, x3, #3
    str     x7, [x2, #(510 * 8)]
    // L2 kernel[i] = kpa + i * 2 MiB, for the whole image including .bss
    ldr     x8, =__kernel_size
    ldr     x9, =0x1fffff
    add     x8, x8, x9
    lsr     x8, x8, #21
    mov     x4, #0
    orr     x7, x21, x6
4:  str     x7, [x3, x4, lsl #3]
    add     x7, x7, #0x200000
    add     x4, x4, #1
    cmp     x4, x8
    b.lo    4b
    // Make the tables visible to the (cacheable) table walker.
    dsb     sy
    adrp    x2, {boot_pt}
    add     x3, x2, #(4 * 4096)
5:  dc      ivac, x2
    add     x2, x2, x5
    cmp     x2, x3
    b.lo    5b
    dsb     sy
    isb
    ret

// x0 = TTBR0, x1 = TTBR1. Programs MAIR/TCR/SCTLR and turns the MMU on. Clobbers x9-x12.
.global mmu_enable
mmu_enable:
    ldr     x9, ={mair}
    msr     mair_el1, x9
    ldr     x10, ={tcr}
    mrs     x9, id_aa64mmfr0_el1
    and     x11, x9, #0xf           // PARange, capped at 48 bits
    mov     x12, #5
    cmp     x11, x12
    csel    x11, x11, x12, ls
    bfi     x10, x11, #32, #3       // TCR.IPS
    ubfx    x11, x9, #4, #4         // ASIDBits == 0b0010 -> 16-bit ASIDs
    cmp     x11, #2
    b.ne    1f
    orr     x10, x10, #(1 << 36)    // TCR.AS
1:  msr     tcr_el1, x10
    msr     ttbr0_el1, x0
    msr     ttbr1_el1, x1
    mov     x9, #(3 << 20)          // CPACR_EL1.FPEN: no FP/SIMD traps (user threads use FP)
    msr     cpacr_el1, x9
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    ldr     x9, ={sctlr}
    msr     sctlr_el1, x9
    isb
    ic      iallu
    dsb     nsh
    isb
    ret

boot_hang:
    wfe
    b       boot_hang

.global secondary_entry
secondary_entry:
    mov     x19, x0                 // SecondaryBoot PA
    bl      el2_to_el1
    msr     daifset, #0xf
    ldr     x1, [x19]               // final TTBR1 (cleaned to PoC by the boot CPU)
    adrp    x0, {boot_pt}           // identity map for the switch-over
    bl      mmu_enable
    ldr     x9, =secondary_high
    br      x9

// Spin-table release (the parked core is at EL2/EL1 in `wfe`, MMU off, x0 = 0): fetch the
// SecondaryBoot PA from the slot (PC-relative: PC is physical here) and join secondary_entry.
.global spin_entry
spin_entry:
    adrp    x0, {spin_slot}
    ldr     x0, [x0, :lo12:{spin_slot}]
    b       secondary_entry

.ltorg

.section .text, "ax"
primary_high:
    adrp    x0, __bss_start
    add     x0, x0, :lo12:__bss_start
    adrp    x1, __bss_end
    add     x1, x1, :lo12:__bss_end
1:  cmp     x0, x1
    b.hs    2f
    stp     xzr, xzr, [x0], #16
    b       1b
2:  adrp    x0, {boot_stack}
    add     x0, x0, :lo12:{boot_stack}
    add     x0, x0, #{boot_stack_size}
    mov     sp, x0
    adrp    x0, exception_vectors
    add     x0, x0, :lo12:exception_vectors
    msr     vbar_el1, x0
    mrs     x9, id_aa64mmfr1_el1    // PAN implemented (ARMv8.1+)?
    ubfx    x9, x9, #20, #4
    cbz     x9, 7f
    mrs     x9, sctlr_el1
    bic     x9, x9, #(1 << 23)      // SPAN = 0: every exception to EL1 sets PSTATE.PAN
    msr     sctlr_el1, x9
    .inst   0xd500419f              // msr pan, #1 (the kernel runs with PAN set)
7:  mrs     x9, id_aa64mmfr2_el1    // UAO implemented (ARMv8.2+)?
    ubfx    x9, x9, #4, #4
    cbz     x9, 8f
    .inst   0xd500407f              // msr uao, #0: LDTR/STTR (user copies) stay unprivileged
8:
    adrp    x0, {cpus}
    add     x0, x0, :lo12:{cpus}
    msr     tpidr_el1, x0
    isb
    mov     x0, x19
    mov     x1, x21
    mov     x2, x20
    mov     x3, x22
    bl      kmain
    b       boot_hang

secondary_high:
    ldr     x9, ={direct_map}
    add     x19, x19, x9            // SecondaryBoot through the direct map
    ldr     x9, [x19, #8]
    mov     sp, x9
    ldr     x9, [x19, #16]
    msr     tpidr_el1, x9
    adrp    x0, exception_vectors
    add     x0, x0, :lo12:exception_vectors
    msr     vbar_el1, x0
    mrs     x9, id_aa64mmfr1_el1    // PAN implemented (ARMv8.1+)?
    ubfx    x9, x9, #20, #4
    cbz     x9, 7f
    mrs     x9, sctlr_el1
    bic     x9, x9, #(1 << 23)      // SPAN = 0: every exception to EL1 sets PSTATE.PAN
    msr     sctlr_el1, x9
    .inst   0xd500419f              // msr pan, #1 (the kernel runs with PAN set)
7:  mrs     x9, id_aa64mmfr2_el1    // UAO implemented (ARMv8.2+)?
    ubfx    x9, x9, #4, #4
    cbz     x9, 8f
    .inst   0xd500407f              // msr uao, #0: LDTR/STTR (user copies) stay unprivileged
8:
    isb
    ldr     x0, [x19, #24]
    bl      secondary_main
    b       boot_hang
"#,
    boot_pt = sym BOOT_PT,
    spin_slot = sym SPIN_SLOT,
    boot_stack = sym BOOT_STACK,
    boot_stack_size = const BOOT_STACK_SIZE,
    cpus = sym crate::percpu::CPUS,
    sctlr_mmu_off = const mmu::SCTLR_MMU_OFF,
    sctlr = const mmu::SCTLR_VALUE,
    mair = const mmu::MAIR_VALUE,
    tcr = const mmu::TCR_BASE,
    normal_block = const mmu::BOOT_NORMAL_BLOCK,
    device_block = const mmu::BOOT_DEVICE_BLOCK,
    direct_map = const DIRECT_MAP_BASE,
);
