//! vibeOS kernel.
//!
//! Boot path (boot CPU): `arch::boot` (asm) -> [`kmain`]: clock, per-CPU, device tree, console,
//! memory, interrupts, timer, PSCI, scheduler; then the `init` thread runs the ordered late-init
//! stages in [`init::LATE_INIT`] (SMP, drivers, processes...).

#![no_std]
#![no_main]
// Much of the kernel is API surface for subsystems that are not written yet (processes,
// drivers); unused items are expected until they land.
#![allow(dead_code)]

extern crate alloc;

mod arch;
mod bootargs;
mod console;
mod drivers;
mod dtb;
mod fs;
mod hwinfo;
mod init;
mod irq;
mod mm;
mod net;
mod object;
mod panic;
mod percpu;
mod proc;
mod random;
mod sched;
mod smp;
mod stall;
mod sync;
mod syscall;
mod test;
mod time;

use arch::{cpu, psci};
use mm::layout::DIRECT_MAP_BASE;

/// The upstream vibeOS release RustPi is based on (the same as `vibe_rt::version::VIBEOS`).
const VIBEOS_UPSTREAM: &str = "0.1.0";

/// Narrows the early 1 GiB Normal mappings to RAM, the kernel image and the device tree (see
/// [`arch::boot::restrict_early_map`]), before anything else reads memory through them.
fn restrict_early_map(
    fdt: &dtb::Fdt,
    dtb_pa: usize,
    kernel_pa: usize,
) -> arch::boot::EarlyMapReport {
    const MAX: usize = 16;
    let mut keep = [(0u64, 0u64); MAX];
    keep[0] = (kernel_pa as u64, mm::kernel_image_size() as u64);
    keep[1] = (dtb_pa as u64, fdt.total_size() as u64);
    let mut n = 2;
    for r in fdt.memory_regions().take(MAX - n) {
        keep[n] = r;
        n += 1;
    }
    // `no-map` reserved memory stays out (as in the final direct map, `mm::init`). More ranges
    // than this are left to `mm::init` alone.
    let mut avoid = [(0u64, 0u64); 8];
    let mut m = 0;
    for r in fdt
        .reserved_regions()
        .filter(|r| r.no_map)
        .take(avoid.len())
    {
        avoid[m] = (r.base, r.size);
        m += 1;
    }
    arch::boot::restrict_early_map(kernel_pa, &keep[..n], &avoid[..m])
}

/// Rust entry point on the boot CPU, MMU on (boot page tables), IRQs masked.
#[unsafe(no_mangle)]
extern "C" fn kmain(dtb_pa: usize, kernel_pa: usize, entry_ticks: u64, entry_el: u64) -> ! {
    time::early_init(entry_ticks);
    percpu::init_slot(0, cpu::mpidr());

    // SAFETY: the boot page tables map the 1 GiB block holding the DTB through the direct map;
    // the blob is reserved from the frame allocator and never modified.
    let fdt = unsafe { dtb::init((DIRECT_MAP_BASE + dtb_pa) as *const u8) };
    console::early_init(fdt.as_ref().ok().copied(), kernel_pa);
    let fdt = fdt.unwrap_or_else(|e| panic!("invalid device tree at {dtb_pa:#x}: {e:?}"));
    let early_map = restrict_early_map(fdt, dtb_pa, kernel_pa);
    // Where the boot tables could not map the UART (RAM in its GiB: the Pi, the BPI-M5), it is
    // mapped now that the early map is narrowed: output is immediate from here, not held until
    // `mm::init`.
    console::early_attach(fdt, kernel_pa);
    bootargs::init(fdt.bootargs());
    if bootargs::has("debug") {
        console::set_max_level(console::Level::Debug);
    }
    info!(
        "RustPi {} ({}), vibeOS {}: entered at EL{}, kernel at {:#x}, DTB at {:#x}, bootargs \"{}\"",
        env!("CARGO_PKG_VERSION"),
        option_env!("VIBEOS_GIT").unwrap_or("no git commit"),
        VIBEOS_UPSTREAM,
        entry_el,
        kernel_pa,
        dtb_pa,
        bootargs::get()
    );
    debug!("boot: early map narrowed to RAM: {:?}", early_map);
    if early_map.kept_whole + early_map.rounded_chunks + early_map.no_map_chunks > 0 {
        warn!(
            "boot: early map not fully narrowed to RAM ({:?}): device or no-map memory may be mapped Normal until the final tables",
            early_map
        );
    }
    // The virtual counter starts near 0 when QEMU starts the VM (TCG and HVF), so raw values
    // are times since power-on; the UEFI loader records when it started.
    if let Some(t) = fdt
        .chosen()
        .and_then(|c| c.prop_u64("vibeos,loader-ticks"))
        .filter(|&t| t <= entry_ticks)
    {
        let ms = |ticks: u64| ticks * 1000 / time::frequency().max(1);
        info!(
            "boot: UEFI firmware {} ms, loader {} ms (kernel entered {} ms after power-on)",
            ms(t),
            ms(entry_ticks - t),
            ms(entry_ticks)
        );
    }

    mm::init(fdt, kernel_pa);
    // Before any driver takes device memory.
    mm::dma::init(fdt);
    proc::usercopy::init();
    if cpu::enable_dit(bootargs::has("nodit")) {
        info!("cpu: data-independent timing (PSTATE.DIT) on for the kernel and user threads");
    }
    irq::init(fdt);
    time::timer::init(fdt);
    let psci_ok = psci::init(fdt);
    let wdt_ok = drivers::bcm2835_wdt::init(fdt);
    if !psci_ok {
        warn!(
            "no PSCI node: power off / reset via {}",
            if wdt_ok {
                "the BCM2835 watchdog"
            } else {
                "nothing (halt)"
            }
        );
    }
    info!(
        "cpu0: MIDR {:#x}, timer {} Hz, PSCI via {} (fallback: {})",
        cpu::midr(),
        time::frequency(),
        psci::conduit_name(),
        if wdt_ok { "bcm2835 watchdog" } else { "halt" }
    );

    let boot_cpu = percpu::get(0);
    sched::init_cpu(boot_cpu, None);
    percpu::mark_online(boot_cpu);
    sched::start();
    sched::spawn("init", init::init_thread_main).expect("cannot spawn init thread");
    info!(
        "sched: scheduler running ({} us after kernel entry)",
        time::now_ns() / 1000
    );
    sched::idle_loop()
}
