//! A simulated VDEC_1 behind the [`Io`] trait, for the host tests and the kernel's self-tests.
//!
//! It models what the driver relies on, as the fact sheet states it, and checks the driver's
//! side of every contract it can see (each breach is recorded in [`Sim::violations`]):
//!
//! * power and clocks: decoder registers touched only with the domain powered and its clock on;
//! * the firmware: loaded by the instruction-memory DMA (the bytes must be the image), the
//!   extended firmware at AV_SCRATCH_G, the workspace offset (AV_SCRATCH_1 + 16 MiB must be an
//!   allocated workspace), and only then run by MPSR = 1;
//! * the parser: one fetch at a time from an allocated buffer, the length in PARSER_CONTROL and
//!   PARSER_FETCH_CMD consistent, at least 4 KiB, followed by the 00 00 01 FF tail, never more
//!   than the ring has room for; the tail raises the parser interrupt;
//! * the firmware's protocol: SRC_CHANGE with the stream's geometry, the answer read back from
//!   the canvases and ANC registers (entries in the decoder's range, 64-bit swap, large enough),
//!   the motion-vector buffer size; FRAMES_READY with indices, offsets (the high halves in
//!   AV_SCRATCH_A..) and error flags; a picture is decoded only into a buffer the host has
//!   recycled through AV_SCRATCH_7/8 and that is not the reference;
//! * decoding: with [`reader`] (independent of the generator), written into the buffers through
//!   their canvases (a canvas without the 64-bit swap scrambles the bytes, as on the hardware).
//!
//! Time is simulated: `wait_irq` runs the firmware until it raises an interrupt or has nothing
//! to do, then advances the clock by the timeout.

pub mod reader;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::annexb;
use crate::canvas::{self, Entry};
use crate::io::{Gate, Io, Irqs};
use crate::layout;
use crate::protocol;
use crate::regs::*;
use crate::stream;
use reader::{Reader, Unit};

/// Fault injection and behaviour switches.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// The instruction-memory DMA never finishes.
    pub dma_never: bool,
    /// The parser's interrupt is never raised (the packet is still consumed).
    pub drop_parser_irq: bool,
    /// What SRC_CHANGE reports as max_refs - 1 (default 0: one reference frame).
    pub refs_field: u8,
    /// FATAL_ERROR instead of decoding this picture (0-based count of pictures).
    pub fatal_at: Option<u64>,
    /// Pictures per FRAMES_READY (default 1; more waits for that many or for a stall).
    pub batch: u32,
    /// Report a crop of this many more pixels than the stream's (a firmware bug to catch).
    pub crop_skew: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Buf {
    Firmware,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for a sequence.
    Idle,
    /// SRC_CHANGE raised, waiting for the configuration word.
    WaitConfig {
        mb_w: u32,
        mb_h: u32,
    },
    Run,
}

struct Firmware {
    reader: Reader,
    phase: Phase,
    /// Output pictures: canvas entries (luma, chroma) and owner.
    bufs: Vec<(Entry, Entry, Buf)>,
    reference: Option<usize>,
    /// A command is up and not yet answered.
    waiting: bool,
    /// Decoded pictures not reported yet: (index, offset, error).
    batch: Vec<(u8, u32, bool)>,
    geometry: Option<(u32, u32)>,
    errors: u32,
    configs: u32,
}

impl Firmware {
    fn new() -> Firmware {
        Firmware {
            reader: Reader::new(),
            phase: Phase::Idle,
            bufs: Vec::new(),
            reference: None,
            waiting: false,
            batch: Vec::new(),
            geometry: None,
            errors: 0,
            configs: 0,
        }
    }
}

pub struct Sim {
    base: u32,
    mem: Vec<u8>,
    free_list: Vec<(u32, u32)>,
    allocated: BTreeMap<u32, u32>,
    regs: BTreeMap<(Block, u32), u32>,
    canvases: Vec<Option<Entry>>,
    imem: Vec<u8>,
    ext: Vec<u8>,
    now: u64,
    gates: [bool; 2],
    dma_busy_reads: u32,
    imem_loaded: bool,
    fw: Option<Firmware>,
    /// Everything the parser wrote into the ring, from `es_base` on; `es_rd` = consumed.
    es: Vec<u8>,
    es_base: u64,
    es_rd: usize,
    parser_irq: bool,
    mailbox_irqs: u32,
    fetching: Option<u32>,
    pub opts: Options,
    pub violations: Vec<String>,
    /// Every register write, in order.
    pub writes: Vec<(Reg, u32)>,
    pub pictures_decoded: u64,
    pub max_level: u32,
    pub parser_resets: u32,
}

const RING_SLACK: usize = 1 << 20;

impl Sim {
    /// Memory `[base, base + size)` and the firmware it expects to be loaded.
    pub fn new(base: u32, size: u32, firmware: &[u8]) -> Sim {
        let fw = crate::firmware::split(firmware).expect("sim firmware");
        let mut regs = BTreeMap::new();
        // Hand-over state as measured: VDEC_1 and HEVC asleep and isolated.
        regs.insert((Block::Ao, AO_RTI_GEN_PWR_SLEEP0.off), 0xFFFF_FEFF);
        regs.insert((Block::Ao, AO_RTI_GEN_PWR_ISO0.off), 0xFFFF_FEFF);
        regs.insert((Block::Dos, DOS_MEM_PD_VDEC.off), 0xFFFF_FFFF);
        // Every memory-controller port open, as U-Boot leaves them (decoding works without
        // touching it).
        regs.insert((Block::Dmc, DMC_REQ_CTRL.off), 0xFFFF_FFFF);
        Sim {
            base,
            mem: vec![0; size as usize],
            free_list: vec![(base, size)],
            allocated: BTreeMap::new(),
            regs,
            canvases: vec![None; 256],
            imem: fw.imem.to_vec(),
            ext: fw.ext.to_vec(),
            now: 1_000,
            gates: [true, true],
            dma_busy_reads: 0,
            imem_loaded: false,
            fw: None,
            es: Vec::new(),
            es_base: 0,
            es_rd: 0,
            parser_irq: false,
            mailbox_irqs: 0,
            fetching: None,
            opts: Options::default(),
            violations: Vec::new(),
            writes: Vec::new(),
            pictures_decoded: 0,
            max_level: 0,
            parser_resets: 0,
        }
    }

    /// A firmware file that passes the checks (the real one is not needed on the host).
    pub fn fake_firmware() -> Vec<u8> {
        (0..crate::firmware::SIZE as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect()
    }

    fn violation(&mut self, s: String) {
        if self.violations.len() < 64 {
            self.violations.push(s);
        }
    }

    pub fn reg(&self, r: Reg) -> u32 {
        self.regs.get(&(r.block, r.off)).copied().unwrap_or(0)
    }

    fn set(&mut self, r: Reg, v: u32) {
        self.regs.insert((r.block, r.off), v);
    }

    /// Bytes allocated and not freed.
    pub fn allocated_bytes(&self) -> u64 {
        self.allocated.values().map(|&s| s as u64).sum()
    }

    pub fn canvas_entry(&self, i: u8) -> Option<Entry> {
        self.canvases[i as usize]
    }

    pub fn powered(&self) -> bool {
        self.reg(AO_RTI_GEN_PWR_SLEEP0) & PWR_VDEC_1 == 0
    }

    pub fn running(&self) -> bool {
        self.fw.is_some()
    }

    fn slice(&self, pa: u32, len: u32) -> Option<core::ops::Range<usize>> {
        let off = pa.checked_sub(self.base)? as usize;
        let end = off.checked_add(len as usize)?;
        (end <= self.mem.len()).then_some(off..end)
    }

    /// Whether `[pa, pa + len)` is inside one allocated block.
    fn owned(&self, pa: u32, len: u32) -> bool {
        self.allocated
            .range(..=pa)
            .next_back()
            .is_some_and(|(&b, &s)| pa as u64 + len as u64 <= b as u64 + s as u64)
    }

    fn mem_ok(&mut self, what: &str, pa: u32, len: u32) -> Option<core::ops::Range<usize>> {
        if !self.owned(pa, len) {
            self.violation(format!(
                "{what}: {pa:#x}+{len:#x} is not inside an allocated block"
            ));
            return None;
        }
        self.slice(pa, len)
    }

    fn check_dos(&mut self, r: Reg, write: bool) {
        if r.block != Block::Dos {
            return;
        }
        if !self.powered() {
            self.violation(format!(
                "{} {} with VDEC_1 powered off",
                if write { "write" } else { "read" },
                r.name
            ));
        } else if !self.gates[1] || self.reg(HHI_VDEC_CLK_CNTL) & VDEC_CLK_GATE == 0 {
            self.violation(format!("{} with the decoder's clock off", r.name));
        }
    }

    /// The memory-controller port rules (checked before the write takes effect).
    fn check_port(&mut self, r: Reg, v: u32) {
        let open = self.reg(DMC_REQ_CTRL) & DMC_REQ_VDEC != 0;
        if r == AO_RTI_GEN_PWR_ISO0
            && v & PWR_VDEC_1 != 0
            && self.reg(AO_RTI_GEN_PWR_ISO0) & PWR_VDEC_1 == 0
            && open
        {
            // On the board this hung the memory controller with a transaction in flight.
            self.violation("VDEC_1 isolated with its memory port open".into());
        }
        if r == MPSR && v & 1 != 0 && !open {
            self.violation("the firmware started with the decoder's memory port closed".into());
        }
    }

    fn on_write(&mut self, r: Reg, v: u32) {
        self.check_port(r, v);
        match (r.block, r.off) {
            (Block::Dos, o) if o == IMEM_DMA_CTRL.off => {
                if v & IMEM_DMA_BUSY != 0 {
                    let (adr, words) = (self.reg(IMEM_DMA_ADR), self.reg(IMEM_DMA_COUNT));
                    if self.reg(MPSR) != 0 || self.reg(CPSR) != 0 {
                        self.violation("IMEM DMA with a processor running".into());
                    }
                    if v != IMEM_DMA_START || words != crate::firmware::IMEM_WORDS {
                        self.violation(format!("IMEM DMA ctrl {v:#x} count {words}"));
                    }
                    match self.mem_ok("IMEM DMA", adr, words * 4) {
                        Some(rg) => self.imem_loaded = self.mem[rg] == self.imem[..],
                        None => self.imem_loaded = false,
                    }
                    if !self.imem_loaded {
                        self.violation("the IMEM DMA read something else than the image".into());
                    }
                    self.dma_busy_reads = if self.opts.dma_never { u32::MAX } else { 2 };
                }
            }
            (Block::Dos, o) if o == MPSR.off => {
                if v & 1 != 0 && self.fw.is_none() {
                    self.start_firmware();
                } else if v == 0 {
                    self.fw = None;
                }
            }
            (Block::Dos, o) if o == AV_SCRATCH_0.off => self.host_answer(v),
            (Block::Parser, o) if o == PARSER_FETCH_CMD.off && v != 0 => {
                // The parser fetches in the background: done at the next `wait_irq`.
                if self.fetching.is_some() {
                    self.violation("a fetch started while the parser is still fetching".into());
                }
                self.fetching = Some(v);
            }
            (Block::Parser, o) if o == PARSER_FETCH_CMD.off => self.fetching = None,
            (Block::Parser, o) if o == PARSER_INT_STATUS.off => {
                let st = self.reg(PARSER_INT_STATUS) & !v;
                self.set(PARSER_INT_STATUS, st);
                return;
            }
            _ => {}
        }
        self.set(r, v);
    }

    fn start_firmware(&mut self) {
        let mut ok = self.imem_loaded;
        if !ok {
            self.violation("MPSR = 1 without the firmware image loaded".into());
        }
        let g = self.reg(AV_SCRATCH_G);
        let elen = self.ext.len() as u32;
        match self.mem_ok("extended firmware", g, elen) {
            Some(rg) if self.mem[rg.clone()] == self.ext[..] => {}
            _ => {
                self.violation("AV_SCRATCH_G does not point at the extended firmware".into());
                ok = false;
            }
        }
        let ws = self
            .reg(AV_SCRATCH_1)
            .wrapping_add(layout::WORKSPACE_OFFSET);
        if self
            .mem_ok("workspace", ws, layout::WORKSPACE_SIZE)
            .is_none()
        {
            ok = false;
        }
        if self.reg(ASSIST_MBOX1_MASK) & 1 == 0 {
            self.violation("firmware started with the mailbox interrupt masked".into());
        }
        if self.reg(MDEC_PIC_DC_CTRL) & DC_CTRL_NV12 == 0 {
            self.violation("firmware started without NV12 output".into());
        }
        if ok {
            self.fw = Some(Firmware::new());
        }
    }

    fn fetch(&mut self, cmd: u32) {
        if self.reg(PARSER_INT_STATUS) & PARSER_INT_SC_FOUND != 0 {
            self.violation("a fetch before the previous packet's interrupt was cleared".into());
        }
        let ctrl = self.reg(PARSER_CONTROL);
        let len = ctrl >> 8;
        let total = cmd & 0x07FF_FFFF;
        if ctrl & 0xFF != 0x23 || cmd >> 27 != 7 || total != len + stream::TAIL {
            self.violation(format!("PARSER_CONTROL {ctrl:#x} with FETCH_CMD {cmd:#x}"));
            return;
        }
        if len < stream::MIN_PACKET {
            self.violation(format!("a packet of {len} bytes (below 4 KiB)"));
        }
        let addr = self.reg(PARSER_FETCH_ADDR);
        let Some(rg) = self.mem_ok("packet", addr, total) else {
            return;
        };
        let data = self.mem[rg].to_vec();
        if data[len as usize..len as usize + 4] != stream::TAIL_START {
            self.violation("packet without the 00 00 01 FF tail".into());
        }
        let level = (self.es.len() - self.es_rd) as u32;
        let fifo = self.reg(PARSER_VIDEO_END_PTR) + 8 - self.reg(PARSER_VIDEO_START_PTR);
        if level as u64 + total as u64 > fifo as u64 {
            self.violation(format!("ring overflow: level {level} + {total} > {fifo}"));
        }
        self.es.extend_from_slice(&data);
        self.max_level = self.max_level.max(level + total);
        let st = self.reg(PARSER_INT_STATUS) | PARSER_INT_SC_FOUND;
        self.set(PARSER_INT_STATUS, st);
        if self.reg(PARSER_INT_ENABLE) & PARSER_INT_HOST_EN != 0 && !self.opts.drop_parser_irq {
            self.parser_irq = true;
        }
    }

    /// The host wrote AV_SCRATCH_0.
    fn host_answer(&mut self, v: u32) {
        let Some(fw) = self.fw.as_mut() else {
            return;
        };
        match fw.phase {
            Phase::WaitConfig { mb_w, mb_h } if v != 0 && v as u8 != protocol::SRC_CHANGE => {
                let count = (v >> 16) & 0xFF;
                let refs = v >> 24;
                if refs != self.opts.refs_field as u32 + 1 || (v >> 8) & 0xFF != refs - 1 {
                    self.violation(format!("configuration word {v:#x}"));
                }
                if count < refs + 1 || count > 24 {
                    self.violation(format!("{count} output pictures for {refs} references"));
                }
                let mv = self.reg(AV_SCRATCH_1);
                let need = layout::align(mb_w, 4) * layout::align(mb_h, 4) * 96 * refs;
                if self.reg(AV_SCRATCH_4).wrapping_sub(mv) < need
                    || self.mem_ok("motion vectors", mv, need).is_none()
                {
                    self.violation("motion-vector buffer too small".into());
                }
                let mut bufs = Vec::new();
                for k in 0..count {
                    let anc = self.reg(ANC0_CANVAS_ADDR.plus(k));
                    let (y, uv) = (anc as u8, (anc >> 8) as u8);
                    if (anc >> 16) as u8 != uv || y < canvas::FIRST || uv < canvas::FIRST {
                        self.violation(format!("ANC word {anc:#x} of picture {k}"));
                    }
                    let (Some(ey), Some(euv)) =
                        (self.canvases[y as usize], self.canvases[uv as usize])
                    else {
                        self.violation(format!("picture {k}: canvas {y:#x}/{uv:#x} not written"));
                        continue;
                    };
                    let (w, h) = (mb_w * 16, mb_h * 16);
                    if ey.stride < w || ey.height < h || euv.stride < w || euv.height < h / 2 {
                        self.violation(format!("picture {k}: canvases too small for {w}x{h}"));
                    }
                    for e in [ey, euv] {
                        if self
                            .mem_ok("picture", e.addr, e.stride * e.height)
                            .is_none()
                        {
                            self.violation(format!("picture {k}: canvas outside its buffer"));
                        }
                    }
                    bufs.push((ey, euv, Buf::Firmware));
                }
                let fw = self.fw.as_mut().expect("running");
                fw.bufs = bufs;
                fw.reference = None;
                fw.phase = Phase::Run;
                fw.geometry = Some((mb_w, mb_h));
                fw.waiting = false;
                fw.configs += 1;
            }
            _ if v == 0 => fw.waiting = false,
            _ => {}
        }
    }

    fn raise(&mut self, s0: u32) {
        self.set(AV_SCRATCH_0, s0);
        if let Some(fw) = self.fw.as_mut() {
            fw.waiting = true;
        }
        if self.reg(ASSIST_MBOX1_MASK) & 1 != 0 {
            self.mailbox_irqs += 1;
        }
    }

    fn report(&mut self) {
        let Some(fw) = self.fw.as_mut() else {
            return;
        };
        if fw.batch.is_empty() {
            return;
        }
        let list = core::mem::take(&mut fw.batch);
        let errors = core::mem::take(&mut fw.errors);
        for (i, &(idx, off, err)) in list.iter().enumerate() {
            let i = i as u32;
            self.set(
                AV_SCRATCH_1.plus(i),
                idx as u32 | (err as u32) << 9 | (off & 0xFFFF) << 16,
            );
            let a = AV_SCRATCH_A.plus(i / 2);
            let hi = off >> 16;
            let v = if i & 1 == 0 {
                (self.reg(a) & 0xFFFF_0000) | hi
            } else {
                (self.reg(a) & 0xFFFF) | hi << 16
            };
            self.set(a, v);
        }
        self.set(AV_SCRATCH_D, errors);
        self.raise(protocol::FRAMES_READY as u32 | (list.len() as u32) << 8);
    }

    /// The next complete NAL unit in the ring: (its start in `es`, end, payload).
    fn next_nal(&self) -> Option<(usize, usize)> {
        let s = &self.es[self.es_rd..];
        let us = annexb::units(s);
        // Complete only when another start code follows it.
        if us.len() < 2 {
            return None;
        }
        Some((self.es_rd + us[0].start, self.es_rd + us[1].start))
    }

    fn free_buffer(fw: &Firmware) -> Option<usize> {
        fw.bufs
            .iter()
            .enumerate()
            .position(|(k, b)| b.2 == Buf::Firmware && Some(k) != fw.reference)
    }

    fn take_recycled(&mut self) {
        for slot in [AV_SCRATCH_7, AV_SCRATCH_8] {
            let v = self.reg(slot);
            if v == 0 {
                continue;
            }
            self.set(slot, 0);
            let k = v as usize - 1;
            let fw = self.fw.as_mut().expect("running");
            match fw.bufs.get_mut(k) {
                Some(b) if b.2 == Buf::Host => b.2 = Buf::Firmware,
                // After a second configuration every picture is the firmware's again.
                Some(_) if fw.configs > 1 => {}
                _ => {
                    let s = format!("recycled picture {k} the host does not hold");
                    self.violation(s);
                }
            }
        }
    }

    fn write_picture(&mut self, k: usize, error: bool) {
        let fw = self.fw.as_ref().expect("running");
        let (ey, euv, _) = fw.bufs[k];
        let Some(p) = fw.reader.picture().cloned() else {
            return;
        };
        let _ = error;
        let swap = |row: &mut [u8], e: &Entry| {
            if e.endian != canvas::ENDIAN_SWAP64 {
                for c in row.as_chunks_mut::<8>().0.iter_mut() {
                    c.reverse();
                }
            }
        };
        let mut row = vec![0u8; p.w as usize];
        for y in 0..p.h.min(ey.height) {
            row.copy_from_slice(&p.y[(y * p.w) as usize..((y + 1) * p.w) as usize]);
            swap(&mut row, &ey);
            if let Some(rg) = self.slice(ey.addr + y * ey.stride, p.w) {
                self.mem[rg].copy_from_slice(&row);
            }
        }
        for y in 0..(p.h / 2).min(euv.height) {
            for x in 0..(p.w / 2) as usize {
                let at = (y * p.w / 2) as usize + x;
                row[2 * x] = p.cb[at];
                row[2 * x + 1] = p.cr[at];
            }
            swap(&mut row, &euv);
            if let Some(rg) = self.slice(euv.addr + y * euv.stride, p.w) {
                self.mem[rg].copy_from_slice(&row);
            }
        }
    }

    /// Runs the firmware until it waits for the host or for more stream.
    fn step(&mut self) {
        loop {
            let Some(fw) = self.fw.as_ref() else {
                return;
            };
            if fw.waiting {
                return;
            }
            if fw.phase == Phase::Run {
                self.take_recycled();
            }
            let Some((start, end)) = self.next_nal() else {
                self.report();
                return;
            };
            let nal = annexb::units(&self.es[start..end])[0].bytes.to_vec();
            let offset = (self.es_base + start as u64) as u32;
            let kind = nal.first().map_or(0, |h| h & 0x1F);
            let fw = self.fw.as_mut().expect("running");
            if matches!(kind, 1 | 5) && nal[0] != 0xFF {
                if fw.phase != Phase::Run {
                    self.violation("a slice before the configuration".into());
                    self.es_rd = end;
                    continue;
                }
                let Some(k) = Self::free_buffer(fw) else {
                    // Stalled: wait for a recycle. Report what is decoded first.
                    self.report();
                    return;
                };
                if self.opts.fatal_at == Some(self.pictures_decoded) {
                    self.es_rd = end;
                    self.raise(protocol::FATAL_ERROR as u32);
                    return;
                }
                let error = fw.reader.nal(&nal).is_err();
                if error {
                    fw.errors += 1;
                }
                fw.bufs[k].2 = Buf::Host;
                fw.reference = Some(k);
                self.write_picture(k, error);
                self.pictures_decoded += 1;
                let fw = self.fw.as_mut().expect("running");
                fw.batch.push((k as u8, offset, error));
                self.es_rd = end;
                if fw.batch.len() as u32 >= self.opts.batch.max(1) {
                    self.report();
                    return;
                }
                continue;
            }
            match fw.reader.nal(&nal) {
                Ok(Unit::Sps(s)) => {
                    self.es_rd = end;
                    let (mb_w, mb_h) = (s.mb_w, s.mb_h);
                    if fw.geometry == Some((mb_w, mb_h)) && fw.phase == Phase::Run {
                        continue;
                    }
                    // Pictures decoded before a new sequence are reported first.
                    if !fw.batch.is_empty() {
                        self.es_rd = start;
                        self.report();
                        return;
                    }
                    fw.phase = Phase::WaitConfig { mb_w, mb_h };
                    self.set(
                        AV_SCRATCH_1,
                        mb_w | (mb_w * mb_h) << 8 | (self.opts.refs_field as u32) << 24,
                    );
                    let crop = self.opts.crop_skew;
                    self.set(
                        AV_SCRATCH_6,
                        (s.crop_bottom + crop) | (s.crop_right + crop) << 16,
                    );
                    self.raise(protocol::SRC_CHANGE as u32);
                    return;
                }
                Ok(_) => self.es_rd = end,
                Err(e) => {
                    self.es_rd = end;
                    let s = format!("stream error outside a slice: {e:?}");
                    self.violation(s);
                    self.raise(protocol::FATAL_ERROR as u32);
                    return;
                }
            }
            // Forget consumed stream now and then.
            if self.es_rd > RING_SLACK {
                self.es.drain(..self.es_rd);
                self.es_base += self.es_rd as u64;
                self.es_rd = 0;
            }
        }
    }

    /// A parser interrupt left over (as an earlier session's last packet can leave one).
    pub fn inject_parser_irq(&mut self) {
        self.parser_irq = true;
    }

    /// Mailbox interrupts raised so far that the host has not been told of.
    pub fn pending(&self) -> Irqs {
        Irqs {
            parser: self.parser_irq,
            mailbox: self.mailbox_irqs,
        }
    }
}

impl Io for Sim {
    fn read(&mut self, r: Reg) -> u32 {
        self.check_dos(r, false);
        match (r.block, r.off) {
            (Block::Dos, o) if o == IMEM_DMA_CTRL.off => {
                let v = self.reg(r);
                if self.dma_busy_reads > 0 {
                    self.dma_busy_reads = self.dma_busy_reads.saturating_sub(1);
                    v | IMEM_DMA_BUSY
                } else {
                    v & !IMEM_DMA_BUSY
                }
            }
            (Block::Dos, o) if o == VLD_MEM_VIFIFO_LEVEL.off => (self.es.len() - self.es_rd) as u32,
            (Block::Parser, o) if o == PARSER_VIDEO_WP.off => {
                let size = self.reg(PARSER_VIDEO_END_PTR) + 8 - self.reg(PARSER_VIDEO_START_PTR);
                let written = self.es_base + self.es.len() as u64;
                self.reg(PARSER_VIDEO_START_PTR) + (written % size.max(8) as u64) as u32
            }
            (Block::Parser, o) if o == PARSER_VIDEO_HOLE.off => 0,
            _ => self.reg(r),
        }
    }

    fn write(&mut self, r: Reg, v: u32) {
        self.check_dos(r, true);
        self.writes.push((r, v));
        self.on_write(r, v);
    }

    fn modify(&mut self, r: Reg, clear: u32, set: u32) -> u32 {
        let v = (self.read(r) & !clear) | set;
        self.write(r, v);
        v
    }

    fn gate(&mut self, g: Gate, on: bool) -> bool {
        let i = match g {
            Gate::Parser => 0,
            Gate::Dos => 1,
        };
        let was = self.gates[i];
        self.gates[i] = on;
        was
    }

    fn reset_parser(&mut self) {
        self.parser_resets += 1;
        // A new ring: what a previous session left unread is gone.
        self.es.clear();
        self.es_base = 0;
        self.es_rd = 0;
    }

    fn canvas(&mut self, index: u8, e: Entry) {
        if index < canvas::FIRST {
            self.violation(format!("canvas {index:#x} is the display's"));
            return;
        }
        if !e.valid() {
            self.violation(format!("canvas {index:#x}: invalid {e:?}"));
        }
        if e.endian != canvas::ENDIAN_SWAP64 {
            self.violation(format!("canvas {index:#x} without the 64-bit swap"));
        }
        self.canvases[index as usize] = Some(e);
    }

    fn alloc(&mut self, size: u32, align: u32) -> Option<u32> {
        for i in 0..self.free_list.len() {
            let (s, len) = self.free_list[i];
            let a = s.div_ceil(align) * align;
            let end = s as u64 + len as u64;
            if a as u64 + size as u64 <= end {
                self.free_list.remove(i);
                if a > s {
                    self.free_list.push((s, a - s));
                }
                if (a as u64 + size as u64) < end {
                    self.free_list
                        .push((a + size, (end - a as u64 - size as u64) as u32));
                }
                self.free_list.sort_unstable();
                self.allocated.insert(a, size);
                return Some(a);
            }
        }
        None
    }

    fn free(&mut self, pa: u32, size: u32) {
        match self.allocated.remove(&pa) {
            Some(s) if s == size => {
                self.free_list.push((pa, size));
                self.free_list.sort_unstable();
                // Merge neighbours.
                let mut merged: Vec<(u32, u32)> = Vec::new();
                for &(s, l) in &self.free_list {
                    match merged.last_mut() {
                        Some(m) if m.0 + m.1 == s => m.1 += l,
                        _ => merged.push((s, l)),
                    }
                }
                self.free_list = merged;
            }
            other => self.violation(format!("free({pa:#x}, {size:#x}) of {other:?}")),
        }
    }

    fn mem_write(&mut self, pa: u32, data: &[u8]) {
        if let Some(rg) = self.mem_ok("mem_write", pa, data.len() as u32) {
            self.mem[rg].copy_from_slice(data);
        }
    }

    fn mem_fill(&mut self, pa: u32, len: u32, byte: u8) {
        if let Some(rg) = self.mem_ok("mem_fill", pa, len) {
            self.mem[rg].fill(byte);
        }
    }

    fn mem_read(&mut self, pa: u32, out: &mut [u8]) {
        if let Some(rg) = self.mem_ok("mem_read", pa, out.len() as u32) {
            out.copy_from_slice(&self.mem[rg]);
        }
    }

    fn sleep_us(&mut self, us: u32) {
        self.now += us as u64;
    }

    fn now_us(&mut self) -> u64 {
        self.now
    }

    fn wait_irq(&mut self, timeout_us: u64) -> Irqs {
        // What is already pending is delivered at once, before the hardware moves on.
        let pre = self.pending();
        if pre.any() {
            self.parser_irq = false;
            self.mailbox_irqs = 0;
            self.now += 1;
            return pre;
        }
        if let Some(cmd) = self.fetching.take() {
            self.fetch(cmd);
        }
        self.step();
        let irqs = self.pending();
        if irqs.any() {
            self.parser_irq = false;
            self.mailbox_irqs = 0;
            if irqs.parser {
                // The handler's acknowledge.
                let st = self.reg(PARSER_INT_STATUS);
                self.set(PARSER_INT_STATUS, 0);
                let _ = st;
            }
            self.now += 50;
            return irqs;
        }
        self.now += timeout_us;
        Irqs::default()
    }
}
