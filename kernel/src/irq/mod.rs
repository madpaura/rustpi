//! Interrupt registration and dispatch (architecture-neutral layer over the GIC).
//!
//! ```ignore
//! fn my_irq(intid: u32, ctx: usize) { let dev = unsafe { &*(ctx as *const MyDev) }; ... }
//! irq::register_spec(spec, my_irq, dev as *const _ as usize)?; // from dtb::Node::interrupts()
//! ```
//! Handlers run in IRQ context with IRQs masked on this CPU: no blocking, keep them short
//! (wake a thread / signal an `Event` for the heavy lifting). Acknowledge/EOI is done by the core.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::arch::irqchip;
use crate::dtb::{Fdt, IrqSpec, Trigger};

pub type Handler = fn(intid: u32, ctx: usize);

pub const MAX_IRQS: usize = 1020;

/// Software-generated interrupts used by the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Ipi {
    /// Ask the target CPU to run its scheduler.
    Reschedule = 0,
    /// Stop the target CPU (panic).
    Stop = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    InvalidIrq,
    AlreadyRegistered,
}

struct Slot {
    handler: AtomicUsize,
    ctx: AtomicUsize,
    /// Registered with [`register_shared`]: more handlers may join in [`SHARED`].
    shared: AtomicBool,
}

static HANDLERS: [Slot; MAX_IRQS] = [const {
    Slot {
        handler: AtomicUsize::new(0),
        ctx: AtomicUsize::new(0),
        shared: AtomicBool::new(false),
    }
}; MAX_IRQS];

/// The second and later handlers of shared lines (the Raspberry Pi 4 wires its EMMC2 and the
/// WiFi's SDIO controller to one interrupt). A handful at most: a fixed table, read without a
/// lock in the dispatch.
const MAX_SHARED: usize = 8;

struct SharedSlot {
    /// The interrupt plus one (0: free).
    intid: AtomicUsize,
    handler: AtomicUsize,
    ctx: AtomicUsize,
}

static SHARED: [SharedSlot; MAX_SHARED] = [const {
    SharedSlot {
        intid: AtomicUsize::new(0),
        handler: AtomicUsize::new(0),
        ctx: AtomicUsize::new(0),
    }
}; MAX_SHARED];

/// Brings up the interrupt controller from the device tree and installs the IPI handlers.
pub fn init(fdt: &Fdt) {
    let g = irqchip::init(fdt).unwrap_or_else(|e| panic!("irq: {e}"));
    match g.as_gic() {
        Some(gic) => crate::info!(
            "irq: GICv{} with {} interrupt lines",
            gic.version(),
            gic.num_irqs()
        ),
        None => crate::info!("irq: {}, {} interrupt lines", g.name(), g.num_irqs()),
    }
    register(
        Ipi::Reschedule as u32,
        |_, _| crate::sched::ipi_reschedule(),
        0,
    )
    .expect("IPI slot");
    register(Ipi::Stop as u32, |_, _| crate::arch::cpu::halt(), 0).expect("IPI slot");
}

/// Per-CPU interrupt controller setup for a secondary CPU.
pub fn init_cpu() {
    irqchip::get().init_cpu();
}

/// Installs `handler` for `intid` (does not enable it). `ctx` is passed back verbatim.
pub fn register(intid: u32, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    let slot = HANDLERS.get(intid as usize).ok_or(IrqError::InvalidIrq)?;
    if slot.handler.load(Ordering::Acquire) != 0 {
        return Err(IrqError::AlreadyRegistered);
    }
    slot.ctx.store(ctx, Ordering::Relaxed);
    slot.handler
        .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| ())
        .map_err(|_| IrqError::AlreadyRegistered)
}

/// Device-tree flavoured registration: sets the trigger mode, installs the handler and enables
/// the interrupt (SPIs are routed to the boot CPU).
pub fn register_spec(spec: IrqSpec, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    register(spec.intid, handler, ctx)?;
    set_trigger(spec.intid, spec.trigger);
    enable(spec.intid);
    Ok(())
}

/// [`register_spec`] for a line other devices may share: every handler runs on each interrupt
/// and must look at its own device's status first (a level line stays asserted while any
/// device holds it). Refused if the line was registered exclusively.
pub fn register_shared(spec: IrqSpec, handler: Handler, ctx: usize) -> Result<(), IrqError> {
    let slot = HANDLERS
        .get(spec.intid as usize)
        .ok_or(IrqError::InvalidIrq)?;
    if slot.handler.load(Ordering::Acquire) == 0 {
        slot.shared.store(true, Ordering::Release);
        if register_spec(spec, handler, ctx).is_ok() {
            return Ok(());
        }
    }
    if !slot.shared.load(Ordering::Acquire) {
        return Err(IrqError::AlreadyRegistered);
    }
    for s in &SHARED {
        // The handler and context are stored before the interrupt number publishes the entry.
        if s.intid.load(Ordering::Acquire) == 0
            && s.handler
                .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            s.ctx.store(ctx, Ordering::Relaxed);
            s.intid.store(spec.intid as usize + 1, Ordering::Release);
            return Ok(());
        }
    }
    Err(IrqError::AlreadyRegistered)
}

/// Disables `intid` and removes its handler.
pub fn unregister(intid: u32) {
    if let Some(slot) = HANDLERS.get(intid as usize) {
        disable(intid);
        slot.handler.store(0, Ordering::Release);
    }
}

/// Enables `intid` (for PPIs/SGIs: on the calling CPU only).
pub fn enable(intid: u32) {
    irqchip::get().enable(intid);
}

pub fn disable(intid: u32) {
    irqchip::get().disable(intid);
}

pub fn set_trigger(intid: u32, trigger: Trigger) {
    irqchip::get().set_trigger(intid, trigger == Trigger::Edge);
}

/// Routes SPI `intid` to `cpu`.
pub fn set_affinity(intid: u32, cpu: usize) {
    irqchip::get().set_target(intid, cpu);
}

/// Whether [`set_pending`] works on this machine's interrupt controller.
pub fn can_set_pending() -> bool {
    irqchip::try_get().is_some_and(|g| g.can_set_pending())
}

/// Makes SPI `intid` pending by software: its handler runs as if the device had raised it.
/// Callable with any lock held and interrupts masked (one register write); `false` if the
/// controller cannot (or is not set up yet).
pub fn set_pending(intid: u32) -> bool {
    irqchip::try_get().is_some_and(|g| g.set_pending(intid))
}

pub fn send_ipi(cpu: usize, ipi: Ipi) {
    irqchip::get().send_sgi(ipi as u32, cpu);
}

/// Called by the exception vectors: handles every pending interrupt.
/// Interrupts taken per line (diagnostics: `cpudiag` logs the busiest).
pub static COUNTS: [core::sync::atomic::AtomicU32; 1024] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 1024];

pub fn dispatch() {
    let Some(g) = irqchip::try_get() else { return };
    crate::sched::irq_enter();
    while let Some(ack) = g.ack() {
        if let Some(c) = COUNTS.get(ack.intid as usize) {
            c.fetch_add(1, Ordering::Relaxed);
        }
        let slot = &HANDLERS[ack.intid as usize];
        let h = slot.handler.load(Ordering::Acquire);
        if crate::stall::hooks() {
            crate::stall::irq(Some(ack.intid));
        }
        if h != 0 {
            // SAFETY: non-zero slots only ever hold a `Handler` stored by `register`.
            let f: Handler = unsafe { core::mem::transmute::<usize, Handler>(h) };
            f(ack.intid, slot.ctx.load(Ordering::Relaxed));
            if slot.shared.load(Ordering::Relaxed) {
                for s in &SHARED {
                    if s.intid.load(Ordering::Acquire) == ack.intid as usize + 1 {
                        let h = s.handler.load(Ordering::Relaxed);
                        // SAFETY: a published entry holds a `Handler` stored by
                        // `register_shared`.
                        let f: Handler = unsafe { core::mem::transmute::<usize, Handler>(h) };
                        f(ack.intid, s.ctx.load(Ordering::Relaxed));
                    }
                }
            }
        } else {
            crate::warn!("irq: unhandled interrupt {}, disabling", ack.intid);
            g.disable(ack.intid);
        }
        g.eoi(ack);
    }
    if crate::stall::hooks() {
        crate::stall::irq(None);
    }
    crate::sched::irq_exit();
}
