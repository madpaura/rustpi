//! USB HID class: keyboards, mice and absolute pointers (tablets) feeding the kernel input
//! stream ([`crate::drivers::input`]) in evdev numbering, like virtio-input.
//!
//! The interface's report descriptor is read and parsed (`vibe_usb::hid`), falling back to the
//! boot protocol for boot keyboards and mice whose descriptor cannot be used. `SET_IDLE(0)` asks
//! the device to report changes only. Reports arrive on the interrupt-IN pipe in interrupt
//! context and are decoded there into events; key repeat is the compositor's.

use alloc::format;
use alloc::sync::Arc;

use super::bus::{control, interval_ms};
use super::dwc2::{Dwc2, EpType, Target, XferError};
use crate::drivers::display;
use crate::drivers::input::{self, AbsInfo, DeviceKind, InputDeviceInfo, InputEvent, ev};
use crate::sync::SpinLock;
use crate::{info, time, warn};
use vibe_usb::desc::{DeviceDescriptor, Interface, TransferType};
use vibe_usb::hid::{Decoder, Event, ReportDescriptor, Role};
use vibe_usb::setup::Setup;

/// Largest report descriptor read.
const MAX_REPORT_DESC: usize = 1024;
/// Events published at once (a 6-key rollover report is at most ~16).
const BATCH: usize = 32;
const BUS_USB: u16 = 0x03;

struct Ctx {
    desc: ReportDescriptor,
    decoder: SpinLock<Decoder>,
    id: u8,
    kind: DeviceKind,
    abs: [Option<AbsInfo>; 2],
}

/// A HID interface in use: its interrupt pipe and decoding state.
pub struct Handle {
    channel: usize,
    ctx: Arc<Ctx>,
}

/// Sets up HID interface `iface` of the device reached by `ctl`; `None` if it is not a kind of
/// input device we handle or setting it up failed (logged).
pub fn attach(hc: &Dwc2, ctl: &Target, iface: &Interface, dd: &DeviceDescriptor) -> Option<Handle> {
    let ep = iface
        .endpoints
        .iter()
        .flatten()
        .find(|e| e.transfer == TransferType::Interrupt && e.is_in())
        .copied()?;
    let n = iface.number as u16;
    let mut desc = None;
    if let Some(len) = iface.hid_report_len {
        let len = (len as usize).min(MAX_REPORT_DESC);
        let mut b = alloc::vec![0u8; len];
        match control(
            hc,
            *ctl,
            Setup::hid_report_descriptor(n, len as u16),
            &mut b,
        ) {
            Ok(got) => match ReportDescriptor::parse(&b[..got]) {
                Ok(d) => desc = Some(d),
                Err(e) => warn!("usb: hid {}: report descriptor: {:?}", n, e),
            },
            Err(e) => warn!("usb: hid {}: no report descriptor: {:?}", n, e),
        }
    }
    let desc = match desc {
        Some(d) if d.role() != Role::Other => d,
        // Boot interface (subclass 1): keyboard (protocol 1) or mouse (protocol 2).
        _ if iface.subclass == 1 && (iface.protocol == 1 || iface.protocol == 2) => {
            if let Err(e) = control(hc, *ctl, Setup::hid_set_protocol(n, false), &mut []) {
                warn!("usb: hid {}: SET_PROTOCOL(boot): {:?}", n, e);
                return None;
            }
            if iface.protocol == 1 {
                ReportDescriptor::boot_keyboard()
            } else {
                ReportDescriptor::boot_mouse()
            }
        }
        _ => return None,
    };
    // Changes only (a STALL is fine: the request is optional for non-boot devices).
    let _ = control(hc, *ctl, Setup::hid_set_idle(n, 0, 0), &mut []);
    let kind = match desc.role() {
        Role::Keyboard => DeviceKind::Keyboard,
        Role::Mouse => DeviceKind::Mouse,
        Role::Tablet => DeviceKind::Tablet,
        Role::Other => return None,
    };
    let range = |axis| {
        desc.abs_range(axis).map(|(min, max)| AbsInfo {
            min,
            max,
            ..AbsInfo::default()
        })
    };
    let abs = if kind == DeviceKind::Tablet {
        [range(0), range(1)]
    } else {
        [None, None]
    };
    let id = input::register_device(InputDeviceInfo {
        id: 0,
        kind,
        name: format!("USB HID {:04x}:{:04x}", dd.vendor, dd.product),
        abs,
        keys: if kind == DeviceKind::Keyboard { 256 } else { 5 },
        ids: (BUS_USB, dd.vendor, dd.product, dd.release),
    });
    let ctx = Arc::new(Ctx {
        desc,
        decoder: SpinLock::new(Decoder::new()),
        id,
        kind,
        abs,
    });
    let target = Target {
        addr: ctl.addr,
        ep: ep.number(),
        ep_type: EpType::Interrupt,
        max_packet: ep.max_packet,
        speed: ctl.speed,
        tt: ctl.tt,
    };
    let ms = interval_ms(ctl.speed, ep.interval);
    let channel = match hc.start_interrupt_in(target, ms, report, Arc::as_ptr(&ctx) as usize) {
        Ok(c) => c,
        Err(e) => {
            warn!("usb: hid {}: cannot start its pipe: {:?}", n, e);
            return None;
        }
    };
    info!(
        "usb: input{} {:?} \"USB HID {:04x}:{:04x}\" (interface {}, every {} ms){}",
        id,
        kind,
        dd.vendor,
        dd.product,
        n,
        ms,
        match abs {
            [Some(x), Some(y)] => format!(", abs x {}..{} y {}..{}", x.min, x.max, y.min, y.max),
            _ => alloc::string::String::new(),
        }
    );
    Some(Handle { channel, ctx })
}

/// Stops the interface's pipe and releases whatever it held pressed.
pub fn detach(hc: &Dwc2, h: Handle) {
    hc.stop(h.channel);
    let mut batch = Batch::new(&h.ctx);
    h.ctx.decoder.lock().reset(&mut |e| batch.push(e));
    batch.flush();
    // `h.ctx` drops here: the pipe no longer refers to it.
}

struct Batch<'a> {
    ctx: &'a Ctx,
    now: u64,
    screen: Option<(u32, u32)>,
    evs: [InputEvent; BATCH],
    n: usize,
}

impl<'a> Batch<'a> {
    fn new(ctx: &'a Ctx) -> Self {
        Batch {
            ctx,
            now: time::now_ns(),
            screen: display::screen_size(),
            evs: [InputEvent::default(); BATCH],
            n: 0,
        }
    }

    fn push(&mut self, e: Event) {
        let mut value = e.value;
        if e.ev_type == ev::EV_ABS
            && (e.code == ev::ABS_X || e.code == ev::ABS_Y)
            && let (Some(info), Some((w, h))) = (self.ctx.abs[e.code as usize], self.screen)
        {
            value = input::scale_abs(e.value, &info, if e.code == ev::ABS_X { w } else { h });
        }
        self.evs[self.n] = InputEvent {
            time_ns: self.now,
            device: self.ctx.id,
            kind: self.ctx.kind as u8,
            ev_type: e.ev_type,
            code: e.code,
            _reserved: 0,
            value,
            raw: e.value,
        };
        self.n += 1;
        if self.n == BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        input::publish(&self.evs[..self.n]);
        self.n = 0;
    }
}

fn report(ctx: usize, data: Result<&[u8], XferError>) {
    // SAFETY: `ctx` is the `Arc<Ctx>` held by this pipe's `Handle`; `detach` stops the pipe
    // before dropping it, and a stopped pipe's callback is never called again.
    let ctx = unsafe { &*(ctx as *const Ctx) };
    match data {
        Ok(r) => {
            let mut batch = Batch::new(ctx);
            ctx.decoder
                .lock()
                .decode(&ctx.desc, r, &mut |e| batch.push(e));
            batch.flush();
        }
        Err(e) => super::dwc2::log_error("hid pipe", e),
    }
}
