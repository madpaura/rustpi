//! Where an xHCI comes from: the DWC3 of the Amlogic S905X3 boards (`drivers::dwc3`, which
//! powers and sets up everything below the xHCI registers) or a PCI function of class 0x0c,
//! subclass 0x03, interface 0x30 (QEMU's `qemu-xhci`). If a machine had both, the platform
//! controller wins (one controller per machine for now).
//!
//! The boot option `xhci=noncoherent` treats a coherent controller as a non-coherent one
//! (uncached rings and contexts, cache maintenance on the bounce buffers): the board's memory
//! path, exercised on QEMU.

use alloc::format;

use super::{Config, Quirks, Xhci};
use crate::drivers::dwc3::{self, Host};
use crate::drivers::pci::{self, PciDevice};
use crate::{bootargs, info, irq, warn};

/// A controller found at boot.
pub enum Found {
    Platform(&'static Host),
    Pci(&'static PciDevice),
}

/// PCI class code of an xHCI (base class serial bus, subclass USB, interface xHCI).
const CLASS_XHCI: u32 = 0x0c_03_30;

pub fn find() -> Option<Found> {
    if let Some(h) = dwc3::host() {
        return Some(Found::Platform(h));
    }
    pci::devices()
        .iter()
        .find(|d| d.class.0 == CLASS_XHCI && d.claimed_by().is_none())
        .map(Found::Pci)
}

fn forced_noncoherent() -> bool {
    bootargs::value("xhci") == Some("noncoherent")
}

fn handler(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the leaked `&'static Xhci` registered below.
    let hc = unsafe { &*(ctx as *const Xhci) };
    hc.irq();
}

/// Brings the controller up and runs it (thread context: resets and handshakes sleep).
pub fn bring_up(f: Found) -> Option<&'static Xhci> {
    match f {
        Found::Platform(h) => {
            let cfg = Config {
                source: format!("DWC3 at {:#x} (GSNPSID {:#010x})", h.phys, h.snpsid),
                regs: h.xhci,
                dma_delta: h.dma_delta,
                coherent: h.dma_coherent && !forced_noncoherent(),
                quirks: Quirks {
                    erstba_hi_lo: h.quirks.erstba_hi_lo,
                    broken_port_ped: h.quirks.broken_port_ped,
                    sg_trb_cache: h.quirks.sg_trb_cache,
                },
            };
            let hc = new(cfg)?;
            let ctx = hc as *const Xhci as usize;
            if irq::register_spec(h.irq, handler, ctx).is_err() {
                warn!("xhci: interrupt {} already taken", h.irq.intid);
                return None;
            }
            info!(
                "xhci: interrupt INTID {} ({:?}-triggered)",
                h.irq.intid, h.irq.trigger
            );
            start(hc)?;
            h.xhci_started();
            Some(hc)
        }
        Found::Pci(d) => {
            if d.claim("xhci").is_err() {
                return None;
            }
            if let Err(e) = d.enable() {
                warn!("xhci: PCI {}: cannot enable: {:?}", d.address, e);
                return None;
            }
            let regs = match d.map_bar(0) {
                Ok(r) => r,
                Err(e) => {
                    warn!("xhci: PCI {}: cannot map BAR 0: {:?}", d.address, e);
                    return None;
                }
            };
            let cfg = Config {
                source: format!(
                    "PCI {} {:04x}:{:04x}",
                    d.address, d.ids.vendor, d.ids.device
                ),
                regs,
                dma_delta: 0,
                coherent: !forced_noncoherent(),
                quirks: Quirks::default(),
            };
            let hc = new(cfg)?;
            let ctx = hc as *const Xhci as usize;
            let msix = d.msix_vectors().is_some() && bootargs::value("pci") != Some("nomsi");
            match msix.then(|| d.enable_msix(1)) {
                Some(Ok(first)) => {
                    if pci::register_msi(first, handler, ctx).is_err() {
                        warn!("xhci: MSI-X vector {} not available", first);
                        return None;
                    }
                    info!("xhci: interrupt MSI-X INTID {}", first);
                }
                _ => {
                    let Some(spec) = d.intx() else {
                        warn!("xhci: PCI {}: no interrupt", d.address);
                        return None;
                    };
                    if pci::register_intx(spec, handler, ctx).is_err() {
                        warn!("xhci: INTx {} not available", spec.intid);
                        return None;
                    }
                    info!("xhci: interrupt INTx INTID {} (level, shared)", spec.intid);
                }
            }
            start(hc)?;
            Some(hc)
        }
    }
}

fn new(cfg: Config) -> Option<&'static Xhci> {
    match Xhci::new(cfg) {
        Ok(hc) => Some(crate::drivers::virtio::leak(hc)),
        Err(e) => {
            warn!("xhci: {}", e);
            None
        }
    }
}

fn start(hc: &'static Xhci) -> Option<()> {
    match hc.start() {
        Ok(()) => Some(()),
        Err(e) => {
            warn!("xhci: {}", e);
            None
        }
    }
}
