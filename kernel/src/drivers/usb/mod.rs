//! USB host stack: the DWC2 controller of the Raspberry Pi ([`dwc2`]), the bus manager thread
//! with enumeration and hubs ([`bus`]) and the HID class driver for keyboards and pointers
//! ([`hid`]). Protocol parsing (descriptors, HID reports) is the pure `vibe-usb` library.
//!
//! [`init`] (late-init stage `usb`) only finds the controller and starts the `usb` thread; the
//! controller reset and every enumeration happen there, so boot never waits for USB.

pub mod bus;
pub mod dwc2;
pub mod hid;
pub mod smsc95xx;
pub mod storage;

use crate::drivers::bcm2835_mbox;
use crate::dtb::{self, Fdt, Node};
use crate::mm::mmio::MmioRegion;
use crate::{irq, mm, sched, warn};

const COMPATIBLE: [&str; 3] = ["brcm,bcm2835-usb", "brcm,bcm2708-usb", "snps,dwc2"];
/// Mailbox power domain of the USB controller.
const POWER_USB_HCD: u32 = 3;

/// Finds the controller and starts the `usb` thread. Thread context, never blocks for long.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = host_controller(fdt) else {
        return;
    };
    let Some((pa, len)) = fdt.translate_reg(&node).next() else {
        warn!("usb: controller without a translatable reg");
        return;
    };
    let Some(spec) = dtb::irq_spec(fdt, &node, 0) else {
        warn!("usb: controller without an interrupt");
        return;
    };
    let Some(dma_delta) = dtb::dma_address(fdt, &node, 0) else {
        warn!("usb: no DMA address translation");
        return;
    };
    let regs = match mm::ioremap(pa as usize, (len as usize).max(0x1000)) {
        Ok(r) => r,
        Err(_) => {
            warn!("usb: cannot map {:#x}", pa);
            return;
        }
    };
    let spawned = sched::spawn("usb", move || thread(regs, spec, dma_delta));
    if spawned.is_err() {
        warn!("usb: cannot start the usb thread");
    }
}

fn thread(regs: MmioRegion, spec: crate::dtb::IrqSpec, dma_delta: u64) {
    if bcm2835_mbox::available() {
        match bcm2835_mbox::set_power(POWER_USB_HCD, true) {
            Ok(true) => {}
            Ok(false) => warn!("usb: the firmware did not power the controller"),
            Err(e) => warn!("usb: power on: {:?}", e),
        }
    }
    let hc = match dwc2::Dwc2::new(dwc2::Config {
        regs,
        dma_delta,
        port_changed: bus::port_changed,
    }) {
        Ok(hc) => crate::drivers::virtio::leak(hc),
        Err(e) => {
            warn!("usb: controller: {}", e);
            return;
        }
    };
    let _ = dwc2::HC.set(hc);
    if irq::register_spec(spec, usb_irq, 0).is_err() {
        warn!("usb: interrupt {} already taken", spec.intid);
        return;
    }
    hc.start();
    bus::run(hc)
}

fn usb_irq(_intid: u32, _ctx: usize) {
    if let Some(hc) = dwc2::HC.get() {
        hc.irq();
    }
}

/// The first controller this host stack may take: available ([`Fdt::is_available`]) and not
/// wired as a device-only port. `dr_mode = "peripheral"` is the Banana Pi M5's DWC2 (the device
/// side of its OTG port; its host ports are on a DWC3/xHCI this stack does not drive); `"host"`,
/// `"otg"` or no `dr_mode` (the Raspberry Pi's trees) is a host.
fn host_controller(fdt: &Fdt) -> Option<Node<'_>> {
    COMPATIBLE.iter().find_map(|c| {
        fdt.find_available(c)
            .find(|n| n.prop_str("dr_mode") != Some("peripheral"))
    })
}

/// Whether the device tree has a USB controller this stack drives.
pub fn present(fdt: &Fdt) -> bool {
    host_controller(fdt).is_some()
}
