//! USB host stack: the host-controller interface ([`hcd`]) and its controllers (the Raspberry
//! Pi's DWC2: [`dwc2`], behind the interface in [`dwc2_hcd`]; xHCI: [`xhci`], on PCI and the
//! DWC3 of the Amlogic S905X3 boards), the bus manager thread with
//! enumeration and hubs ([`bus`]) and the class drivers: HID keyboards and pointers ([`hid`]),
//! mass storage ([`storage`]), the LAN95xx Ethernet ([`smsc95xx`]). The bus and the class
//! drivers reach a controller only through [`hcd::Hcd`]. Protocol parsing (descriptors, HID
//! reports) is the pure `vibe-usb` library.
//!
//! [`init`] (late-init stage `usb`) only finds the controller and starts the `usb` thread; the
//! controller reset and every enumeration happen there, so boot never waits for USB. One
//! controller per machine: a host-mode DWC2 in the device tree (the Pi), else the DWC3's xHCI
//! (`drivers::dwc3`, the Banana Pi boards), else the first PCI xHCI (QEMU `qemu-xhci`).

pub mod bus;
pub mod dwc2;
pub mod dwc2_hcd;
pub mod hcd;
pub mod hid;
pub mod lan78xx;
pub mod serial;
pub mod smsc95xx;
pub mod storage;
pub mod xhci;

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
        if let Some(found) = xhci::attach::find()
            && sched::spawn("usb", move || xhci_thread(found)).is_err()
        {
            warn!("usb: cannot start the usb thread");
        }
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
        port_changed: dwc2_port_changed,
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
    let hcd: &'static hcd::Hcd =
        crate::drivers::virtio::leak(hcd::Hcd::Dwc2(dwc2_hcd::Dwc2Hcd::new(hc)));
    hc.start();
    bus::run(hcd)
}

fn xhci_thread(found: xhci::attach::Found) {
    let Some(hc) = xhci::attach::bring_up(found) else {
        return;
    };
    let hcd: &'static hcd::Hcd =
        crate::drivers::virtio::leak(hcd::Hcd::Xhci(xhci::hcd::XhciHcd::new(hc)));
    bus::run(hcd)
}

/// The DWC2 has one root port.
fn dwc2_port_changed() {
    bus::root_port_changed(1);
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
