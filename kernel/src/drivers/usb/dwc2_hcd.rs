//! The DWC2 behind the host-controller interface ([`super::hcd`]): the device table, address
//! assignment, data toggles and the one-control-transfer-at-a-time rule, on top of the
//! channel-level driver in [`super::dwc2`].
//!
//! Every request goes to the wire exactly as the stack sent it before the interface existed:
//! a new device is reached at address 0 with an 8-byte packet size, `set_ep0_max_packet`
//! assigns the lowest free address with SET_ADDRESS (sent at address 0 with the real packet
//! size) and waits 10 ms; a control transfer is three channel transfers (SETUP, DATA1 data
//! stage, DATA1 status) under a per-address lock; a bulk transfer starts with the pipe's
//! toggle, which advances by the packets moved when it succeeds and is left alone when it
//! fails. Nothing here changes what the controller does.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use super::dwc2::{self, Dwc2, EpType, Pid, Target};
use super::hcd::{
    CONTROL_TIMEOUT, DeviceId, EndpointDesc, EpKind, HubInfo, NewDevice, PipeId, ReportFn,
    RootPortStatus, Speed, XferError, interval_ms,
};
use crate::sync::{Mutex, SpinLock};
use crate::{sched, warn};
use vibe_usb::setup::Setup;

/// Devices at most (USB addresses 1..=127).
const MAX_DEVICES: usize = 128;

/// Control transfers in progress, by device address modulo the array's length (two devices
/// sharing a slot only wait for each other).
///
/// A control transfer is three transfers (setup, data, status) on a device's endpoint 0, and a
/// device follows the last SETUP it received: two threads talking to one device at once (the
/// LAN95xx's link thread reading the PHY while the `usb` thread reads its ID) cross their
/// stages. The loser then waits on NAKs until its timeout, and the device could stop
/// answering altogether (a dead Ethernet chip after a JTAG boot).
static CONTROL: [Mutex<()>; 16] = [const { Mutex::new(()) }; 16];

struct Pipe {
    target: Target,
    dir_in: bool,
    /// bInterval, for interrupt pipes.
    interval: u8,
    /// The data PID of the next packet.
    pid: Pid,
    /// The channel polling it (interrupt IN).
    channel: Option<usize>,
}

struct Device {
    generation: u32,
    /// 0 until `set_ep0_max_packet` gave it one.
    addr: u8,
    speed: Speed,
    /// (high-speed hub address, port) for a full/low-speed device behind a high-speed hub.
    tt: Option<(u8, u8)>,
    mps0: u16,
    configured: bool,
    pipes: Vec<Pipe>,
}

pub struct Dwc2Hcd {
    hc: &'static Dwc2,
    devices: SpinLock<Vec<Option<Device>>>,
    /// Bit n: address n in use (0 is the default address, never assigned).
    addrs: SpinLock<u128>,
    next_gen: AtomicU32,
}

impl Dwc2Hcd {
    pub fn new(hc: &'static Dwc2) -> Dwc2Hcd {
        Dwc2Hcd {
            hc,
            // Never grown under the spinlock.
            devices: SpinLock::new(Vec::with_capacity(MAX_DEVICES)),
            addrs: SpinLock::new(1),
            next_gen: AtomicU32::new(1),
        }
    }

    pub fn max_transfer(&self) -> usize {
        dwc2::MAX_XFER
    }

    pub fn root_ports(&self) -> u8 {
        1
    }

    pub fn root_port_status(&self, port: u8) -> Option<RootPortStatus> {
        (port == 1).then(|| {
            let (connected, enabled, speed) = self.hc.port_status();
            RootPortStatus {
                connected,
                enabled,
                speed,
            }
        })
    }

    pub fn root_port_reset(&self, port: u8) {
        if port == 1 {
            self.hc.port_reset();
        }
    }

    /// Runs `f` on the live device `dev` under the table's lock (`Gone` if it is stale).
    fn with<R>(&self, dev: DeviceId, f: impl FnOnce(&mut Device) -> R) -> Result<R, XferError> {
        let mut t = self.devices.lock();
        match t.get_mut(dev.slot()) {
            Some(Some(d)) if d.generation == dev.generation() => Ok(f(d)),
            _ => Err(XferError::Gone),
        }
    }

    fn with_pipe<R>(&self, pipe: PipeId, f: impl FnOnce(&mut Pipe) -> R) -> Result<R, XferError> {
        self.with(pipe.device(), |d| d.pipes.get_mut(pipe.index()).map(f))?
            .ok_or(XferError::Gone)
    }

    pub fn new_device(&self, nd: &NewDevice) -> Result<DeviceId, XferError> {
        if nd.speed > Speed::High {
            return Err(XferError::Invalid);
        }
        let tt = match nd.tt {
            Some(t) => Some((self.address(t.hub).ok_or(XferError::Gone)?, t.port)),
            None => None,
        };
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let dev = Device {
            generation,
            addr: 0,
            speed: nd.speed,
            tt,
            mps0: 8,
            configured: false,
            pipes: Vec::new(),
        };
        let mut t = self.devices.lock();
        let slot = match t.iter().position(|d| d.is_none()) {
            Some(s) => s,
            None if t.len() < MAX_DEVICES => {
                t.push(None);
                t.len() - 1
            }
            None => return Err(XferError::NoResources),
        };
        t[slot] = Some(dev);
        Ok(DeviceId::new(slot as u16, generation))
    }

    fn alloc_addr(&self) -> Option<u8> {
        let mut a = self.addrs.lock();
        let free = (!*a).trailing_zeros();
        (free < 128).then(|| {
            *a |= 1 << free;
            free as u8
        })
    }

    fn free_addr(&self, addr: u8) {
        if addr != 0 {
            *self.addrs.lock() &= !(1u128 << addr);
        }
    }

    /// SET_ADDRESS with the real packet size, at address 0 (the only device there: the `usb`
    /// thread enumerates one device after the other).
    pub fn set_ep0_max_packet(&self, dev: DeviceId, mps0: u16) -> Result<(), XferError> {
        let addressed = self.with(dev, |d| {
            d.mps0 = mps0;
            d.addr != 0
        })?;
        if addressed {
            return Ok(());
        }
        let Some(addr) = self.alloc_addr() else {
            warn!("usb: no free address");
            return Err(XferError::NoResources);
        };
        if let Err(e) = self.control(dev, Setup::set_address(addr), &mut []) {
            warn!("usb: SET_ADDRESS {}: {:?}", addr, e);
            self.free_addr(addr);
            return Err(e);
        }
        // SET_ADDRESS recovery (USB 2.0 9.2.6.3: 2 ms).
        sched::sleep(Duration::from_millis(10));
        if self.with(dev, |d| d.addr = addr).is_err() {
            self.free_addr(addr);
            return Err(XferError::Gone);
        }
        Ok(())
    }

    pub fn address(&self, dev: DeviceId) -> Option<u8> {
        self.with(dev, |d| d.addr).ok().filter(|&a| a != 0)
    }

    /// Nothing to tell the DWC2: split transactions name the hub by address, from the route.
    pub fn set_hub(&self, dev: DeviceId, _hub: &HubInfo) -> Result<(), XferError> {
        self.with(dev, |_| ())
    }

    pub fn configure(&self, dev: DeviceId, eps: &[EndpointDesc]) -> Result<Vec<PipeId>, XferError> {
        if eps.len() > u8::MAX as usize {
            return Err(XferError::NoResources);
        }
        let (addr, speed, tt) = self.with(dev, |d| (d.addr, d.speed, d.tt))?;
        let mut pipes = Vec::with_capacity(eps.len());
        let mut ids = Vec::with_capacity(eps.len());
        for (i, e) in eps.iter().enumerate() {
            pipes.push(Pipe {
                target: Target {
                    addr,
                    ep: e.number(),
                    ep_type: match e.kind {
                        EpKind::Bulk => EpType::Bulk,
                        EpKind::Interrupt => EpType::Interrupt,
                    },
                    max_packet: e.max_packet,
                    speed,
                    tt,
                },
                dir_in: e.is_in(),
                interval: e.interval,
                pid: Pid::Data0,
                channel: None,
            });
            ids.push(PipeId::new(dev, i as u8));
        }
        self.with(dev, |d| {
            if d.configured {
                return Err(XferError::Invalid);
            }
            d.pipes = pipes;
            d.configured = true;
            Ok(())
        })??;
        Ok(ids)
    }

    pub fn release_device(&self, dev: DeviceId) {
        let gone = {
            let mut t = self.devices.lock();
            match t.get_mut(dev.slot()) {
                Some(slot)
                    if slot
                        .as_ref()
                        .is_some_and(|d| d.generation == dev.generation()) =>
                {
                    slot.take()
                }
                _ => None,
            }
        };
        let Some(d) = gone else { return };
        for p in &d.pipes {
            if let Some(c) = p.channel {
                // Once this returns the pipe's callback is not called again.
                self.hc.stop(c);
            }
        }
        self.free_addr(d.addr);
        // `d.pipes` is freed here, outside the table's spinlock.
    }

    pub fn control(
        &self,
        dev: DeviceId,
        setup: Setup,
        data: &mut [u8],
    ) -> Result<usize, XferError> {
        let t = self.with(dev, |d| Target {
            addr: d.addr,
            ep: 0,
            ep_type: EpType::Control,
            max_packet: d.mps0,
            speed: d.speed,
            tt: d.tt,
        })?;
        let hc = self.hc;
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

    /// Bulk pipes only: an interrupt endpoint's NAK halts a channel, which a synchronous
    /// transfer would re-arm at once, again and again (interrupt IN is polled with
    /// [`Dwc2Hcd::start_interrupt_in`]).
    pub fn transfer(
        &self,
        pipe: PipeId,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        let (t, dir_in, pid) = self.with_pipe(pipe, |p| (p.target, p.dir_in, p.pid))?;
        if t.ep_type != EpType::Bulk {
            return Err(XferError::Invalid);
        }
        let n = self.hc.transfer(t, dir_in, pid, data, timeout)?;
        let mps = t.max_packet.max(1) as usize;
        // The device has gone (stale handle): nothing to keep.
        let _ = self.with_pipe(pipe, |p| p.pid = pid.after(n.div_ceil(mps).max(1)));
        Ok(n)
    }

    pub fn clear_halt(&self, pipe: PipeId) -> Result<(), XferError> {
        let (t, dir_in) = self.with_pipe(pipe, |p| (p.target, p.dir_in))?;
        let s = Setup {
            request_type: 0x02,
            request: 1,
            value: 0,
            index: (t.ep | if dir_in { 0x80 } else { 0 }) as u16,
            length: 0,
        };
        let r = self.control(pipe.device(), s, &mut []);
        // The endpoint's toggle restarts at DATA0 (it does if the request got there).
        let _ = self.with_pipe(pipe, |p| p.pid = Pid::Data0);
        r.map(|_| ())
    }

    pub fn start_interrupt_in(
        &self,
        pipe: PipeId,
        min_interval_ms: u32,
        report: ReportFn,
        ctx: usize,
    ) -> Result<(), XferError> {
        // Under the table's lock (the channel code takes only its channel spinlocks and never
        // sleeps here), so a release cannot slip in between start and record.
        self.with_pipe(pipe, |p| {
            if p.target.ep_type != EpType::Interrupt || !p.dir_in || p.channel.is_some() {
                return Err(XferError::Invalid);
            }
            let ms = interval_ms(p.target.speed, p.interval).max(min_interval_ms);
            p.channel = Some(self.hc.start_interrupt_in(p.target, ms, report, ctx)?);
            Ok(())
        })?
    }

    pub fn stop_interrupt_in(&self, pipe: PipeId) {
        if let Ok(Some(c)) = self.with_pipe(pipe, |p| p.channel.take()) {
            self.hc.stop(c);
        }
    }
}
