//! Synopsys DesignWare USB 2.0 OTG controller (DWC2) in host mode, as on the Raspberry Pi
//! (`brcm,bcm2835-usb`): one root port, host channels in internal-DMA mode.
//!
//! Every transfer runs on a *channel*: the driver programs the target (device, endpoint, type,
//! packet size, split route), the size and the data PID, points the channel's DMA at a buffer and
//! enables it; the channel halts when it is done or something went wrong, and raises the one
//! interrupt the driver unmasks (`ChHltd`, plus `AHBErr`); `HCINT` then says why.
//!
//! * Control and bulk: the controller retries NAKs by itself in DMA mode, so a halt is a result.
//!   One synchronous transfer per channel ([`Dwc2::transfer`]); the caller sleeps until the halt.
//! * Interrupt endpoints ([`Dwc2::start_interrupt_in`]): a NAK *halts* the channel. The driver
//!   re-enables it after the endpoint's interval with a one-shot kernel timer, so an idle device
//!   costs one wakeup per interval (the hardware has no periodic NAK retry; Linux's dwc2 pays the
//!   same). Data is handed to the pipe's callback in interrupt context, then polling resumes.
//! * Split transactions (full/low-speed devices behind a high-speed hub, i.e. everything on a real
//!   Pi 3, whose ports sit behind the LAN9514): a start split, then complete splits until the
//!   hub's transaction translator has the answer (`NYET` = not yet). QEMU emulates no split:
//!   that path only runs on hardware.
//!
//! Buffers: one page per channel, handed to the controller by bus address (`dma-ranges`). The
//! controller does not snoop the ARM caches: OUT data is cleaned to the point of coherency,
//! IN buffers are cleaned and invalidated before the transfer and invalidated again after.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use crate::arch::cpu;
use crate::drivers::virtio::dma::DmaBuf;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Event, Once, SpinLock};
use crate::time::Instant;
use crate::time::timer::{self, TimerAction};
use crate::{info, sched, warn};
use vibe_usb::desc::Speed;

// Global registers.
const GAHBCFG: usize = 0x008;
const GUSBCFG: usize = 0x00c;
const GRSTCTL: usize = 0x010;
const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GRXFSIZ: usize = 0x024;
const GNPTXFSIZ: usize = 0x028;
const GSNPSID: usize = 0x040;
const GHWCFG2: usize = 0x048;
const HPTXFSIZ: usize = 0x100;
// Host registers.
const HCFG: usize = 0x400;
const HFNUM: usize = 0x408;
const HAINT: usize = 0x414;
const HAINTMSK: usize = 0x418;
const HPRT: usize = 0x440;
const PCGCCTL: usize = 0xe00;
// Channel n registers: base + 0x20 * n.
const HCCHAR: usize = 0x500;
const HCSPLT: usize = 0x504;
const HCINT: usize = 0x508;
const HCINTMSK: usize = 0x50c;
const HCTSIZ: usize = 0x510;
const HCDMA: usize = 0x514;

const GAHBCFG_GLBL_INTR_EN: u32 = 1 << 0;
/// The AHB burst setting Linux's dwc2 uses on the BCM2835 family (`dwc2_set_bcm_params`:
/// ahbcfg 0x10). With INCR4 bursts the Pi 3's controller deadlocked under mixed load (a USB
/// stick read while Ethernet uploads and the VideoCore decodes): its DMA master never went
/// idle, every channel halt hung, and USB (Ethernet, storage, keyboard) stopped for good.
const GAHBCFG_HBSTLEN_BCM: u32 = 0x10;
const GAHBCFG_DMA_EN: u32 = 1 << 5;
const GUSBCFG_FORCE_HOST: u32 = 1 << 29;
const GUSBCFG_FORCE_DEVICE: u32 = 1 << 30;
const GRSTCTL_CSFTRST: u32 = 1 << 0;
const GRSTCTL_RXFFLSH: u32 = 1 << 4;
const GRSTCTL_TXFFLSH: u32 = 1 << 5;
const GRSTCTL_TXFNUM_ALL: u32 = 0x10 << 6;
const GRSTCTL_AHBIDLE: u32 = 1 << 31;
const GINT_PRTINT: u32 = 1 << 24;
const GINT_HCHINT: u32 = 1 << 25;
const GINT_DISCONN: u32 = 1 << 29;
/// GINTSTS.CurMod: the core is in host mode (host registers are live only then).
const GINT_CURMOD_HOST: u32 = 1 << 0;

const HPRT_CONN_STS: u32 = 1 << 0;
const HPRT_CONN_DET: u32 = 1 << 1;
const HPRT_ENA: u32 = 1 << 2;
const HPRT_ENA_CHG: u32 = 1 << 3;
const HPRT_OVRCUR_CHG: u32 = 1 << 5;
const HPRT_RST: u32 = 1 << 8;
const HPRT_PWR: u32 = 1 << 12;
/// Write-1-to-clear bits: never write them back by accident (writing ENA disables the port).
const HPRT_W1C: u32 = HPRT_CONN_DET | HPRT_ENA | HPRT_ENA_CHG | HPRT_OVRCUR_CHG;

const HCCHAR_EPDIR_IN: u32 = 1 << 15;
const HCCHAR_LSPD: u32 = 1 << 17;
const HCCHAR_MC_1: u32 = 1 << 20;
const HCCHAR_ODDFRM: u32 = 1 << 29;
const HCCHAR_CHDIS: u32 = 1 << 30;
const HCCHAR_CHENA: u32 = 1 << 31;
const HCSPLT_COMPSPLT: u32 = 1 << 16;
const HCSPLT_XACTPOS_ALL: u32 = 3 << 14;
const HCSPLT_SPLTENA: u32 = 1 << 31;
const HCINT_XFERCOMPL: u32 = 1 << 0;
const HCINT_CHHLTD: u32 = 1 << 1;
const HCINT_AHBERR: u32 = 1 << 2;
const HCINT_STALL: u32 = 1 << 3;
const HCINT_NAK: u32 = 1 << 4;
const HCINT_ACK: u32 = 1 << 5;
const HCINT_NYET: u32 = 1 << 6;
const HCINT_XACTERR: u32 = 1 << 7;
const HCINT_BBLERR: u32 = 1 << 8;
const HCINT_FRMOVRUN: u32 = 1 << 9;
const HCINT_DATATGLERR: u32 = 1 << 10;
const HCTSIZ_PKTCNT_SHIFT: u32 = 19;
const HCTSIZ_PID_SHIFT: u32 = 29;
const HCTSIZ_XFERSIZE_MASK: u32 = (1 << 19) - 1;

/// The controller, once set up (one per machine). Timer callbacks find it here.
pub static HC: Once<&'static Dwc2> = Once::new();

/// Channels the driver manages at most (the Pi's controller has 8).
pub const MAX_CHANNELS: usize = 16;
/// Largest single transfer: one page per channel.
pub const MAX_XFER: usize = 4096;
/// How long a transfer waits for a free channel.
const CLAIM_WAIT: Duration = Duration::from_secs(1);
/// Transaction errors retried before a transfer fails.
const XACT_RETRIES: u8 = 3;
/// Complete splits retried on NYET before starting the split over.
const NYET_RETRIES: u16 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpType {
    Control = 0,
    Bulk = 2,
    Interrupt = 3,
}

/// Data PID of a transfer's first packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pid {
    Data0 = 0,
    Data1 = 2,
    Setup = 3,
}

impl Pid {
    /// The PID after `packets` packets of a DATA0/DATA1 sequence.
    pub fn after(self, packets: usize) -> Pid {
        match (self, packets % 2 == 1) {
            (Pid::Data0, true) => Pid::Data1,
            (Pid::Data1, true) | (Pid::Setup, true) => Pid::Data0,
            (p, false) => p,
        }
    }
}

/// What the next kick of `job` moves: (bytes, packets), from `job.done` on. A split transfer
/// moves one packet per kick.
fn span(job: &Job) -> (usize, usize) {
    let mps = job.target.max_packet.max(1) as usize;
    let rem = job.len.saturating_sub(job.done);
    if job.split != Split::None {
        (rem.min(mps), 1)
    } else {
        (rem, rem.div_ceil(mps).max(1))
    }
}

/// Where a transfer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub addr: u8,
    pub ep: u8,
    pub ep_type: EpType,
    pub max_packet: u16,
    pub speed: Speed,
    /// Transaction translator: (high-speed hub address, port) for a full/low-speed device
    /// behind a high-speed hub.
    pub tt: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XferError {
    Stall,
    /// Transaction errors past the retries (CRC, timeout, bit stuffing), babble, toggle errors.
    Transaction(u32),
    /// The controller could not reach memory.
    Bus,
    Timeout,
    NoChannel,
    TooLong,
    /// The port went away (or the channel was stopped).
    Gone,
}

/// Called in interrupt context with each interrupt-IN report (or with the error that ended the
/// pipe; the pipe is stopped then).
pub type ReportFn = fn(ctx: usize, data: Result<&[u8], XferError>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Split {
    None,
    Start,
    Complete(u16),
}

#[derive(Clone, Copy)]
enum Mode {
    /// A thread waits on the channel's `done`.
    Sync,
    Periodic {
        report: ReportFn,
        ctx: usize,
        interval_ms: u32,
    },
}

#[derive(Clone, Copy)]
struct Job {
    target: Target,
    dir_in: bool,
    /// The data PID of the next packet.
    pid: Pid,
    len: usize,
    /// Bytes moved by earlier kicks of this transfer (a transaction error halts the channel
    /// mid-transfer: the next kick resumes after them, never from the start).
    done: usize,
    split: Split,
    xact_errors: u8,
    mode: Mode,
    result: Option<Result<usize, XferError>>,
    stopped: bool,
    /// Unique per job: a poll timer armed for an earlier job on this channel finds a different
    /// serial and does nothing.
    serial: usize,
}

static SERIAL: AtomicUsize = AtomicUsize::new(1);

struct Channel {
    job: SpinLock<Option<Job>>,
    done: Event,
    buf: DmaBuf,
}

pub struct Dwc2 {
    regs: MmioRegion,
    channels: alloc::vec::Vec<Channel>,
    /// Bus address = physical address + this.
    dma_delta: u64,
    /// Notified on root-port changes (connect, disconnect, enable change).
    port_changed: fn(),
    running: AtomicBool,
    /// Set whenever a channel becomes free: a transfer that found none waits on it.
    freed: Event,
}

/// Physical register window, `dma_delta`, and the callback for root-port changes.
pub struct Config {
    pub regs: MmioRegion,
    pub dma_delta: u64,
    pub port_changed: fn(),
}

impl Dwc2 {
    /// Resets the core into host mode, sizes the FIFOs, powers the root port and enables the
    /// interrupts. Thread context (it sleeps through the resets).
    pub fn new(cfg: Config) -> Result<Dwc2, &'static str> {
        let r = &cfg.regs;
        let id = r.read32(GSNPSID);
        if id >> 16 != 0x4f54 {
            return Err("not a DWC2 (GSNPSID)");
        }
        let n = (((r.read32(GHWCFG2) >> 14) & 0xf) + 1) as usize;
        let n = n.min(MAX_CHANNELS);
        let mut channels = alloc::vec::Vec::with_capacity(n);
        for _ in 0..n {
            channels.push(Channel {
                job: SpinLock::new(None),
                done: Event::new(),
                buf: DmaBuf::new(MAX_XFER).ok_or("no memory for DMA buffers")?,
            });
        }
        let hc = Dwc2 {
            regs: cfg.regs,
            channels,
            dma_delta: cfg.dma_delta,
            port_changed: cfg.port_changed,
            running: AtomicBool::new(false),
            freed: Event::new(),
        };
        hc.reset_core()?;
        info!(
            "usb: DWC2 {:x}.{:03x}, {} host channels",
            (id >> 12) & 0xf,
            id & 0xfff,
            n
        );
        Ok(hc)
    }

    fn wait_reg(&self, reg: usize, mask: u32, set: bool, ms: u32) -> bool {
        // Init-time handshakes with the core: bounded, sleeping between looks.
        for _ in 0..ms {
            if (self.regs.read32(reg) & mask != 0) == set {
                return true;
            }
            sched::sleep(Duration::from_millis(1));
        }
        (self.regs.read32(reg) & mask != 0) == set
    }

    fn reset_core(&self) -> Result<(), &'static str> {
        let r = &self.regs;
        r.write32(GAHBCFG, 0);
        r.write32(GINTMSK, 0);
        if !self.wait_reg(GRSTCTL, GRSTCTL_AHBIDLE, true, 100) {
            return Err("AHB master never idle");
        }
        r.write32(GRSTCTL, GRSTCTL_CSFTRST);
        if !self.wait_reg(GRSTCTL, GRSTCTL_CSFTRST, false, 100) {
            return Err("core soft reset did not finish");
        }
        sched::sleep(Duration::from_millis(20));
        // Host mode; the PHY settings are the firmware's (UTMI+ on the Pi): left alone.
        let u = r.read32(GUSBCFG);
        r.write32(GUSBCFG, (u & !GUSBCFG_FORCE_DEVICE) | GUSBCFG_FORCE_HOST);
        // Host registers written before the core has switched are lost (seen on a Pi 3: HCFG
        // and HAINTMSK kept their old values), so wait for CurMod, then give it a little more.
        if !self.wait_reg(GINTSTS, GINT_CURMOD_HOST, true, 200) {
            return Err("the core did not enter host mode");
        }
        sched::sleep(Duration::from_millis(25));
        r.write32(PCGCCTL, 0);
        // High-speed PHY clock for FS/LS too (FSLSPclkSel = 0), high speed allowed.
        r.write32(HCFG, r.read32(HCFG) & !0x7);
        // FIFOs in words, as Linux sizes them on the BCM2835 (4080 words in all).
        r.write32(GRXFSIZ, 774);
        r.write32(GNPTXFSIZ, (256 << 16) | 774);
        r.write32(HPTXFSIZ, (512 << 16) | (774 + 256));
        r.write32(GRSTCTL, GRSTCTL_TXFFLSH | GRSTCTL_TXFNUM_ALL);
        self.wait_reg(GRSTCTL, GRSTCTL_TXFFLSH, false, 10);
        r.write32(GRSTCTL, GRSTCTL_RXFFLSH);
        self.wait_reg(GRSTCTL, GRSTCTL_RXFFLSH, false, 10);
        for c in 0..self.channels.len() {
            r.write32(HCINTMSK + 0x20 * c, HCINT_CHHLTD | HCINT_AHBERR);
            r.write32(HCINT + 0x20 * c, !0);
        }
        r.write32(HAINTMSK, (1 << self.channels.len()) - 1);
        r.write32(GINTSTS, !0);
        r.write32(GINTMSK, GINT_PRTINT | GINT_HCHINT | GINT_DISCONN);
        r.write32(GAHBCFG, GAHBCFG_DMA_EN | GAHBCFG_HBSTLEN_BCM);
        self.hprt_write(HPRT_PWR, 0);
        Ok(())
    }

    /// Interrupts on: call once the IRQ handler is registered.
    pub fn start(&self) {
        self.running.store(true, Ordering::Release);
        let a = self.regs.read32(GAHBCFG);
        self.regs.write32(GAHBCFG, a | GAHBCFG_GLBL_INTR_EN);
        // A device present from power-on raised no interrupt we saw.
        (self.port_changed)();
    }

    /// Sets `set` and clears `clear` in HPRT without touching its write-1-to-clear bits.
    fn hprt_write(&self, set: u32, clear: u32) {
        let v = self.regs.read32(HPRT) & !HPRT_W1C;
        self.regs.write32(HPRT, (v | set) & !clear);
    }

    /// Root port: (connected, enabled, speed).
    pub fn port_status(&self) -> (bool, bool, Speed) {
        let v = self.regs.read32(HPRT);
        let speed = match (v >> 17) & 3 {
            0 => Speed::High,
            2 => Speed::Low,
            _ => Speed::Full,
        };
        (v & HPRT_CONN_STS != 0, v & HPRT_ENA != 0, speed)
    }

    /// Resets the root port (USB 2.0: at least 50 ms for a root port), then lets it recover.
    pub fn port_reset(&self) {
        self.hprt_write(HPRT_RST | HPRT_PWR, 0);
        sched::sleep(Duration::from_millis(60));
        self.hprt_write(0, HPRT_RST);
        sched::sleep(Duration::from_millis(20));
    }

    /// The interrupt handler (registered by the caller with this controller as context).
    pub fn irq(&self) {
        let r = &self.regs;
        let sts = r.read32(GINTSTS) & r.read32(GINTMSK);
        if sts & GINT_PRTINT != 0 {
            // Acknowledge the change bits; the port is looked at in thread context.
            let v = r.read32(HPRT);
            r.write32(
                HPRT,
                (v & !HPRT_W1C) | (v & (HPRT_CONN_DET | HPRT_ENA_CHG | HPRT_OVRCUR_CHG)),
            );
            (self.port_changed)();
        }
        if sts & GINT_DISCONN != 0 {
            r.write32(GINTSTS, GINT_DISCONN);
            (self.port_changed)();
        }
        if sts & GINT_HCHINT != 0 {
            let mut haint = r.read32(HAINT) & ((1 << self.channels.len()) - 1);
            while haint != 0 {
                let c = haint.trailing_zeros() as usize;
                haint &= haint - 1;
                let hcint = r.read32(HCINT + 0x20 * c);
                r.write32(HCINT + 0x20 * c, hcint);
                self.channel_halted(c, hcint);
            }
        }
    }

    fn bus(&self, c: usize) -> u32 {
        (self.channels[c].buf.pa(0).as_usize() as u64 + self.dma_delta) as u32
    }

    /// Programs channel `c` for `job` (what is left of it: from `job.done`) and enables it.
    /// Under the channel's lock.
    fn kick(&self, c: usize, job: &Job) {
        let r = &self.regs;
        let base = 0x20 * c;
        let t = &job.target;
        let (len, pkts) = span(job);
        let off = job.done;
        let buf = &self.channels[c].buf;
        if job.dir_in {
            cpu::dcache_clean_inval_poc(buf.va(off), len.max(1));
        } else {
            cpu::dcache_clean_poc(buf.va(off), len.max(1));
        }
        let splt = match (job.split, t.tt) {
            (Split::None, _) | (_, None) => 0,
            (s, Some((hub, port))) => {
                HCSPLT_SPLTENA
                    | HCSPLT_XACTPOS_ALL
                    | (hub as u32 & 0x7f) << 7
                    | (port as u32 & 0x7f)
                    | if matches!(s, Split::Complete(_)) {
                        HCSPLT_COMPSPLT
                    } else {
                        0
                    }
            }
        };
        r.write32(HCSPLT + base, splt);
        r.write32(
            HCTSIZ + base,
            (len as u32 & HCTSIZ_XFERSIZE_MASK)
                | (pkts as u32) << HCTSIZ_PKTCNT_SHIFT
                | (job.pid as u32) << HCTSIZ_PID_SHIFT,
        );
        r.write32(HCDMA + base, self.bus(c) + off as u32);
        // This channel's interrupts on, every time (cheap, and immune to a mask lost earlier).
        r.write32(HCINT + base, !0);
        r.write32(HCINTMSK + base, HCINT_CHHLTD | HCINT_AHBERR);
        r.write32(HAINTMSK, r.read32(HAINTMSK) | 1 << c);
        let mut ch = (t.max_packet as u32 & 0x7ff)
            | (t.ep as u32 & 0xf) << 11
            | (t.ep_type as u32) << 18
            | HCCHAR_MC_1
            | (t.addr as u32 & 0x7f) << 22;
        if job.dir_in {
            ch |= HCCHAR_EPDIR_IN;
        }
        if t.speed == Speed::Low {
            ch |= HCCHAR_LSPD;
        }
        if t.ep_type == EpType::Interrupt && r.read32(HFNUM) & 1 == 0 {
            // Periodic transfers run in the frame whose parity matches: the next one.
            ch |= HCCHAR_ODDFRM;
        }
        r.write32(HCCHAR + base, ch | HCCHAR_CHENA);
    }

    /// A channel halted with `hcint`: decide what happened. Interrupt context.
    fn channel_halted(&self, c: usize, hcint: u32) {
        let ch = &self.channels[c];
        let mut g = ch.job.lock();
        let Some(job) = g.as_mut() else { return };
        if job.stopped {
            *g = None;
            self.freed.set();
            return;
        }
        let r = &self.regs;
        let base = 0x20 * c;
        let split = job.split != Split::None;
        let mut again = false;
        let mut later = false;
        let outcome: Option<Result<usize, XferError>> = if hcint & HCINT_AHBERR != 0 {
            Some(Err(XferError::Bus))
        } else if hcint & HCINT_STALL != 0 {
            Some(Err(XferError::Stall))
        } else if hcint & (HCINT_XACTERR | HCINT_BBLERR | HCINT_DATATGLERR | HCINT_FRMOVRUN) != 0 {
            if !split {
                // Packets before the error were delivered (the device has moved on, and so has
                // the data toggle): resume after them. Restarting from the start would put the
                // device's next packets at the buffer's start, with a stale toggle the device
                // takes as a resend: silently wrong data both ways (USB storage reads under
                // load; a USB Ethernet adapter losing its framing and stalling).
                let tsiz = r.read32(HCTSIZ + base);
                let (klen, kpkts) = span(job);
                let mps = job.target.max_packet.max(1) as usize;
                let moved = if job.dir_in {
                    klen.saturating_sub((tsiz & HCTSIZ_XFERSIZE_MASK) as usize)
                } else {
                    let left = ((tsiz >> HCTSIZ_PKTCNT_SHIFT) & 0x3ff) as usize;
                    (kpkts.saturating_sub(left) * mps).min(klen)
                };
                job.done = (job.done + moved).min(job.len);
                job.pid = match (tsiz >> HCTSIZ_PID_SHIFT) & 3 {
                    0 => Pid::Data0,
                    2 => Pid::Data1,
                    _ => job.pid,
                };
                if moved > 0 {
                    // Errors that keep the transfer moving are not the ones that end it.
                    job.xact_errors = 0;
                }
            }
            job.xact_errors += 1;
            if job.xact_errors > XACT_RETRIES {
                Some(Err(XferError::Transaction(hcint)))
            } else {
                if split {
                    job.split = Split::Start;
                }
                again = true;
                None
            }
        } else if split && job.split == Split::Start && hcint & HCINT_ACK != 0 {
            job.split = Split::Complete(0);
            again = true;
            None
        } else if let (true, Split::Complete(n)) = (hcint & HCINT_NYET != 0, job.split) {
            if n + 1 >= NYET_RETRIES {
                job.split = Split::Start;
            } else {
                job.split = Split::Complete(n + 1);
            }
            again = true;
            None
        } else if hcint & HCINT_NAK != 0 {
            job.xact_errors = 0;
            if split {
                job.split = Split::Start;
            }
            match job.mode {
                Mode::Periodic { .. } => later = true,
                // A split control/bulk NAK: try again (non-split ones never halt on NAK).
                Mode::Sync => again = true,
            }
            None
        } else if hcint & HCINT_XFERCOMPL != 0 {
            let left = (r.read32(HCTSIZ + base) & HCTSIZ_XFERSIZE_MASK) as usize;
            let (sent, _) = span(job);
            let now = if job.dir_in {
                sent.saturating_sub(left)
            } else {
                sent
            };
            Some(Ok(job.done + now))
        } else if hcint & HCINT_CHHLTD != 0 && !self.running.load(Ordering::Acquire) {
            Some(Err(XferError::Gone))
        } else {
            // Halted for no reason we know (e.g. the port went away): give up.
            Some(Err(XferError::Transaction(hcint)))
        };
        if again {
            let j = *job;
            self.kick(c, &j);
            return;
        }
        match (job.mode, outcome) {
            (Mode::Sync, Some(res)) => {
                job.result = Some(res);
                ch.done.set();
            }
            (
                Mode::Periodic {
                    report,
                    ctx,
                    interval_ms,
                },
                res,
            ) => {
                let delay = match res {
                    Some(Ok(n)) => {
                        let mps = job.target.max_packet.max(1) as usize;
                        job.pid = job.pid.after(n.div_ceil(mps).max(1));
                        job.xact_errors = 0;
                        job.done = 0;
                        cpu::dcache_clean_inval_poc(ch.buf.va(0), n.max(1));
                        // The buffer is ours until the channel is enabled again.
                        let mut tmp = [0u8; 64];
                        let n = n.min(tmp.len());
                        ch.buf.read_bytes(0, &mut tmp[..n]);
                        report(ctx, Ok(&tmp[..n]));
                        // Poll again at the device's interval: it reports changes only.
                        interval_ms
                    }
                    Some(Err(e)) => {
                        // The pipe is dead; its owner frees the channel with `stop` (freeing it
                        // here would let a stale handle stop someone else's transfer).
                        job.stopped = true;
                        report(ctx, Err(e));
                        return;
                    }
                    None => {
                        debug_assert!(later);
                        interval_ms
                    }
                };
                let serial = job.serial;
                drop(g);
                self.poll_later(c, serial, delay);
            }
            (Mode::Sync, None) => {}
        }
    }

    fn poll_later(&self, c: usize, serial: usize, ms: u32) {
        timer::add(
            Instant::now() + Duration::from_millis(ms.max(1) as u64),
            TimerAction::Call(poll_timer, serial << 4 | c),
        );
    }

    fn repoll(&self, c: usize, serial: usize) {
        let Some(ch) = self.channels.get(c) else {
            return;
        };
        let g = ch.job.lock();
        if let Some(job) = g.as_ref()
            && !job.stopped
            && job.serial == serial
            && self.regs.read32(HCCHAR + 0x20 * c) & HCCHAR_CHENA == 0
        {
            let j = *job;
            self.kick(c, &j);
        }
    }

    /// [`Dwc2::claim`], waiting up to [`CLAIM_WAIT`] for a channel (all eight can be busy for a
    /// moment: five pipes are always open on a Pi 3 with a keyboard and mouse) or for the
    /// endpoint's previous channel to halt. Thread context.
    fn claim_waiting(&self, job: Job) -> Result<usize, XferError> {
        let deadline = Instant::now() + CLAIM_WAIT;
        loop {
            self.freed.reset();
            if let Some(c) = self.claim(job) {
                return Ok(c);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(XferError::NoChannel);
            }
            self.freed.wait_timeout(deadline - now);
        }
    }

    /// A free channel for `job`; `None` if there is none, or if a channel still works on the
    /// same endpoint (one that timed out and has not halted yet): two channels on one endpoint
    /// at once confuse the controller and the device's data toggle.
    fn claim(&self, mut job: Job) -> Option<usize> {
        job.serial = SERIAL.fetch_add(1, Ordering::Relaxed) & (usize::MAX >> 4);
        let t = &job.target;
        let same = |o: &Job| {
            o.target.addr == t.addr
                && o.target.ep == t.ep
                && (t.ep_type == EpType::Control || o.dir_in == job.dir_in)
        };
        loop {
            let mut free = None;
            for (c, ch) in self.channels.iter().enumerate() {
                match ch.job.lock().as_ref() {
                    Some(o) if same(o) => return None,
                    Some(_) => {}
                    None => free = free.or(Some(c)),
                }
            }
            let c = free?;
            let mut g = self.channels[c].job.lock();
            if g.is_none() {
                *g = Some(job);
                return Some(c);
            }
            // Taken between the look and the claim (the Ethernet receive thread re-arms all
            // the time): look again now. Giving up here made the caller wait for the next
            // channel to be freed (up to a second when traffic is light: a stalled sender, TCP
            // retransmitting, uploads at half speed).
        }
    }

    /// One synchronous transfer: `data` is sent (OUT) or filled (IN, returns the length
    /// received). Thread context.
    pub fn transfer(
        &self,
        target: Target,
        dir_in: bool,
        pid: Pid,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        if !self.running.load(Ordering::Acquire) {
            return Err(XferError::Gone);
        }
        if data.len() > MAX_XFER {
            return Err(XferError::TooLong);
        }
        let split = target.tt.is_some() && target.speed != Speed::High;
        if split && data.len() > target.max_packet as usize {
            // One packet per split: send the transfer packet by packet.
            return self.transfer_by_packet(target, dir_in, pid, data, timeout);
        }
        let job = Job {
            target,
            dir_in,
            pid,
            len: data.len(),
            done: 0,
            split: if split { Split::Start } else { Split::None },
            xact_errors: 0,
            mode: Mode::Sync,
            result: None,
            stopped: false,
            serial: 0,
        };
        let c = self.claim_waiting(job)?;
        let ch = &self.channels[c];
        if !dir_in {
            ch.buf.write_bytes(0, data);
        }
        ch.done.reset();
        {
            let g = ch.job.lock();
            self.kick(c, g.as_ref().expect("claimed"));
        }
        let finished = ch.done.wait_timeout(timeout);
        let g = ch.job.lock();
        let res = if finished {
            g.as_ref()
                .and_then(|j| j.result)
                .unwrap_or(Err(XferError::Gone))
        } else {
            drop(g);
            self.stop(c);
            // The channel halts within a (micro)frame or so; until it does, its endpoint takes
            // no new transfer ([`Dwc2::claim`]).
            for _ in 0..20 {
                if self.channels[c].job.lock().is_none() {
                    break;
                }
                crate::sched::sleep(Duration::from_millis(1));
            }
            return Err(XferError::Timeout);
        };
        drop(g);
        // The data is copied out while the channel is still ours: freed first, another
        // transfer could claim it and write its own bytes into the buffer under the copy (an
        // Ethernet frame sent meanwhile landed in a USB stick's read: silently wrong files).
        if let Ok(n) = res
            && dir_in
        {
            cpu::dcache_clean_inval_poc(ch.buf.va(0), n.max(1));
            let n = n.min(data.len());
            ch.buf.read_bytes(0, &mut data[..n]);
        }
        *ch.job.lock() = None;
        self.freed.set();
        res
    }

    fn transfer_by_packet(
        &self,
        target: Target,
        dir_in: bool,
        mut pid: Pid,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, XferError> {
        let mps = target.max_packet.max(1) as usize;
        let mut off = 0;
        while off < data.len() {
            let want = mps.min(data.len() - off);
            let n = self.transfer(target, dir_in, pid, &mut data[off..off + want], timeout)?;
            pid = pid.after(1);
            off += n;
            if dir_in && n < want {
                break; // short packet: end of the transfer
            }
        }
        Ok(off)
    }

    /// Starts polling interrupt-IN endpoint `target` every `interval_ms`; each report goes to
    /// `report(ctx, ...)` in interrupt context. Returns the channel, for [`Dwc2::stop`].
    pub fn start_interrupt_in(
        &self,
        target: Target,
        interval_ms: u32,
        report: ReportFn,
        ctx: usize,
    ) -> Result<usize, XferError> {
        let split = target.tt.is_some() && target.speed != Speed::High;
        let job = Job {
            target,
            dir_in: true,
            pid: Pid::Data0,
            len: (target.max_packet as usize).min(64),
            done: 0,
            split: if split { Split::Start } else { Split::None },
            xact_errors: 0,
            mode: Mode::Periodic {
                report,
                ctx,
                interval_ms,
            },
            result: None,
            stopped: false,
            serial: 0,
        };
        let c = self.claim(job).ok_or(XferError::NoChannel)?;
        let g = self.channels[c].job.lock();
        self.kick(c, g.as_ref().expect("claimed"));
        Ok(c)
    }

    /// Stops a pipe started by [`Dwc2::start_interrupt_in`]: once this returns its callback is
    /// not called again (the channel frees itself when it halts).
    pub fn stop(&self, c: usize) {
        let ch = &self.channels[c];
        let mut g = ch.job.lock();
        if let Some(j) = g.as_mut() {
            j.stopped = true;
            let base = 0x20 * c;
            let v = self.regs.read32(HCCHAR + base);
            if v & HCCHAR_CHENA != 0 {
                self.regs
                    .write32(HCCHAR + base, v | HCCHAR_CHDIS | HCCHAR_CHENA);
            } else {
                // Not running (between polls): free it now; a pending repoll finds nothing.
                *g = None;
                self.freed.set();
            }
        }
    }
}

fn poll_timer(arg: usize) {
    if let Some(hc) = HC.get() {
        hc.repoll(arg & (MAX_CHANNELS - 1), arg >> 4);
    }
}

/// Warns once about a transfer error worth seeing in the log.
pub fn log_error(what: &str, e: XferError) {
    if e != XferError::Stall {
        warn!("usb: {}: {:?}", what, e);
    }
}
