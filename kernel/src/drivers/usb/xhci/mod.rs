//! xHCI host controllers (eXtensible Host Controller Interface 1.2; section numbers below are
//! the specification's): QEMU's `qemu-xhci` on PCI and the Synopsys DWC3 of the Amlogic S905X3
//! boards (`drivers::dwc3`). The register and TRB arithmetic is the pure `vibe_usb::xhci`; this
//! is the half that touches memory, registers and interrupts. [`hcd`] puts it behind the
//! host-controller interface ([`super::hcd`]).
//!
//! # Structure and contexts
//!
//! * [`Xhci`]: one controller. Bring-up (`new`, `start`, thread context: halt, reset, DCBAA,
//!   scratchpad buffers, command ring, one interrupter with a one-segment event ring, port
//!   power), commands (thread context, one at a time, each bounded by [`COMMAND_TIMEOUT`];
//!   one that never completes aborts the command ring and, if even that is not answered,
//!   declares the controller dead: every later call fails at once), root ports.
//! * [`Ep`]: one endpoint of one device slot: its transfer ring, the TD in flight, the waiter's
//!   result, and for a polled interrupt-IN pipe the report callback. Shared between the thread
//!   that queues a transfer and the interrupt handler that completes it.
//! * The interrupt handler ([`Xhci::irq`]) drains the event ring: command completions wake the
//!   command's waiter, transfer events complete their endpoint's TD (waking its thread, or
//!   calling the report callback and queueing the next poll: the controller schedules
//!   interrupt endpoints itself, no software timer), port status changes are acknowledged,
//!   logged and passed to the bus thread ([`super::bus::root_port_changed`]).
//!
//! Every TD is at most three TRBs: a bulk or interrupt transfer is one Normal TRB over a bounce
//! buffer of at most 64 KiB aligned to 64 KiB (so it never crosses a 64 KiB boundary and the
//! DWC3's TRB-cache quirk for scatter-gather lists cannot apply), a control transfer is Setup,
//! optional Data, Status. A TD is recognised in events by the ring slots it occupies: an event
//! for a slot of the TD in flight completes it (control: a short Data stage only records the
//! length; the Status stage, which the controller still runs, completes it), any other event
//! (a second event some controllers send after a short packet, a stopped TD's leftovers) is
//! stale and dropped.
//!
//! # Memory ordering and caches ([`mem`])
//!
//! TRBs are written dwords 0..2 first, then dword 3 with the cycle bit; the first TRB of a TD
//! last, after a `dsb st` (`mem::wmb`), so the controller never runs half a TD; another
//! `dsb st` precedes every doorbell and every register write that hands memory over. Events are
//! read cycle bit first, then (after `dsb ld`) the rest. On a non-coherent controller every
//! structure is in Normal Non-cacheable memory and data moves through bounce buffers cleaned
//! before OUT and invalidated around IN transfers.
//!
//! # The interrupt line
//!
//! Interrupter 0 only. A level-triggered line (the DWC3's SPI, PCI INTx, possibly shared) stays
//! asserted while USBSTS.EINT/IMAN.IP are set: the handler first checks that the interrupt is
//! this controller's (nothing set: returns, for the line's other devices), acknowledges USBSTS
//! (RW1C) and IMAN.IP **before** reading events, drains the ring, then writes ERDP with Event
//! Handler Busy cleared. An event that arrives after the last one read is past ERDP, so the
//! controller raises IP again at once: nothing is lost and nothing keeps the line asserted.

pub mod hcd;
pub mod attach;
pub mod mem;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use super::hcd::{ReportFn, Speed, XferError};
use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, Mutex, SpinLock};
use crate::time::Instant;
use crate::{debug, error, info, sched, warn};
use mem::{Bounce, Mem, Pool};
use vibe_usb::xhci::context::ContextSize;
use vibe_usb::xhci::event::{Action, CompletionCode, Event as XEvent};
use vibe_usb::xhci::extcap::{self, ExtCaps, SupportedProtocol, legacy};
use vibe_usb::xhci::port::{self, PortSc, PortSpeed, SpeedClass};
use vibe_usb::xhci::regs::{self, Capabilities, cap, iman, op, rt, usbcmd, usbsts};
use vibe_usb::xhci::ring::{EventRing, Producer, TRB_BYTES};
use vibe_usb::xhci::trb::{Trb, flag, ty};

/// Bound on one command (Address Device waits for the device's SET_ADDRESS).
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on a root port reset.
const PORT_RESET_TIMEOUT: Duration = Duration::from_millis(500);
/// TRBs per command and transfer ring (one [`mem::CHUNK`]; one TD of at most three TRBs is in
/// flight per endpoint, so a small ring wraps often and is exercised).
const RING_TRBS: u16 = (mem::CHUNK / 16) as u16;
/// TRBs of the event ring's one segment (one page).
const EVENT_TRBS: u16 = 256;
/// Interrupt moderation: at most one interrupt per 40 us (IMOD counts 250 ns).
const IMOD_250NS: u16 = 160;
/// Port events logged at info level per port before the rest go to debug (a USB 3 port whose
/// PHY is not running could report link changes forever).
const PORT_LOG_BUDGET: u32 = 48;

/// What a platform tells the driver about its controller (the DWC3's are from the device tree
/// and its revision, `drivers::dwc3::Quirks`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Quirks {
    /// Write ERSTBA high dword first (Linux `XHCI_WRITE_64_HI_LO`).
    pub erstba_hi_lo: bool,
    /// Never disable a port through PORTSC.PED (`XHCI_BROKEN_PORT_PED`). This driver never
    /// disables ports, so it only shows in the log.
    pub broken_port_ped: bool,
    /// The TRB cache needs each window of a TD's TRBs to carry a max packet
    /// (`XHCI_SG_TRB_CACHE_SIZE_QUIRK`): every TD here has one data TRB, so it cannot apply.
    pub sg_trb_cache: bool,
}

/// A controller to bring up.
pub struct Config {
    /// For the log ("PCI 00:02.0", "DWC3 ...").
    pub source: alloc::string::String,
    /// The xHCI register window (capability registers at offset 0).
    pub regs: MmioRegion,
    /// Bus address = physical address + this.
    pub dma_delta: u64,
    /// The controller snoops the CPU caches.
    pub coherent: bool,
    pub quirks: Quirks,
}

#[derive(Clone, Copy, Debug)]
pub struct CmdResult {
    pub code: CompletionCode,
    pub slot: u8,
}

struct CmdRing {
    mem: Mem,
    prod: Producer,
    /// Bus address of the command being waited for.
    pending: Option<u64>,
    result: Option<CmdResult>,
}

struct Evt {
    mem: Mem,
    ring: EventRing,
}

/// A root port: its protocol (Supported Protocol capability) and change notification.
struct PortInfo {
    proto: Option<SupportedProtocol>,
    psis: [u32; 16],
    /// Port events seen since the last connect (log budget).
    events: AtomicU32,
    /// Set on every port status change event (a port reset's waiter).
    changed: Event,
}

impl PortInfo {
    fn usb3(&self) -> bool {
        self.proto.is_some_and(|p| p.major >= 3)
    }

    fn label(&self) -> &'static str {
        match self.proto.map(|p| p.major) {
            Some(3) => "USB 3",
            Some(2) => "USB 2",
            _ => "USB ?",
        }
    }
}

/// The TD in flight on an endpoint.
#[derive(Clone, Copy, Debug)]
struct Td {
    /// Ring slots of its TRBs, in order.
    idx: [u16; 3],
    n: usize,
    /// The TRB that carries the data (Normal TD: 0; control: the Data stage), its length.
    data: Option<(usize, u32)>,
    /// Bytes of a control Data stage that ended short (the Status stage follows).
    short: Option<u32>,
}

/// An interrupt-IN pipe being polled.
struct Periodic {
    report: ReportFn,
    ctx: usize,
    len: u32,
}

struct EpState {
    prod: Producer,
    td: Option<Td>,
    result: Option<Result<usize, XferError>>,
    /// The device is gone (release, controller death): nothing more is queued.
    gone: bool,
    periodic: Option<Periodic>,
    /// The polled pipe's buffer (interrupt context reads it).
    pbuf: Option<Bounce>,
}

/// One endpoint of a device slot.
pub struct Ep {
    hc: &'static Xhci,
    pub slot: u8,
    pub dci: u8,
    pub dir_in: bool,
    pub max_packet: u16,
    ring: Mem,
    /// The slot's output device context (the endpoint's state is read there).
    out: Mem,
    /// One transfer at a time; the bounce buffer of synchronous transfers.
    xfer: Mutex<Option<Bounce>>,
    st: SpinLock<EpState>,
    done: Event,
    /// The controller no longer uses the ring: it goes back to the pool when dropped.
    reclaim: AtomicBool,
}

impl Ep {
    /// The controller dropped this endpoint (Disable Slot, a refused Configure Endpoint):
    /// its ring may go back to the pool once the last reference is gone.
    pub fn reclaim_after_disable(&self) {
        self.reclaim.store(true, Ordering::Release);
    }
}

impl Drop for Ep {
    fn drop(&mut self) {
        if self.reclaim.load(Ordering::Acquire) {
            self.hc.pool.put_chunk(self.ring);
        }
    }
}

/// Endpoint states in the output context (6.2.3).
const EP_RUNNING: u32 = 1;
const EP_HALTED: u32 = 2;

pub struct Xhci {
    regs: MmioRegion,
    op: usize,
    rt: usize,
    db: usize,
    pub caps: Capabilities,
    pub csz: ContextSize,
    quirks: Quirks,
    pub pool: Pool,
    ports: Vec<PortInfo>,
    dcbaa: Mem,
    cmd: SpinLock<CmdRing>,
    cmd_lock: Mutex<()>,
    cmd_done: Event,
    evt: SpinLock<Evt>,
    /// Endpoints by slot ID and DCI (interrupt context looks them up).
    eps: SpinLock<Vec<[Option<Arc<Ep>>; 32]>>,
    dead: AtomicBool,
}

fn wait_reg(r: &MmioRegion, off: usize, mask: u32, set: bool, ms: u32) -> bool {
    // Bring-up handshakes only (halt, reset): bounded, sleeping between looks.
    for _ in 0..ms {
        let v = r.read32(off);
        if v != u32::MAX && (v & mask != 0) == set {
            return true;
        }
        sched::sleep(Duration::from_millis(1));
    }
    (r.read32(off) & mask != 0) == set
}

/// What a completion code means for a transfer.
fn xfer_error(code: CompletionCode) -> XferError {
    match code.action() {
        Action::Stall => XferError::Stall,
        Action::DeviceGone => XferError::Gone,
        Action::Stopped => XferError::Timeout,
        Action::NoResources => XferError::NoResources,
        Action::Done | Action::Short | Action::Retry | Action::Bug => {
            XferError::Transaction(code.0 as u32)
        }
    }
}

/// Writes one TRB: dwords 0..2, then dword 3 (the cycle bit); a TD's first TRB (`publish`)
/// after a barrier that makes every TRB written before it visible first.
fn write_trb(ring: &Mem, i: u16, t: Trb, publish: bool) {
    let off = i as usize * TRB_BYTES as usize;
    ring.write32(off, t.0[0]);
    ring.write32(off + 4, t.0[1]);
    ring.write32(off + 8, t.0[2]);
    if publish {
        mem::wmb();
    }
    ring.write32(off + 12, t.0[3]);
}

/// Pushes a TD of at most three TRBs; returns the slots it occupies.
fn push_td(ring: &Mem, prod: &mut Producer, trbs: &[Trb]) -> Option<[u16; 3]> {
    let first = prod.enqueue_index();
    let mut idx = [first; 3];
    let mut k = 1;
    let r = prod.push(ring.bus(), trbs, |i, t, publish| {
        if !publish && t.trb_type() != ty::LINK && k < 3 {
            idx[k] = i;
            k += 1;
        }
        write_trb(ring, i, t, publish);
    });
    r.ok().map(|_| idx)
}

impl Xhci {
    // ---- registers ----

    fn op_read(&self, off: usize) -> u32 {
        self.regs.read32(self.op + off)
    }

    fn op_write(&self, off: usize, v: u32) {
        self.regs.write32(self.op + off, v)
    }

    /// 64-bit registers as two dwords, low first (works on 32-bit-only buses too).
    fn write64(&self, off: usize, v: u64) {
        self.regs.write32(off, v as u32);
        self.regs.write32(off + 4, (v >> 32) as u32);
    }

    fn ir(&self) -> usize {
        self.rt + regs::interrupter_offset(0)
    }

    fn doorbell(&self, slot: u8, value: u32) {
        // Everything the controller will read (TRBs, contexts, OUT data) is visible first.
        mem::wmb();
        self.regs.write32(self.db + regs::doorbell_offset(slot), value);
    }

    pub fn portsc(&self, port: u8) -> u32 {
        match regs::port_offset(port) {
            Some(o) if port <= self.caps.max_ports => self.op_read(o + op::PORTSC),
            _ => 0,
        }
    }

    /// PORTLI: for a USB 3 port, its link error count (bits 0..15, USB 3.2's "link errors
    /// detected"; cleared at reset).
    pub fn port_link_info(&self, port: u8) -> u32 {
        match regs::port_offset(port) {
            Some(o) if port <= self.caps.max_ports => self.op_read(o + op::PORTLI),
            _ => 0,
        }
    }

    fn portsc_write(&self, port: u8, v: u32) {
        if let Some(o) = regs::port_offset(port) {
            self.op_write(o + op::PORTSC, v);
        }
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    // ---- bring-up ----

    /// Resets the controller and sets up its memory (thread context, sleeps). The controller
    /// is left halted: register the interrupt handler, then [`Xhci::start`].
    pub fn new(cfg: Config) -> Result<Xhci, &'static str> {
        let r = cfg.regs;
        let mut words = [0u32; cap::DWORDS];
        for (i, w) in words.iter_mut().enumerate() {
            *w = r.read32(4 * i);
        }
        if words[0] == u32::MAX {
            return Err("registers read all ones (no device)");
        }
        let caps = Capabilities::parse(&words);
        let csz = caps.context_size();
        let opo = caps.operational_offset();
        info!(
            "xhci: {}: version {}.{}{}, {} slots, {} ports, {} interrupters, {} scratchpad \
             buffers, {}-byte contexts, {}-bit addressing, port power {}, {} DMA",
            cfg.source,
            caps.hci_version >> 8,
            (caps.hci_version >> 4) & 0xf,
            if caps.hci_version & 0xf != 0 { "+" } else { "" },
            caps.max_slots,
            caps.max_ports,
            caps.max_interrupters,
            caps.scratchpad_buffers,
            if csz == ContextSize::Bytes64 { 64 } else { 32 },
            if caps.ac64() { 64 } else { 32 },
            if caps.port_power_control() {
                "switched"
            } else {
                "always on"
            },
            if cfg.coherent {
                "coherent"
            } else {
                "non-coherent (uncached rings, bounce buffers with cache maintenance)"
            },
        );
        let q = cfg.quirks;
        if q.erstba_hi_lo || q.broken_port_ped || q.sg_trb_cache {
            info!(
                "xhci: quirks:{}{}{}",
                if q.erstba_hi_lo { " ERSTBA high dword first" } else { "" },
                if q.broken_port_ped {
                    " no port disable (never done here)"
                } else {
                    ""
                },
                if q.sg_trb_cache {
                    " TRB cache (single-buffer TDs: not affected)"
                } else {
                    ""
                },
            );
        }
        if opo < 0x20 || opo + 0x400 > r.len() || caps.runtime_offset as usize + 0x40 > r.len()
        {
            return Err("register offsets outside the window");
        }
        let max_slots = caps.max_slots;
        if max_slots == 0 || caps.max_ports == 0 {
            return Err("no slots or no ports");
        }
        // Root ports by protocol.
        let mut ports: Vec<PortInfo> = (0..caps.max_ports)
            .map(|_| PortInfo {
                proto: None,
                psis: [0; 16],
                events: AtomicU32::new(0),
                changed: Event::new(),
            })
            .collect();
        let limit = r.len();
        let caps_list: Vec<extcap::ExtCap> =
            ExtCaps::new(caps.ext_caps_offset(), limit, |o| r.read32(o)).collect();
        for c in caps_list {
            match c.id {
                extcap::id::LEGACY_SUPPORT => {
                    let v = r.read32(c.offset);
                    if legacy::bios_owned(v) {
                        r.write32(c.offset, legacy::request_ownership(v));
                        let mut ok = false;
                        for _ in 0..1000 {
                            if !legacy::bios_owned(r.read32(c.offset)) {
                                ok = true;
                                break;
                            }
                            sched::sleep(Duration::from_millis(1));
                        }
                        if !ok {
                            warn!("xhci: the firmware did not hand the controller over");
                        }
                    }
                    if c.offset + legacy::CTLSTS + 4 <= limit {
                        let s = r.read32(c.offset + legacy::CTLSTS);
                        r.write32(c.offset + legacy::CTLSTS, legacy::disable_smis(s));
                    }
                }
                extcap::id::SUPPORTED_PROTOCOL if c.offset + 16 <= limit => {
                    let d: [u32; 4] = core::array::from_fn(|i| r.read32(c.offset + 4 * i));
                    let Some(p) = SupportedProtocol::parse(&d) else {
                        continue;
                    };
                    let mut psis = [0u32; 16];
                    for (i, s) in psis.iter_mut().enumerate().take(p.psi_count as usize) {
                        if c.offset + 16 + 4 * i + 4 <= limit {
                            *s = r.read32(c.offset + 16 + 4 * i);
                        }
                    }
                    let last = (p.port_offset as u16 + p.port_count as u16).saturating_sub(1);
                    info!(
                        "xhci: USB {}.{:x} root ports {}-{} (slot type {}, {} speed IDs{})",
                        p.major,
                        p.minor >> 4,
                        p.port_offset,
                        last,
                        p.slot_type,
                        p.psi_count,
                        if p.high_speed_only() {
                            ", high speed only"
                        } else {
                            ""
                        }
                    );
                    for (i, pi) in ports.iter_mut().enumerate() {
                        if p.is_usb() && p.contains_port(i as u8 + 1) {
                            pi.proto = Some(p);
                            pi.psis = psis;
                        }
                    }
                }
                _ => {}
            }
        }
        for (i, p) in ports.iter().enumerate() {
            if p.proto.is_none() {
                warn!(
                    "xhci: root port {} has no Supported Protocol capability: treated as USB 2",
                    i + 1
                );
            }
        }
        // Halt, then reset (a firmware may have left it running, with DMA into its memory).
        if !wait_reg(&r, opo + op::USBSTS, usbsts::CNR, false, 1000) {
            return Err("controller not ready (USBSTS.CNR) after 1 s");
        }
        let cmd = r.read32(opo + op::USBCMD);
        if cmd & usbcmd::RS != 0 {
            r.write32(opo + op::USBCMD, cmd & !(usbcmd::RS | usbcmd::INTE));
        }
        if !wait_reg(&r, opo + op::USBSTS, usbsts::HCH, true, 100) {
            return Err("controller does not halt");
        }
        r.write32(opo + op::USBCMD, usbcmd::HCRST);
        // Some controllers must not be touched for a moment after HCRST.
        sched::sleep(Duration::from_millis(1));
        if !wait_reg(&r, opo + op::USBCMD, usbcmd::HCRST, false, 1000)
            || !wait_reg(&r, opo + op::USBSTS, usbsts::CNR, false, 1000)
        {
            return Err("controller reset does not complete");
        }
        let pagesize = r.read32(opo + op::PAGESIZE);
        if pagesize & 1 == 0 {
            return Err("controller does not support 4 KiB pages");
        }
        let pool = Pool::new(cfg.coherent, cfg.dma_delta, !caps.ac64());
        let nomem = "no memory for the controller's structures";
        // DCBAA (entries 0..=MaxSlots, entry 0 the scratchpad array).
        let dcbaa = pool.page().ok_or(nomem)?;
        let nsp = caps.scratchpad_buffers as usize;
        if nsp > 0 {
            if nsp > 512 {
                return Err("more than 512 scratchpad buffers");
            }
            let arr = pool.page().ok_or(nomem)?;
            for i in 0..nsp {
                arr.write64(8 * i, mem::scratch_page(&pool).ok_or(nomem)?);
            }
            dcbaa.write64(0, arr.bus());
        }
        // Command ring.
        let cmem = pool.chunk().ok_or(nomem)?;
        let cprod = Producer::new(RING_TRBS).ok_or("bad ring size")?;
        // Event ring: one segment and its one-entry table.
        let emem = pool.page().ok_or(nomem)?;
        let erst = pool.chunk().ok_or(nomem)?;
        erst.write_words(0, &regs::erst_entry(emem.bus(), EVENT_TRBS));
        let ering = EventRing::new(EVENT_TRBS).ok_or("bad event ring size")?;
        let rto = caps.runtime_offset as usize;
        let hc = Xhci {
            regs: r,
            op: opo,
            rt: rto,
            db: caps.doorbell_offset as usize,
            caps,
            csz,
            quirks: cfg.quirks,
            pool,
            ports,
            dcbaa,
            cmd: SpinLock::new(CmdRing {
                mem: cmem,
                prod: cprod,
                pending: None,
                result: None,
            }),
            cmd_lock: Mutex::new(()),
            cmd_done: Event::new(),
            evt: SpinLock::new(Evt {
                mem: emem,
                ring: ering,
            }),
            eps: SpinLock::new(
                (0..=max_slots as usize)
                    .map(|_| core::array::from_fn(|_| None))
                    .collect(),
            ),
            dead: AtomicBool::new(false),
        };
        // Hand the structures over (memory written above is visible first).
        mem::wmb();
        let config = hc.op_read(op::CONFIG);
        hc.op_write(op::CONFIG, regs::config(config, max_slots));
        hc.write64(opo + op::DCBAAP, regs::dcbaap(hc.dcbaa.bus()));
        hc.write64(opo + op::CRCR, regs::crcr(cmem.bus(), true));
        let ir = hc.ir();
        let sz = hc.regs.read32(ir + rt::ERSTSZ);
        hc.regs.write32(ir + rt::ERSTSZ, regs::erstsz(sz, 1));
        hc.write64(ir + rt::ERDP, regs::erdp(emem.bus(), 0));
        let old = hc.regs.read32(ir + rt::ERSTBA) as u64;
        let ba = regs::erstba(old, erst.bus());
        if hc.quirks.erstba_hi_lo {
            hc.regs.write32(ir + rt::ERSTBA + 4, (ba >> 32) as u32);
            hc.regs.write32(ir + rt::ERSTBA, ba as u32);
        } else {
            hc.write64(ir + rt::ERSTBA, ba);
        }
        hc.regs.write32(ir + rt::IMOD, regs::imod(IMOD_250NS, 0));
        hc.regs.write32(ir + rt::IMAN, regs::iman_ack(true));
        Ok(hc)
    }

    /// Runs the controller (its interrupt handler must be registered): Run/Stop with
    /// interrupts, port power, then one root-port notification for devices present already.
    pub fn start(&'static self) -> Result<(), &'static str> {
        self.op_write(op::USBCMD, usbcmd::RS | usbcmd::INTE | usbcmd::HSEE);
        if !wait_reg(&self.regs, self.op + op::USBSTS, usbsts::HCH, false, 100) {
            self.dead.store(true, Ordering::Release);
            return Err("controller does not run (USBSTS.HCH stays set)");
        }
        let mut powered = 0;
        for p in 1..=self.caps.max_ports {
            let sc = self.portsc(p);
            if !PortSc(sc).powered() {
                // Without port power control PP is read-only and always 1.
                self.portsc_write(p, port::power_on(sc));
                powered += 1;
            }
        }
        if powered > 0 {
            info!("xhci: powered {} root ports", powered);
            // Power-on to power-good (the root hub's is not described: 20 ms as Linux).
            sched::sleep(Duration::from_millis(20));
        }
        for p in 1..=self.caps.max_ports {
            let sc = self.portsc(p);
            info!(
                "xhci: port {} ({}): PORTSC {:#010x}{}",
                p,
                self.ports[p as usize - 1].label(),
                sc,
                describe(sc)
            );
        }
        info!("xhci: running");
        super::bus::root_port_changed(0);
        Ok(())
    }

    // ---- interrupt ----

    /// The interrupt handler (interrupt context). Returns quietly when the interrupt is not
    /// this controller's (a shared INTx line).
    pub fn irq(&self) {
        if self.is_dead() {
            return;
        }
        let sts = self.op_read(op::USBSTS);
        if sts == u32::MAX {
            error!("xhci: the controller went away (registers read all ones)");
            self.die();
            return;
        }
        let ir = self.ir();
        let iman_v = self.regs.read32(ir + rt::IMAN);
        let mine = usbsts::EINT | usbsts::PCD | usbsts::HSE | usbsts::HCE;
        if sts & mine == 0 && iman_v & iman::IP == 0 {
            return;
        }
        // Acknowledge first: an event written from here on raises IP again.
        self.op_write(op::USBSTS, regs::usbsts_ack(sts));
        if iman_v & iman::IP != 0 {
            self.regs.write32(ir + rt::IMAN, regs::iman_ack(true));
        }
        if sts & (usbsts::HSE | usbsts::HCE) != 0 {
            error!(
                "xhci: host controller {} (USBSTS {:#x}): controller stopped",
                if sts & usbsts::HSE != 0 {
                    "system error"
                } else {
                    "error"
                },
                sts
            );
            self.die();
            return;
        }
        self.drain_events();
    }

    fn drain_events(&self) {
        let mut ev = self.evt.lock();
        let m = ev.mem;
        loop {
            let off = ev.ring.dequeue_index() as usize * TRB_BYTES as usize;
            let d3 = m.read32(off + 12);
            if (d3 & flag::CYCLE != 0) != ev.ring.cycle() {
                break;
            }
            // The rest of the TRB is read after its cycle bit.
            mem::rmb();
            let t = Trb([m.read32(off), m.read32(off + 4), m.read32(off + 8), d3]);
            ev.ring.advance();
            self.dispatch(XEvent::decode(&t));
        }
        let erdp = ev.ring.erdp(m.bus());
        self.write64(self.ir() + rt::ERDP, erdp);
    }

    fn dispatch(&self, e: XEvent) {
        match e {
            XEvent::CommandCompletion {
                pointer,
                code,
                slot,
                ..
            } => {
                let mut c = self.cmd.lock();
                if code == CompletionCode::COMMAND_RING_STOPPED {
                    debug!("xhci: command ring stopped");
                    return;
                }
                let base = c.mem.bus();
                if let Some(i) = c.prod.index_of(base, pointer) {
                    c.prod.retire(i);
                }
                if c.pending == Some(pointer) {
                    c.pending = None;
                    c.result = Some(CmdResult { code, slot });
                    self.cmd_done.set();
                } else {
                    debug!("xhci: stale command completion ({})", code.name());
                }
            }
            XEvent::Transfer {
                pointer,
                length,
                code,
                endpoint,
                slot,
                event_data,
            } => {
                if !event_data {
                    self.on_transfer(slot, endpoint, pointer, length, code);
                }
            }
            XEvent::PortStatusChange { port, .. } => self.on_port(port),
            XEvent::HostController { code } => {
                warn!("xhci: host controller event: {}", code.name());
            }
            XEvent::MfindexWrap { .. } | XEvent::BandwidthRequest { .. } => {}
            other => debug!("xhci: event {:?}", other),
        }
    }

    fn on_port(&self, port: u8) {
        let Some(p) = self.ports.get((port as usize).wrapping_sub(1)) else {
            return;
        };
        let sc = self.portsc(port);
        // Acknowledge every change bit (never PED: writing it 1 would disable the port).
        self.portsc_write(port, port::ack_all(sc));
        if PortSc(sc).connect_changed() && PortSc(sc).connected() {
            p.events.store(0, Ordering::Relaxed);
        }
        let n = p.events.fetch_add(1, Ordering::Relaxed);
        if n < PORT_LOG_BUDGET {
            info!(
                "xhci: port {} ({}): PORTSC {:#010x}{}",
                port,
                p.label(),
                sc,
                describe(sc)
            );
        } else {
            if n == PORT_LOG_BUDGET {
                info!(
                    "xhci: port {}: {} events without a connect: further ones at debug level",
                    port, n
                );
            }
            debug!("xhci: port {}: PORTSC {:#010x}{}", port, sc, describe(sc));
        }
        p.changed.set();
        super::bus::root_port_changed(port);
    }

    /// The controller cannot be used any more: every waiter is woken with an error.
    fn die(&self) {
        if self.dead.swap(true, Ordering::AcqRel) {
            return;
        }
        let cmd = self.op_read(op::USBCMD);
        self.op_write(op::USBCMD, cmd & !(usbcmd::RS | usbcmd::INTE));
        self.regs.write32(self.ir() + rt::IMAN, iman::IP);
        self.cmd_done.set();
        let all: Vec<Arc<Ep>> = {
            let t = self.eps.lock();
            t.iter().flatten().flatten().cloned().collect()
        };
        for ep in all {
            self.cancel(&ep, XferError::Gone);
        }
        for p in &self.ports {
            p.changed.set();
        }
        super::bus::root_port_changed(0);
    }

    // ---- commands ----

    /// Runs one command and waits for its completion (thread context).
    pub fn command(&self, t: Trb) -> Result<CmdResult, XferError> {
        if self.is_dead() {
            return Err(XferError::Gone);
        }
        let _one = self.cmd_lock.lock();
        self.cmd_done.reset();
        let ptr = {
            let mut c = self.cmd.lock();
            let m = c.mem;
            let Some(idx) = push_td(&m, &mut c.prod, &[t]) else {
                warn!("xhci: command ring full");
                return Err(XferError::NoResources);
            };
            let ptr = Producer::address_of(m.bus(), idx[0]);
            c.pending = Some(ptr);
            c.result = None;
            ptr
        };
        self.doorbell(0, regs::doorbell_command());
        let mut done = self.cmd_done.wait_timeout(COMMAND_TIMEOUT);
        if !done && !self.is_dead() {
            warn!(
                "xhci: command {} not completed in {} s: aborting it",
                cmd_name(t.trb_type()),
                COMMAND_TIMEOUT.as_secs()
            );
            // CRCR.CA (RW1S); the pointer bits are ignored while the ring runs.
            self.op_write(op::CRCR, regs::crcr::CA as u32);
            done = self.cmd_done.wait_timeout(Duration::from_secs(1));
            if !done {
                error!("xhci: the controller does not answer commands: giving up on it");
                self.die();
            }
        }
        let r = {
            let mut c = self.cmd.lock();
            if c.pending == Some(ptr) {
                c.pending = None;
            }
            c.result.take()
        };
        match r {
            Some(r) => {
                debug!(
                    "xhci: command {} slot {}: {}",
                    cmd_name(t.trb_type()),
                    r.slot,
                    r.code.name()
                );
                Ok(r)
            }
            None => Err(XferError::Timeout),
        }
    }

    /// [`Xhci::command`], with any completion other than success logged and an error.
    pub fn command_ok(&self, t: Trb, slot: u8) -> Result<CmdResult, XferError> {
        let r = self.command(t)?;
        if r.code != CompletionCode::SUCCESS {
            warn!(
                "xhci: {} (slot {}): {}",
                cmd_name(t.trb_type()),
                slot,
                r.code.name()
            );
            return Err(match r.code.action() {
                Action::NoResources => XferError::NoResources,
                Action::DeviceGone => XferError::Gone,
                _ => XferError::Transaction(r.code.0 as u32),
            });
        }
        Ok(r)
    }

    pub fn set_dcbaa(&self, slot: u8, bus: u64) {
        self.dcbaa.write64(8 * slot as usize, bus);
        mem::wmb();
    }

    // ---- root ports ----

    pub fn root_ports(&self) -> u8 {
        self.caps.max_ports
    }

    pub fn port_usb3(&self, port: u8) -> bool {
        self.ports
            .get((port as usize).wrapping_sub(1))
            .is_some_and(|p| p.usb3())
    }

    pub fn slot_type(&self, port: u8) -> u8 {
        self.ports
            .get((port as usize).wrapping_sub(1))
            .and_then(|p| p.proto)
            .map_or(0, |p| p.slot_type)
    }

    /// The speed of port speed ID `psiv` on root port `port`.
    pub fn speed(&self, port: u8, psiv: u8) -> Option<Speed> {
        let p = self.ports.get((port as usize).wrapping_sub(1))?;
        let class = match p.proto {
            Some(pr) => pr.speed_class(&p.psis, psiv),
            None => PortSpeed(psiv).class(),
        }?;
        Some(match class {
            SpeedClass::Low => Speed::Low,
            SpeedClass::Full => Speed::Full,
            SpeedClass::High => Speed::High,
            SpeedClass::Super
                if p.proto.is_some_and(|pr| pr.psi_count == 0) && psiv >= 5 =>
            {
                Speed::SuperPlus
            }
            SpeedClass::Super => Speed::Super,
        })
    }

    /// Resets root port `port` (USB 2: PORTSC.PR; USB 3, which trains its link by itself:
    /// a warm reset only when it is connected but not enabled) and waits for the outcome
    /// (thread context, at most [`PORT_RESET_TIMEOUT`]).
    pub fn port_reset(&self, port: u8) {
        if self.is_dead() {
            return;
        }
        let Some(p) = self.ports.get((port as usize).wrapping_sub(1)) else {
            return;
        };
        let sc = PortSc(self.portsc(port));
        if !sc.connected() {
            return;
        }
        let usb3 = p.usb3();
        if usb3 {
            if sc.enabled() {
                return;
            }
            info!("xhci: port {}: warm reset", port);
            self.portsc_write(port, port::warm_reset(sc.0));
        } else {
            self.portsc_write(port, port::reset(sc.0));
        }
        let deadline = Instant::now() + PORT_RESET_TIMEOUT;
        loop {
            p.changed.reset();
            let s = PortSc(self.portsc(port));
            if !s.connected() || (!s.resetting() && s.enabled()) || self.is_dead() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                warn!(
                    "xhci: port {}: reset not finished after {} ms (PORTSC {:#010x})",
                    port,
                    PORT_RESET_TIMEOUT.as_millis(),
                    s.0
                );
                break;
            }
            // Woken by the port's status change event; the bound covers a lost one.
            p.changed
                .wait_timeout((deadline.saturating_duration_since(now)).min(Duration::from_millis(50)));
        }
        if !usb3 {
            // Reset recovery (USB 2.0 7.1.7.5).
            sched::sleep(Duration::from_millis(10));
        }
    }

    // ---- endpoints ----

    pub fn new_ep(
        &'static self,
        slot: u8,
        dci: u8,
        dir_in: bool,
        max_packet: u16,
        out: Mem,
    ) -> Option<Arc<Ep>> {
        let ring = self.pool.chunk()?;
        Some(Arc::new(Ep {
            hc: self,
            slot,
            dci,
            dir_in,
            max_packet,
            ring,
            out,
            xfer: Mutex::new(None),
            st: SpinLock::new(EpState {
                prod: Producer::new(RING_TRBS)?,
                td: None,
                result: None,
                gone: false,
                periodic: None,
                pbuf: None,
            }),
            done: Event::new(),
            reclaim: AtomicBool::new(false),
        }))
    }

    /// The bus address of the endpoint's ring and its cycle state, for its context.
    pub fn ring_start(ep: &Ep) -> (u64, bool) {
        let st = ep.st.lock();
        st.prod.skip_target(ep.ring.bus())
    }

    pub fn register_ep(&self, ep: &Arc<Ep>) {
        if let Some(s) = self.eps.lock().get_mut(ep.slot as usize) {
            s[ep.dci as usize] = Some(ep.clone());
        }
    }

    /// Removes every endpoint of `slot` from the interrupt handler's table and cancels what
    /// they have in flight (their waiters see `Gone` at once).
    pub fn unregister_slot(&self, slot: u8) -> Vec<Arc<Ep>> {
        let eps: Vec<Arc<Ep>> = {
            let mut t = self.eps.lock();
            match t.get_mut(slot as usize) {
                Some(s) => s.iter_mut().filter_map(|e| e.take()).collect(),
                None => Vec::new(),
            }
        };
        for ep in &eps {
            self.cancel(ep, XferError::Gone);
        }
        // Any interrupt handler that found one of them before has finished with it.
        drop(self.evt.lock());
        eps
    }

    pub fn unregister_ep(&self, slot: u8, dci: u8) {
        let ep = self
            .eps
            .lock()
            .get_mut(slot as usize)
            .and_then(|s| s[dci as usize].take());
        drop(self.evt.lock());
        drop(ep);
    }

    fn cancel(&self, ep: &Ep, e: XferError) {
        let mut st = ep.st.lock();
        st.gone = true;
        if let Some(p) = st.periodic.take() {
            (p.report)(p.ctx, Err(e));
        }
        if st.td.take().is_some() || st.result.is_none() {
            st.result = Some(Err(e));
        }
        ep.done.set();
    }

    /// The endpoint's state in the output device context.
    fn ep_state(&self, ep: &Ep) -> u32 {
        let entry = self.csz.entry_dwords() * 4;
        ep.out.read32(entry * ep.dci as usize) & 7
    }

    /// Stops what the endpoint has queued and points it past everything (thread context):
    /// Stop Endpoint if it runs, Reset Endpoint if it halted (its toggle back to DATA0), then
    /// Set TR Dequeue Pointer to the enqueue slot.
    pub fn reset_ring(&self, ep: &Ep) -> Result<(), XferError> {
        if self.is_dead() || ep.st.lock().gone {
            return Err(XferError::Gone);
        }
        if self.ep_state(ep) == EP_RUNNING {
            // Context State Error: it stopped or halted on its own meanwhile.
            self.command(Trb::stop_endpoint(ep.slot, ep.dci, false))?;
        }
        if self.ep_state(ep) == EP_HALTED {
            self.command_ok(Trb::reset_endpoint(ep.slot, ep.dci, false), ep.slot)?;
        }
        let (deq, cycle) = ep.st.lock().prod.skip_target(ep.ring.bus());
        self.command_ok(
            Trb::set_tr_dequeue(ep.slot, ep.dci, deq, cycle, 0, 0),
            ep.slot,
        )?;
        let mut st = ep.st.lock();
        st.prod.discard_all();
        if st.td.take().is_some() && st.result.is_none() {
            st.result = Some(Err(XferError::Timeout));
        }
        Ok(())
    }

    /// After a drop-and-add of the endpoint (Configure Endpoint) at its skip target: the ring
    /// is empty again.
    pub fn ring_reset_done(ep: &Ep) {
        let mut st = ep.st.lock();
        st.prod.discard_all();
        st.td = None;
    }

    pub fn ring_skip_target(ep: &Ep) -> (u64, bool) {
        Self::ring_start(ep)
    }

    pub fn ep_running(&self, ep: &Ep) -> bool {
        self.ep_state(ep) == EP_RUNNING
    }

    pub fn ep_halted(&self, ep: &Ep) -> bool {
        self.ep_state(ep) == EP_HALTED
    }

    /// Queues `trbs` as the endpoint's TD and waits for it (thread context; the caller holds
    /// `ep.xfer`). `data` is the TRB that carries the data and its length.
    fn run_td(
        &self,
        ep: &Ep,
        trbs: &[Trb],
        data: Option<(usize, u32)>,
        timeout: Duration,
    ) -> Result<usize, XferError> {
        if self.is_dead() {
            return Err(XferError::Gone);
        }
        ep.done.reset();
        {
            let mut st = ep.st.lock();
            if st.gone {
                return Err(XferError::Gone);
            }
            if st.td.is_some() || st.periodic.is_some() {
                return Err(XferError::Invalid);
            }
            let ring = ep.ring;
            let Some(idx) = push_td(&ring, &mut st.prod, trbs) else {
                warn!("xhci: slot {} endpoint {}: ring full", ep.slot, ep.dci);
                return Err(XferError::NoResources);
            };
            st.td = Some(Td {
                idx,
                n: trbs.len(),
                data,
                short: None,
            });
            st.result = None;
        }
        self.doorbell(ep.slot, regs::doorbell_endpoint(ep.dci, 0));
        let finished = ep.done.wait_timeout(timeout);
        let mut r = ep.st.lock().result.take();
        if r.is_none() && !finished {
            debug!(
                "xhci: slot {} endpoint {}: timeout, stopping it",
                ep.slot, ep.dci
            );
            if self.reset_ring(ep).is_err() && !self.is_dead() && !ep.st.lock().gone {
                warn!(
                    "xhci: slot {} endpoint {}: cannot stop a timed-out transfer",
                    ep.slot, ep.dci
                );
            }
            let late = ep.st.lock().result.take();
            r = match late {
                // It completed while we gave up: keep what it moved.
                Some(Ok(n)) => Some(Ok(n)),
                _ => Some(Err(XferError::Timeout)),
            };
        }
        let r = r.unwrap_or(Err(XferError::Timeout));
        if let Err(e @ (XferError::Stall | XferError::Transaction(_))) = r
            && self.ep_halted(ep)
        {
            // The endpoint halted: reset it (sequence back to 0) and skip the failed TD, so
            // the next transfer runs; a bulk endpoint's device side is the class driver's
            // `clear_halt`.
            if let Err(re) = self.reset_ring(ep) {
                debug!("xhci: slot {} endpoint {}: reset after {:?}: {:?}", ep.slot, ep.dci, e, re);
            }
        }
        r
    }

    /// One control transfer on endpoint 0 (thread context).
    pub fn control(
        &self,
        ep: &Ep,
        setup: vibe_usb::setup::Setup,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        let len = (setup.length as usize).min(data.len());
        if setup.length > 0 && len == 0 {
            return Err(XferError::Invalid);
        }
        let mut buf = ep.xfer.lock();
        let b = self.bounce(&mut buf, len)?;
        let dir_in = setup.is_in();
        if dir_in {
            self.pool.for_device_write(b.va(), len);
        } else {
            b.fill(&data[..len]);
            self.pool.to_device(b.va(), len);
        }
        let mut trbs = [Trb::default(); 3];
        let mut n = 0;
        trbs[n] = Trb::setup_stage(&setup, 0, 0);
        n += 1;
        let mut dk = None;
        if len > 0 {
            let isp = if dir_in { flag::ISP } else { 0 };
            trbs[n] = Trb::data_stage(b.bus(), len as u32, 0, dir_in, 0, isp);
            dk = Some((n, len as u32));
            n += 1;
        }
        let status_in = len == 0 || !dir_in;
        trbs[n] = Trb::status_stage(status_in, 0, flag::IOC);
        n += 1;
        let r = self.run_td(ep, &trbs[..n], dk, timeout);
        match r {
            Ok(got) => {
                let got = got.min(len);
                if dir_in {
                    self.pool.for_device_write(b.va(), got);
                    b.copy_out(&mut data[..got]);
                }
                Ok(got)
            }
            Err(e) => {
                if matches!(e, XferError::Timeout | XferError::Gone) && self.ep_running(ep) {
                    // The controller may still be using the buffer: never reuse it.
                    core::mem::forget(buf.take());
                }
                Err(e)
            }
        }
    }

    /// One bulk or interrupt transfer (thread context).
    pub fn normal(&self, ep: &Ep, data: &mut [u8], timeout: Duration) -> Result<usize, XferError> {
        let len = data.len();
        if len > mem::BIG {
            return Err(XferError::TooLong);
        }
        let mut buf = ep.xfer.lock();
        let b = self.bounce(&mut buf, len)?;
        if ep.dir_in {
            self.pool.for_device_write(b.va(), len);
        } else {
            b.fill(data);
            self.pool.to_device(b.va(), len);
        }
        let isp = if ep.dir_in { flag::ISP } else { 0 };
        let t = Trb::normal(b.bus(), len as u32, 0, 0, flag::IOC | isp);
        let r = self.run_td(ep, &[t], Some((0, len as u32)), timeout);
        match r {
            Ok(got) => {
                let got = got.min(len);
                if ep.dir_in {
                    self.pool.for_device_write(b.va(), got);
                    b.copy_out(&mut data[..got]);
                }
                Ok(got)
            }
            Err(e) => {
                if matches!(e, XferError::Timeout | XferError::Gone) && self.ep_running(ep) {
                    core::mem::forget(buf.take());
                }
                Err(e)
            }
        }
    }

    /// The endpoint's bounce buffer, at least `len` bytes (one page, else 64 KiB).
    fn bounce<'a>(
        &self,
        slot: &'a mut Option<Bounce>,
        len: usize,
    ) -> Result<&'a Bounce, XferError> {
        if len > mem::BIG {
            return Err(XferError::TooLong);
        }
        if slot.as_ref().is_none_or(|b| b.cap() < len) {
            let order = if len <= crate::mm::PAGE_SIZE { 0 } else { mem::BIG_ORDER };
            *slot = None;
            *slot = Some(Bounce::new(&self.pool, order).ok_or(XferError::NoResources)?);
        }
        Ok(slot.as_ref().unwrap())
    }

    /// Starts polling an interrupt-IN endpoint: one TD of one max packet at a time, queued
    /// again from the interrupt handler after each report.
    pub fn start_periodic(&self, ep: &Ep, report: ReportFn, ctx: usize) -> Result<(), XferError> {
        if self.is_dead() {
            return Err(XferError::Gone);
        }
        let len = (ep.max_packet as u32).clamp(1, crate::mm::PAGE_SIZE as u32);
        let have = ep.st.lock().pbuf.is_some();
        let fresh = if have {
            None
        } else {
            Some(Bounce::new(&self.pool, 0).ok_or(XferError::NoResources)?)
        };
        {
            let mut st = ep.st.lock();
            if st.gone {
                return Err(XferError::Gone);
            }
            if st.periodic.is_some() || st.td.is_some() {
                return Err(XferError::Invalid);
            }
            if st.pbuf.is_none() {
                st.pbuf = fresh;
            }
            st.periodic = Some(Periodic { report, ctx, len });
            self.queue_poll(ep, &mut st)?;
        }
        self.doorbell(ep.slot, regs::doorbell_endpoint(ep.dci, 0));
        Ok(())
    }

    /// Queues the next poll of a periodic endpoint (its state locked); the caller rings.
    fn queue_poll(&self, ep: &Ep, st: &mut EpState) -> Result<(), XferError> {
        let (Some(p), Some(b)) = (st.periodic.as_ref(), st.pbuf.as_ref()) else {
            return Err(XferError::Invalid);
        };
        let len = p.len;
        self.pool.for_device_write(b.va(), len as usize);
        let t = Trb::normal(b.bus(), len, 0, 0, flag::IOC | flag::ISP);
        let ring = ep.ring;
        let Some(idx) = push_td(&ring, &mut st.prod, &[t]) else {
            st.periodic = None;
            return Err(XferError::NoResources);
        };
        st.td = Some(Td {
            idx,
            n: 1,
            data: Some((0, len)),
            short: None,
        });
        Ok(())
    }

    /// Stops polling: once this returns the callback is not running and never called again.
    pub fn stop_periodic(&self, ep: &Ep) {
        let busy = {
            let mut st = ep.st.lock();
            st.periodic = None;
            st.td.is_some() && !st.gone
        };
        // The callback runs with the endpoint locked: it has returned by now.
        if busy && let Err(e) = self.reset_ring(ep) {
            debug!("xhci: slot {} endpoint {}: stop polling: {:?}", ep.slot, ep.dci, e);
        }
    }

    /// A Transfer Event (interrupt context).
    fn on_transfer(&self, slot: u8, dci: u8, pointer: u64, residual: u32, code: CompletionCode) {
        let ep = self
            .eps
            .lock()
            .get(slot as usize)
            .and_then(|s| s.get(dci as usize).cloned().flatten());
        let Some(ep) = ep else {
            debug!(
                "xhci: transfer event for slot {} endpoint {} that has none ({})",
                slot,
                dci,
                code.name()
            );
            return;
        };
        let mut st = ep.st.lock();
        let base = ep.ring.bus();
        let (Some(idx), Some(td)) = (st.prod.index_of(base, pointer), st.td) else {
            debug!(
                "xhci: slot {} endpoint {}: stale event ({})",
                slot,
                dci,
                code.name()
            );
            return;
        };
        let Some(k) = td.idx[..td.n].iter().position(|&i| i == idx) else {
            debug!(
                "xhci: slot {} endpoint {}: event outside the TD in flight ({})",
                slot,
                dci,
                code.name()
            );
            return;
        };
        let last = k + 1 == td.n;
        let res = if code.is_ok() {
            match td.data {
                Some((d, len)) if d == k => {
                    let got = len.saturating_sub(residual);
                    if !last {
                        // A short Data stage: the Status stage still runs.
                        if let Some(t) = st.td.as_mut() {
                            t.short = Some(got);
                        }
                        return;
                    }
                    Ok(got as usize)
                }
                Some((_, len)) if last => Ok(td.short.unwrap_or(len) as usize),
                None if last => Ok(0),
                // Success on a TRB without IOC: not expected, nothing to do.
                _ => return,
            }
        } else {
            if !matches!(code.action(), Action::Stopped) {
                debug!(
                    "xhci: slot {} endpoint {}: {} (residual {})",
                    slot,
                    dci,
                    code.name(),
                    residual
                );
            }
            Err(xfer_error(code))
        };
        if res.is_ok() {
            st.prod.retire(td.idx[td.n - 1]);
        }
        st.td = None;
        if st.periodic.is_some() {
            match res {
                Ok(n) => {
                    if let (Some(p), Some(b)) = (st.periodic.as_ref(), st.pbuf.as_ref()) {
                        self.pool.for_device_write(b.va(), n);
                        (p.report)(p.ctx, Ok(b.bytes(n.min(64))));
                    }
                    if self.queue_poll(&ep, &mut st).is_ok() {
                        self.doorbell(slot, regs::doorbell_endpoint(dci, 0));
                    }
                }
                Err(e) => {
                    if let Some(p) = st.periodic.take() {
                        (p.report)(p.ctx, Err(e));
                    }
                }
            }
        } else {
            st.result = Some(res);
            ep.done.set();
        }
    }
}

/// A command's name for the log.
pub fn cmd_name(t: u8) -> &'static str {
    match t {
        ty::ENABLE_SLOT => "Enable Slot",
        ty::DISABLE_SLOT => "Disable Slot",
        ty::ADDRESS_DEVICE => "Address Device",
        ty::CONFIGURE_ENDPOINT => "Configure Endpoint",
        ty::EVALUATE_CONTEXT => "Evaluate Context",
        ty::RESET_ENDPOINT => "Reset Endpoint",
        ty::STOP_ENDPOINT => "Stop Endpoint",
        ty::SET_TR_DEQUEUE => "Set TR Dequeue Pointer",
        ty::RESET_DEVICE => "Reset Device",
        ty::NOOP_COMMAND => "No Op",
        _ => "command",
    }
}

/// PORTSC in words, for the log (no allocation: interrupt context).
struct Describe(u32);

impl core::fmt::Display for Describe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = PortSc(self.0);
        if !s.powered() {
            f.write_str(" power-off")?;
        }
        if s.connected() {
            f.write_str(" connected")?;
        }
        if s.enabled() {
            f.write_str(" enabled")?;
        }
        if s.resetting() {
            f.write_str(" resetting")?;
        }
        if s.over_current() {
            f.write_str(" over-current")?;
        }
        if s.connected() {
            write!(f, " speed-id {}", s.speed().0)?;
        }
        match s.link_state() {
            Some(l) => write!(f, " link {:?}", l)?,
            None => write!(f, " link {}", s.link_state_raw())?,
        }
        let c = s.changes();
        if c != 0 {
            f.write_str(" changes:")?;
            for (bit, name) in [
                (port::CSC, " connect"),
                (port::PEC, " enable"),
                (port::WRC, " warm-reset"),
                (port::OCC, " over-current"),
                (port::PRC, " reset"),
                (port::PLC, " link"),
                (port::CEC, " config-error"),
            ] {
                if c & bit != 0 {
                    f.write_str(name)?;
                }
            }
        }
        Ok(())
    }
}

fn describe(sc: u32) -> Describe {
    Describe(sc)
}
