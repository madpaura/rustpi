//! The interrupt controller of the machine: a GIC (QEMU `virt`, most boards) or the BCM2836/7
//! pair of the Raspberry Pi 2/3. Chosen from the device tree; the `irq` layer only sees this type.

use super::bcm2836::Bcm2836;
use super::gic::{self, Ack, Gic};
use crate::dtb::Fdt;
use crate::sync::Once;

#[derive(Clone, Copy)]
pub enum IrqChip {
    Gic(&'static Gic),
    Bcm2836(&'static Bcm2836),
}

static CHIP: Once<IrqChip> = Once::new();
static BCM: Once<Bcm2836> = Once::new();

/// The BCM2836 local controller (Raspberry Pi 2/3) when it is the machine's interrupt
/// controller: the root's `interrupt-parent` names it, or its armctrl companion. The BCM2711
/// (Raspberry Pi 4) still has the local controller's node, but there the root's
/// `interrupt-parent` is the GIC-400, which then takes every interrupt.
fn bcm2836_l1<'a>(fdt: &'a Fdt) -> Option<crate::dtb::Node<'a>> {
    let l1 = fdt.find_available("brcm,bcm2836-l1-intc").next()?;
    match fdt
        .root()
        .and_then(|r| r.prop_u32("interrupt-parent"))
        .and_then(|ph| fdt.find_phandle(ph))
    {
        Some(parent) if parent.is_compatible("arm,gic-400")
            || parent.is_compatible("arm,cortex-a15-gic")
            || parent.is_compatible("arm,gic-v3") =>
        {
            None
        }
        _ => Some(l1),
    }
}

/// Finds the interrupt controller in the device tree and initialises it plus the boot CPU.
pub fn init(fdt: &Fdt) -> Result<IrqChip, &'static str> {
    let chip = if let Some(l1) = bcm2836_l1(fdt) {
        let b = BCM
            .set(Bcm2836::from_dtb(fdt, &l1)?)
            .map_err(|_| "interrupt controller initialised twice")?;
        b.init_distributor();
        b.init_cpu();
        IrqChip::Bcm2836(b)
    } else {
        IrqChip::Gic(gic::init(fdt)?)
    };
    CHIP.set(chip)
        .map_err(|_| "interrupt controller initialised twice")?;
    Ok(chip)
}

/// The controller; panics if called before [`init`].
pub fn get() -> IrqChip {
    *CHIP.get().expect("interrupt controller not initialised")
}

pub fn try_get() -> Option<IrqChip> {
    CHIP.get().copied()
}

impl IrqChip {
    pub fn as_gic(&self) -> Option<&'static Gic> {
        match self {
            IrqChip::Gic(g) => Some(g),
            IrqChip::Bcm2836(_) => None,
        }
    }

    /// Short description for the boot log.
    pub fn name(&self) -> &'static str {
        match self {
            IrqChip::Gic(g) if g.version() == 3 => "GICv3",
            IrqChip::Gic(_) => "GICv2",
            IrqChip::Bcm2836(_) => "BCM2836 local + armctrl",
        }
    }

    pub fn num_irqs(&self) -> u32 {
        match self {
            IrqChip::Gic(g) => g.num_irqs(),
            IrqChip::Bcm2836(b) => b.num_irqs(),
        }
    }

    /// Per-CPU setup; every CPU calls this once while coming online.
    pub fn init_cpu(&self) {
        match self {
            IrqChip::Gic(g) => g.init_cpu(),
            IrqChip::Bcm2836(b) => b.init_cpu(),
        }
    }

    #[inline]
    pub fn ack(&self) -> Option<Ack> {
        match self {
            IrqChip::Gic(g) => g.ack(),
            IrqChip::Bcm2836(b) => b.ack().map(Ack::plain),
        }
    }

    #[inline]
    pub fn eoi(&self, ack: Ack) {
        match self {
            IrqChip::Gic(g) => g.eoi(ack),
            IrqChip::Bcm2836(_) => {}
        }
    }

    pub fn enable(&self, intid: u32) {
        match self {
            IrqChip::Gic(g) => g.enable(intid),
            IrqChip::Bcm2836(b) => b.enable(intid),
        }
    }

    pub fn disable(&self, intid: u32) {
        match self {
            IrqChip::Gic(g) => g.disable(intid),
            IrqChip::Bcm2836(b) => b.disable(intid),
        }
    }

    /// Edge (true) or level (false); the BCM controllers are always level triggered.
    pub fn set_trigger(&self, intid: u32, edge: bool) {
        if let IrqChip::Gic(g) = self {
            g.set_trigger(intid, edge);
        }
    }

    /// Routes SPI `intid` to kernel CPU `cpu` (the BCM controllers keep everything on core 0).
    pub fn set_target(&self, intid: u32, cpu: usize) {
        if let IrqChip::Gic(g) = self {
            g.set_target(intid, cpu);
        }
    }

    /// Whether [`set_pending`](Self::set_pending) works (a GIC; the BCM controllers cannot).
    pub fn can_set_pending(&self) -> bool {
        matches!(self, IrqChip::Gic(_))
    }

    /// Marks SPI `intid` pending by software, so its handler runs as if the device had raised
    /// it (once, even if it is edge triggered). One register write, no lock: callable with any
    /// lock held and interrupts masked. Returns `false` where the controller cannot.
    pub fn set_pending(&self, intid: u32) -> bool {
        match self {
            IrqChip::Gic(g) => {
                g.set_pending(intid);
                true
            }
            IrqChip::Bcm2836(_) => false,
        }
    }

    /// Sends IPI `intid` (0-15) to kernel CPU `cpu`.
    pub fn send_sgi(&self, intid: u32, cpu: usize) {
        match self {
            IrqChip::Gic(g) => g.send_sgi(intid, cpu),
            IrqChip::Bcm2836(b) => b.send_sgi(intid, cpu),
        }
    }
}
