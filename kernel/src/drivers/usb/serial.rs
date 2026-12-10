//! USB serial adapters as serial ports for programs (`UART_OPEN` port 1 and up, in the order
//! they were plugged in): FTDI, Silicon Labs CP210x, WCH CH340/CH341 and CDC-ACM boards
//! (Arduino, Raspberry Pi Pico...). What each chip wants is `vibe_usb::serial` (host-tested);
//! this moves the bytes.
//!
//! Two threads per adapter, both asleep while the port is closed: `userial-rx` keeps a bulk-IN
//! transfer pending while it is open (the chip NAKs while it has nothing and the DWC2 retries
//! NAKs itself, so a quiet line costs no CPU; an FTDI answers every latency period, 16 ms, with
//! its status bytes), `userial-tx` sends what programs queued. Received bytes wait in a 4 KiB
//! queue (`READABLE`); more are dropped and counted.
//!
//! Unplugged: the port reports `PEER_CLOSED` and its number is free again once closed.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::bus::control;
use super::dwc2::{Dwc2, EpType, MAX_XFER, Pid, Target, XferError};
use crate::drivers::serial::SerialPort;
use crate::object::SignalState;
use crate::sync::{Event, SpinLock};
use crate::{info, sched, warn};
use vibe_abi::{signals, uart as uabi};
use vibe_usb::desc::{Configuration, TransferType};
use vibe_usb::serial::{Kind, acm, ch34x, cp210x, ftdi};
use vibe_usb::setup::Setup;

/// Most ports at once.
const MAX_PORTS: usize = 8;
/// Bytes per bulk-OUT transfer.
const TX_CHUNK: usize = 512;

struct State {
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
    /// The owner's signal state (0: closed).
    watcher: usize,
}

pub struct UsbSerial {
    kind: Kind,
    hc: &'static Dwc2,
    ctl: Target,
    /// The interface the bulk pipes belong to (FTDI port index, CP210x requests).
    iface: u8,
    multi_port: bool,
    bulk_in: Target,
    bulk_out: Target,
    state: SpinLock<State>,
    open: AtomicBool,
    gone: AtomicBool,
    /// Bytes handed to the controller, not yet sent.
    in_flight: AtomicUsize,
    overruns: AtomicU64,
    rx_wake: Event,
    tx_wake: Event,
}

/// Ports by number less one.
static PORTS: SpinLock<[Option<&'static UsbSerial>; MAX_PORTS]> = SpinLock::new([None; MAX_PORTS]);

/// Port `n` (1-based), if an adapter has it and nobody holds it open: taken for the caller.
/// `Err(true)`: there, but open elsewhere.
pub fn take(n: usize) -> Result<&'static UsbSerial, bool> {
    let p = n
        .checked_sub(1)
        .and_then(|i| PORTS.lock().get(i).copied().flatten())
        .filter(|p| !p.gone.load(Ordering::Acquire))
        .ok_or(false)?;
    if p.open.swap(true, Ordering::AcqRel) {
        return Err(true);
    }
    Ok(p)
}

/// An adapter in use (kept by the bus until the device goes away).
pub struct Handle(&'static UsbSerial);

/// Sets up the adapter behind control target `t` and gives it a port number. Thread context
/// (the `usb` thread).
pub fn attach(hc: &'static Dwc2, t: &Target, cfg: &Configuration, kind: Kind) -> Option<Handle> {
    // The bulk pipes: the data interface's for CDC-ACM, else the first interface with both.
    let iface = cfg.interfaces.iter().flatten().find(|i| {
        let has = |dir_in: bool| {
            i.endpoints
                .iter()
                .flatten()
                .any(|e| e.transfer == TransferType::Bulk && e.is_in() == dir_in)
        };
        has(true) && has(false) && (!matches!(kind, Kind::Acm { .. }) || i.class == 0x0a)
    })?;
    let ep = |dir_in: bool| {
        iface
            .endpoints
            .iter()
            .flatten()
            .find(|e| e.transfer == TransferType::Bulk && e.is_in() == dir_in)
            .copied()
    };
    let (ein, eout) = (ep(true)?, ep(false)?);
    let bulk = |e: vibe_usb::desc::Endpoint| Target {
        addr: t.addr,
        ep: e.number(),
        ep_type: EpType::Bulk,
        max_packet: e.max_packet,
        speed: t.speed,
        tt: t.tt,
    };
    let dev: &'static UsbSerial = crate::drivers::virtio::leak(UsbSerial {
        kind,
        hc,
        ctl: *t,
        iface: iface.number,
        multi_port: cfg.interfaces.iter().flatten().count() > 1 && kind == Kind::Ftdi,
        bulk_in: bulk(ein),
        bulk_out: bulk(eout),
        state: SpinLock::new(State {
            rx: VecDeque::with_capacity(uabi::QUEUE),
            tx: VecDeque::with_capacity(uabi::QUEUE),
            watcher: 0,
        }),
        open: AtomicBool::new(false),
        gone: AtomicBool::new(false),
        in_flight: AtomicUsize::new(0),
        overruns: AtomicU64::new(0),
        rx_wake: Event::new(),
        tx_wake: Event::new(),
    });
    let port = {
        let mut ports = PORTS.lock();
        let free = ports
            .iter()
            .position(|p| p.is_none_or(|p| p.gone.load(Ordering::Acquire) && !p.open.load(Ordering::Acquire)));
        free.map(|i| {
            ports[i] = Some(dev);
            i + 1
        })
    };
    let Some(port) = port else {
        warn!("usb: serial: more than {} adapters; this one is not used", MAX_PORTS);
        return None;
    };
    for (name, f) in [("userial-rx", rx_thread as fn(&'static UsbSerial)), ("userial-tx", tx_thread)] {
        if sched::spawn(name, move || f(dev)).is_err() {
            warn!("usb: serial: cannot start {}", name);
        }
    }
    info!("usb: serial port {}: {} (open it with `uart --port {}`)", port, kind.name(), port);
    crate::hwinfo::set(
        &alloc::format!("serial.usb{port}"),
        &alloc::format!("{} (uart --port {port})", kind.name()),
    );
    Some(Handle(dev))
}

/// The adapter went away: its port reports `PEER_CLOSED`.
pub fn detach(h: Handle) {
    let d = h.0;
    d.gone.store(true, Ordering::Release);
    d.rx_wake.set();
    d.tx_wake.set();
    let s = d.state.lock();
    if s.watcher != 0 {
        // SAFETY: `watcher` is the owner's signal state, cleared under this lock (`stop`).
        unsafe { &*(s.watcher as *const SignalState) }.update(signals::PEER_CLOSED, signals::PEER_CLOSED);
    }
}

impl UsbSerial {
    fn vendor(&self, request_type: u8, request: u8, value: u16, index: u16, data: &mut [u8]) -> Result<(), XferError> {
        let s = Setup { request_type, request, value, index, length: data.len() as u16 };
        control(self.hc, self.ctl, s, data).map(|_| ())
    }

    /// FTDI's port index: 0 on single-port chips, the interface (1-based) on the others.
    fn ftdi_port(&self) -> u16 {
        if self.multi_port { self.iface as u16 + 1 } else { 0 }
    }

    /// Line settings and the baud rate; returns the actual baud.
    fn configure(&self, baud: u32) -> Result<u32, XferError> {
        match self.kind {
            Kind::Ftdi => {
                let p = self.ftdi_port();
                let (value, high, actual) = ftdi::divisor(baud);
                let index = if self.multi_port { (high << 8) | p } else { high };
                self.vendor(0x40, ftdi::SET_BAUD_RATE, value, index, &mut [])?;
                Ok(actual)
            }
            Kind::Cp210x => {
                self.vendor(0x41, cp210x::SET_BAUDRATE, 0, self.iface as u16, &mut baud.to_le_bytes())?;
                Ok(baud)
            }
            Kind::Ch34x => {
                let (v, actual) = ch34x::divisor(baud).ok_or(XferError::Stall)?;
                self.vendor(0x40, ch34x::WRITE_REG, ch34x::REG_BAUD, v, &mut [])?;
                self.vendor(0x40, ch34x::WRITE_REG, ch34x::REG_LCR, ch34x::LCR_8N1, &mut [])?;
                Ok(actual)
            }
            Kind::Acm { comm } => {
                self.vendor(0x21, acm::SET_LINE_CODING, 0, comm as u16, &mut acm::line_coding(baud))?;
                Ok(baud)
            }
        }
    }

    /// Once at open: the chip's own setup, DTR and RTS on.
    fn power_up(&self) -> Result<(), XferError> {
        match self.kind {
            Kind::Ftdi => {
                let p = self.ftdi_port();
                self.vendor(0x40, ftdi::RESET, 0, p, &mut [])?;
                self.vendor(0x40, ftdi::SET_DATA, ftdi::DATA_8N1, p, &mut [])?;
                self.vendor(0x40, ftdi::SET_FLOW_CTRL, 0, p, &mut [])?;
                self.vendor(0x40, ftdi::SET_LATENCY_TIMER, 16, p, &mut [])?;
                self.vendor(0x40, ftdi::MODEM_CTRL, ftdi::DTR_RTS_ON, p, &mut [])
            }
            Kind::Cp210x => {
                let i = self.iface as u16;
                self.vendor(0x41, cp210x::IFC_ENABLE, 1, i, &mut [])?;
                self.vendor(0x41, cp210x::SET_LINE_CTL, cp210x::LINE_8N1, i, &mut [])?;
                self.vendor(0x41, cp210x::SET_MHS, cp210x::DTR_RTS_ON, i, &mut [])
            }
            Kind::Ch34x => {
                self.vendor(0x40, ch34x::SERIAL_INIT, 0, 0, &mut [])?;
                self.vendor(0x40, ch34x::MODEM_CTRL, ch34x::DTR_RTS_ON, 0, &mut [])
            }
            Kind::Acm { comm } => self.vendor(0x21, acm::SET_CONTROL_LINE_STATE, acm::DTR_RTS_ON, comm as u16, &mut []),
        }
    }

    /// The owner's `READABLE` / `WRITABLE`.
    fn refresh(&self, s: &State) {
        if s.watcher == 0 {
            return;
        }
        let mut set = 0;
        if !s.rx.is_empty() {
            set |= signals::READABLE;
        }
        if s.tx.len() < uabi::QUEUE {
            set |= signals::WRITABLE;
        }
        // SAFETY: `watcher` is the owner's signal state, cleared under this lock (`stop`) before
        // the owner goes away.
        unsafe { &*(s.watcher as *const SignalState) }.update(signals::READABLE | signals::WRITABLE, set);
    }
}

impl SerialPort for UsbSerial {
    fn start(&self, baud: u32, watcher: &SignalState) -> u32 {
        {
            let mut s = self.state.lock();
            s.rx.clear();
            s.tx.clear();
            s.watcher = watcher as *const SignalState as usize;
            self.refresh(&s);
        }
        let actual = self
            .power_up()
            .and_then(|_| self.configure(baud))
            .unwrap_or_else(|e| {
                warn!("usb: serial: setup failed: {:?}", e);
                baud
            });
        self.rx_wake.set();
        actual
    }

    fn set_baud(&self, baud: u32) -> u32 {
        self.configure(baud).unwrap_or_else(|e| {
            warn!("usb: serial: baud change failed: {:?}", e);
            baud
        })
    }

    fn read(&self, out: &mut [u8]) -> usize {
        let mut s = self.state.lock();
        let n = out.len().min(s.rx.len());
        for (o, b) in out.iter_mut().zip(s.rx.drain(..n)) {
            *o = b;
        }
        self.refresh(&s);
        n
    }

    fn write(&self, data: &[u8]) -> usize {
        let mut s = self.state.lock();
        let n = data.len().min(uabi::QUEUE - s.tx.len());
        s.tx.extend(&data[..n]);
        self.refresh(&s);
        drop(s);
        if n > 0 {
            self.tx_wake.set();
        }
        n
    }

    fn pending(&self) -> usize {
        self.state.lock().tx.len() + self.in_flight.load(Ordering::Acquire)
    }

    fn stop(&self) {
        {
            let mut s = self.state.lock();
            s.watcher = 0;
            s.tx.clear();
        }
        if self.kind == Kind::Cp210x && !self.gone() {
            let _ = self.vendor(0x41, cp210x::IFC_ENABLE, 0, self.iface as u16, &mut []);
        }
        self.open.store(false, Ordering::Release);
    }

    fn gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }
}

fn rx_thread(d: &'static UsbSerial) {
    let mut buf = alloc::vec![0u8; MAX_XFER.min(4096)];
    let mut pid = Pid::Data0;
    let mps = d.bulk_in.max_packet.max(1) as usize;
    loop {
        if d.gone() {
            return;
        }
        if !d.open.load(Ordering::Acquire) {
            d.rx_wake.reset();
            if !d.open.load(Ordering::Acquire) {
                d.rx_wake.wait();
            }
            continue;
        }
        // An FTDI frames every packet with its two status bytes: take one packet at a time,
        // so each transfer holds exactly one frame (QEMU's model frames a transfer, not a packet).
        let want = if d.kind == Kind::Ftdi { mps } else { buf.len() };
        match d.hc.transfer(d.bulk_in, true, pid, &mut buf[..want], Duration::from_secs(60)) {
            Ok(n) => {
                pid = pid.after(n.div_ceil(mps).max(1));
                let len = if d.kind == Kind::Ftdi { ftdi::strip_status(&mut buf[..n], mps) } else { n };
                if len == 0 {
                    continue;
                }
                let mut s = d.state.lock();
                if s.watcher == 0 {
                    continue; // closed meanwhile: nobody wants it
                }
                let room = uabi::QUEUE - s.rx.len();
                if len > room {
                    d.overruns.fetch_add((len - room) as u64, Ordering::Relaxed);
                }
                s.rx.extend(&buf[..len.min(room)]);
                d.refresh(&s);
            }
            Err(XferError::Timeout) => {}
            Err(e) => {
                if !d.gone() {
                    warn!("usb: serial: receive: {:?}", e);
                }
                sched::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn tx_thread(d: &'static UsbSerial) {
    let mut pid = Pid::Data0;
    let mps = d.bulk_out.max_packet.max(1) as usize;
    let mut chunk: Vec<u8> = Vec::with_capacity(TX_CHUNK);
    loop {
        if d.gone() {
            return;
        }
        d.tx_wake.reset();
        loop {
            chunk.clear();
            {
                let mut s = d.state.lock();
                let n = s.tx.len().min(TX_CHUNK);
                chunk.extend(s.tx.drain(..n));
                d.in_flight.store(chunk.len(), Ordering::Release);
                d.refresh(&s);
            }
            if chunk.is_empty() {
                break;
            }
            match d.hc.transfer(d.bulk_out, false, pid, &mut chunk, Duration::from_secs(5)) {
                Ok(n) => pid = pid.after(n.div_ceil(mps).max(1)),
                Err(e) => {
                    if !d.gone() {
                        warn!("usb: serial: send: {:?}", e);
                    }
                }
            }
            d.in_flight.store(0, Ordering::Release);
        }
        d.tx_wake.wait();
    }
}
