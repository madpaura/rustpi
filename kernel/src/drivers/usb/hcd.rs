//! The host-controller interface: what the USB stack ([`super::bus`] and the class drivers)
//! asks of a controller, and the only way it reaches one. [`Hcd`] dispatches statically over
//! the controllers (an enum, no trait objects in the transfer path): the Raspberry Pi's DWC2
//! ([`super::dwc2_hcd`]) and xHCI controllers ([`super::xhci::hcd`]: PCI, and the DWC3 of the
//! Amlogic S905X3 boards).
//!
//! # The contract (for a controller's author)
//!
//! ## Model
//!
//! * **Root ports** are numbered `1..=root_ports()`. USB 2 and USB 3 ports are separate root
//!   ports (an xHCI's USB 3 port and its USB 2 companion are two numbers). The controller calls
//!   the stack's root-port callback ([`super::bus::root_port_changed`], any context, IRQ
//!   included) with the port that changed, or `0` for "some port changed, look at all". It
//!   acknowledges its own change bits (PORTSC's W1C bits, HPRT's): the stack only ever reads
//!   the current state with [`Hcd::root_port_status`]. One extra notification is harmless; a
//!   missed one leaves a device unseen, so notify once after start-up for devices present from
//!   power-on.
//! * **Devices** are announced with [`Hcd::new_device`] once their port is reset and enabled:
//!   the stack gives the speed and the route ([`NewDevice`]: root port, the hub ports below
//!   it, the parent hub and port, the transaction translator) and gets a [`DeviceId`]. The
//!   stack never chooses USB addresses and never sends SET_ADDRESS: the controller does
//!   (xHCI's Address Device command does it in hardware; the DWC2 sends it from
//!   [`Hcd::set_ep0_max_packet`]). Nothing is assumed reachable at address 0. Enumeration
//!   then goes:
//!   1. `new_device` (xHCI: Enable Slot, then Address Device with the speed's default
//!      endpoint-0 packet size: LS 8, FS 64 or 8, HS 64, SS 512);
//!   2. `control(GET_DESCRIPTOR(DEVICE), 8 bytes)`: the **only** request the stack sends
//!      before step 3, with a data stage that fits in one 8-byte packet;
//!   3. `set_ep0_max_packet(bMaxPacketSize0)`, called even when it did not change (xHCI:
//!      Evaluate Context when it differs; DWC2: SET_ADDRESS here). After it the device is
//!      addressed and [`Hcd::address`] gives its address (for logs and `hwinfo` names);
//!   4. descriptors, then [`Hcd::configure`] with every bulk and interrupt endpoint of the
//!      configuration (alternate setting 0 of each interface) **before** the stack sends
//!      SET_CONFIGURATION (xHCI: Configure Endpoint; DWC2: bookkeeping). Once per device;
//!   5. for a hub, [`Hcd::set_hub`] after SET_CONFIGURATION and before any device below it is
//!      announced;
//!   6. [`Hcd::release_device`] when the device is gone (or enumeration failed after step 1).
//! * **Handles** ([`DeviceId`], [`PipeId`]) are small `Copy` values (a slot and a
//!   generation). After `release_device` every call with them fails with
//!   [`XferError::Gone`] (or does nothing): they never reach another device, even when the
//!   slot is reused. The controller keeps a table and checks the generation on every call.
//! * **Data toggles and sequence numbers** belong to the controller. [`Hcd::clear_halt`] sends
//!   CLEAR_FEATURE(ENDPOINT_HALT) to the endpoint **and** resets the controller's state for it
//!   (DATA0; xHCI: Reset Endpoint when halted, Set TR Dequeue Pointer), whether or not the
//!   request succeeded.
//!
//! ## Transfers
//!
//! * [`Hcd::control`]: setup, optional data stage (`min(setup.length, data.len())` bytes in
//!   the setup's direction), status stage, as one call; returns the data-stage length. One
//!   control transfer at a time per device: the controller serialises them itself (two
//!   threads talking to one device at once must not interleave stages: the LAN9514's link
//!   thread and the `usb` thread do). Each stage is bounded by [`CONTROL_TIMEOUT`].
//! * [`Hcd::transfer`]: one bulk (or interrupt) transfer on a pipe, in the pipe's direction,
//!   at most [`Hcd::max_transfer`] bytes (more is [`XferError::TooLong`]: the caller cuts),
//!   sleeping until it completes or `timeout` passes. NAKs are retried without CPU cost
//!   (hardware retries, or the controller's own pacing), never by spinning. A short IN packet
//!   ends the transfer (the length tells). One transfer at a time per pipe: callers serialise
//!   (the toggle continues from one call to the next). A timeout leaves the endpoint usable:
//!   the controller stops the transfer and keeps the toggle consistent with what moved.
//! * [`Hcd::start_interrupt_in`]: polls an interrupt-IN pipe; every report goes to
//!   `report(ctx, Ok(bytes))` **in interrupt context** (at most 64 bytes: a longer report is
//!   cut), the error that ends polling to `report(ctx, Err(e))` once (the pipe then stays
//!   stopped until [`Hcd::stop_interrupt_in`]). `min_interval_ms` lengthens the endpoint's
//!   interval for a controller that polls in software (the DWC2 re-arms after a NAK with a
//!   timer); one whose hardware polls may ignore it. Once `stop_interrupt_in` returns, the
//!   callback is not running and is never called again: only then may the caller free `ctx`.
//!   The callback must not sleep, take sleeping locks or call into the controller.
//!
//! ## Removal at any time
//!
//! A device can vanish in the middle of anything. Transfers to it then fail (`Gone`,
//! `Transaction`, `Timeout`, whatever the hardware says); periodic pipes report their error and
//! stop. The stack notices from port status, detaches the class drivers (which stop their own
//! interrupt pipes and free their contexts) and calls `release_device`: it cancels every pipe
//! still running (no callback after it returns), completes transfers still waiting with an
//! error (an xHCI does this at once, by stopping the endpoints; the DWC2 lets them end with
//! their own error or timeout, as it always has), frees the slot and the address. Threads of a
//! class driver can still hold the handles: their next call fails with `Gone`.
//!
//! ## Contexts
//!
//! Every [`Hcd`] method runs in **thread context** and may sleep (port resets, commands,
//! transfers), except [`Hcd::name`], [`Hcd::max_transfer`] and [`Hcd::root_ports`], which
//! only read. None may be called from interrupt context or from a report callback. They may be
//! called from several threads at once (the `usb` thread, class-driver threads such as
//! `eth-rx`/`eth-tx`/`eth-link`, block I/O callers): the controller locks its own state and
//! never holds a spinlock across a sleep. Only the `usb` thread announces, configures and
//! releases devices, so those calls never race with each other for one device.
//!
//! # Adding a controller
//!
//! Write its driver beside `dwc2.rs` (registers, rings or channels, interrupts) and an
//! implementation of the methods below with the same signatures (as `dwc2_hcd.rs` does for
//! the DWC2), add a variant to [`Hcd`] (as `Xhci(xhci::hcd::XhciHcd)`) and an arm to each method's
//! `match`, then find and start it in [`super::init`] the way the DWC2 is (its interrupt
//! handler registered before the first root-port notification; `bus::run` with the leaked
//! `&'static Hcd` last).

use alloc::vec::Vec;
use core::time::Duration;

use super::dwc2_hcd::Dwc2Hcd;
use super::xhci::hcd::XhciHcd;
use crate::warn;
use vibe_usb::desc;
use vibe_usb::setup::Setup;

/// Bound on each stage of a control transfer.
pub const CONTROL_TIMEOUT: Duration = Duration::from_millis(1000);
/// Hubs between the root port and a device, at most (USB 2.0 4.1.1; xHCI route strings).
pub const MAX_TIERS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Speed {
    Low,
    Full,
    High,
    /// USB 3 SuperSpeed (5 Gbit/s).
    Super,
    /// USB 3.1+ SuperSpeedPlus.
    SuperPlus,
}

impl From<desc::Speed> for Speed {
    fn from(s: desc::Speed) -> Speed {
        match s {
            desc::Speed::Low => Speed::Low,
            desc::Speed::Full => Speed::Full,
            desc::Speed::High => Speed::High,
        }
    }
}

/// Why a transfer or a controller call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XferError {
    /// The endpoint answered STALL (halted, or a request it refuses).
    Stall,
    /// Transaction errors past the controller's retries (CRC, timeout on the wire, bit
    /// stuffing, babble, toggle errors); the code is the controller's own (DWC2: HCINT; xHCI:
    /// the completion code), for the log.
    Transaction(u32),
    /// The controller could not reach memory.
    Bus,
    Timeout,
    /// No channel, slot, ring or address free.
    NoResources,
    /// More than [`Hcd::max_transfer`] bytes.
    TooLong,
    /// The device or its port went away, or the handle is stale.
    Gone,
    /// The call does not fit this pipe, device or controller (wrong type or direction, polling
    /// already, configured twice, a speed this controller cannot drive).
    Invalid,
}

/// Called in interrupt context with each interrupt-IN report, or once with the error that ended
/// the pipe's polling.
pub type ReportFn = fn(ctx: usize, data: Result<&[u8], XferError>);

/// A device announced to a controller. Stale after [`Hcd::release_device`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceId {
    slot: u16,
    generation: u32,
}

impl DeviceId {
    /// For controllers: `slot` indexes their table, `generation` tells reuses of a slot apart.
    pub(super) fn new(slot: u16, generation: u32) -> DeviceId {
        DeviceId { slot, generation }
    }
    pub(super) fn slot(self) -> usize {
        self.slot as usize
    }
    pub(super) fn generation(self) -> u32 {
        self.generation
    }
}

/// An endpoint of a device, declared by [`Hcd::configure`]. Stale with its device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeId {
    dev: DeviceId,
    index: u8,
}

impl PipeId {
    /// For controllers: `index` is the endpoint's place in the list `configure` was given.
    pub(super) fn new(dev: DeviceId, index: u8) -> PipeId {
        PipeId { dev, index }
    }
    pub fn device(self) -> DeviceId {
        self.dev
    }
    pub(super) fn index(self) -> usize {
        self.index as usize
    }
}

/// Where a device hangs: its root port and the hub port of each tier below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    root_port: u8,
    depth: u8,
    ports: [u8; MAX_TIERS],
}

impl Route {
    /// A device on root port `port` (1-based).
    pub fn root(port: u8) -> Route {
        Route {
            root_port: port,
            depth: 0,
            ports: [0; MAX_TIERS],
        }
    }

    /// A device on port `port` of the hub at `self`; `None` past [`MAX_TIERS`] hubs.
    pub fn child(&self, port: u8) -> Option<Route> {
        let d = self.depth as usize;
        if d >= MAX_TIERS {
            return None;
        }
        let mut r = *self;
        r.ports[d] = port;
        r.depth += 1;
        Some(r)
    }

    pub fn root_port(&self) -> u8 {
        self.root_port
    }

    /// The hub ports from the root port down (empty for a device on a root port).
    pub fn hub_ports(&self) -> &[u8] {
        &self.ports[..self.depth as usize]
    }

    /// The xHCI route string: tier 1's port in bits 0..4, tier 2's in 4..8, ... (ports above
    /// 15 are written as 15, as the format allows no more).
    pub fn string(&self) -> u32 {
        self.hub_ports()
            .iter()
            .enumerate()
            .fold(0, |s, (i, &p)| s | (p.min(15) as u32) << (4 * i))
    }
}

/// The transaction translator a full/low-speed device behind a high-speed hub is reached
/// through: that hub and the port (inherited down through full-speed hubs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tt {
    pub hub: DeviceId,
    pub port: u8,
}

/// A device that appeared, as [`Hcd::new_device`] is told.
#[derive(Clone, Copy, Debug)]
pub struct NewDevice {
    pub speed: Speed,
    pub route: Route,
    /// The hub and port it is on; `None` on a root port.
    pub parent: Option<(DeviceId, u8)>,
    pub tt: Option<Tt>,
}

/// A root port as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootPortStatus {
    pub connected: bool,
    pub enabled: bool,
    /// Meaningful once enabled.
    pub speed: Speed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpKind {
    Bulk,
    Interrupt,
}

/// The SuperSpeed endpoint companion descriptor's fields (USB 3.2 9.6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SsCompanion {
    /// bMaxBurst: packets per burst - 1.
    pub max_burst: u8,
    /// bmAttributes (bulk: MaxStreams; isochronous: Mult).
    pub attributes: u8,
    /// wBytesPerInterval (periodic endpoints).
    pub bytes_per_interval: u16,
}

/// An endpoint to declare, from its descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointDesc {
    /// bEndpointAddress: number, and bit 7 for IN.
    pub address: u8,
    pub kind: EpKind,
    /// wMaxPacketSize bits 0..10.
    pub max_packet: u16,
    /// bInterval as in the descriptor (its meaning depends on the speed).
    pub interval: u8,
    /// wMaxPacketSize bits 11..12: additional transactions per microframe (high-speed
    /// periodic endpoints).
    pub extra_transactions: u8,
    /// SuperSpeed only.
    pub companion: Option<SsCompanion>,
}

impl EndpointDesc {
    /// The declaration of a bulk or interrupt endpoint, with its SuperSpeed companion if the
    /// configuration had one (`None` for the other kinds, which the stack does not drive).
    pub fn from_desc(e: &desc::Endpoint) -> Option<EndpointDesc> {
        let kind = match e.transfer {
            desc::TransferType::Bulk => EpKind::Bulk,
            desc::TransferType::Interrupt => EpKind::Interrupt,
            _ => return None,
        };
        Some(EndpointDesc {
            address: e.address,
            kind,
            max_packet: e.max_packet,
            interval: e.interval,
            extra_transactions: e.extra_transactions,
            companion: e.companion.map(|c| SsCompanion {
                max_burst: c.max_burst,
                attributes: c.attributes,
                bytes_per_interval: c.bytes_per_interval,
            }),
        })
    }

    pub fn number(&self) -> u8 {
        self.address & 0x0f
    }

    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }
}

/// What a controller needs to know about a hub (xHCI: the slot context's hub fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubInfo {
    pub ports: u8,
    /// Transaction-translator think time in full-speed bit times (8, 16, 24, 32).
    pub tt_think_time_bits: u8,
    /// One transaction translator per port (the selected interface's protocol is 2).
    pub multi_tt: bool,
}

/// Polling interval of an interrupt endpoint in milliseconds, from its bInterval.
pub fn interval_ms(speed: Speed, b_interval: u8) -> u32 {
    match speed {
        // 2^(bInterval-1) (micro)frames of 125 us.
        Speed::High | Speed::Super | Speed::SuperPlus => {
            ((1u32 << (b_interval.clamp(1, 16) - 1)) / 8).max(1)
        }
        _ => (b_interval as u32).max(1),
    }
}

/// Warns about a transfer error worth seeing in the log (a STALL is an answer, not a fault).
pub fn log_error(what: &str, e: XferError) {
    if e != XferError::Stall {
        warn!("usb: {}: {:?}", what, e);
    }
}

/// A host controller, dispatched statically.
pub enum Hcd {
    Dwc2(Dwc2Hcd),
    Xhci(XhciHcd),
}

impl Hcd {
    /// For the log.
    pub fn name(&self) -> &'static str {
        match self {
            Hcd::Dwc2(_) => "DWC2",
            Hcd::Xhci(_) => "xHCI",
        }
    }

    /// The largest single [`Hcd::transfer`] in bytes.
    pub fn max_transfer(&self) -> usize {
        match self {
            Hcd::Dwc2(h) => h.max_transfer(),
            Hcd::Xhci(h) => h.max_transfer(),
        }
    }

    /// Diagnostics: link error counts of USB 3 root ports `(port, errors, PORTSC)` (xHCI).
    pub fn link_errors(&self) -> alloc::vec::Vec<(u8, u16, u32)> {
        match self {
            Hcd::Dwc2(_) => alloc::vec::Vec::new(),
            Hcd::Xhci(h) => h.link_errors(),
        }
    }

    /// Root ports are `1..=root_ports()`.
    pub fn root_ports(&self) -> u8 {
        match self {
            Hcd::Dwc2(h) => h.root_ports(),
            Hcd::Xhci(h) => h.root_ports(),
        }
    }

    /// `None` for a port that does not exist.
    pub fn root_port_status(&self, port: u8) -> Option<RootPortStatus> {
        match self {
            Hcd::Dwc2(h) => h.root_port_status(port),
            Hcd::Xhci(h) => h.root_port_status(port),
        }
    }

    /// Resets the root port and lets it recover (sleeps); the caller reads the status after.
    /// A USB 3 port, which trains its link by itself, may do nothing here.
    pub fn root_port_reset(&self, port: u8) {
        match self {
            Hcd::Dwc2(h) => h.root_port_reset(port),
            Hcd::Xhci(h) => h.root_port_reset(port),
        }
    }

    /// Announces a device just reset and enabled on its port.
    pub fn new_device(&self, d: &NewDevice) -> Result<DeviceId, XferError> {
        match self {
            Hcd::Dwc2(h) => h.new_device(d),
            Hcd::Xhci(h) => h.new_device(d),
        }
    }

    /// Endpoint 0's packet size from the device descriptor's first 8 bytes; the device is
    /// addressed once this returns `Ok`.
    pub fn set_ep0_max_packet(&self, dev: DeviceId, mps0: u16) -> Result<(), XferError> {
        match self {
            Hcd::Dwc2(h) => h.set_ep0_max_packet(dev, mps0),
            Hcd::Xhci(h) => h.set_ep0_max_packet(dev, mps0),
        }
    }

    /// The USB address the controller gave the device (after `set_ep0_max_packet`).
    pub fn address(&self, dev: DeviceId) -> Option<u8> {
        match self {
            Hcd::Dwc2(h) => h.address(dev),
            Hcd::Xhci(h) => h.address(dev),
        }
    }

    /// The device is a hub.
    pub fn set_hub(&self, dev: DeviceId, hub: &HubInfo) -> Result<(), XferError> {
        match self {
            Hcd::Dwc2(h) => h.set_hub(dev, hub),
            Hcd::Xhci(h) => h.set_hub(dev, hub),
        }
    }

    /// Declares the configuration's endpoints; the pipes come back in the same order.
    pub fn configure(&self, dev: DeviceId, eps: &[EndpointDesc]) -> Result<Vec<PipeId>, XferError> {
        match self {
            Hcd::Dwc2(h) => h.configure(dev, eps),
            Hcd::Xhci(h) => h.configure(dev, eps),
        }
    }

    /// The device is gone: cancels its pipes, frees its slot and address. Its handles are
    /// stale from now on.
    pub fn release_device(&self, dev: DeviceId) {
        match self {
            Hcd::Dwc2(h) => h.release_device(dev),
            Hcd::Xhci(h) => h.release_device(dev),
        }
    }

    /// One control transfer on endpoint 0; returns the data-stage length.
    pub fn control(
        &self,
        dev: DeviceId,
        setup: Setup,
        data: &mut [u8],
    ) -> Result<usize, XferError> {
        match self {
            Hcd::Dwc2(h) => h.control(dev, setup, data),
            Hcd::Xhci(h) => h.control(dev, setup, data),
        }
    }

    /// One transfer on a bulk or interrupt pipe, in its direction: `data` is sent (OUT) or
    /// filled (IN); returns the length moved.
    pub fn transfer(
        &self,
        pipe: PipeId,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        match self {
            Hcd::Dwc2(h) => h.transfer(pipe, data, timeout),
            Hcd::Xhci(h) => h.transfer(pipe, data, timeout),
        }
    }

    /// CLEAR_FEATURE(ENDPOINT_HALT) to the pipe's endpoint, and its toggle back to DATA0.
    pub fn clear_halt(&self, pipe: PipeId) -> Result<(), XferError> {
        match self {
            Hcd::Dwc2(h) => h.clear_halt(pipe),
            Hcd::Xhci(h) => h.clear_halt(pipe),
        }
    }

    /// Starts polling an interrupt-IN pipe; reports go to `report(ctx, ..)` in interrupt
    /// context.
    pub fn start_interrupt_in(
        &self,
        pipe: PipeId,
        min_interval_ms: u32,
        report: ReportFn,
        ctx: usize,
    ) -> Result<(), XferError> {
        match self {
            Hcd::Dwc2(h) => h.start_interrupt_in(pipe, min_interval_ms, report, ctx),
            Hcd::Xhci(h) => h.start_interrupt_in(pipe, min_interval_ms, report, ctx),
        }
    }

    /// Stops polling: once this returns the callback is never called again.
    pub fn stop_interrupt_in(&self, pipe: PipeId) {
        match self {
            Hcd::Dwc2(h) => h.stop_interrupt_in(pipe),
            Hcd::Xhci(h) => h.stop_interrupt_in(pipe),
        }
    }
}
