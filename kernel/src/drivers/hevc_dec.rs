//! The Raspberry Pi 4's H.265 decoder block (`brcm,bcm2711-hevc-dec`): registers `hevc` (64 KiB)
//! and an interrupt controller `intc`, one interrupt, the firmware's clock 11.
//!
//! The block decodes a picture in two phases. Phase 1 reads a list of register writes from
//! memory (the command FIFO: CABAC tables, slice messages, where the slice data is) and leaves
//! intermediate data (prediction units and coefficients) in two buffers, a stride per CTB row;
//! when they are too small it stops and says which, and the phase runs again with bigger ones.
//! Phase 2 reconstructs the picture from them into SAND columns, reading the reference pictures,
//! and writes the picture's motion vectors for later pictures that use it as collocated.
//!
//! Userspace builds the command list (`vibe_abi::hevc` has the contract); this driver checks it
//! and supplies every physical address itself: the bitstream's (from an offset into a buffer it
//! knows), the intermediate buffers' (its own), the pictures' (buffers whose size it checked
//! against the picture). What the block does with commands that are within the contract but
//! inconsistent (a slice that says another picture size than phase 2 is told) is not known: the
//! addresses it is given are all bounded, the rest relies on the block.
//!
//! Register meanings come from Linux's `hevc_dec` driver (Raspberry Pi Ltd), the only
//! description of the block; this code is written for this kernel, not taken from it.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use vibe_abi::hevc as abi;

use crate::arch::cpu;
use crate::drivers::bcm2835_clk;
use crate::dtb;
use crate::irq;
use crate::mm::frame::PhysPages;
use crate::mm::mmio::MmioRegion;
use crate::mm::{self, PAGE_SIZE, PhysAddr};
use crate::sync::{Event, Mutex, Once};
use crate::{info, warn};

// Phase-1 registers the kernel writes (the FIFO never may).
const REG_STATUS: usize = 56;
const REG_PUWBASE: usize = 80;
const REG_PUWSTRIDE: usize = 84;
const REG_COEFFWBASE: usize = 88;
const REG_COEFFWSTRIDE: usize = 92;
const REG_CFBASE: usize = 108;
const REG_CFNUM: usize = 112;
const REG_CFSTATUS: usize = 116;
// Phase 2.
const REG_PURBASE: usize = 0x8000;
const REG_PURSTRIDE: usize = 0x8004;
const REG_COEFFRBASE: usize = 0x8008;
const REG_COEFFRSTRIDE: usize = 0x800c;
const REG_NUMROWS: usize = 0x8010;
const REG_CONFIG2: usize = 0x8014;
const REG_OUTYBASE: usize = 0x8018;
const REG_OUTYSTRIDE: usize = 0x801c;
const REG_OUTCBASE: usize = 0x8020;
const REG_OUTCSTRIDE: usize = 0x8024;
const REG_FRAMESIZE: usize = 0x802c;
const REG_MVBASE: usize = 0x8030;
const REG_MVSTRIDE: usize = 0x8034;
const REG_COLBASE: usize = 0x8038;
const REG_COLSTRIDE: usize = 0x803c;
const REG_CURRPOC: usize = 0x8040;
/// 16 reference slots of four words: luma base, luma stride, chroma base, chroma stride.
const REG_REFS: usize = 0x9000;

// The interrupt controller's one register.
const ICTRL: usize = 0;
const ACTIVE1_INT: u32 = 1 << 0;
const ACTIVE1_EN: u32 = 1 << 2;
const ACTIVE2_INT: u32 = 1 << 4;
const ACTIVE2_EN: u32 = 1 << 6;
/// Bits written back as zero when acknowledging (the rest: write one to clear).
const ICTRL_SET_ZERO: u32 = (0xff << 12) | (1 << 11);
const ICTRL_ANY: u32 = ACTIVE1_INT | ACTIVE2_INT | (1 << 25) | (1 << 29);

/// Phase 1 ran out of room: coefficients, prediction units.
const STATUS_COEFF_EXHAUSTED: u32 = 8;
const STATUS_PU_EXHAUSTED: u32 = 16;

/// The firmware's clock for the block.
const CLOCK_HEVC: u32 = 11;
/// A phase that takes longer has stopped (a 4K picture takes some tens of milliseconds).
const PHASE_TIMEOUT: Duration = Duration::from_secs(1);
/// Intermediate buffers grow by doubling up to this.
const INTERMEDIATE_MAX: usize = 64 << 20;

pub struct HevcBlock {
    regs: MmioRegion,
    intc: MmioRegion,
    phase1: Event,
    phase2: Event,
    /// Open decoder handles: the clock runs while there is one. Their pictures take turns on
    /// the block (`work`'s lock is held for a whole picture).
    users: Mutex<u32>,
    /// The clock runs: the registers may be touched (the interrupt handler checks).
    clocked: AtomicBool,
    work: Mutex<Work>,
    pictures: AtomicU64,
}

/// The kernel's own buffers, kept between pictures.
#[derive(Default)]
struct Work {
    pu: Option<PhysPages>,
    coeff: Option<PhysPages>,
    cmds: Option<PhysPages>,
}

static BLOCK: Once<HevcBlock> = Once::new();

pub fn get() -> Option<&'static HevcBlock> {
    BLOCK.get()
}

/// Late-init stage `hevc`: finds the block. Silent where there is none; `hevc=off` leaves it
/// alone.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_available("brcm,bcm2711-hevc-dec").next() else {
        return;
    };
    if crate::bootargs::value("hevc") == Some("off") {
        info!("hevc: left alone (hevc=off)");
        return;
    }
    let (mut hevc, mut intc) = (None, None);
    for (name, r) in node.prop_strs("reg-names").zip(fdt.translate_reg(&node)) {
        match name {
            "hevc" if r.1 >= 0xa000 => hevc = Some(r.0),
            "intc" if r.1 >= 4 => intc = Some(r.0),
            _ => {}
        }
    }
    let (Some(hevc), Some(intc)) = (hevc, intc) else {
        warn!("hevc: the node's registers are not as expected");
        return;
    };
    let (Ok(regs), Ok(intc)) = (
        mm::ioremap(hevc as usize, 0x10000),
        mm::ioremap(intc as usize, PAGE_SIZE),
    ) else {
        warn!("hevc: cannot map the registers");
        return;
    };
    let Some(spec) = dtb::irq_spec(fdt, &node, 0) else {
        warn!("hevc: no interrupt in the tree");
        return;
    };
    BLOCK.call_once(|| HevcBlock {
        regs,
        intc,
        phase1: Event::new(),
        phase2: Event::new(),
        users: Mutex::new(0),
        clocked: AtomicBool::new(false),
        work: Mutex::new(Work::default()),
        pictures: AtomicU64::new(0),
    });
    // No register is touched here: the block's clock is off until a program opens it, and an
    // access to an unclocked block is a bus error (an SError that killed init on the bench
    // Pi 4 one boot in three, when the firmware had left the clock off). `claim` sets up the
    // interrupt controller once the clock runs.
    if let Err(e) = irq::register_spec(spec, on_irq, 0) {
        warn!("hevc: interrupt {}: {:?}", spec.intid, e);
        return;
    }
    info!(
        "hevc: H.265 decoder at {:#x} (interrupt {})",
        hevc, spec.intid
    );
    crate::hwinfo::set("video.hevc", "BCM2711 HEVC block (Main, Main 10)");
}

fn on_irq(_intid: u32, _ctx: usize) {
    let Some(b) = get() else { return };
    if !b.clocked.load(Ordering::Acquire) {
        return;
    }
    let v = b.intc.read32(ICTRL);
    if v & ICTRL_ANY == 0 {
        return;
    }
    b.intc.write32(ICTRL, v & !ICTRL_SET_ZERO);
    if v & ACTIVE2_INT != 0 {
        b.phase2.set();
    }
    if v & ACTIVE1_INT != 0 {
        b.phase1.set();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A command or parameter outside the contract.
    Invalid,
    /// A buffer smaller than what it must hold.
    TooSmall,
    NoMemory,
    /// The block reported a decoding error.
    Decode,
    TimedOut,
}

/// A buffer the block may use: its physical base and size (a `VC_BUFFER`).
#[derive(Clone, Copy, Debug)]
pub struct Buffer {
    pub base: PhysAddr,
    pub size: u64,
}

/// A checked job: the buffers resolved, the command list copied (unchecked: [`HevcBlock::decode`]
/// checks it while copying it into the FIFO).
pub struct Job<'a> {
    pub cmds: &'a [abi::Cmd],
    pub bitstream: Buffer,
    pub output: Buffer,
    pub col: Option<Buffer>,
    pub refs: [Option<Buffer>; 16],
    pub params: abi::Job,
}

/// The block's address for `pa` (the bus maps RAM 1:1; 64-byte units).
fn addr(pa: u64) -> u32 {
    (pa >> 6) as u32
}

/// A length or stride in 64-byte units.
fn len64(x: u64) -> u32 {
    x.div_ceil(64) as u32
}

impl HevcBlock {
    /// Takes the block for one program; its clock runs until [`HevcBlock::release`].
    /// A program opens the block: the first starts its clock. Any number may: the block does
    /// a 1080p picture in about 3.5 ms, so several videos share it (a picture at a time).
    pub fn claim(&self) -> Result<(), Error> {
        let mut users = self.users.lock();
        if *users == 0 {
            let Some(hz) = bcm2835_clk::set_max(CLOCK_HEVC) else {
                // Not a register is touched without the clock (a bus error).
                warn!("hevc: the firmware did not start the clock");
                return Err(Error::Decode);
            };
            info!("hevc: clock at {} MHz", hz / 1_000_000);
            self.clocked.store(true, Ordering::Release);
            // Both phases' interrupts enabled, anything pending dropped.
            self.intc.write32(ICTRL, ACTIVE1_EN | ACTIVE2_EN);
            let pending = self.intc.read32(ICTRL);
            self.intc.write32(ICTRL, pending & !ICTRL_SET_ZERO);
        }
        *users += 1;
        Ok(())
    }

    /// A program closes the block: the last stops its clock and gives back the intermediate
    /// buffers (tens of MiB for 4K).
    pub fn release(&self) {
        let mut users = self.users.lock();
        *users = users.saturating_sub(1);
        if *users == 0 {
            *self.work.lock() = Work::default();
            self.clocked.store(false, Ordering::Release);
            bcm2835_clk::set_min(CLOCK_HEVC);
        }
    }

    /// Decodes one picture (the caller holds the block).
    pub fn decode(&self, job: &Job) -> Result<(), Error> {
        let p = &job.params;
        let (w, h) = (p.width as u32, p.height as u32);
        if w == 0 || h == 0 || w > abi::WIDTH_MAX || h > abi::HEIGHT_MAX {
            return Err(Error::Invalid);
        }
        if !matches!(p.bit_depth, 8 | 10) || p.flags & !abi::JOB_WRITE_MV != 0 {
            return Err(Error::Invalid);
        }
        let c2 = p.config2;
        let depth8 = p.bit_depth > 8;
        if c2 & 0xf != p.bit_depth
            || (c2 >> 4) & 0xf != p.bit_depth
            || (c2 >> 8) & 1 != depth8 as u32
            || (c2 >> 9) & 1 != depth8 as u32
        {
            return Err(Error::Invalid);
        }
        let log2_ctb = (c2 >> 10) & 7;
        if !(4..=6).contains(&log2_ctb) {
            return Err(Error::Invalid);
        }
        // Bit 15 (write motion vectors) is the kernel's: from the job's flag.
        let write_mv = p.flags & abi::JOB_WRITE_MV != 0;
        let config2 = (c2 & !(1 << 15)) | ((write_mv as u32) << 15);
        let rows = h.div_ceil(1 << log2_ctb);
        let h8 = abi::align8(h);
        if p.col_height < h8 * 3 / 2 || p.col_height > 2 * abi::HEIGHT_MAX {
            return Err(Error::Invalid);
        }
        let need = abi::picture_size(w, h, p.col_height, p.bit_depth);
        let pictures = core::iter::once(Some(job.output))
            .chain([job.col])
            .chain(job.refs.iter().copied());
        for b in pictures.flatten() {
            if b.size < need {
                return Err(Error::TooSmall);
            }
        }
        if p.cmd_count as usize != job.cmds.len() || job.cmds.is_empty() {
            return Err(Error::Invalid);
        }

        let mut work = self.work.lock();
        self.fill_fifo(&mut work, job)?;
        let wxh = w as usize * h as usize;
        for attempt in 0.. {
            let status = self.phase1(&mut work, job.cmds.len(), wxh, rows)?;
            if status == 0 {
                break;
            }
            if attempt == 4 || status < 0 {
                return Err(Error::Decode);
            }
            // Out of room: double what ran out, then phase 1 again.
            let grow = |b: &mut Option<PhysPages>| -> Result<(), Error> {
                let now = b.as_ref().map_or(0, |p| p.len());
                let size = (now * 2).max(PAGE_SIZE);
                if size > INTERMEDIATE_MAX {
                    return Err(Error::NoMemory);
                }
                *b = None;
                *b = Some(intermediate(size).ok_or(Error::NoMemory)?);
                Ok(())
            };
            if status as u32 & STATUS_PU_EXHAUSTED != 0 {
                grow(&mut work.pu)?;
            }
            if status as u32 & STATUS_COEFF_EXHAUSTED != 0 {
                grow(&mut work.coeff)?;
            }
            info!("hevc: intermediate buffers grown (status {:#x})", status);
        }
        self.phase2(&work, job, rows, config2)?;
        self.pictures.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Checks the command list against the contract and copies it into the FIFO buffer, with
    /// the bitstream's address in place of the offsets.
    fn fill_fifo(&self, work: &mut Work, job: &Job) -> Result<(), Error> {
        let n = job.cmds.len();
        if n > abi::CMDS_MAX as usize {
            return Err(Error::Invalid);
        }
        let bytes = core::mem::size_of_val(job.cmds);
        if work.cmds.as_ref().is_none_or(|b| b.len() < bytes) {
            work.cmds = None;
            let pages = bytes.div_ceil(PAGE_SIZE).next_power_of_two();
            work.cmds = Some(PhysPages::zeroed_dma(pages).ok_or(Error::NoMemory)?);
        }
        let fifo = work.cmds.as_ref().ok_or(Error::NoMemory)?;
        let out = fifo.as_mut_ptr() as *mut abi::Cmd;
        let bits = job.bitstream;
        abi::check(job.cmds, bits.size, |i, data| {
            let addr_ = job.cmds[i].addr;
            let data = if addr_ == abi::REG_BFBASE {
                addr(bits.base.as_usize() as u64 + data as u64)
            } else {
                data
            };
            // SAFETY: `fifo` holds at least `n` commands (sized above) and `i < n`; it is owned
            // by `work`, which the caller holds locked: nothing else writes it.
            unsafe {
                out.add(i).write(abi::Cmd { addr: addr_, data });
            }
        })
        .map_err(|e| match e {
            abi::CheckError::PastBitstream(_) => Error::TooSmall,
            _ => Error::Invalid,
        })?;
        // The block reads the FIFO from memory: written back before it starts.
        cpu::dcache_clean_poc(fifo.as_mut_ptr() as usize, bytes);
        Ok(())
    }

    /// Runs phase 1: 0 done, the exhausted bits if a buffer was too small, negative on a
    /// decoding error.
    fn phase1(&self, work: &mut Work, n: usize, wxh: usize, rows: u32) -> Result<i32, Error> {
        // At least the usual size for this picture (programs sharing the block may decode
        // different sizes); grown further when the block says it ran out.
        for (b, want) in [
            (&mut work.pu, round_up_size(wxh / 4)),
            (&mut work.coeff, round_up_size(wxh)),
        ] {
            if b.as_ref().is_none_or(|p| p.len() < want) {
                *b = None;
                *b = Some(intermediate(want).ok_or(Error::NoMemory)?);
            }
        }
        let (Some(pu), Some(coeff), Some(fifo)) = (&work.pu, &work.coeff, &work.cmds) else {
            return Err(Error::NoMemory);
        };
        let r = &self.regs;
        let stride = |p: &PhysPages| (p.len() as u64 / rows as u64) & !63;
        r.write32(REG_PUWBASE, addr(pu.pa().as_usize() as u64));
        r.write32(REG_PUWSTRIDE, len64(stride(pu)));
        r.write32(REG_COEFFWBASE, addr(coeff.pa().as_usize() as u64));
        r.write32(REG_COEFFWSTRIDE, len64(stride(coeff)));
        r.write32(REG_CFNUM, n as u32);
        self.phase1.reset();
        r.write32(REG_CFBASE, addr(fifo.pa().as_usize() as u64));
        if !self.phase1.wait_timeout(PHASE_TIMEOUT) {
            warn!(
                "hevc: phase 1 did not finish ({} of {} commands, status {:#x})",
                r.read32(REG_CFSTATUS),
                n,
                r.read32(REG_STATUS)
            );
            return Err(Error::TimedOut);
        }
        if r.read32(REG_CFSTATUS) == r.read32(REG_CFNUM) {
            return Ok(0);
        }
        let status = r.read32(REG_STATUS) & (STATUS_PU_EXHAUSTED | STATUS_COEFF_EXHAUSTED);
        if status != 0 {
            return Ok(status as i32);
        }
        warn!(
            "hevc: phase 1 stopped at command {} of {} (status {:#x})",
            r.read32(REG_CFSTATUS),
            n,
            r.read32(REG_STATUS)
        );
        Ok(-1)
    }

    fn phase2(&self, work: &Work, job: &Job, rows: u32, config2: u32) -> Result<(), Error> {
        let (Some(pu), Some(coeff)) = (&work.pu, &work.coeff) else {
            return Err(Error::NoMemory);
        };
        let p = &job.params;
        let (w, h) = (p.width as u32, p.height as u32);
        let r = &self.regs;
        let stride = |b: &PhysPages| (b.len() as u64 / rows as u64) & !63;
        r.write32(REG_PURBASE, addr(pu.pa().as_usize() as u64));
        r.write32(REG_PURSTRIDE, len64(stride(pu)));
        r.write32(REG_COEFFRBASE, addr(coeff.pa().as_usize() as u64));
        r.write32(REG_COEFFRSTRIDE, len64(stride(coeff)));
        let col_stride = p.col_height as u64 * 128;
        let chroma = abi::align8(h) as u64 * 128;
        let luma = |b: Buffer| b.base.as_usize() as u64;
        let out = job.output;
        r.write32(REG_OUTYBASE, addr(luma(out)));
        r.write32(REG_OUTCBASE, addr(luma(out) + chroma));
        r.write32(REG_OUTYSTRIDE, len64(col_stride));
        r.write32(REG_OUTCSTRIDE, len64(col_stride));
        for (i, rf) in job.refs.iter().enumerate() {
            let b = rf.unwrap_or(out);
            let slot = REG_REFS + 16 * i;
            r.write32(slot, addr(luma(b)));
            r.write32(slot + 4, len64(col_stride));
            r.write32(slot + 8, addr(luma(b) + chroma));
            r.write32(slot + 12, len64(col_stride));
        }
        r.write32(REG_CONFIG2, config2);
        r.write32(REG_FRAMESIZE, h << 16 | w);
        r.write32(REG_CURRPOC, p.currpoc);
        let mv_stride = w.div_ceil(64) as u64 * 64;
        let mv_at = |b: Buffer| luma(b) + abi::mv_offset(w, p.col_height, p.bit_depth);
        r.write32(REG_COLSTRIDE, len64(mv_stride));
        r.write32(REG_MVSTRIDE, len64(mv_stride));
        r.write32(
            REG_MVBASE,
            if config2 & (1 << 15) != 0 {
                addr(mv_at(out))
            } else {
                0
            },
        );
        r.write32(REG_COLBASE, job.col.map_or(0, |c| addr(mv_at(c))));
        self.phase2.reset();
        r.write32(REG_NUMROWS, rows);
        if !self.phase2.wait_timeout(PHASE_TIMEOUT) {
            warn!("hevc: phase 2 did not finish");
            return Err(Error::TimedOut);
        }
        Ok(())
    }
}

/// Intermediate buffer of at least `bytes`: contiguous, below the DMA limit, nothing of it left
/// in the cache (only the block touches it).
fn intermediate(bytes: usize) -> Option<PhysPages> {
    let pages = PhysPages::zeroed_dma(bytes.div_ceil(PAGE_SIZE))?;
    cpu::dcache_clean_inval_poc(pages.as_mut_ptr() as usize, pages.len());
    Some(pages)
}

/// The next size of the form 3·2ⁿ or 4·2ⁿ at or above `x` (256 at least), as Linux sizes them.
fn round_up_size(x: usize) -> usize {
    let n = if x < 256 { 8 } else { x.ilog2() };
    if x >= 3 << n { 4 << n } else { 3 << n }
}

/// The object a program holds (`HEVC_OPEN`): the block until it is dropped.
pub struct Decoder {
    koid: u64,
    pub block: &'static HevcBlock,
}

impl Decoder {
    pub fn open() -> Result<Arc<Decoder>, Error> {
        let block = get().ok_or(Error::Invalid)?;
        block.claim()?;
        Ok(Arc::new(Decoder {
            koid: crate::object::new_koid(),
            block,
        }))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.block.release();
    }
}

impl crate::object::KernelObject for Decoder {
    fn obj_type(&self) -> u32 {
        vibe_abi::obj::HEVC_DECODER
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}
