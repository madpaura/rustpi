//! Secondary CPU bring-up through PSCI CPU_ON, or the device tree spin table (Raspberry Pi).
//!
//! Each secondary enters `secondary_entry` (boot.rs) with the MMU off, switches to the final
//! kernel page tables, then runs [`secondary_main`]: GIC CPU interface, timer, idle thread.
//! Disable with the `nosmp` boot argument.

use alloc::boxed::Box;
use core::sync::atomic::Ordering;
use core::time::Duration;

use crate::arch::boot::{self, SecondaryBoot};
use crate::arch::{cpu, mmu, psci};
use crate::mm::kstack::KernelStack;
use crate::mm::{self, layout::DIRECT_MAP_BASE};
use crate::percpu::{self, MAX_CPUS};
use crate::sync::{Semaphore, SpinLock};
use crate::{bootargs, dtb, info, irq, sched, time, warn};

unsafe extern "C" {
    fn secondary_entry();
    fn spin_entry();
}

/// How a parked CPU is released.
#[derive(Clone, Copy)]
enum Method {
    Psci,
    /// `cpu-release-addr`: physical address of the 64-bit word the CPU polls in `wfe`.
    SpinTable(u64),
}

/// Stack handed to each secondary (becomes its idle thread's stack).
static STACKS: SpinLock<[Option<KernelStack>; MAX_CPUS]> =
    SpinLock::new([const { None }; MAX_CPUS]);
static ONLINE_SIGNAL: Semaphore = Semaphore::new(0);

pub fn init() {
    if bootargs::has("nosmp") {
        return;
    }
    let fdt = dtb::get();
    let Some(cpus) = fdt.find_path("/cpus") else {
        return;
    };
    let me = cpu::mpidr_affinity(cpu::mpidr());
    let mut index = 1;
    for node in cpus
        .children()
        .filter(|n| n.prop_str("device_type") == Some("cpu"))
    {
        let Some((mpidr, _)) = node.reg().next() else {
            continue;
        };
        if mpidr == me {
            continue;
        }
        if index >= MAX_CPUS {
            warn!("smp: more than {} CPUs, ignoring the rest", MAX_CPUS);
            break;
        }
        let method = match node.prop_str("enable-method") {
            Some("psci") => Method::Psci,
            Some("spin-table") => match node
                .prop_u64("cpu-release-addr")
                .filter(|&a| in_ram(fdt, a))
            {
                Some(a) => Method::SpinTable(a),
                None => {
                    warn!("smp: {} has no usable cpu-release-addr", node.name());
                    continue;
                }
            },
            _ => {
                warn!("smp: {} has no supported enable-method", node.name());
                continue;
            }
        };
        if start_cpu(index, mpidr, method) {
            index += 1;
        }
    }
    if percpu::online_count() > 1 {
        info!("smp: {} CPUs online", percpu::online_count());
        // Userspace is built for the CRC32 instructions (.cargo/config.toml): say it if this CPU
        // lacks them (programs computing a CRC would then die on an undefined instruction).
        if (crate::arch::cpu::isar0() >> 16) & 0xf == 0 {
            crate::warn!("cpu: no CRC32 instructions: gzip/zip/PNG checks in programs will fault");
        }
    }
}

/// Whether the 8 bytes at `pa` are RAM the direct map reaches (not `no-map` reserved memory,
/// which `mm::init` leaves unmapped page by page).
fn in_ram(fdt: &dtb::Fdt, pa: u64) -> bool {
    let (page, page_end) = (
        pa & !(mm::PAGE_SIZE as u64 - 1),
        (pa | (mm::PAGE_SIZE as u64 - 1)).saturating_add(1),
    );
    pa.is_multiple_of(8)
        && fdt
            .memory_regions()
            .any(|(b, s)| pa >= b && pa + 8 <= b + s)
        && !fdt
            .reserved_regions()
            .any(|r| r.no_map && page < r.base.saturating_add(r.size) && r.base < page_end)
}

/// Releases a spin-table CPU. The CPU is parked (any EL, MMU off) in a `wfe` loop re-reading
/// `release_pa`; it jumps to the address it finds there with `x0` = 0.
///
/// Must only be called for one CPU at a time (see [`SPIN_SLOT`]).
fn spin_table_release(release_pa: u64, boot_pa: u64) {
    let slot = &boot::SPIN_SLOT.0;
    slot.store(boot_pa, Ordering::Relaxed);
    // `spin_entry` reads the slot with the MMU and caches off.
    cpu::dcache_clean_poc(slot as *const _ as usize, 8);
    let entry = mm::kernel_virt_to_phys(spin_entry as *const () as usize) as u64;
    let word = (DIRECT_MAP_BASE + release_pa as usize) as *mut u64;
    // SAFETY: `in_ram` checked that the aligned 8 bytes at `release_pa` are RAM, which the
    // direct map covers read-write; nothing else in the kernel uses this word (page 0 on the Pi
    // is a firmware reservation, never handed out by the frame allocator).
    unsafe { core::ptr::write_volatile(word, entry) };
    // The parked CPU reads it with caches off: clean to the PoC, then wake it.
    cpu::dcache_clean_poc(word as usize, 8);
    cpu::sev();
}

fn start_cpu(index: usize, mpidr: u64, method: Method) -> bool {
    let Some(stack) = KernelStack::new() else {
        return false;
    };
    let c = percpu::init_slot(index, mpidr);
    let boot = Box::new(SecondaryBoot {
        ttbr1: mm::kernel_space().ttbr(),
        stack_top: stack.top() as u64,
        percpu: c as *const _ as u64,
        cpu_index: index as u64,
    });
    STACKS.lock()[index] = Some(stack);
    let boot_va = &*boot as *const SecondaryBoot as usize;
    // The secondary reads this with its MMU (and caches) off.
    cpu::dcache_clean_poc(boot_va, core::mem::size_of::<SecondaryBoot>());
    let boot_pa = (boot_va - DIRECT_MAP_BASE) as u64;
    match method {
        Method::Psci => {
            let entry = mm::kernel_virt_to_phys(secondary_entry as *const () as usize);
            if let Err(e) = psci::cpu_on(mpidr, entry as u64, boot_pa) {
                warn!("smp: CPU_ON({:#x}) failed: {:?}", mpidr, e);
                STACKS.lock()[index] = None;
                return false;
            }
        }
        Method::SpinTable(release_pa) => spin_table_release(release_pa, boot_pa),
    }
    if !ONLINE_SIGNAL.acquire_timeout(Duration::from_secs(1)) {
        // The CPU may still come up and use `boot`; leak it rather than free it under its feet.
        core::mem::forget(boot);
        warn!("smp: cpu{} ({:#x}) did not come online", index, mpidr);
        return false;
    }
    true
}

#[unsafe(no_mangle)]
extern "C" fn secondary_main(index: usize) -> ! {
    let c = percpu::get(index);
    crate::arch::cpu::enable_dit(!crate::arch::cpu::dit_on());
    // The identity map got this CPU's MMU on: leave it, with its TLB entries.
    mmu::leave_identity_map(mm::vm::kernel_only_ttbr0());
    irq::init_cpu();
    time::timer::init_cpu();
    let stack = STACKS.lock()[index].take();
    sched::init_cpu(c, stack);
    percpu::mark_online(c);
    ONLINE_SIGNAL.release();
    crate::debug!("smp: cpu{} online (mpidr {:#x})", index, c.mpidr());
    sched::idle_loop()
}
