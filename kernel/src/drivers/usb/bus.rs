//! The USB bus: one kernel thread (`usb`) owns the device tree and does everything that sleeps —
//! port resets, enumeration, configuration, hub port handling, removal. Interrupt context only
//! records what changed (the root port, a hub's status-change bitmap) and wakes the thread.
//!
//! Enumeration (USB 2.0 ch. 9): reset the port, read the first 8 bytes of the device descriptor
//! at address 0 to learn the control packet size, assign an address, read the device and
//! configuration descriptors, select the first configuration, then hand each interface to its
//! class driver (hub here, HID in [`super::hid`]). One device is at address 0 at a time: the
//! thread does one enumeration after the other.
//!
//! Full/low-speed devices behind a high-speed hub are reached through that hub's transaction
//! translator ([`Target::tt`]): (hub address, port), inherited down through full-speed hubs.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use super::dwc2::{Dwc2, EpType, Pid, Target, XferError};
use super::{hid, lan78xx, serial, smsc95xx, storage};
use crate::sync::{Event, Mutex};
use crate::{info, sched, warn};
use vibe_usb::desc::{
    Configuration, DeviceDescriptor, HubDescriptor, PortStatus, Speed, TransferType, class,
};
use vibe_usb::setup::{Setup, desc_type, port_feature};

static ROOT_CHANGED: AtomicBool = AtomicBool::new(false);
static WORK: Event = Event::new();

/// Root port changed (interrupt context): look at it in the thread.
pub fn port_changed() {
    ROOT_CHANGED.store(true, Ordering::Release);
    WORK.set();
}

const CONTROL_TIMEOUT: Duration = Duration::from_millis(1000);
/// Largest configuration descriptor read (the controller moves at most a page per transfer).
const MAX_CONFIG: usize = 1024;

/// A hub's state shared with its status-change pipe (interrupt context).
struct HubPipe {
    /// Bit n: port n changed (bit 0: the hub itself).
    changes: AtomicU32,
}

struct Hub {
    ports: u8,
    pipe: Option<(usize, Arc<HubPipe>)>,
}

struct Device {
    addr: u8,
    speed: Speed,
    /// (hub address, port) this device hangs off; `None` on the root port.
    parent: Option<(u8, u8)>,
    tt: Option<(u8, u8)>,
    mps0: u16,
    hub: Option<Hub>,
    hids: Vec<hid::Handle>,
    storage: Vec<storage::Handle>,
    eth: Option<Eth>,
    serial: Option<serial::Handle>,
}

/// The board's (or an adapter's) Ethernet chip.
enum Eth {
    /// The Model B's LAN9514.
    Smsc(smsc95xx::Handle),
    /// The Model B+'s LAN7515 (a LAN7800 behind its hub), or a LAN7800 adapter.
    Lan78xx(lan78xx::Handle),
}

impl Device {
    fn control_target(&self) -> Target {
        Target {
            addr: self.addr,
            ep: 0,
            ep_type: EpType::Control,
            max_packet: self.mps0,
            speed: self.speed,
            tt: self.tt,
        }
    }
}

struct Manager {
    hc: &'static Dwc2,
    devices: Vec<Device>,
    /// Bit n: address n in use (0 is the default address, never assigned).
    addrs: u128,
    /// Enumeration attempts on the root port since its device was connected.
    root_tries: u8,
}

/// The thread body: never returns.
pub fn run(hc: &'static Dwc2) -> ! {
    let mut m = Manager {
        hc,
        devices: Vec::new(),
        addrs: 1,
        root_tries: 0,
    };
    loop {
        WORK.wait();
        WORK.reset();
        if ROOT_CHANGED.swap(false, Ordering::AcqRel) {
            m.root_port();
        }
        // Hubs whose status-change pipe reported something.
        let mut todo: Vec<(u8, u32)> = Vec::new();
        for d in &m.devices {
            if let Some(Hub {
                pipe: Some((_, p)), ..
            }) = &d.hub
            {
                let bits = p.changes.swap(0, Ordering::AcqRel);
                if bits != 0 {
                    todo.push((d.addr, bits));
                }
            }
        }
        for (hub, bits) in todo {
            for port in 1..32u8 {
                if bits & (1 << port) != 0 {
                    m.hub_port(hub, port);
                }
            }
        }
    }
}

/// Control transfers in progress, by device address modulo the array's length (two devices
/// sharing a slot only wait for each other).
///
/// A control transfer is three transfers (setup, data, status) on a device's endpoint 0, and a
/// device follows the last SETUP it received: two threads talking to one device at once (the
/// LAN95xx's link thread reading the PHY while the `usb` thread reads its ID) cross their
/// stages. The loser then waits on NAKs until its timeout, and the device could stop
/// answering altogether (a dead Ethernet chip after a JTAG boot).
static CONTROL: [Mutex<()>; 16] = [const { Mutex::new(()) }; 16];

/// One control transfer: setup, optional data stage, status stage. Thread context: it sleeps,
/// waiting for any other control transfer to the same device to finish first.
pub fn control(hc: &Dwc2, t: Target, setup: Setup, data: &mut [u8]) -> Result<usize, XferError> {
    let _one_at_a_time = CONTROL[t.addr as usize % CONTROL.len()].lock();
    let mut s = setup.to_bytes();
    hc.transfer(t, false, Pid::Setup, &mut s, CONTROL_TIMEOUT)?;
    let len = (setup.length as usize).min(data.len());
    let mut n = 0;
    if len > 0 {
        n = hc.transfer(
            t,
            setup.is_in(),
            Pid::Data1,
            &mut data[..len],
            CONTROL_TIMEOUT,
        )?;
    }
    // Status stage: the other direction from the data (IN when there was none).
    let status_in = len == 0 || !setup.is_in();
    hc.transfer(t, status_in, Pid::Data1, &mut [], CONTROL_TIMEOUT)?;
    Ok(n)
}

/// Polling interval of an interrupt endpoint in milliseconds.
pub fn interval_ms(speed: Speed, b_interval: u8) -> u32 {
    match speed {
        // 2^(bInterval-1) microframes of 125 us.
        Speed::High => ((1u32 << (b_interval.clamp(1, 16) - 1)) / 8).max(1),
        _ => (b_interval as u32).max(1),
    }
}

impl Manager {
    fn find(&self, addr: u8) -> Option<&Device> {
        self.devices.iter().find(|d| d.addr == addr)
    }

    fn root_port(&mut self) {
        let (connected, enabled, _) = self.hc.port_status();
        if (!connected || !enabled)
            && let Some(root) = self
                .devices
                .iter()
                .find(|d| d.parent.is_none())
                .map(|d| d.addr)
        {
            self.remove(root);
        }
        if !connected {
            self.root_tries = 0;
            return;
        }
        if self.devices.iter().any(|d| d.parent.is_none()) {
            return;
        }
        // A device that never answers would otherwise be reset and retried forever (each
        // reset is a port change): three tries per connection.
        if self.root_tries >= 3 {
            return;
        }
        self.root_tries += 1;
        // Debounce (USB 2.0 7.1.7.3: 100 ms), then reset.
        sched::sleep(Duration::from_millis(100));
        self.hc.port_reset();
        let (connected, enabled, speed) = self.hc.port_status();
        if !connected || !enabled {
            warn!("usb: root port not enabled after reset");
            return;
        }
        if self.enumerate(speed, None, None) {
            self.root_tries = 0;
        } else if self.root_tries >= 3 {
            warn!("usb: root port: giving up on this device until it is plugged in again");
        }
    }

    fn alloc_addr(&mut self) -> Option<u8> {
        let free = (!self.addrs).trailing_zeros();
        (free < 128).then(|| {
            self.addrs |= 1 << free;
            free as u8
        })
    }

    /// Enumerates and configures the device just reset on `parent`'s port; whether it worked.
    fn enumerate(&mut self, speed: Speed, parent: Option<(u8, u8)>, tt: Option<(u8, u8)>) -> bool {
        let hc = self.hc;
        let mut t = Target {
            addr: 0,
            ep: 0,
            ep_type: EpType::Control,
            max_packet: 8,
            speed,
            tt,
        };
        let mut buf = [0u8; 18];
        if let Err(e) = control(
            hc,
            t,
            Setup::get_descriptor(desc_type::DEVICE, 0, 8),
            &mut buf[..8],
        ) {
            warn!(
                "usb: no device descriptor from a new {:?}-speed device: {:?}",
                speed, e
            );
            return false;
        }
        let mps0 = match vibe_usb::desc::DeviceDescriptor::max_packet0(&buf[..8]) {
            Some(m @ (8 | 16 | 32 | 64)) => m as u16,
            other => {
                warn!("usb: bad control packet size {:?}", other);
                return false;
            }
        };
        let Some(addr) = self.alloc_addr() else {
            warn!("usb: no free address");
            return false;
        };
        t.max_packet = mps0;
        if let Err(e) = control(hc, t, Setup::set_address(addr), &mut []) {
            warn!("usb: SET_ADDRESS {}: {:?}", addr, e);
            self.addrs &= !(1 << addr);
            return false;
        }
        // SET_ADDRESS recovery (USB 2.0 9.2.6.3: 2 ms).
        sched::sleep(Duration::from_millis(10));
        let mut dev = Device {
            addr,
            speed,
            parent,
            tt,
            mps0,
            hub: None,
            hids: Vec::new(),
            storage: Vec::new(),
            eth: None,
            serial: None,
        };
        t = dev.control_target();
        let dd = match control(
            hc,
            t,
            Setup::get_descriptor(desc_type::DEVICE, 0, 18),
            &mut buf,
        )
        .ok()
        .and_then(|n| DeviceDescriptor::parse(&buf[..n]).ok())
        {
            Some(d) => d,
            None => {
                warn!("usb: device {}: unreadable device descriptor", addr);
                self.addrs &= !(1 << addr);
                return false;
            }
        };
        let mut cfg_buf = alloc::vec![0u8; MAX_CONFIG];
        let cfg = control(
            hc,
            t,
            Setup::get_descriptor(desc_type::CONFIGURATION, 0, 9),
            &mut cfg_buf[..9],
        )
        .ok()
        .and_then(|_| Configuration::total_length(&cfg_buf[..9]))
        .map(|total| (total as usize).clamp(9, MAX_CONFIG))
        .and_then(|total| {
            control(
                hc,
                t,
                Setup::get_descriptor(desc_type::CONFIGURATION, 0, total as u16),
                &mut cfg_buf[..total],
            )
            .ok()
        })
        .and_then(|n| Configuration::parse(&cfg_buf[..n]).ok());
        let Some(cfg) = cfg else {
            warn!("usb: device {}: unreadable configuration descriptor", addr);
            self.addrs &= !(1 << addr);
            return false;
        };
        if let Err(e) = control(hc, t, Setup::set_configuration(cfg.value), &mut []) {
            warn!("usb: device {}: SET_CONFIGURATION: {:?}", addr, e);
            self.addrs &= !(1 << addr);
            return false;
        }
        crate::hwinfo::set(
            &alloc::format!("usb.{addr:03}"),
            &alloc::format!(
                "{:04x}:{:04x} {} ({:?} speed)",
                dd.vendor,
                dd.product,
                usb_kind(dd.vendor, dd.product, dd.class, &cfg),
                speed
            ),
        );
        info!(
            "usb: device {} {:04x}:{:04x} class {:02x} at {:?} speed{}",
            addr,
            dd.vendor,
            dd.product,
            dd.class,
            speed,
            match parent {
                Some((h, p)) => alloc::format!(", hub {} port {}", h, p),
                None => alloc::string::String::from(", root port"),
            }
        );
        let is_hub = dd.class == class::HUB
            || cfg
                .interfaces
                .iter()
                .flatten()
                .any(|i| i.class == class::HUB);
        if is_hub {
            dev.hub = self.hub_attach(&dev, &cfg);
        } else if smsc95xx::matches(dd.vendor, dd.product) {
            if let Some(iface) = cfg.interfaces.iter().flatten().next() {
                dev.eth = smsc95xx::attach(hc, &dev.control_target(), iface).map(Eth::Smsc);
            }
        } else if let Some(kind) = vibe_usb::serial::identify(dd.vendor, dd.product, &cfg) {
            dev.serial = serial::attach(hc, &dev.control_target(), &cfg, kind);
        } else if lan78xx::matches(dd.vendor, dd.product) {
            if let Some(iface) = cfg.interfaces.iter().flatten().next() {
                dev.eth = lan78xx::attach(hc, &dev.control_target(), iface).map(Eth::Lan78xx);
            }
        } else {
            for iface in cfg.interfaces.iter().flatten() {
                if iface.class == class::HID
                    && let Some(h) = hid::attach(hc, &dev.control_target(), iface, &dd)
                {
                    dev.hids.push(h);
                } else if iface.class == 8
                    && let Some(h) = storage::attach(hc, &dev.control_target(), iface)
                {
                    dev.storage.push(h);
                }
            }
        }
        let hub_scan = dev
            .hub
            .as_ref()
            .and_then(|h| h.pipe.as_ref().map(|(_, p)| (p.clone(), h.ports)));
        self.devices.push(dev);
        // Look at every port of a new hub once (devices present before it was powered).
        if let Some((p, ports)) = hub_scan {
            let all = ((1u64 << (ports as u32 + 1)) - 2) as u32;
            p.changes.fetch_or(all, Ordering::AcqRel);
            WORK.set();
        }
        true
    }

    fn hub_attach(&self, dev: &Device, cfg: &Configuration) -> Option<Hub> {
        let hc = self.hc;
        let t = dev.control_target();
        let mut b = [0u8; 71];
        let hd = match control(hc, t, Setup::hub_descriptor(71), &mut b)
            .ok()
            .and_then(|n| HubDescriptor::parse(&b[..n]).ok())
        {
            Some(h) => h,
            None => {
                warn!("usb: hub {}: unreadable hub descriptor", dev.addr);
                return None;
            }
        };
        for port in 1..=hd.ports as u16 {
            let _ = control(
                hc,
                t,
                Setup::hub_set_port_feature(port, port_feature::POWER),
                &mut [],
            );
        }
        sched::sleep(Duration::from_millis(
            (hd.power_on_to_good_2ms as u64 * 2).clamp(20, 500),
        ));
        let ep = cfg
            .interfaces
            .iter()
            .flatten()
            .flat_map(|i| i.endpoints.iter().flatten())
            .find(|e| e.transfer == TransferType::Interrupt && e.is_in())
            .copied();
        let Some(ep) = ep else {
            warn!("usb: hub {}: no status-change endpoint", dev.addr);
            return Some(Hub {
                ports: hd.ports,
                pipe: None,
            });
        };
        let pipe = Arc::new(HubPipe {
            changes: AtomicU32::new(0),
        });
        let target = Target {
            addr: dev.addr,
            ep: ep.number(),
            ep_type: EpType::Interrupt,
            max_packet: ep.max_packet,
            speed: dev.speed,
            tt: dev.tt,
        };
        let ctx = Arc::as_ptr(&pipe) as usize;
        let pipe = match hc.start_interrupt_in(
            target,
            interval_ms(dev.speed, ep.interval),
            hub_report,
            ctx,
        ) {
            Ok(c) => Some((c, pipe)),
            Err(e) => {
                warn!("usb: hub {}: status pipe: {:?}", dev.addr, e);
                None
            }
        };
        info!("usb: hub {}: {} ports", dev.addr, hd.ports);
        Some(Hub {
            ports: hd.ports,
            pipe,
        })
    }

    fn port_status(&self, hub: &Device, port: u8) -> Option<PortStatus> {
        let mut b = [0u8; 4];
        control(
            self.hc,
            hub.control_target(),
            Setup::hub_port_status(port as u16),
            &mut b,
        )
        .ok()
        .and_then(|n| PortStatus::parse(&b[..n]))
    }

    fn hub_port(&mut self, hub_addr: u8, port: u8) {
        let Some(hub) = self.find(hub_addr) else {
            return;
        };
        let (hub_speed, hub_tt, t) = (hub.speed, hub.tt, hub.control_target());
        let Some(st) = self.port_status(hub, port) else {
            return;
        };
        let clear = |f| {
            let _ = control(
                self.hc,
                t,
                Setup::hub_clear_port_feature(port as u16, f),
                &mut [],
            );
        };
        if st.connection_changed() {
            clear(port_feature::C_CONNECTION);
        }
        if st.enable_changed() {
            clear(port_feature::C_ENABLE);
        }
        if st.over_current_changed() {
            clear(port_feature::C_OVER_CURRENT);
        }
        if st.reset_changed() {
            clear(port_feature::C_RESET);
        }
        let child = self
            .devices
            .iter()
            .find(|d| d.parent == Some((hub_addr, port)))
            .map(|d| d.addr);
        if let Some(c) = child
            && (!st.connected() || st.connection_changed())
        {
            self.remove(c);
        }
        if !st.connected() {
            return;
        }
        if self
            .devices
            .iter()
            .any(|d| d.parent == Some((hub_addr, port)))
        {
            return;
        }
        sched::sleep(Duration::from_millis(100));
        let _ = control(
            self.hc,
            t,
            Setup::hub_set_port_feature(port as u16, port_feature::RESET),
            &mut [],
        );
        let mut st = st;
        for _ in 0..50 {
            sched::sleep(Duration::from_millis(10));
            let Some(hub) = self.find(hub_addr) else {
                return;
            };
            match self.port_status(hub, port) {
                Some(s) if s.reset_changed() || (!s.resetting() && s.enabled()) => {
                    st = s;
                    break;
                }
                Some(s) => st = s,
                None => return,
            }
        }
        clear(port_feature::C_RESET);
        if !st.connected() || !st.enabled() {
            warn!(
                "usb: hub {} port {}: not enabled after reset",
                hub_addr, port
            );
            return;
        }
        // Reset recovery (USB 2.0 7.1.7.5: 10 ms).
        sched::sleep(Duration::from_millis(10));
        let speed = st.speed();
        let tt = if hub_speed == Speed::High && speed != Speed::High {
            Some((hub_addr, port))
        } else {
            hub_tt
        };
        self.enumerate(speed, Some((hub_addr, port)), tt);
    }

    /// Removes `addr` and everything below it.
    fn remove(&mut self, addr: u8) {
        let children: Vec<u8> = self
            .devices
            .iter()
            .filter(|d| d.parent.is_some_and(|(h, _)| h == addr))
            .map(|d| d.addr)
            .collect();
        for c in children {
            self.remove(c);
        }
        let Some(i) = self.devices.iter().position(|d| d.addr == addr) else {
            return;
        };
        let d = self.devices.swap_remove(i);
        for h in d.hids {
            hid::detach(self.hc, h);
        }
        for h in d.storage {
            storage::detach(h);
        }
        if let Some(h) = d.serial {
            serial::detach(h);
        }
        match d.eth {
            Some(Eth::Smsc(h)) => smsc95xx::detach(h),
            Some(Eth::Lan78xx(h)) => lan78xx::detach(h),
            None => {}
        }
        if let Some(Hub {
            pipe: Some((c, _pipe)),
            ..
        }) = d.hub
        {
            // `_pipe` (the callback's context) is dropped only after the pipe is stopped.
            self.hc.stop(c);
        }
        self.addrs &= !(1 << addr);
        crate::hwinfo::remove_prefix(&alloc::format!("usb.{addr:03}"));
        info!("usb: device {} removed", addr);
    }
}

fn hub_report(ctx: usize, data: Result<&[u8], XferError>) {
    // SAFETY: `ctx` is an `Arc<HubPipe>` kept alive by the hub's `Device` until its pipe is
    // stopped, after which this is not called (`Dwc2::stop`).
    let p = unsafe { &*(ctx as *const HubPipe) };
    match data {
        Ok(bits) => {
            let mut v = 0u32;
            for (i, b) in bits.iter().take(4).enumerate() {
                v |= (*b as u32) << (8 * i);
            }
            if v != 0 {
                p.changes.fetch_or(v, Ordering::AcqRel);
                WORK.set();
            }
        }
        Err(e) => super::dwc2::log_error("hub status pipe", e),
    }
}

/// A device's kind for the hardware report: known parts by ID, else its class.
fn usb_kind(
    vendor: u16,
    product: u16,
    class_code: u8,
    cfg: &vibe_usb::desc::Configuration,
) -> &'static str {
    match (vendor, product) {
        (0x0424, 0x9514) => return "SMSC LAN9514 hub",
        (0x0424, 0xec00) => return "SMSC LAN9514 Ethernet",
        (0x0424, 0x2514) => return "Microchip LAN7515 hub",
        (0x0424, 0x7800) => return "Microchip LAN7800 Ethernet",
        _ => {}
    }
    let iface = cfg.interfaces.iter().flatten().next().map(|i| i.class);
    match iface.filter(|_| class_code == 0).unwrap_or(class_code) {
        0x03 => "HID (keyboard / mouse)",
        0x08 => "mass storage",
        0x09 => "hub",
        0x02 | 0x0a => "communications",
        0x01 => "audio",
        0x0e => "video",
        0xe0 => "wireless controller",
        0xff => "vendor-specific",
        _ => "device",
    }
}
