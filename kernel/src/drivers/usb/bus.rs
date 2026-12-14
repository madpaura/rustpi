//! The USB bus: one kernel thread (`usb`) owns the device tree and does everything that sleeps —
//! port resets, enumeration, configuration, hub port handling, removal. Interrupt context only
//! records what changed (a root port, a hub's status-change bitmap) and wakes the thread.
//!
//! Enumeration (USB 2.0 ch. 9) against the host-controller interface ([`super::hcd`]): reset
//! the port, announce the device to the controller, read the first 8 bytes of the device
//! descriptor to learn the control packet size and tell the controller (which addresses the
//! device), read the device and configuration descriptors, declare the configuration's
//! endpoints, select the first configuration, then hand each interface to its class driver
//! (hub here, HID in [`super::hid`], ...). The thread does one enumeration after the other.
//!
//! Full/low-speed devices behind a high-speed hub are reached through that hub's transaction
//! translator ([`Tt`]): (hub, port), inherited down through full-speed hubs.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use super::hcd::{
    self, DeviceId, EndpointDesc, Hcd, HubInfo, NewDevice, PipeId, Route, Speed, Tt, XferError,
};
use super::{hid, lan78xx, serial, smsc95xx, storage};
use crate::sync::Event;
use crate::{info, sched, warn};
use vibe_usb::desc::{
    Configuration, DeviceDescriptor, Endpoint, HubDescriptor, PortStatus, SsHubDescriptor,
    SsPortStatus, TransferType, class,
};
use vibe_usb::setup::{Setup, desc_type, port_feature};

/// Root ports that changed: bit n of word n / 64 is port n; bit 0 means "look at every port".
static ROOT_CHANGED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static WORK: Event = Event::new();

/// Root port `port` changed, or some port if `port` is 0. Any context (the controller calls it
/// from its interrupt handler): the port is looked at in the thread.
pub fn root_port_changed(port: u8) {
    ROOT_CHANGED[port as usize / 64].fetch_or(1 << (port % 64), Ordering::AcqRel);
    WORK.set();
}

/// Largest configuration descriptor read (one transfer of the smallest controller's).
const MAX_CONFIG: usize = 1024;

/// A configured device as its class drivers see it.
pub struct UsbDevice {
    pub hc: &'static Hcd,
    pub id: DeviceId,
    /// For the log.
    pub addr: u8,
    pub speed: Speed,
    /// The configuration's pipes, by endpoint address.
    pipes: Vec<(u8, PipeId)>,
}

impl UsbDevice {
    /// One control transfer on endpoint 0. Thread context.
    pub fn control(&self, setup: Setup, data: &mut [u8]) -> Result<usize, XferError> {
        self.hc.control(self.id, setup, data)
    }

    /// The pipe declared for endpoint `e` of the configuration.
    pub fn pipe(&self, e: &Endpoint) -> Option<PipeId> {
        self.pipes
            .iter()
            .find(|(a, _)| *a == e.address)
            .map(|(_, p)| *p)
    }
}

/// A hub's state shared with its status-change pipe (interrupt context).
struct HubPipe {
    /// Bit n: port n changed (bit 0: the hub itself).
    changes: AtomicU32,
}

struct Hub {
    ports: u8,
    /// A SuperSpeed hub (USB 3.2 chapter 10): its own descriptor and port status layout.
    ss: bool,
    pipe: Option<(PipeId, Arc<HubPipe>)>,
}

struct Device {
    usb: UsbDevice,
    route: Route,
    /// (hub, port) this device hangs off; `None` on a root port.
    parent: Option<(DeviceId, u8)>,
    tt: Option<Tt>,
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

struct Manager {
    hc: &'static Hcd,
    devices: Vec<Device>,
    /// Enumeration attempts on each root port (index port - 1) since its device was connected.
    root_tries: Vec<u8>,
}

/// The thread body: never returns.
pub fn run(hc: &'static Hcd) -> ! {
    let mut m = Manager {
        hc,
        devices: Vec::new(),
        root_tries: alloc::vec![0; hc.root_ports() as usize],
    };
    loop {
        WORK.wait();
        WORK.reset();
        let mut changed = [0u64; 4];
        for (c, w) in changed.iter_mut().zip(&ROOT_CHANGED) {
            *c = w.swap(0, Ordering::AcqRel);
        }
        let all = changed[0] & 1 != 0;
        for port in 1..=hc.root_ports() {
            if all || changed[port as usize / 64] & 1 << (port % 64) != 0 {
                m.root_port(port);
            }
        }
        // Hubs whose status-change pipe reported something.
        let mut todo: Vec<(DeviceId, u32)> = Vec::new();
        for d in &m.devices {
            if let Some(Hub {
                pipe: Some((_, p)), ..
            }) = &d.hub
            {
                let bits = p.changes.swap(0, Ordering::AcqRel);
                if bits != 0 {
                    todo.push((d.usb.id, bits));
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

impl Manager {
    fn find(&self, id: DeviceId) -> Option<&Device> {
        self.devices.iter().find(|d| d.usb.id == id)
    }

    /// The device on root port `port`.
    fn on_root(&self, port: u8) -> Option<DeviceId> {
        self.devices
            .iter()
            .find(|d| d.parent.is_none() && d.route.root_port() == port)
            .map(|d| d.usb.id)
    }

    fn root_port(&mut self, port: u8) {
        let st = self.hc.root_port_status(port);
        let (connected, enabled) = st.map_or((false, false), |s| (s.connected, s.enabled));
        if (!connected || !enabled)
            && let Some(root) = self.on_root(port)
        {
            self.remove(root);
        }
        let tries = &mut self.root_tries[port as usize - 1];
        if !connected {
            *tries = 0;
            return;
        }
        if self.on_root(port).is_some() {
            return;
        }
        // A device that never answers would otherwise be reset and retried forever (each
        // reset is a port change): three tries per connection.
        let tries = &mut self.root_tries[port as usize - 1];
        if *tries >= 3 {
            return;
        }
        *tries += 1;
        // Debounce (USB 2.0 7.1.7.3: 100 ms), then reset.
        sched::sleep(Duration::from_millis(100));
        self.hc.root_port_reset(port);
        let Some(st) = self
            .hc
            .root_port_status(port)
            .filter(|s| s.connected && s.enabled)
        else {
            warn!("usb: {} not enabled after reset", self.root_name(port));
            return;
        };
        if self.enumerate(st.speed, Route::root(port), None, None) {
            self.root_tries[port as usize - 1] = 0;
        } else if self.root_tries[port as usize - 1] >= 3 {
            warn!(
                "usb: {}: giving up on this device until it is plugged in again",
                self.root_name(port)
            );
        }
    }

    /// "root port", numbered when the controller has more than one.
    fn root_name(&self, port: u8) -> alloc::string::String {
        if self.hc.root_ports() == 1 {
            alloc::string::String::from("root port")
        } else {
            alloc::format!("root port {}", port)
        }
    }

    /// Enumerates and configures the device just reset on its port; whether it worked.
    fn enumerate(
        &mut self,
        speed: Speed,
        route: Route,
        parent: Option<(DeviceId, u8)>,
        tt: Option<Tt>,
    ) -> bool {
        let hc = self.hc;
        let id = match hc.new_device(&NewDevice {
            speed,
            route,
            parent,
            tt,
        }) {
            Ok(id) => id,
            Err(e) => {
                warn!(
                    "usb: cannot announce a new {:?}-speed device: {:?}",
                    speed, e
                );
                return false;
            }
        };
        let ok = self.configure(id, speed, route, parent, tt);
        if !ok {
            hc.release_device(id);
        }
        ok
    }

    /// [`Manager::enumerate`] once the controller knows the device; the caller releases it on
    /// failure.
    fn configure(
        &mut self,
        id: DeviceId,
        speed: Speed,
        route: Route,
        parent: Option<(DeviceId, u8)>,
        tt: Option<Tt>,
    ) -> bool {
        let hc = self.hc;
        let mut buf = [0u8; 18];
        if let Err(e) = hc.control(
            id,
            Setup::get_descriptor(desc_type::DEVICE, 0, 8),
            &mut buf[..8],
        ) {
            warn!(
                "usb: no device descriptor from a new {:?}-speed device: {:?}",
                speed, e
            );
            return false;
        }
        let mps0 = match (DeviceDescriptor::max_packet0(&buf[..8]), speed) {
            // SuperSpeed: an exponent, always 2^9.
            (Some(9), Speed::Super | Speed::SuperPlus) => 512,
            (Some(m @ (8 | 16 | 32 | 64)), Speed::Low | Speed::Full | Speed::High) => m as u16,
            (other, _) => {
                warn!("usb: bad control packet size {:?}", other);
                return false;
            }
        };
        // The controller logs why it could not address the device.
        if hc.set_ep0_max_packet(id, mps0).is_err() {
            return false;
        }
        let addr = hc.address(id).unwrap_or(0);
        let dd = match hc
            .control(
                id,
                Setup::get_descriptor(desc_type::DEVICE, 0, 18),
                &mut buf,
            )
            .ok()
            .and_then(|n| DeviceDescriptor::parse(&buf[..n]).ok())
        {
            Some(d) => d,
            None => {
                warn!("usb: device {}: unreadable device descriptor", addr);
                return false;
            }
        };
        let mut cfg_buf = alloc::vec![0u8; MAX_CONFIG];
        let cfg = hc
            .control(
                id,
                Setup::get_descriptor(desc_type::CONFIGURATION, 0, 9),
                &mut cfg_buf[..9],
            )
            .ok()
            .and_then(|_| Configuration::total_length(&cfg_buf[..9]))
            .map(|total| (total as usize).clamp(9, MAX_CONFIG))
            .and_then(|total| {
                hc.control(
                    id,
                    Setup::get_descriptor(desc_type::CONFIGURATION, 0, total as u16),
                    &mut cfg_buf[..total],
                )
                .ok()
            })
            .and_then(|n| Configuration::parse(&cfg_buf[..n]).ok());
        let Some(cfg) = cfg else {
            warn!("usb: device {}: unreadable configuration descriptor", addr);
            return false;
        };
        // Every bulk and interrupt endpoint of the configuration, declared before it is
        // selected (an xHCI reserves their bandwidth then).
        let eps: Vec<EndpointDesc> = cfg
            .interfaces
            .iter()
            .flatten()
            .flat_map(|i| i.endpoints.iter().flatten())
            .filter_map(EndpointDesc::from_desc)
            .collect();
        let pipes = match hc.configure(id, &eps) {
            Ok(p) => p,
            Err(e) => {
                warn!("usb: device {}: endpoints: {:?}", addr, e);
                return false;
            }
        };
        if let Err(e) = hc.control(id, Setup::set_configuration(cfg.value), &mut []) {
            warn!("usb: device {}: SET_CONFIGURATION: {:?}", addr, e);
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
        let place = match parent {
            Some((h, p)) => alloc::format!(
                ", hub {} port {}",
                self.find(h).map_or(0, |h| h.usb.addr),
                p
            ),
            None => alloc::format!(", {}", self.root_name(route.root_port())),
        };
        info!(
            "usb: device {} {:04x}:{:04x} class {:02x} at {:?} speed{}",
            addr, dd.vendor, dd.product, dd.class, speed, place
        );
        let mut dev = Device {
            usb: UsbDevice {
                hc,
                id,
                addr,
                speed,
                pipes: eps.iter().map(|e| e.address).zip(pipes).collect(),
            },
            route,
            parent,
            tt,
            hub: None,
            hids: Vec::new(),
            storage: Vec::new(),
            eth: None,
            serial: None,
        };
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
                dev.eth = smsc95xx::attach(&dev.usb, iface).map(Eth::Smsc);
            }
        } else if let Some(kind) = vibe_usb::serial::identify(dd.vendor, dd.product, &cfg) {
            dev.serial = serial::attach(&dev.usb, &cfg, kind);
        } else if lan78xx::matches(dd.vendor, dd.product) {
            if let Some(iface) = cfg.interfaces.iter().flatten().next() {
                dev.eth = lan78xx::attach(&dev.usb, iface).map(Eth::Lan78xx);
            }
        } else {
            for iface in cfg.interfaces.iter().flatten() {
                if iface.class == class::HID
                    && let Some(h) = hid::attach(&dev.usb, iface, &dd)
                {
                    dev.hids.push(h);
                } else if iface.class == 8
                    && let Some(h) = storage::attach(&dev.usb, iface)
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
        let usb = &dev.usb;
        let ss = usb.speed >= Speed::Super;
        let (ports, power_on_to_good_2ms, info) = if ss {
            let mut b = [0u8; 12];
            let hd = match usb
                .control(Setup::ss_hub_descriptor(), &mut b)
                .ok()
                .and_then(|n| SsHubDescriptor::parse(&b[..n]).ok())
            {
                Some(h) => h,
                None => {
                    warn!("usb: hub {}: unreadable SuperSpeed hub descriptor", usb.addr);
                    return None;
                }
            };
            // No transaction translators on SuperSpeed.
            let info = HubInfo {
                ports: hd.ports,
                tt_think_time_bits: 0,
                multi_tt: false,
            };
            (hd.ports, hd.power_on_to_good_2ms, info)
        } else {
            let mut b = [0u8; 71];
            let hd = match usb
                .control(Setup::hub_descriptor(71), &mut b)
                .ok()
                .and_then(|n| HubDescriptor::parse(&b[..n]).ok())
            {
                Some(h) => h,
                None => {
                    warn!("usb: hub {}: unreadable hub descriptor", usb.addr);
                    return None;
                }
            };
            let iface = cfg
                .interfaces
                .iter()
                .flatten()
                .find(|i| i.class == class::HUB);
            let info = HubInfo {
                ports: hd.ports,
                tt_think_time_bits: hd.tt_think_time_bits(),
                // Alternate setting 0 is selected: its protocol says whether it is multi-TT.
                multi_tt: iface.is_some_and(|i| i.protocol == 2),
            };
            (hd.ports, hd.power_on_to_good_2ms, info)
        };
        let hd = HubPorts {
            ports,
            power_on_to_good_2ms,
        };
        if let Err(e) = self.hc.set_hub(usb.id, &info) {
            warn!("usb: hub {}: {:?}", usb.addr, e);
            return None;
        }
        if ss {
            // Its tier below the root (0 on a root port), before any port is used.
            let depth = dev.route.hub_ports().len() as u16;
            if let Err(e) = usb.control(Setup::set_hub_depth(depth), &mut []) {
                warn!("usb: hub {}: SET_HUB_DEPTH {}: {:?}", usb.addr, depth, e);
                return None;
            }
        }
        for port in 1..=hd.ports as u16 {
            let _ = usb.control(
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
        let Some(pipe_id) = ep.and_then(|e| usb.pipe(&e)) else {
            warn!("usb: hub {}: no status-change endpoint", usb.addr);
            return Some(Hub {
                ports: hd.ports,
                ss,
                pipe: None,
            });
        };
        let pipe = Arc::new(HubPipe {
            changes: AtomicU32::new(0),
        });
        let ctx = Arc::as_ptr(&pipe) as usize;
        let pipe = match self.hc.start_interrupt_in(pipe_id, 0, hub_report, ctx) {
            Ok(()) => Some((pipe_id, pipe)),
            Err(e) => {
                warn!("usb: hub {}: status pipe: {:?}", usb.addr, e);
                None
            }
        };
        info!(
            "usb: hub {}: {} ports{}",
            usb.addr,
            hd.ports,
            if ss { ", SuperSpeed" } else { "" }
        );
        Some(Hub {
            ports: hd.ports,
            ss,
            pipe,
        })
    }

    fn port_status(&self, hub: &Device, port: u8) -> Option<PortStatus> {
        let mut b = [0u8; 4];
        hub.usb
            .control(Setup::hub_port_status(port as u16), &mut b)
            .ok()
            .and_then(|n| PortStatus::parse(&b[..n]))
    }

    fn ss_port_status(&self, hub: &Device, port: u8) -> Option<SsPortStatus> {
        let mut b = [0u8; 4];
        hub.usb
            .control(Setup::hub_port_status(port as u16), &mut b)
            .ok()
            .and_then(|n| SsPortStatus::parse(&b[..n]))
    }

    /// A port of a SuperSpeed hub changed (USB 3.2 10.3): its devices are SuperSpeed (a
    /// slower one appears on the hub's USB 2 half instead). The link trains by itself; a
    /// device is reset (warm when its link failed) before it is addressed.
    fn ss_hub_port(&mut self, hub_id: DeviceId, port: u8) {
        let Some(hub) = self.find(hub_id) else {
            return;
        };
        let (hub_route, hub_addr) = (hub.route, hub.usb.addr);
        let Some(st) = self.ss_port_status(hub, port) else {
            return;
        };
        let hc = self.hc;
        let clear = |f| {
            let _ = hc.control(
                hub_id,
                Setup::hub_clear_port_feature(port as u16, f),
                &mut [],
            );
        };
        let acknowledge = |s: &SsPortStatus| {
            for (on, f) in [
                (s.connection_changed(), port_feature::C_CONNECTION),
                (s.over_current_changed(), port_feature::C_OVER_CURRENT),
                (s.reset_changed(), port_feature::C_RESET),
                (s.warm_reset_changed(), port_feature::C_BH_PORT_RESET),
                (s.link_state_changed(), port_feature::C_PORT_LINK_STATE),
                (s.config_error_changed(), port_feature::C_PORT_CONFIG_ERROR),
            ] {
                if on {
                    clear(f);
                }
            }
        };
        acknowledge(&st);
        let child = self
            .devices
            .iter()
            .find(|d| d.parent == Some((hub_id, port)))
            .map(|d| d.usb.id);
        if let Some(c) = child
            && (!st.connected() || st.connection_changed() || st.needs_warm_reset())
        {
            self.remove(c);
        }
        if !st.connected() && !st.needs_warm_reset() {
            return;
        }
        if self
            .devices
            .iter()
            .any(|d| d.parent == Some((hub_id, port)))
        {
            return;
        }
        let Some(route) = hub_route.child(port) else {
            warn!(
                "usb: hub {} port {}: more than {} hubs deep",
                hub_addr,
                port,
                hcd::MAX_TIERS
            );
            return;
        };
        let warm = st.needs_warm_reset();
        let _ = hc.control(
            hub_id,
            Setup::hub_set_port_feature(
                port as u16,
                if warm {
                    port_feature::BH_PORT_RESET
                } else {
                    port_feature::RESET
                },
            ),
            &mut [],
        );
        let mut st = st;
        // A warm reset may take up to 100 ms (USB 3.2 7.5.4.6), a hot one far less.
        for _ in 0..60 {
            sched::sleep(Duration::from_millis(10));
            let Some(hub) = self.find(hub_id) else {
                return;
            };
            match self.ss_port_status(hub, port) {
                Some(s)
                    if s.reset_changed()
                        || s.warm_reset_changed()
                        || (!s.resetting() && s.enabled()) =>
                {
                    st = s;
                    break;
                }
                Some(s) => st = s,
                None => return,
            }
        }
        acknowledge(&st);
        if !st.connected() || !st.enabled() {
            warn!(
                "usb: hub {} port {}: SuperSpeed link not enabled after {} reset ({:?})",
                hub_addr,
                port,
                if warm { "warm" } else { "hot" },
                st.link_state()
            );
            return;
        }
        sched::sleep(Duration::from_millis(10));
        self.enumerate(Speed::Super, route, Some((hub_id, port)), None);
    }

    fn hub_port(&mut self, hub_id: DeviceId, port: u8) {
        let Some(hub) = self.find(hub_id) else {
            return;
        };
        if hub.hub.as_ref().is_some_and(|h| h.ss) {
            self.ss_hub_port(hub_id, port);
            return;
        }
        let (hub_speed, hub_tt, hub_route, hub_addr) =
            (hub.usb.speed, hub.tt, hub.route, hub.usb.addr);
        let Some(st) = self.port_status(hub, port) else {
            return;
        };
        let hc = self.hc;
        let clear = |f| {
            let _ = hc.control(
                hub_id,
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
            .find(|d| d.parent == Some((hub_id, port)))
            .map(|d| d.usb.id);
        if let Some(c) = child
            && (!st.connected() || st.connection_changed())
        {
            info!(
                "usb: hub {} port {}: status {:#06x} change {:#06x}: its device goes",
                hub_addr, port, st.status, st.change
            );
            self.remove(c);
        }
        if !st.connected() {
            return;
        }
        if self
            .devices
            .iter()
            .any(|d| d.parent == Some((hub_id, port)))
        {
            return;
        }
        let Some(route) = hub_route.child(port) else {
            warn!(
                "usb: hub {} port {}: more than {} hubs deep",
                hub_addr,
                port,
                hcd::MAX_TIERS
            );
            return;
        };
        // Debounce (USB 2.0 7.1.7.3, as Linux's hub driver): the connection must hold for
        // 100 ms with no new change before the port is reset; a bouncing plug or a hub
        // browning out as its ports power up would otherwise be enumerated mid-bounce and
        // dropped at the next change.
        let mut stable = 0;
        let mut waited = 0;
        loop {
            sched::sleep(Duration::from_millis(25));
            waited += 25;
            let Some(hub) = self.find(hub_id) else {
                return;
            };
            let Some(s) = self.port_status(hub, port) else {
                return;
            };
            if s.connection_changed() {
                clear(port_feature::C_CONNECTION);
                stable = 0;
            } else if s.connected() {
                stable += 25;
            }
            if !s.connected() && stable == 0 && waited >= 100 {
                return; // gone again
            }
            if stable >= 100 {
                break;
            }
            if waited >= 1500 {
                warn!(
                    "usb: hub {} port {}: connection never settled (status {:#06x})",
                    hub_addr, port, s.status
                );
                return;
            }
        }
        let _ = hc.control(
            hub_id,
            Setup::hub_set_port_feature(port as u16, port_feature::RESET),
            &mut [],
        );
        let mut st = st;
        for _ in 0..50 {
            sched::sleep(Duration::from_millis(10));
            let Some(hub) = self.find(hub_id) else {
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
        let speed = Speed::from(st.speed());
        let tt = if hub_speed == Speed::High && matches!(speed, Speed::Low | Speed::Full) {
            Some(Tt { hub: hub_id, port })
        } else {
            hub_tt
        };
        self.enumerate(speed, route, Some((hub_id, port)), tt);
    }

    /// Removes `id` and everything below it.
    fn remove(&mut self, id: DeviceId) {
        let children: Vec<DeviceId> = self
            .devices
            .iter()
            .filter(|d| d.parent.is_some_and(|(h, _)| h == id))
            .map(|d| d.usb.id)
            .collect();
        for c in children {
            self.remove(c);
        }
        let Some(i) = self.devices.iter().position(|d| d.usb.id == id) else {
            return;
        };
        let d = self.devices.swap_remove(i);
        for h in d.hids {
            hid::detach(h);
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
            pipe: Some((p, _pipe)),
            ..
        }) = d.hub
        {
            // `_pipe` (the callback's context) is dropped only after the pipe is stopped.
            self.hc.stop_interrupt_in(p);
        }
        // Whatever still runs on the device is cancelled; its handles go stale.
        self.hc.release_device(id);
        let addr = d.usb.addr;
        crate::hwinfo::remove_prefix(&alloc::format!("usb.{addr:03}"));
        info!("usb: device {} removed", addr);
    }
}

/// What powering a hub's ports needs from either descriptor.
struct HubPorts {
    ports: u8,
    power_on_to_good_2ms: u8,
}

fn hub_report(ctx: usize, data: Result<&[u8], XferError>) {
    // SAFETY: `ctx` is an `Arc<HubPipe>` kept alive by the hub's `Device` until its pipe is
    // stopped, after which this is not called (`Hcd::stop_interrupt_in`).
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
        Err(e) => hcd::log_error("hub status pipe", e),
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
