//! `cpudiag` (boot argument, Cortex-A72 only): the core's implementation-defined control
//! registers and a few in-kernel micro-benchmarks (an ALU loop timed by the PMU's cycle counter
//! and the clock, dependent loads over 16 KiB, 256 KiB and 64 MiB), logged once. For comparing
//! what the kernel gets with what `bench` measures in a program (the Pi 4's slow numbers).

use alloc::vec::Vec;
use core::arch::asm;

use crate::time::Instant;
use crate::{bootargs, info};

macro_rules! mrs {
    ($reg:literal) => {{
        let v: u64;
        // SAFETY: reading a system register; EL1 access to the A72's IMPLEMENTATION DEFINED
        // ones is granted by `el2_to_el1` (ACTLR_EL2) on that core.
        unsafe { asm!(concat!("mrs {0}, ", $reg), out(reg) v, options(nomem, nostack)) };
        v
    }};
}

fn is_a72() -> bool {
    (mrs!("midr_el1") >> 4) & 0xfff == 0xd08
}

/// Cycles from the PMU's cycle counter (enabled here; EL1 only).
fn cycles() -> u64 {
    mrs!("pmccntr_el0")
}

fn enable_cycle_counter() {
    // SAFETY: PMCR_EL0.E (enable) and PMCNTENSET_EL0.C (cycle counter); EL1 owns the PMU.
    unsafe {
        asm!(
            "mrs {t}, pmcr_el0",
            "orr {t}, {t}, #1",
            "msr pmcr_el0, {t}",
            "mov {t}, #(1 << 31)",
            "msr pmcntenset_el0, {t}",
            "isb",
            t = out(reg) _,
            options(nostack)
        )
    };
}

/// ns and cycles per load of a dependent walk over `bytes`.
fn chase(bytes: usize) -> (u64, u64) {
    let n = bytes / 64;
    // A random cycle through one word per 64-byte line.
    let mut order: Vec<usize> = (0..n).collect();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for i in (1..n).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        order.swap(i, (seed % (i as u64 + 1)) as usize);
    }
    let mut buf = alloc::vec![0usize; n * 8];
    for w in 0..n {
        buf[order[w] * 8] = order[(w + 1) % n] * 8;
    }
    let steps = 4_000_000u64;
    let mut p = 0usize;
    // Warm up (one round).
    for _ in 0..n {
        p = buf[p];
    }
    let (t, c) = (Instant::now(), cycles());
    for _ in 0..steps {
        p = buf[p];
    }
    let (ns, cy) = (t.elapsed().as_nanos() as u64, cycles() - c);
    core::hint::black_box(p);
    (ns * 1000 / steps, cy * 1000 / steps)
}

pub fn run() {
    if !bootargs::has("cpudiag") || !is_a72() {
        return;
    }
    info!(
        "cpudiag: CPUECTLR {:#x} (SMPEN {}), CPUACTLR {:#x}, L2CTLR {:#x}, L2ECTLR {:#x}, L2ACTLR {:#x}",
        mrs!("s3_1_c15_c2_1"),
        mrs!("s3_1_c15_c2_1") >> 6 & 1,
        mrs!("s3_1_c15_c2_0"),
        mrs!("s3_1_c11_c0_2"),
        mrs!("s3_1_c11_c0_3"),
        mrs!("s3_1_c15_c0_0")
    );
    info!(
        "cpudiag: SCTLR_EL1 {:#x}, TCR_EL1 {:#x}, MAIR_EL1 {:#x}, CLIDR {:#x}, CTR {:#x}, CurrentEL-entry ACTLR_EL1 {:#x}",
        mrs!("sctlr_el1"),
        mrs!("tcr_el1"),
        mrs!("mair_el1"),
        mrs!("clidr_el1"),
        mrs!("ctr_el0"),
        mrs!("actlr_el1")
    );
    enable_cycle_counter();
    // An ALU loop: one add, one subtract-and-compare, one branch per iteration.
    let iters = 300_000_000u64;
    let (t, c) = (Instant::now(), cycles());
    let mut x = 0u64;
    let mut n = iters;
    // SAFETY: a register-only loop.
    unsafe {
        asm!(
            "1: add {x}, {x}, #1",
            "subs {n}, {n}, #1",
            "b.ne 1b",
            x = inout(reg) x,
            n = inout(reg) n,
            options(nomem, nostack)
        )
    };
    let (ns, cy) = (t.elapsed().as_nanos() as u64, cycles() - c);
    core::hint::black_box((x, n));
    info!(
        "cpudiag: ALU loop: {} iterations in {} ms: {} ps and {} millicycles each; the core ran at {} MHz",
        iters,
        ns / 1_000_000,
        ns * 1000 / iters,
        cy * 1000 / iters,
        cy * 1000 / ns.max(1)
    );
    // Every 10 s: the busiest interrupt lines over that time.
    let _ = crate::sched::spawn("cpudiag", || {
        let n = crate::irq::COUNTS.len();
        let mut last = alloc::vec![0u32; n];
        loop {
            crate::sched::sleep(core::time::Duration::from_secs(10));
            let mut d: Vec<(u32, usize)> = (0..n)
                .map(|i| {
                    let v = crate::irq::COUNTS[i].load(core::sync::atomic::Ordering::Relaxed);
                    let delta = v.wrapping_sub(last[i]);
                    last[i] = v;
                    (delta, i)
                })
                .filter(|&(delta, _)| delta > 0)
                .collect();
            d.sort_unstable_by(|a, b| b.cmp(a));
            let total: u64 = d.iter().map(|&(x, _)| x as u64).sum();
            let mut line = alloc::string::String::new();
            for (delta, i) in d.iter().take(5) {
                line.push_str(&alloc::format!(" {}:{}", i, delta));
            }
            info!(
                "cpudiag: interrupts in 10 s: {} (line:count{})",
                total, line
            );
        }
    });
    let l1 = chase(16 << 10);
    let l2 = chase(256 << 10);
    let ram = chase(64 << 20);
    info!(
        "cpudiag: dependent loads (ps / millicycles): 16 KiB {} / {}, 256 KiB {} / {}, 64 MiB {} / {}",
        l1.0, l1.1, l2.0, l2.1, ram.0, ram.1
    );
}
