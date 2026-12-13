//! aarch64 (ARMv8-A) support: boot, exceptions, MMU, GIC, generic timer, PSCI.

pub mod bcm2836;
pub mod boot;
pub mod context;
pub mod cpu;
pub mod cpudiag;
pub mod exceptions;
pub mod fpu;
pub mod gic;
pub mod irqchip;
pub mod mmu;
pub mod psci;
pub mod timer;

pub use exceptions::TrapFrame;
