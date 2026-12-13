//! The xHCI behind the host-controller interface ([`super::super::hcd`]): device slots and
//! their contexts, endpoints as pipes, and how each call of the interface maps to commands and
//! TDs.
//!
//! | interface call | xHCI |
//! |---|---|
//! | `root_port_status` | PORTSC: CCS, PED, Port Speed through the port's Supported Protocol |
//! | `root_port_reset` | USB 2: PR, wait for the change; USB 3: nothing, or a warm reset when connected but not enabled |
//! | `new_device` | Enable Slot (the port's slot type), output context into the DCBAA, Address Device (BSR 0) with the slot context (speed, route string, root port, TT hub slot/port/MTT) and endpoint 0 at the speed's default packet size |
//! | `set_ep0_max_packet` | Evaluate Context of endpoint 0 when the size differs |
//! | `address` | the output slot context's USB device address |
//! | `configure` | Configure Endpoint adding every endpoint (contexts from `vibe_usb::xhci::context`, SuperSpeed burst from the companion) |
//! | `set_hub` | Configure Endpoint of the slot context alone: Hub, Number of Ports, TTT, MTT |
//! | `control` / `transfer` | a TD on the endpoint's ring, doorbell, the completion event; a timeout stops the endpoint and skips the TD |
//! | `clear_halt` | CLEAR_FEATURE(ENDPOINT_HALT), then Reset Endpoint + Set TR Dequeue Pointer when halted, else Stop Endpoint and a drop-and-add Configure Endpoint (the only way to reset a running endpoint's sequence number) |
//! | `start_interrupt_in` | one TD of a max packet at a time, re-queued from the interrupt handler |
//! | `stop_interrupt_in` | no more callbacks; Stop Endpoint + Set TR Dequeue Pointer if a TD is queued |
//! | `release_device` | waiters woken with `Gone`, Disable Slot, DCBAA entry cleared, memory back to the pool |

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use super::mem::Mem;
use super::{Ep, Xhci};
use crate::drivers::usb::hcd::{
    CONTROL_TIMEOUT, DeviceId, EndpointDesc, EpKind, HubInfo, NewDevice, PipeId, ReportFn,
    RootPortStatus, Speed, XferError,
};
use crate::sync::{Mutex, SpinLock};
use crate::{debug, info, warn};
use alloc::sync::Arc;
use vibe_usb::desc::{self, SsEndpointCompanion, TransferType};
use vibe_usb::setup::Setup;
use vibe_usb::xhci::context::{
    EndpointContext, InputContext, InputControl, SlotContext, dci as dci_of,
};
use vibe_usb::xhci::port::{PortSc, PortSpeed, SpeedClass};
use vibe_usb::xhci::trb::Trb;

/// A device slot's contexts: kept for the slot's next device once allocated.
#[derive(Clone, Copy)]
struct SlotMem {
    out: Mem,
    input: Mem,
}

struct Pipe {
    dci: u8,
    kind: EpKind,
    dir_in: bool,
    ctx: EndpointContext,
}

struct Device {
    generation: u32,
    slot: u8,
    speed: Speed,
    slot_ctx: SlotContext,
    addr: u8,
    mps0: u16,
    configured: bool,
    /// Multi-TT, for devices behind it.
    mtt: bool,
    pipes: Vec<Pipe>,
    ep0: Arc<Ep>,
    eps: Vec<Arc<Ep>>,
}

pub struct XhciHcd {
    hc: &'static Xhci,
    devices: SpinLock<Vec<Option<Device>>>,
    mem: SpinLock<Vec<Option<SlotMem>>>,
    /// Input contexts are built and handed over one at a time.
    input_lock: Mutex<()>,
    next_gen: AtomicU32,
}

fn speed_class(s: Speed) -> SpeedClass {
    match s {
        Speed::Low => SpeedClass::Low,
        Speed::Full => SpeedClass::Full,
        Speed::High => SpeedClass::High,
        Speed::Super | Speed::SuperPlus => SpeedClass::Super,
    }
}

/// The default protocol speed ID of a speed (7.2.2.1.1), for devices behind hubs.
fn default_psiv(s: Speed) -> u8 {
    match s {
        Speed::Full => 1,
        Speed::Low => 2,
        Speed::High => 3,
        Speed::Super => 4,
        Speed::SuperPlus => 5,
    }
}

impl XhciHcd {
    pub fn new(hc: &'static Xhci) -> XhciHcd {
        let n = hc.caps.max_slots as usize + 1;
        XhciHcd {
            hc,
            devices: SpinLock::new((0..n).map(|_| None).collect()),
            mem: SpinLock::new((0..n).map(|_| None).collect()),
            input_lock: Mutex::new(()),
            next_gen: AtomicU32::new(1),
        }
    }

    pub fn max_transfer(&self) -> usize {
        super::mem::BIG
    }

    pub fn root_ports(&self) -> u8 {
        self.hc.root_ports()
    }

    /// Diagnostics: the link error counts of the USB 3 root ports, `(port, errors, PORTSC)`.
    pub fn link_errors(&self) -> Vec<(u8, u16, u32)> {
        (1..=self.hc.root_ports())
            .filter(|&p| self.hc.port_usb3(p))
            .map(|p| (p, self.hc.port_link_info(p) as u16, self.hc.portsc(p)))
            .collect()
    }

    pub fn root_port_status(&self, port: u8) -> Option<RootPortStatus> {
        if port == 0 || port > self.hc.root_ports() {
            return None;
        }
        if self.hc.is_dead() {
            return Some(RootPortStatus {
                connected: false,
                enabled: false,
                speed: Speed::Full,
            });
        }
        let sc = PortSc(self.hc.portsc(port));
        Some(RootPortStatus {
            connected: sc.connected(),
            enabled: sc.enabled(),
            speed: self.hc.speed(port, sc.speed().0).unwrap_or(Speed::Full),
        })
    }

    pub fn root_port_reset(&self, port: u8) {
        self.hc.port_reset(port);
    }

    fn with<R>(&self, dev: DeviceId, f: impl FnOnce(&mut Device) -> R) -> Result<R, XferError> {
        let mut t = self.devices.lock();
        match t.get_mut(dev.slot()) {
            Some(Some(d)) if d.generation == dev.generation() => Ok(f(d)),
            _ => Err(XferError::Gone),
        }
    }

    fn slot_mem(&self, slot: u8) -> Option<SlotMem> {
        if let Some(m) = self.mem.lock()[slot as usize] {
            m.out.zero();
            m.input.zero();
            return Some(m);
        }
        let m = SlotMem {
            out: self.hc.pool.page()?,
            input: self.hc.pool.page()?,
        };
        self.mem.lock()[slot as usize] = Some(m);
        Some(m)
    }

    /// Builds an input context with `f` and copies it into the slot's input page.
    fn write_input(&self, slot: u8, f: impl FnOnce(&mut InputContext)) -> Option<u64> {
        let m = self.mem.lock()[slot as usize]?;
        let csz = self.hc.csz;
        let mut words = alloc::vec![0u32; csz.input_context_bytes() / 4];
        let mut ic = InputContext::new(&mut words, csz)?;
        f(&mut ic);
        m.input.write_words(0, &words);
        Some(m.input.bus())
    }

    fn out_slot(&self, slot: u8) -> Option<SlotContext> {
        let m = self.mem.lock()[slot as usize]?;
        let mut w = [0u32; 8];
        m.out.read_words(0, &mut w);
        Some(SlotContext::decode(&w))
    }

    pub fn new_device(&self, nd: &NewDevice) -> Result<DeviceId, XferError> {
        let hc = self.hc;
        let port = nd.route.root_port();
        if port == 0 || port > hc.root_ports() {
            return Err(XferError::Invalid);
        }
        let psiv = if nd.route.hub_ports().is_empty() {
            PortSc(hc.portsc(port)).speed().0
        } else {
            default_psiv(nd.speed)
        };
        let tt = match nd.tt {
            Some(t) => {
                let mtt = self.with(t.hub, |h| h.mtt)?;
                Some((t.hub.slot() as u8, t.port, mtt))
            }
            None => None,
        };
        let r = hc.command_ok(Trb::enable_slot(hc.slot_type(port)), 0)?;
        let slot = r.slot;
        if slot == 0 || slot > hc.caps.max_slots {
            warn!("xhci: Enable Slot returned slot {}", slot);
            return Err(XferError::NoResources);
        }
        let fail = |e: XferError| {
            if hc.command_ok(Trb::disable_slot(slot), slot).is_ok() {
                hc.set_dcbaa(slot, 0);
            }
            e
        };
        let Some(m) = self.slot_mem(slot) else {
            return Err(fail(XferError::NoResources));
        };
        hc.set_dcbaa(slot, m.out.bus());
        let mps0 = speed_class(nd.speed).default_max_packet0();
        let Some(ep0) = hc.new_ep(slot, 1, false, mps0, m.out) else {
            return Err(fail(XferError::NoResources));
        };
        let slot_ctx = SlotContext::for_device(
            PortSpeed(psiv),
            nd.route.string(),
            port,
            tt,
        );
        let (deq, dcs) = Xhci::ring_start(&ep0);
        let input = {
            let _one = self.input_lock.lock();
            let input = self.write_input(slot, |ic| {
                ic.set_control(&InputControl {
                    add: 0b11,
                    ..Default::default()
                });
                ic.set_slot(&slot_ctx);
                ic.set_endpoint(1, &EndpointContext::control(mps0, deq, dcs));
            });
            let Some(input) = input else {
                drop(ep0);
                return Err(fail(XferError::NoResources));
            };
            hc.register_ep(&ep0);
            input
        };
        let r = {
            let _one = self.input_lock.lock();
            hc.command_ok(Trb::address_device(input, slot, false), slot)
        };
        if let Err(e) = r {
            let eps = hc.unregister_slot(slot);
            if hc.command_ok(Trb::disable_slot(slot), slot).is_ok() {
                hc.set_dcbaa(slot, 0);
                for ep in &eps {
                    ep.reclaim_after_disable();
                }
            } else {
                self.mem.lock()[slot as usize] = None;
                for ep in eps {
                    core::mem::forget(ep);
                }
            }
            return Err(e);
        }
        let addr = self.out_slot(slot).map_or(0, |s| s.device_address);
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        info!(
            "xhci: slot {}: {:?} speed device on root port {}{}, address {}",
            slot,
            nd.speed,
            port,
            RouteText(nd.route.hub_ports()),
            addr
        );
        self.devices.lock()[slot as usize] = Some(Device {
            generation,
            slot,
            speed: nd.speed,
            slot_ctx,
            addr,
            mps0,
            configured: false,
            mtt: false,
            pipes: Vec::new(),
            ep0,
            eps: Vec::new(),
        });
        Ok(DeviceId::new(slot as u16, generation))
    }

    pub fn set_ep0_max_packet(&self, dev: DeviceId, mps0: u16) -> Result<(), XferError> {
        let (slot, old, ep0) = self.with(dev, |d| (d.slot, d.mps0, d.ep0.clone()))?;
        if old == mps0 {
            return Ok(());
        }
        let (deq, dcs) = Xhci::ring_start(&ep0);
        let _one = self.input_lock.lock();
        let input = self
            .write_input(slot, |ic| {
                ic.set_control(&InputControl {
                    add: 0b10,
                    ..Default::default()
                });
                ic.set_endpoint(1, &EndpointContext::control(mps0, deq, dcs));
            })
            .ok_or(XferError::NoResources)?;
        self.hc
            .command_ok(Trb::evaluate_context(input, slot), slot)?;
        self.with(dev, |d| d.mps0 = mps0)
    }

    pub fn address(&self, dev: DeviceId) -> Option<u8> {
        self.with(dev, |d| d.addr).ok().filter(|&a| a != 0)
    }

    pub fn set_hub(&self, dev: DeviceId, hub: &HubInfo) -> Result<(), XferError> {
        let (slot, speed, mut sc) = self.with(dev, |d| (d.slot, d.speed, d.slot_ctx))?;
        sc.set_hub(hub.ports, hub.tt_think_time_bits, hub.multi_tt && speed == Speed::High);
        // Only a high-speed hub has transaction translators (none on SuperSpeed).
        if speed != Speed::High {
            sc.ttt = 0;
            sc.mtt = false;
        }
        let _one = self.input_lock.lock();
        let input = self
            .write_input(slot, |ic| {
                ic.set_control(&InputControl {
                    add: 1,
                    ..Default::default()
                });
                ic.set_slot(&sc);
            })
            .ok_or(XferError::NoResources)?;
        self.hc
            .command_ok(Trb::configure_endpoint(input, slot), slot)?;
        self.with(dev, |d| {
            d.slot_ctx = sc;
            d.mtt = sc.mtt;
        })
    }

    pub fn configure(&self, dev: DeviceId, eps: &[EndpointDesc]) -> Result<Vec<PipeId>, XferError> {
        if eps.len() > u8::MAX as usize {
            return Err(XferError::NoResources);
        }
        let hc = self.hc;
        let (slot, speed, configured, mut sc) =
            self.with(dev, |d| (d.slot, d.speed, d.configured, d.slot_ctx))?;
        if configured {
            return Err(XferError::Invalid);
        }
        let out = self.mem.lock()[slot as usize]
            .ok_or(XferError::Gone)?
            .out;
        let class = speed_class(speed);
        let mut pipes = Vec::with_capacity(eps.len());
        let mut new_eps: Vec<Arc<Ep>> = Vec::with_capacity(eps.len());
        let mut add = 1u32;
        let mut max_dci = 1;
        for e in eps {
            let dci = dci_of(e.address);
            if dci < 2 || add & (1 << dci) != 0 {
                warn!("xhci: slot {}: endpoint {:#04x} declared twice", slot, e.address);
                return Err(XferError::Invalid);
            }
            add |= 1 << dci;
            max_dci = max_dci.max(dci);
            let Some(ep) = hc.new_ep(slot, dci, e.is_in(), e.max_packet, out) else {
                return Err(XferError::NoResources);
            };
            let (deq, dcs) = Xhci::ring_start(&ep);
            let d = desc::Endpoint {
                address: e.address,
                transfer: match e.kind {
                    EpKind::Bulk => TransferType::Bulk,
                    EpKind::Interrupt => TransferType::Interrupt,
                },
                max_packet: e.max_packet,
                interval: e.interval,
                extra_transactions: e.extra_transactions,
                companion: e.companion.map(|c| SsEndpointCompanion {
                    max_burst: c.max_burst,
                    attributes: c.attributes,
                    bytes_per_interval: c.bytes_per_interval,
                }),
            };
            let ctx = EndpointContext::for_endpoint(class, &d, deq, dcs);
            if speed >= Speed::Super {
                debug!(
                    "xhci: slot {}: endpoint {:#04x}: max packet {}, max burst {} (companion {})",
                    slot,
                    e.address,
                    ctx.max_packet,
                    ctx.max_burst,
                    if e.companion.is_some() { "present" } else { "MISSING" }
                );
            }
            pipes.push(Pipe {
                dci,
                kind: e.kind,
                dir_in: e.is_in(),
                ctx,
            });
            new_eps.push(ep);
        }
        sc.context_entries = max_dci;
        if !eps.is_empty() {
            let _one = self.input_lock.lock();
            let input = self
                .write_input(slot, |ic| {
                    ic.set_control(&InputControl {
                        add,
                        ..Default::default()
                    });
                    ic.set_slot(&sc);
                    for p in &pipes {
                        ic.set_endpoint(p.dci, &p.ctx);
                    }
                })
                .ok_or(XferError::NoResources)?;
            for ep in &new_eps {
                hc.register_ep(ep);
            }
            if let Err(e) = hc.command_ok(Trb::configure_endpoint(input, slot), slot) {
                for p in &pipes {
                    hc.unregister_ep(slot, p.dci);
                }
                for ep in &new_eps {
                    ep.reclaim_after_disable();
                }
                return Err(e);
            }
        }
        let n = pipes.len();
        let mut new_eps = Some(new_eps);
        let mut pipes = Some(pipes);
        self.with(dev, |d| {
            d.configured = true;
            d.slot_ctx = sc;
            d.pipes = pipes.take().unwrap_or_default();
            d.eps = new_eps.take().unwrap_or_default();
        })?;
        Ok((0..n).map(|i| PipeId::new(dev, i as u8)).collect())
    }

    pub fn release_device(&self, dev: DeviceId) {
        let gone = {
            let mut t = self.devices.lock();
            match t.get_mut(dev.slot()) {
                Some(s) if s.as_ref().is_some_and(|d| d.generation == dev.generation()) => {
                    s.take()
                }
                _ => None,
            }
        };
        let Some(d) = gone else { return };
        let hc = self.hc;
        // Waiters get `Gone` now; nothing is queued from here on.
        let eps = hc.unregister_slot(d.slot);
        let disabled = hc.command_ok(Trb::disable_slot(d.slot), d.slot).is_ok();
        if disabled {
            hc.set_dcbaa(d.slot, 0);
            for ep in eps.iter().chain(d.eps.iter()).chain(core::iter::once(&d.ep0)) {
                ep.reclaim_after_disable();
            }
        } else {
            // The controller may still use the rings and buffers: never reuse them.
            self.mem.lock()[d.slot as usize] = None;
            for ep in eps.into_iter().chain(d.eps).chain(core::iter::once(d.ep0)) {
                core::mem::forget(ep);
            }
            return;
        }
        info!("xhci: slot {} (address {}) released", d.slot, d.addr);
        // `d` (its endpoints, their rings and buffers) is freed here, outside every lock.
    }

    fn ep0(&self, dev: DeviceId) -> Result<Arc<Ep>, XferError> {
        self.with(dev, |d| d.ep0.clone())
    }

    pub fn control(
        &self,
        dev: DeviceId,
        setup: Setup,
        data: &mut [u8],
    ) -> Result<usize, XferError> {
        let ep0 = self.ep0(dev)?;
        // Each stage is bounded by CONTROL_TIMEOUT: the transfer by their sum.
        self.hc.control(&ep0, setup, data, CONTROL_TIMEOUT * 3)
    }

    fn pipe(&self, pipe: PipeId) -> Result<(Arc<Ep>, EpKind, u8), XferError> {
        self.with(pipe.device(), |d| {
            let p = d.pipes.get(pipe.index())?;
            let ep = d.eps.iter().find(|e| e.dci == p.dci)?.clone();
            Some((ep, p.kind, d.slot))
        })?
        .ok_or(XferError::Gone)
    }

    pub fn transfer(
        &self,
        pipe: PipeId,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        let (ep, _, _) = self.pipe(pipe)?;
        self.hc.normal(&ep, data, timeout)
    }

    pub fn clear_halt(&self, pipe: PipeId) -> Result<(), XferError> {
        let (ep, _, slot) = self.pipe(pipe)?;
        let dev = pipe.device();
        let s = Setup {
            request_type: 0x02,
            request: 1,
            value: 0,
            index: ((ep.dci / 2) | if ep.dir_in { 0x80 } else { 0 }) as u16,
            length: 0,
        };
        let r = self.control(dev, s, &mut []).map(|_| ());
        let hc = self.hc;
        // The device's sequence is back at 0 (if the request got there): the controller's too.
        let _x = ep.xfer.lock();
        if hc.ep_halted(&ep) {
            hc.reset_ring(&ep)?;
        } else {
            if hc.ep_running(&ep) {
                hc.reset_ring(&ep)?;
            }
            // Dropping and adding the endpoint resets its sequence number (4.6.6: Reset
            // Endpoint only works on a halted one).
            let (sc, ctx) = self.with(dev, |d| {
                let p = d.pipes.iter().find(|p| p.dci == ep.dci).map(|p| p.ctx);
                (d.slot_ctx, p)
            })?;
            let Some(mut ctx) = ctx else {
                return Err(XferError::Gone);
            };
            let (deq, dcs) = Xhci::ring_skip_target(&ep);
            ctx.dequeue = deq;
            ctx.dcs = dcs;
            let _one = self.input_lock.lock();
            let bit = 1u32 << ep.dci;
            let input = self
                .write_input(slot, |ic| {
                    ic.set_control(&InputControl {
                        drop: bit,
                        add: bit | 1,
                        ..Default::default()
                    });
                    ic.set_slot(&sc);
                    ic.set_endpoint(ep.dci, &ctx);
                })
                .ok_or(XferError::NoResources)?;
            hc.command_ok(Trb::configure_endpoint(input, slot), slot)?;
            Xhci::ring_reset_done(&ep);
        }
        r
    }

    pub fn start_interrupt_in(
        &self,
        pipe: PipeId,
        _min_interval_ms: u32,
        report: ReportFn,
        ctx: usize,
    ) -> Result<(), XferError> {
        // The controller polls at the endpoint's own interval: no software pacing.
        let (ep, kind, _) = self.pipe(pipe)?;
        if kind != EpKind::Interrupt || !ep.dir_in {
            return Err(XferError::Invalid);
        }
        self.hc.start_periodic(&ep, report, ctx)
    }

    pub fn stop_interrupt_in(&self, pipe: PipeId) {
        if let Ok((ep, _, _)) = self.pipe(pipe) {
            let _x = ep.xfer.lock();
            self.hc.stop_periodic(&ep);
        }
    }
}

/// " hub port 1.3" for a device behind hubs.
struct RouteText<'a>(&'a [u8]);

impl core::fmt::Display for RouteText<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        f.write_str(", hub ports ")?;
        for (i, p) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{}", p)?;
        }
        Ok(())
    }
}
