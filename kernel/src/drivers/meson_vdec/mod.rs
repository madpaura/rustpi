//! The Amlogic SM1 hardware video decoder (VDEC_1, H.264) of the Banana Pi BPI-M5 / BPI-M2
//! Pro: the kernel half. The pure half is `vibe-vdec` (registers, firmware file, session state
//! machine, protocol, buffers, picture bookkeeping, stream generator and the decode check, all
//! host-tested against a simulated decoder); the facts are `docs/bpi-m5-display-video.md` Part B
//! and its section "The decoder on the board". This module is the glue: the device tree, the
//! register blocks, the two interrupts, memory from the media pool ([`crate::mm::media`]), the
//! canvas table ([`super::meson_canvas`]), the firmware from the system image, and the API a
//! kernel object will wrap ([`open`] -> [`Session`]).
//!
//! # Probe (late-init stage `meson-vdec`, after the file systems are mounted)
//!
//! An available `amlogic,sm1-vdec` node with its "dos" and "esparser" `reg`, its "vdec" and
//! "esparser" interrupts, its `amlogic,ao-sysctrl` block (the power bits), its "esparser" reset
//! line, plus the HHI clock block and the canvas table. Nothing else in the tree is needed: the
//! node has no `power-domains` (the driver switches the VDEC_1 bits itself, as Linux does), and
//! its `clocks` are the two gates of [`super::meson_clk`] and HHI_VDEC_CLK_CNTL. A G12A node
//! (other power bits) is refused with a message. Without such a node (QEMU, the Pi) the stage
//! does nothing and logs nothing.
//!
//! Then the media pool is reserved (64 MiB by default: 1080p H.264 with up to 7 reference
//! frames, B.4) and the interrupts registered. The decoder itself stays powered down, its clock
//! off, until a session opens; closing the session powers it down again.
//!
//! Boot option `vdec=`, comma-separated: `off` (no pool, no driver), `mem:N` (pool of N MiB),
//! `test` (the board check: [`bench`]), `trace` (log every protocol event).
//!
//! # Interrupts
//!
//! The mailbox (SPI 44, edge) is acknowledged in the handler (ASSIST_MBOX1_CLR_REG = 1) and
//! counted; the parser's (SPI 32, edge) status is read and written back, and a found start code
//! (the end of a packet) is noted. The session's thread reads the firmware's command itself
//! ([`vibe_vdec::session::Session::on_mailbox`]). The handlers touch the decoder's registers
//! only while it is powered ([`IrqState::live`], switched with its sleep bit).
//!
//! # Waits
//!
//! Interrupt driven with timeouts, with two bounded exceptions the hardware leaves no choice
//! about, both in thread context and sleeping between looks: the firmware's instruction-memory
//! DMA has no completion interrupt (its busy bit is read between 20 us sleeps, at most 10 ms),
//! and a full stream ring has no "room again" interrupt (a feed waiting for room looks at the
//! ring's level again after 10 ms without an interrupt).

pub mod bench;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use vibe_crypto::hash::{Hash, Sha256};
use vibe_fdt::{Fdt, Node};
use vibe_vdec::canvas::Entry;
use vibe_vdec::driver::{Decoder, Next};
use vibe_vdec::firmware;
use vibe_vdec::io::{Gate, Io, Irqs};
use vibe_vdec::regs::{self, Block, Reg};
use vibe_vdec::session::{Config, Error, Stats};

use super::meson_canvas;
use super::meson_clk;
use super::meson_dmc;
use super::meson_pwrc;
use super::meson_reset;
use crate::arch::cpu;
use crate::dtb::{self, IrqSpec};
use crate::mm::{self, PhysAddr, media, mmio::MmioRegion};
use crate::sync::{Mutex, Once, SpinLock, WaitQueue};
use crate::time::Instant;
use crate::{bootargs, debug, info, warn};

pub const COMPATIBLE: &str = "amlogic,sm1-vdec";
const COMPATIBLE_G12A: &str = "amlogic,g12a-vdec";
/// The media pool by default: 64 MiB, one buddy block.
pub const POOL_MIB: u64 = 64;

/// The `vdec=` boot option.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub off: bool,
    pub test: bool,
    pub trace: bool,
    pub mem_mib: Option<u64>,
}

impl Options {
    pub fn parse(v: Option<&str>) -> Result<Options, String> {
        let mut o = Options::default();
        for w in v.unwrap_or("").split(',').filter(|w| !w.is_empty()) {
            match w {
                "off" => o.off = true,
                "test" => o.test = true,
                "trace" => o.trace = true,
                _ => match w.strip_prefix("mem:").and_then(|n| n.parse::<u64>().ok()) {
                    Some(n) if (24..=1024).contains(&n) => o.mem_mib = Some(n),
                    _ => {
                        return Err(format!(
                            "vdec: unknown option \"{}\" (off, test, trace, mem:24..1024)",
                            w
                        ));
                    }
                },
            }
        }
        Ok(o)
    }
}

/// What the device tree says.
#[derive(Clone, Copy, Debug)]
pub struct Found {
    pub dos: (u64, u64),
    pub parser: (u64, u64),
    pub ao: (u64, u64),
    pub reset: meson_reset::Line,
    pub irq_vdec: IrqSpec,
    pub irq_parser: IrqSpec,
}

fn named(node: &Node<'_>, prop: &str, name: &str) -> Option<usize> {
    node.prop_strs(prop).position(|n| n == name)
}

/// The decoder's blocks, interrupts and reset line. `Ok(None)`: no decoder (silent).
pub fn find(fdt: &Fdt<'_>) -> Result<Option<Found>, String> {
    let Some(node) = fdt.find_available(COMPATIBLE).next() else {
        if fdt.find_available(COMPATIBLE_G12A).next().is_some() {
            return Err("a G12A decoder (other power bits than SM1's): not supported".into());
        }
        return Ok(None);
    };
    let reg = |name: &str, need: u32| -> Result<(u64, u64), String> {
        let i = named(&node, "reg-names", name).ok_or(format!("no \"{}\" reg", name))?;
        let r = fdt
            .translate_reg(&node)
            .nth(i)
            .ok_or(format!("\"{}\" reg not translatable", name))?;
        if r.1 < need as u64 {
            return Err(format!(
                "\"{}\" reg {:#x} bytes, {:#x} needed",
                name, r.1, need
            ));
        }
        Ok(r)
    };
    let dos = reg("dos", regs::DOS_SPAN)?;
    let parser = reg("esparser", regs::PARSER_SPAN)?;
    let ao = node
        .prop_u32("amlogic,ao-sysctrl")
        .and_then(|ph| fdt.find_phandle(ph))
        .and_then(|n| fdt.translate_reg(&n).next())
        .filter(|r| r.1 >= regs::AO_SPAN as u64)
        .ok_or("no usable amlogic,ao-sysctrl block")?;
    let reset = meson_reset::resolve(fdt, &node, Some("esparser"))
        .map_err(|e| format!("esparser reset: {:?}", e))?;
    let irq = |name: &str| -> Result<IrqSpec, String> {
        let i =
            named(&node, "interrupt-names", name).ok_or(format!("no \"{}\" interrupt", name))?;
        dtb::irq_spec(fdt, &node, i).ok_or(format!("\"{}\" interrupt unusable", name))
    };
    Ok(Some(Found {
        dos,
        parser,
        ao,
        reset,
        irq_vdec: irq("vdec")?,
        irq_parser: irq("esparser")?,
    }))
}

/// Shared with the interrupt handlers.
pub struct IrqState {
    dos: MmioRegion,
    parser: MmioRegion,
    /// A session holds the decoder powered: the handlers may touch its registers.
    live: AtomicBool,
    /// Held by a handler from its look at `live` to the end of its register accesses, and
    /// taken (empty) by [`IrqState::quiesce`] before the decoder is isolated or powered down:
    /// the handlers run on the boot CPU while the session's thread runs anywhere, so without it
    /// a handler that saw `live` set could still be writing when the power goes.
    gate: SpinLock<()>,
    parser_seen: AtomicBool,
    mailbox: AtomicU32,
    pub parser_irqs: AtomicU64,
    pub mailbox_irqs: AtomicU64,
    /// When the last mailbox interrupt was handled (trace).
    last_mailbox_ns: AtomicU64,
    wq: WaitQueue,
}

impl IrqState {
    /// After this returns, no handler touches the decoder's registers until `live` is set
    /// again: `live` is cleared, then the gate taken once, so a handler that saw it set has
    /// finished its accesses.
    fn quiesce(&self) {
        self.live.store(false, Ordering::Release);
        drop(self.gate.lock());
    }
}

fn on_mailbox(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the address of the `IrqState` leaked at probe (never freed).
    let s = unsafe { &*(ctx as *const IrqState) };
    s.mailbox_irqs.fetch_add(1, Ordering::Relaxed);
    s.last_mailbox_ns
        .store(Instant::now().as_nanos(), Ordering::Relaxed);
    {
        let _g = s.gate.lock_irqs_off();
        if !s.live.load(Ordering::Acquire) {
            return;
        }
        s.dos.write32(regs::ASSIST_MBOX1_CLR_REG.off as usize, 1);
    }
    s.mailbox.fetch_add(1, Ordering::AcqRel);
    s.wq.wake_all();
}

fn on_parser(_intid: u32, ctx: usize) {
    // SAFETY: as in `on_mailbox`.
    let s = unsafe { &*(ctx as *const IrqState) };
    s.parser_irqs.fetch_add(1, Ordering::Relaxed);
    let st = {
        let _g = s.gate.lock_irqs_off();
        if !s.live.load(Ordering::Acquire) {
            return;
        }
        let off = regs::PARSER_INT_STATUS.off as usize;
        let st = s.parser.read32(off);
        s.parser.write32(off, st);
        st
    };
    if st & regs::PARSER_INT_SC_FOUND != 0 {
        s.parser_seen.store(true, Ordering::Release);
        s.wq.wake_all();
    }
}

/// The probed decoder.
pub struct Device {
    dos: MmioRegion,
    parser: MmioRegion,
    ao: MmioRegion,
    reset: MmioRegion,
    reset_mask: u32,
    pub irq: &'static IrqState,
    busy: AtomicBool,
    trace: bool,
    firmware: Mutex<Option<Arc<Vec<u8>>>>,
    pub found: Found,
}

static DEV: Once<Device> = Once::new();

/// The decoder, when this machine has one and it was set up.
pub fn device() -> Option<&'static Device> {
    DEV.get()
}

/// The hardware behind [`Io`]: one session at a time holds it.
pub struct Hw {
    d: &'static Device,
    /// The media-pool blocks the decoder was given, by address. "Freeing" one drops this
    /// reference only: a VMO made over it ([`Session::pictures`]) keeps it out of the pool
    /// until the last handle, mapping and display reference is gone.
    held: BTreeMap<u32, Arc<media::Block>>,
}

impl Hw {
    fn region(&self, b: Block) -> Option<&MmioRegion> {
        match b {
            Block::Dos => Some(&self.d.dos),
            Block::Parser => Some(&self.d.parser),
            Block::Ao => Some(&self.d.ao),
            Block::Hhi | Block::Dmc => None,
        }
    }

    fn va(pa: u32) -> usize {
        PhysAddr::new(pa as usize).to_virt().as_usize()
    }
}

impl Io for Hw {
    fn read(&mut self, r: Reg) -> u32 {
        match self.region(r.block) {
            Some(m) => m.read32(r.off as usize),
            None if r.block == Block::Dmc => meson_dmc::read(r.off as usize).unwrap_or(0),
            None => meson_clk::read(r.off as usize).unwrap_or(0),
        }
    }

    fn write(&mut self, r: Reg, v: u32) {
        match self.region(r.block) {
            Some(m) => m.write32(r.off as usize, v),
            None if r.block == Block::Dmc => {
                let _ = meson_dmc::update(r.off as usize, u32::MAX, v);
            }
            None => {
                let _ = meson_clk::update(r.off as usize, u32::MAX, v);
            }
        }
    }

    fn modify(&mut self, r: Reg, clear: u32, set: u32) -> u32 {
        match r.block {
            Block::Hhi => meson_clk::update(r.off as usize, clear, set).unwrap_or(0),
            Block::Dmc => meson_dmc::update(r.off as usize, clear, set).unwrap_or(0),
            Block::Ao => {
                let _g = meson_pwrc::AO_LOCK.lock();
                let m = &self.d.ao;
                let v = (m.read32(r.off as usize) & !clear) | set;
                // The handlers may touch the decoder's registers exactly while it is powered.
                let sleep = r == regs::AO_RTI_GEN_PWR_SLEEP0;
                let on = v & regs::PWR_VDEC_1 == 0;
                // Isolating or powering down: no handler may be inside the registers then.
                if (sleep || r == regs::AO_RTI_GEN_PWR_ISO0) && !on {
                    self.d.irq.quiesce();
                }
                m.write32(r.off as usize, v);
                if sleep && on {
                    self.d.irq.live.store(true, Ordering::Release);
                }
                v
            }
            _ => {
                let v = (self.read(r) & !clear) | set;
                self.write(r, v);
                v
            }
        }
    }

    fn gate(&mut self, g: Gate, on: bool) -> bool {
        let gate = match g {
            Gate::Parser => meson_clk::PARSER,
            Gate::Dos => meson_clk::DOS,
        };
        if on {
            meson_clk::enable(gate).unwrap_or(false)
        } else {
            let was = meson_clk::is_enabled(gate).unwrap_or(false);
            let _ = meson_clk::disable(gate);
            was
        }
    }

    fn reset_parser(&mut self) {
        self.d.reset.write32(0, self.d.reset_mask);
    }

    fn canvas(&mut self, index: u8, e: Entry) {
        let entry = vibe_vpu::canvas::Entry {
            endian: e.endian as u32,
            ..vibe_vpu::canvas::Entry::linear(e.addr as u64, e.stride, e.height)
        };
        if let Err(err) = meson_canvas::write_decoder(index, &entry) {
            warn!("vdec: canvas {:#x}: {:?}", index, err);
        }
    }

    fn alloc(&mut self, size: u32, align: u32) -> Option<u32> {
        let b = media::Block::alloc(size as u64, align as u64)?;
        let pa = b.pa() as u32;
        self.held.insert(pa, b);
        Some(pa)
    }

    fn free(&mut self, pa: u32, size: u32) {
        match self.held.remove(&pa) {
            Some(b) if b.size() == size as u64 => {}
            Some(b) => {
                warn!(
                    "vdec: free({:#x}, {:#x}) of a block of {:#x} bytes",
                    pa,
                    size,
                    b.size()
                );
            }
            None => warn!("vdec: free({:#x}, {:#x}) of a block not held", pa, size),
        }
    }

    fn mem_write(&mut self, pa: u32, data: &[u8]) {
        let va = Self::va(pa);
        // SAFETY: `[pa, pa + len)` is media-pool memory this session allocated (direct-mapped,
        // owned by the session until freed); the device does not access it while the CPU writes.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), va as *mut u8, data.len()) };
        cpu::dcache_clean_poc(va, data.len());
    }

    fn mem_fill(&mut self, pa: u32, len: u32, byte: u8) {
        let va = Self::va(pa);
        // SAFETY: as in `mem_write`.
        unsafe { core::ptr::write_bytes(va as *mut u8, byte, len as usize) };
        cpu::dcache_clean_inval_poc(va, len as usize);
    }

    fn mem_read(&mut self, pa: u32, out: &mut [u8]) {
        let va = Self::va(pa);
        // The lines are clean (filled with `mem_fill`, never written by the CPU since): this
        // only drops what a speculative read may have brought in before the device wrote.
        cpu::dcache_clean_inval_poc(va, out.len());
        // SAFETY: as in `mem_write`; the device has finished writing the picture it reported.
        unsafe { core::ptr::copy_nonoverlapping(va as *const u8, out.as_mut_ptr(), out.len()) };
    }

    fn sleep_us(&mut self, us: u32) {
        crate::sched::sleep(Duration::from_micros(us as u64));
    }

    fn now_us(&mut self) -> u64 {
        Instant::now().as_nanos() / 1000
    }

    fn wait_irq(&mut self, timeout_us: u64) -> Irqs {
        let s = self.d.irq;
        let pending =
            || s.parser_seen.load(Ordering::Acquire) || s.mailbox.load(Ordering::Acquire) > 0;
        if !pending() && timeout_us > 0 {
            s.wq.wait_timeout(pending, Duration::from_micros(timeout_us));
        }
        Irqs {
            parser: s.parser_seen.swap(false, Ordering::AcqRel),
            mailbox: s.mailbox.swap(0, Ordering::AcqRel),
        }
    }

    fn trace(&mut self, what: &'static str, a: u32, b: u32) {
        if self.d.trace {
            // Kept in memory, not logged: a line on the 115 200 baud console takes ~11 ms, which
            // changes the decoder's timing completely. [`take_trace`] gives them out afterwards.
            let mut g = TRACE.lock();
            if g.len() >= TRACE_MAX {
                g.remove(0);
            }
            g.push((Instant::now().as_nanos() / 1000, what, a, b));
        }
    }
}

const TRACE_MAX: usize = 256;
static TRACE: crate::sync::SpinLock<Vec<(u64, &'static str, u32, u32)>> =
    crate::sync::SpinLock::new(Vec::new());

/// The protocol events recorded since the last call (`vdec=trace`): time in us, what, values.
pub fn take_trace() -> Vec<(u64, &'static str, u32, u32)> {
    core::mem::take(&mut *TRACE.lock())
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// No decoder on this machine (or `vdec=off`).
    NoDevice,
    /// Another session holds it.
    Busy,
    /// The firmware file is missing or unreadable.
    Firmware(String),
    Decoder(Error),
}

/// The firmware, read once through the VFS and kept.
fn firmware(d: &Device) -> Result<Arc<Vec<u8>>, String> {
    let mut g = d.firmware.lock();
    if let Some(f) = g.as_ref() {
        return Ok(f.clone());
    }
    let (node, _) =
        crate::fs::lookup(firmware::PATH).map_err(|e| format!("{}: {:?}", firmware::PATH, e))?;
    let size = node.size() as usize;
    if size != firmware::SIZE {
        return Err(format!(
            "{}: {} bytes, {} expected",
            firmware::PATH,
            size,
            firmware::SIZE
        ));
    }
    let mut buf = vec![0u8; size];
    let mut at = 0;
    while at < size {
        let n = node
            .read_at(at as u64, &mut buf[at..])
            .map_err(|e| format!("{}: {:?}", firmware::PATH, e))?;
        if n == 0 {
            return Err(format!("{}: short read", firmware::PATH));
        }
        at += n;
    }
    firmware::split(&buf).map_err(|e| format!("{}: {:?}", firmware::PATH, e))?;
    let sum = Sha256::digest(&buf);
    if sum != firmware::SHA256 {
        warn!(
            "vdec: {} is not the tested file (SHA-256 {:02x}{:02x}{:02x}{:02x}...); trying it",
            firmware::PATH,
            sum[0],
            sum[1],
            sum[2],
            sum[3]
        );
    } else {
        info!(
            "vdec: firmware {} ({} bytes, the tested file)",
            firmware::PATH,
            size
        );
    }
    let f = Arc::new(buf);
    *g = Some(f.clone());
    Ok(f)
}

/// Holds the decoder for `f` with its firmware (powered down before and after `f`): the board
/// check opens its own sessions on it.
pub fn with_hardware<R>(f: impl FnOnce(&mut Hw, &[u8]) -> R) -> Result<R, OpenError> {
    let d = device().ok_or(OpenError::NoDevice)?;
    if d.busy.swap(true, Ordering::AcqRel) {
        return Err(OpenError::Busy);
    }
    let r = match firmware(d) {
        Ok(fw) => {
            d.irq.parser_seen.store(false, Ordering::Release);
            d.irq.mailbox.store(0, Ordering::Release);
            let mut hw = Hw {
                d,
                held: BTreeMap::new(),
            };
            let r = f(&mut hw, &fw);
            d.irq.live.store(false, Ordering::Release);
            Ok(r)
        }
        Err(e) => Err(OpenError::Firmware(e)),
    };
    d.busy.store(false, Ordering::Release);
    r
}

/// A decoding session: the decoder powered and its firmware running, until [`Session::close`]
/// (or drop). The API a kernel object wraps; all calls from one thread at a time.
pub struct Session {
    dec: Option<Decoder>,
    hw: Hw,
    /// The session holds the device (`Device::busy`) until it is closed or dropped, a failed
    /// [`Session::restart`] included.
    holds: bool,
}

/// Opens a session (`OpenError::Busy` while another one is open).
pub fn open() -> Result<Session, OpenError> {
    let d = device().ok_or(OpenError::NoDevice)?;
    if d.busy.swap(true, Ordering::AcqRel) {
        return Err(OpenError::Busy);
    }
    let mut s = Session {
        dec: None,
        hw: Hw {
            d,
            held: BTreeMap::new(),
        },
        holds: true,
    };
    // On an error `s` is dropped: the device is free again.
    s.start(None)?;
    Ok(s)
}

/// Wakes the thread waiting in [`Session::wait`] (a client's request came).
pub fn wake() {
    if let Some(d) = device() {
        d.irq.wq.wake_all();
    }
}

fn us(t: Duration) -> u64 {
    t.as_micros().min(u64::MAX as u128) as u64
}

impl Session {
    fn start(&mut self, kept: Option<vibe_vdec::session::Kept>) -> Result<(), OpenError> {
        let d = self.hw.d;
        let fw = match firmware(d) {
            Ok(f) => f,
            Err(e) => {
                if let Some(k) = kept {
                    k.free(&mut self.hw);
                }
                return Err(OpenError::Firmware(e));
            }
        };
        d.irq.parser_seen.store(false, Ordering::Release);
        d.irq.mailbox.store(0, Ordering::Release);
        match Decoder::open_with(&mut self.hw, &fw, Config::default(), kept) {
            Ok(dec) => {
                self.dec = Some(dec);
                Ok(())
            }
            Err(e) => {
                d.irq.live.store(false, Ordering::Release);
                Err(OpenError::Decoder(e))
            }
        }
    }

    fn parts(&mut self) -> Result<(&mut Decoder, &mut Hw), Error> {
        let Session { dec, hw, .. } = self;
        Ok((dec.as_mut().ok_or(Error::Closed)?, hw))
    }

    /// Feeds whole NAL units (Annex B; an access unit is the natural packet) with the caller's
    /// timestamp, carried to the pictures decoded from it (`u64::MAX` is reserved). `Ok(false)`:
    /// not taken within `timeout` (back-pressure: take and release pictures, then again).
    pub fn feed(&mut self, data: &[u8], timestamp: u64, timeout: Duration) -> Result<bool, Error> {
        let (dec, hw) = self.parts()?;
        dec.feed(hw, data, timestamp, us(timeout))
    }

    /// The next decoded picture (luma at `pa + luma_offset`, NV12 chroma at `pa +
    /// chroma_offset`, `pitch` bytes per line, `width` x `height` visible, the timestamp it was
    /// fed with), [`Next::End`] once drained, or [`Next::Pending`] after `timeout`. The picture
    /// is the caller's until [`Session::release`]: the CPU reads it only after invalidating its
    /// lines (the decoder does not snoop the caches).
    pub fn next_picture(&mut self, timeout: Duration) -> Result<Next, Error> {
        let (dec, hw) = self.parts()?;
        dec.next(hw, us(timeout))
    }

    /// Gives picture `index` back for reuse.
    pub fn release(&mut self, index: u8) -> Result<(), Error> {
        let (dec, hw) = self.parts()?;
        dec.release(hw, index)
    }

    /// Ends the stream: what the decoder holds comes out, then [`Next::End`].
    pub fn drain(&mut self, timeout: Duration) -> Result<bool, Error> {
        let (dec, hw) = self.parts()?;
        dec.drain(hw, us(timeout))
    }

    /// A flush (for a seek): the firmware is stopped, the decoder powered down and up again
    /// and the firmware started anew, with the picture buffers of this stream kept (offered to
    /// the new start: the same size takes them again). Every picture held is forgotten. On an
    /// error the session is closed (the device stays held until it is dropped).
    pub fn restart(&mut self) -> Result<(), OpenError> {
        let kept = match self.dec.take() {
            Some(dec) => dec.stop_keeping(&mut self.hw).1,
            None => None,
        };
        self.hw.d.irq.live.store(false, Ordering::Release);
        self.start(kept)
    }

    /// The stream's geometry and its picture buffers (by picture index), once the stream's
    /// size is known: the blocks a kernel object makes VMOs over.
    pub fn pictures(&self) -> Option<(vibe_vdec::layout::Geometry, Vec<Arc<media::Block>>)> {
        let (g, blocks) = self.dec.as_ref()?.session().picture_blocks()?;
        let v: Option<Vec<_>> = blocks
            .iter()
            .map(|b| self.hw.held.get(&b.pa).cloned())
            .collect();
        Some((g, v?))
    }

    /// Whether the session needs time to pass without an interrupt: a packet in the parser
    /// (its timeout), a drain judged by quiet time, a full ring (no "room" interrupt).
    pub fn needs_timer(&self) -> bool {
        self.dec.as_ref().is_some_and(|d| {
            let s = d.session();
            s.in_flight() || (s.draining() && !s.ended())
        })
    }

    /// Sleeps until an interrupt is pending, `kick` is set ([`wake`] after setting it), or
    /// `timeout`. Consumes nothing: the next call to the session handles what came.
    pub fn wait(&self, kick: &AtomicBool, timeout: Option<Duration>) {
        let s = self.hw.d.irq;
        let ready = || {
            kick.load(Ordering::Acquire)
                || s.parser_seen.load(Ordering::Acquire)
                || s.mailbox.load(Ordering::Acquire) > 0
        };
        match timeout {
            Some(t) => {
                s.wq.wait_timeout(ready, t);
            }
            None => s.wq.wait_until(ready),
        }
    }

    /// Makes picture `index` readable by the CPU through any cacheable mapping: its lines are
    /// invalidated (cleaned first: nobody writes them but the decoder) after the decoder wrote
    /// it.
    pub fn invalidate_picture(&self, index: u8) {
        let Some((_, blocks)) = self.dec.as_ref().and_then(|d| d.session().picture_blocks()) else {
            return;
        };
        if let Some(b) = blocks.get(index as usize) {
            cpu::dcache_clean_inval_poc(Hw::va(b.pa), b.size as usize);
        }
    }

    /// Powers the decoder down and frees everything (pictures still held included).
    pub fn close(mut self) -> Stats {
        self.shut().unwrap_or_default()
    }

    fn shut(&mut self) -> Option<Stats> {
        let d = self.hw.d;
        let st = self.dec.take().map(|dec| dec.close(&mut self.hw));
        // The session's references to the blocks; VMOs keep theirs.
        self.hw.held.clear();
        if core::mem::take(&mut self.holds) {
            d.irq.live.store(false, Ordering::Release);
            d.busy.store(false, Ordering::Release);
        }
        st
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shut();
    }
}
/// Late-init stage `meson-vdec`.
pub fn init() {
    let opts = match Options::parse(bootargs::value("vdec")) {
        Ok(o) => o,
        Err(e) => {
            warn!("{}", e);
            Options::default()
        }
    };
    let fdt = dtb::get();
    let found = match find(fdt) {
        Ok(Some(f)) => f,
        Ok(None) => return,
        Err(e) => {
            warn!("vdec: not used: {}", e);
            return;
        }
    };
    if opts.off {
        info!("vdec: off (vdec=off): no media pool, no decoder");
        return;
    }
    if !meson_clk::available() || !meson_canvas::available() || !meson_dmc::available() {
        warn!("vdec: not used: no HHI clock block, canvas table or memory controller in the tree");
        return;
    }
    let mib = opts.mem_mib.unwrap_or(POOL_MIB);
    match media::reserve(mib << 20) {
        Ok(total) => {
            let chunks = media::chunks();
            let mut s = String::new();
            for (pa, len) in &chunks {
                s.push_str(&format!(" {:#x}+{}M", pa, len >> 20));
            }
            info!(
                "vdec: media pool {} MiB taken at boot (from applications, video or not; vdec=off keeps it, vdec=mem:N sizes it):{}",
                total >> 20,
                s
            );
        }
        Err(e) => {
            warn!(
                "vdec: not used: no {} MiB of contiguous memory for the media pool ({:?})",
                mib, e
            );
            return;
        }
    }
    let map = |(pa, len): (u64, u64), what: &str| -> Option<MmioRegion> {
        match mm::ioremap(pa as usize, len as usize) {
            Ok(r) => Some(r),
            Err(_) => {
                warn!("vdec: cannot map the {} block at {:#x}", what, pa);
                None
            }
        }
    };
    let (Some(dos), Some(parser), Some(ao), Some(reset)) = (
        map(found.dos, "dos"),
        map(found.parser, "esparser"),
        map((found.ao.0, regs::AO_SPAN as u64), "AO"),
        map((found.reset.pulse, 4), "reset"),
    ) else {
        return;
    };
    let irq: &'static IrqState = alloc::boxed::Box::leak(alloc::boxed::Box::new(IrqState {
        dos,
        parser,
        live: AtomicBool::new(false),
        gate: SpinLock::new(()),
        parser_seen: AtomicBool::new(false),
        mailbox: AtomicU32::new(0),
        parser_irqs: AtomicU64::new(0),
        mailbox_irqs: AtomicU64::new(0),
        last_mailbox_ns: AtomicU64::new(0),
        wq: WaitQueue::new(),
    }));
    let ctx = irq as *const IrqState as usize;
    for (spec, h, name) in [
        (found.irq_vdec, on_mailbox as crate::irq::Handler, "vdec"),
        (
            found.irq_parser,
            on_parser as crate::irq::Handler,
            "esparser",
        ),
    ] {
        if let Err(e) = crate::irq::register_spec(spec, h, ctx) {
            warn!("vdec: not used: {} interrupt {}: {:?}", name, spec.intid, e);
            return;
        }
    }
    let _ = DEV.set(Device {
        dos,
        parser,
        ao,
        reset,
        reset_mask: found.reset.mask,
        irq,
        busy: AtomicBool::new(false),
        trace: opts.trace,
        firmware: Mutex::new(None),
        found,
    });
    info!(
        "vdec: H.264 decoder at {:#x} (parser {:#x}), interrupts {} and {}, memory port DMC_REQ_CTRL {:#x}, powered down until a session opens{}",
        found.dos.0,
        found.parser.0,
        found.irq_vdec.intid,
        found.irq_parser.intid,
        meson_dmc::read(0).unwrap_or(0),
        if opts.test {
            "; vdec=test: the board check runs"
        } else {
            ""
        }
    );
    if opts.test {
        let _ = crate::sched::spawn("vdec-test", bench::run);
    }
    debug!("vdec: {:?}", found);
}

#[cfg(feature = "selftest")]
mod tests;
