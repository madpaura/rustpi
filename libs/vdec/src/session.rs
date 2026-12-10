//! One decoding session on VDEC_1 (B.3): power, clock and firmware up, the parser fed one packet
//! at a time, the firmware's commands answered, pictures handed out and recycled, everything
//! powered down and freed at the end. Non-blocking: [`crate::driver::Decoder`] does the waiting.

use alloc::vec::Vec;

use crate::canvas;
use crate::firmware::{self, FwError};
use crate::io::{Gate, Io};
use crate::layout::{self, Geometry, GeometryError, PAGE};
use crate::pictures::{Book, BookError};
use crate::protocol::{self, Command};
use crate::regs::*;
use crate::stream::{self, Offsets, Stamps};

/// How long the decoder's memory port stays closed before the isolation, for the transactions
/// already granted to complete (Fuchsia's `PowerOff` waits 10 us, Amlogic's V4L2 driver 60..70
/// us around its core reset).
pub const DMC_DRAIN_US: u32 = 70;

/// Tunables (defaults: Linux's values).
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// The stream ring.
    pub fifo_size: u32,
    /// How long one packet may take to go through the parser.
    pub parser_timeout_us: u64,
    /// How long the instruction memory DMA may take.
    pub dma_timeout_us: u64,
    /// While draining: no interrupt for this long means the firmware has given out everything.
    pub quiet_us: u64,
    /// Most output pictures (the firmware asks for max_refs + 5, at most 24).
    pub max_pictures: u32,
    /// A second reset of the cores once their memories are on and isolation is off (not Linux's:
    /// without it, on the board, everything but I_PCM and skipped macroblocks decodes to garbage,
    /// the decoder's memories holding what they held at power-on). Default on.
    pub reset_after_power: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            fifo_size: layout::VIFIFO_SIZE,
            parser_timeout_us: 200_000,
            dma_timeout_us: 10_000,
            quiet_us: 50_000,
            max_pictures: layout::MAX_PICTURES,
            reset_after_power: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A buffer could not be had (which one).
    Memory(&'static str),
    /// The workspace landed below the firmware's 16 MiB offset.
    WorkspaceLow(u32),
    Firmware(FwError),
    /// The instruction memory DMA did not finish (IMEM_DMA_CTRL as last read).
    FirmwareLoad(u32),
    /// The power bits did not read back cleared (SLEEP0, ISO0).
    Power(u32, u32),
    /// A packet was not consumed in time (PARSER_INT_STATUS, VIFIFO level at the time).
    ParserTimeout(u32, u32),
    /// Packet larger than the parser takes.
    PacketTooLarge(u32),
    /// Empty packet.
    EmptyPacket,
    /// FATAL_ERROR from the firmware.
    Fatal,
    BadWidth(u32),
    BadHeight(u32),
    /// SRC_CHANGE with values that make no sense (AV_SCRATCH_1, AV_SCRATCH_6).
    Geometry(GeometryError),
    /// The stream changed size mid-session: close and open again.
    ResolutionChange,
    /// The firmware or the client broke the picture bookkeeping.
    Book(BookError),
    /// FRAMES_READY with more pictures than the protocol carries.
    TooManyFrames(u32),
    /// The session has ended (closed, or failed earlier).
    Closed,
}

/// A buffer: physical address and size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub pa: u32,
    pub size: u32,
}

/// A decoded picture, the client's until released. One contiguous block: luma at
/// `luma_offset`, interleaved chroma (NV12, Cb first) at `chroma_offset`, both `pitch` bytes per
/// line; the visible picture is `width` x `height` at the top left of the coded picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub index: u8,
    pub pa: u32,
    pub size: u32,
    pub luma_offset: u32,
    pub chroma_offset: u32,
    pub pitch: u32,
    pub luma_lines: u32,
    pub chroma_lines: u32,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    /// The timestamp given with the packet the picture came from.
    pub timestamp: Option<u64>,
    /// Low 32 bits of its stream offset.
    pub offset: u32,
    /// The firmware flagged decoding errors.
    pub error: bool,
    /// 5 / 6: two interlaced fields (top / bottom first).
    pub structure: u8,
}

/// The picture buffers (and their motion-vector buffer) of a stopped session, kept for the next
/// session of the same stream: a flush for a seek stops the firmware and starts it again
/// without freeing what the client has mapped or shows ([`Session::stop_keeping`],
/// [`Session::start_with`]). Offered at the next session's first SRC_CHANGE, taken when the
/// geometry is the same, else freed and new buffers allocated.
#[derive(Debug, PartialEq, Eq)]
pub struct Kept {
    pub geometry: Geometry,
    pub mv: Block,
    pub pictures: Vec<Block>,
}

impl Kept {
    /// Gives the blocks back (when no session takes them).
    pub fn free(self, io: &mut dyn Io) {
        io.free(self.mv.pa, self.mv.size);
        for b in self.pictures {
            io.free(b.pa, b.size);
        }
    }
}

/// The timestamp the end-of-stream packet is fed with ([`crate::driver::EOS_STAMP`]; callers'
/// timestamps must differ).
pub const EOS_STAMP: u64 = u64::MAX;

/// What [`Session::feed`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feed {
    /// Handed to the parser; its stream offset.
    Queued(u64),
    /// A packet is still in the parser (one at a time): wait for its interrupt.
    Busy,
    /// Not enough room in the ring: wait for the decoder to consume.
    Full,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub packets: u64,
    pub bytes: u64,
    pub mailbox: u64,
    pub src_changes: u32,
    pub pictures: u64,
    pub flagged: u64,
    /// AV_SCRATCH_D: the firmware's error count, summed.
    pub error_count: u64,
    pub recycled: u64,
    /// Recycles that found AV_SCRATCH_7 and 8 both busy.
    pub recycle_waits: u64,
    pub unmatched_stamps: u64,
    pub other_commands: u64,
    pub sei: u64,
    pub full: u64,
}

pub struct Session {
    cfg: Config,
    fifo: Block,
    workspace: Block,
    sei: Block,
    ext: Block,
    mv: Option<Block>,
    pictures: Vec<Block>,
    packet: Option<Block>,
    geometry: Option<Geometry>,
    /// Buffers of an earlier session offered for this one ([`Kept`]).
    kept: Option<Kept>,
    /// Where the end-of-stream sequence's pictures go (a drain's configuration).
    eos_scratch: Option<Block>,
    book: Book,
    offsets: Offsets,
    stamps: Stamps,
    /// The packet in the parser: when it was started.
    in_flight: Option<u64>,
    gates_were_on: [bool; 2],
    powered: bool,
    draining: bool,
    ended: bool,
    error: Option<Error>,
    /// Last interrupt (or the drain's start).
    last_event_us: u64,
    pub stats: Stats,
}

/// Frees what was allocated if a start fails half-way.
struct Allocs(Vec<Block>);

impl Allocs {
    fn take(
        &mut self,
        io: &mut dyn Io,
        size: u32,
        align: u32,
        what: &'static str,
    ) -> Result<Block, Error> {
        let size = layout::align(size, PAGE);
        let pa = io.alloc(size, align).ok_or(Error::Memory(what))?;
        let b = Block { pa, size };
        self.0.push(b);
        Ok(b)
    }

    fn free_all(&mut self, io: &mut dyn Io) {
        for b in self.0.drain(..) {
            io.free(b.pa, b.size);
        }
    }
}

impl Session {
    /// Powers the decoder up, loads the firmware and starts the parser (B.3 steps 1..17).
    pub fn start(io: &mut dyn Io, firmware: &[u8], cfg: Config) -> Result<Session, Error> {
        Self::start_with(io, firmware, cfg, None)
    }

    /// [`Session::start`], offering the buffers `kept` from an earlier session of the stream
    /// (freed here if the start fails).
    pub fn start_with(
        io: &mut dyn Io,
        firmware: &[u8],
        cfg: Config,
        kept: Option<Kept>,
    ) -> Result<Session, Error> {
        let fw = match firmware::split(firmware) {
            Ok(f) => f,
            Err(e) => {
                if let Some(k) = kept {
                    k.free(io);
                }
                return Err(Error::Firmware(e));
            }
        };
        let mut a = Allocs(Vec::new());
        let r = (|| {
            let fifo = a.take(io, cfg.fifo_size, 64 * 1024, "stream ring")?;
            let workspace = a.take(io, layout::WORKSPACE_SIZE, PAGE, "workspace")?;
            if workspace.pa < layout::WORKSPACE_OFFSET {
                return Err(Error::WorkspaceLow(workspace.pa));
            }
            let sei = a.take(io, layout::SEI_SIZE, PAGE, "SEI buffer")?;
            let ext = a.take(io, firmware::EXT_SIZE as u32, PAGE, "extended firmware")?;
            let imem = a.take(io, firmware::IMEM_SIZE as u32, PAGE, "firmware image")?;
            Ok((fifo, workspace, sei, ext, imem))
        })();
        let (fifo, workspace, sei, ext, imem) = match r {
            Ok(v) => v,
            Err(e) => {
                a.free_all(io);
                if let Some(k) = kept {
                    k.free(io);
                }
                return Err(e);
            }
        };
        for b in [fifo, workspace, sei] {
            io.mem_fill(b.pa, b.size, 0);
        }
        io.mem_write(ext.pa, fw.ext);
        io.mem_write(imem.pa, fw.imem);
        let mut s = Session {
            cfg,
            fifo: Block {
                pa: fifo.pa,
                size: cfg.fifo_size,
            },
            workspace,
            sei,
            ext,
            mv: None,
            pictures: Vec::new(),
            packet: None,
            geometry: None,
            kept,
            eos_scratch: None,
            book: Book::new(),
            offsets: Offsets::new(fifo.pa, cfg.fifo_size),
            stamps: Stamps::new(),
            in_flight: None,
            gates_were_on: [true, true],
            powered: false,
            draining: false,
            ended: false,
            error: None,
            last_event_us: 0,
            stats: Stats::default(),
        };
        let r = s.power_up(io, imem.pa);
        io.free(imem.pa, imem.size);
        if let Err(e) = r {
            s.stop(io);
            return Err(e);
        }
        // Interrupt events of an earlier session (its last packet, its end) must not be taken
        // for this one's: a stale parser event made the first packet look consumed while the
        // parser was still fetching it, and the next fetch then broke the stream (seen on the board).
        let _ = io.wait_irq(0);
        s.last_event_us = io.now_us();
        Ok(s)
    }

    fn power_up(&mut self, io: &mut dyn Io, imem: u32) -> Result<(), Error> {
        // 2. Clock gates (on at hand-over on the bench; switched off again at stop only if
        // they were off).
        self.gates_were_on = [io.gate(Gate::Parser, true), io.gate(Gate::Dos, true)];
        // 3. VDEC_1 clock: FCLK_DIV3 undivided, then the gate.
        io.modify(HHI_VDEC_CLK_CNTL, VDEC_CLK_MASK, VDEC_CLK_SELECT);
        io.modify(HHI_VDEC_CLK_CNTL, 0, VDEC_CLK_GATE);
        // 4. Power on, settle.
        self.powered = true;
        io.modify(AO_RTI_GEN_PWR_SLEEP0, PWR_VDEC_1, 0);
        io.sleep_us(20);
        // 5..7. Reset the cores, their clocks and memories on.
        io.write(DOS_SW_RESET0, 0xFFFF_FFFC);
        io.write(DOS_SW_RESET0, 0);
        io.write(DOS_GCLK_EN0, 0x3FF);
        io.write(DOS_MEM_PD_VDEC, 0);
        // 8. Isolation off.
        io.modify(AO_RTI_GEN_PWR_ISO0, PWR_VDEC_1, 0);
        let (sleep, iso) = (io.read(AO_RTI_GEN_PWR_SLEEP0), io.read(AO_RTI_GEN_PWR_ISO0));
        if sleep & PWR_VDEC_1 != 0 || iso & PWR_VDEC_1 != 0 {
            return Err(Error::Power(sleep, iso));
        }
        // The request port at the memory controller (closed by every stop) opens again only now
        // that the interface is out of isolation.
        io.modify(DMC_REQ_CTRL, 0, DMC_REQ_VDEC);
        if self.cfg.reset_after_power {
            io.write(DOS_SW_RESET0, 0xFFFF_FFFC);
            io.write(DOS_SW_RESET0, 0);
        }
        // 9..10. DOS top.
        io.write(DOS_VDEC_MCRCC_STALL_CTRL, 0);
        io.write(GCLK_EN, 0x3FF);
        io.modify(MDEC_PIC_DC_CTRL, DC_CTRL_BIT31, 0);
        // 11. The ring in the VLD.
        let (fifo, size) = (self.fifo.pa, self.fifo.size);
        io.write(VLD_MEM_VIFIFO_CONTROL, 0);
        io.write(VLD_MEM_VIFIFO_WRAP_COUNT, 0);
        io.write(POWER_CTL_VLD, 1 << 4);
        io.write(VLD_MEM_VIFIFO_START_PTR, fifo);
        io.write(VLD_MEM_VIFIFO_CURR_PTR, fifo);
        io.write(VLD_MEM_VIFIFO_END_PTR, fifo + size - 8);
        io.modify(VLD_MEM_VIFIFO_CONTROL, 0, 1);
        io.modify(VLD_MEM_VIFIFO_CONTROL, 1, 0);
        io.write(VLD_MEM_VIFIFO_BUF_CNTL, 2);
        io.write(VLD_MEM_VIFIFO_WP, fifo);
        io.modify(VLD_MEM_VIFIFO_BUF_CNTL, 0, 1);
        io.modify(VLD_MEM_VIFIFO_BUF_CNTL, 1, 0);
        io.modify(VLD_MEM_VIFIFO_CONTROL, 0, VIFIFO_CONTROL_RUN);
        // 12. Firmware: both processors stopped, the image by DMA. No interrupt says the DMA is
        // over: its busy bit is read between short sleeps, for at most `dma_timeout_us`.
        io.write(MPSR, 0);
        io.write(CPSR, 0);
        io.modify(MDEC_PIC_DC_CTRL, DC_CTRL_BIT31, 0);
        io.write(IMEM_DMA_ADR, imem);
        io.write(IMEM_DMA_COUNT, firmware::IMEM_WORDS);
        io.write(IMEM_DMA_CTRL, IMEM_DMA_START);
        let t0 = io.now_us();
        loop {
            let ctrl = io.read(IMEM_DMA_CTRL);
            if ctrl & IMEM_DMA_BUSY == 0 {
                break;
            }
            if io.now_us() - t0 > self.cfg.dma_timeout_us {
                return Err(Error::FirmwareLoad(ctrl));
            }
            io.sleep_us(20);
        }
        // 13. Codec start.
        io.modify(POWER_CTL_VLD, 0, 1 << 9 | 1 << 6);
        let ws_off = self.workspace.pa - layout::WORKSPACE_OFFSET;
        io.write(AV_SCRATCH_1, ws_off);
        io.write(AV_SCRATCH_G, self.ext.pa);
        io.write(AV_SCRATCH_I, self.sei.pa.wrapping_sub(ws_off));
        let f = io.read(AV_SCRATCH_F);
        io.write(AV_SCRATCH_F, (f & 0xFFFF_FFC3) | 0x90);
        io.write(MDEC_PIC_DC_THRESH, 0x4040_38AA);
        // Not Linux's: the recycle slots cleared before the firmware runs, so a value a
        // previous session left (a picture released after its end) is not taken as a recycle.
        io.write(AV_SCRATCH_7, 0);
        io.write(AV_SCRATCH_8, 0);
        // 14..16. Mailbox interrupt, NV12 output, run.
        io.write(ASSIST_MBOX1_CLR_REG, 1);
        io.write(ASSIST_MBOX1_MASK, 1);
        io.modify(MDEC_PIC_DC_CTRL, 0, DC_CTRL_NV12);
        io.write(MPSR, 1);
        io.sleep_us(20);
        // 17. The parser.
        io.reset_parser();
        io.write(PARSER_CONFIG, PARSER_CONFIG_INIT);
        io.write(PFIFO_RD_PTR, 0);
        io.write(PFIFO_WR_PTR, 0);
        io.write(PARSER_SEARCH_PATTERN, PARSER_PATTERN);
        io.write(PARSER_SEARCH_MASK, PARSER_MASK);
        io.write(PARSER_CONFIG, PARSER_CONFIG_RUN);
        io.write(PARSER_CONTROL, PARSER_SEARCH_START);
        io.write(PARSER_VIDEO_START_PTR, fifo);
        io.write(PARSER_VIDEO_END_PTR, fifo + size - 8);
        io.modify(PARSER_ES_CONTROL, 1, 0);
        io.write(DOS_GEN_CTRL0, 0);
        io.write(VLD_MEM_VIFIFO_BUF_CNTL, 1);
        io.modify(VLD_MEM_VIFIFO_BUF_CNTL, 1, 0);
        io.write(PARSER_INT_STATUS, 0xFFFF);
        io.write(PARSER_INT_ENABLE, PARSER_INT_HOST_EN);
        Ok(())
    }

    pub fn error(&self) -> Option<Error> {
        self.error
    }

    fn fail(&mut self, e: Error) -> Error {
        self.error.get_or_insert(e);
        e
    }

    fn check(&self) -> Result<(), Error> {
        match self.error {
            Some(e) => Err(e),
            None if !self.powered => Err(Error::Closed),
            None => Ok(()),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn geometry(&self) -> Option<Geometry> {
        self.geometry
    }

    pub fn fifo(&self) -> Block {
        self.fifo
    }

    pub fn workspace(&self) -> Block {
        self.workspace
    }

    pub fn pictures(&self) -> &[Block] {
        &self.pictures
    }

    pub fn book(&self) -> &Book {
        &self.book
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn draining(&self) -> bool {
        self.draining
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    pub fn last_event_us(&self) -> u64 {
        self.last_event_us
    }

    /// Hands one packet (whole NAL units, Annex B) to the parser, or says why not now.
    pub fn feed(&mut self, io: &mut dyn Io, data: &[u8], timestamp: u64) -> Result<Feed, Error> {
        self.check()?;
        if data.is_empty() {
            return Err(Error::EmptyPacket);
        }
        if data.len() > stream::MAX_PACKET as usize {
            return Err(Error::PacketTooLarge(data.len() as u32));
        }
        if self.in_flight.is_some() {
            return Ok(Feed::Busy);
        }
        let len = data.len() as u32;
        let padded = stream::padded(len);
        let total = padded + stream::TAIL;
        let level = io.read(VLD_MEM_VIFIFO_LEVEL);
        let hole = io.read(PARSER_VIDEO_HOLE);
        if stream::free_space(self.fifo.size, level, hole) < total {
            self.stats.full += 1;
            return Ok(Feed::Full);
        }
        let need = layout::align(total, 64 * 1024);
        let buf = match self.packet {
            Some(b) if b.size >= total => b,
            old => {
                if let Some(b) = old {
                    io.free(b.pa, b.size);
                    self.packet = None;
                }
                let pa = io
                    .alloc(need, PAGE)
                    .ok_or_else(|| self.fail(Error::Memory("packet buffer")))?;
                let b = Block { pa, size: need };
                self.packet = Some(b);
                b
            }
        };
        io.mem_write(buf.pa, data);
        if padded > len {
            io.mem_fill(buf.pa + len, padded - len, 0);
        }
        io.mem_write(buf.pa + padded, &stream::TAIL_START);
        io.mem_fill(buf.pa + padded + 4, stream::TAIL - 4, 0);
        let offset = self.offsets.at(io.read(PARSER_VIDEO_WP));
        self.stamps.push(offset, timestamp);
        io.write(PFIFO_RD_PTR, 0);
        io.write(PFIFO_WR_PTR, 0);
        io.write(PARSER_CONTROL, stream::control(padded));
        io.write(PARSER_FETCH_ADDR, buf.pa);
        io.write(PARSER_FETCH_CMD, stream::fetch_cmd(padded));
        self.in_flight = Some(io.now_us());
        io.trace("packet", buf.pa, padded);
        self.stats.packets += 1;
        self.stats.bytes += len as u64;
        Ok(Feed::Queued(offset))
    }

    /// The parser interrupt: the packet in flight was consumed.
    pub fn on_parser(&mut self, io: &mut dyn Io) {
        if self.in_flight.take().is_some() {
            let (level, wp) = (io.read(VLD_MEM_VIFIFO_LEVEL), io.read(PARSER_VIDEO_WP));
            io.trace("packet consumed", level, wp);
            io.write(PFIFO_RD_PTR, 0);
            io.write(PFIFO_WR_PTR, 0);
        }
        self.last_event_us = io.now_us();
    }

    /// A packet that has been in the parser too long: it is dropped (Linux writes
    /// PARSER_FETCH_CMD = 0), and since the stream now has a hole the session fails.
    pub fn check_timeouts(&mut self, io: &mut dyn Io) {
        if let Some(t) = self.in_flight
            && io.now_us().saturating_sub(t) > self.cfg.parser_timeout_us
        {
            let st = io.read(PARSER_INT_STATUS);
            let level = io.read(VLD_MEM_VIFIFO_LEVEL);
            io.write(PARSER_FETCH_CMD, 0);
            self.in_flight = None;
            self.fail(Error::ParserTimeout(st, level));
        }
    }

    /// A mailbox interrupt: reads and answers the firmware's command.
    pub fn on_mailbox(&mut self, io: &mut dyn Io) -> Result<(), Error> {
        self.check()?;
        self.stats.mailbox += 1;
        self.last_event_us = io.now_us();
        let s0 = io.read(AV_SCRATCH_0);
        let s1 = io.read(AV_SCRATCH_1);
        io.trace("mailbox", s0, s1);
        let r = match protocol::command(s0) {
            Command::None => Ok(()),
            Command::SrcChange => self.src_change(io),
            Command::FramesReady(n) => self.frames_ready(io, n),
            Command::Fatal => Err(Error::Fatal),
            Command::BadWidth => Err(Error::BadWidth((io.read(AV_SCRATCH_1) + 1) * 16)),
            Command::BadHeight => Err(Error::BadHeight((io.read(AV_SCRATCH_1) + 1) * 16)),
            Command::Other(c) => {
                self.stats.other_commands += 1;
                if c == protocol::CMD_9 {
                    io.write(AV_SCRATCH_0, 0);
                }
                Ok(())
            }
        };
        if io.read(AV_SCRATCH_J) & SEI_READY != 0 {
            io.write(AV_SCRATCH_J, 0);
            self.stats.sei += 1;
        }
        if let Err(e) = r {
            return Err(self.fail(e));
        }
        self.pump_recycle(io);
        Ok(())
    }

    fn src_change(&mut self, io: &mut dyn Io) -> Result<(), Error> {
        let (s1, s6) = (io.read(AV_SCRATCH_1), io.read(AV_SCRATCH_6));
        io.trace("src_change", s1, s6);
        let g = Geometry::from_scratch(s1, s6).map_err(Error::Geometry)?;
        self.stats.src_changes += 1;
        if self.draining {
            // The end-of-stream sequence's own parameters. The firmware gives out the last
            // pictures of the stream only once this is answered (seen on the board): answered
            // with the buffers in place when they hold it (the 16x16 sequence always fits), and
            // its own picture, which comes last, ends the drain (`driver::EOS_STAMP`). Else not
            // answered, and what came is all there is.
            if let (Some(old), Some(mv)) = (self.geometry, self.mv)
                && g.mb_w <= old.mb_w
                && g.mb_h <= old.mb_h
                && g.mv_size() <= mv.size
            {
                let count = (self.pictures.len() as u32).min(g.pictures());
                // A new configuration makes every picture the firmware's again (B.3): its own
                // 16x16 picture would land in one the client may still hold (on screen). The
                // canvases of the pictures it may use point at a scratch block meanwhile; the
                // pictures already decoded are only reported, not written again.
                let size = g.picture_size();
                let Some(pa) = io.alloc(size * count, PAGE) else {
                    self.ended = true;
                    return Ok(());
                };
                let scratch = Block {
                    pa,
                    size: size * count,
                };
                io.mem_fill(scratch.pa, scratch.size, 0);
                for k in 0..count {
                    let (y, uv) = canvas::picture(k as u8);
                    let (ey, euv) = g.canvases(scratch.pa + k * size);
                    io.canvas(y, ey);
                    io.canvas(uv, euv);
                }
                if let Some(old) = self.eos_scratch.replace(scratch) {
                    io.free(old.pa, old.size);
                }
                io.write(AV_SCRATCH_1, mv.pa);
                io.write(AV_SCRATCH_4, mv.pa + g.mv_size());
                io.write(AV_SCRATCH_0, g.config_word(count));
                return Ok(());
            }
            self.ended = true;
            return Ok(());
        }
        match self.geometry {
            Some(old) if old.same_as(&g) => self.answer(io, g),
            Some(_) => Err(Error::ResolutionChange),
            None => {
                match self.kept.take() {
                    // The same stream after a flush: its buffers again (the client may still
                    // have them mapped or on screen; their contents are left alone).
                    Some(k) if k.geometry.same_as(&g) => {
                        io.mem_fill(k.mv.pa, k.mv.size, 0);
                        self.mv = Some(k.mv);
                        self.pictures = k.pictures;
                        self.geometry = Some(g);
                    }
                    other => {
                        if let Some(k) = other {
                            k.free(io);
                        }
                        self.allocate(io, g)?;
                    }
                }
                self.answer(io, g)
            }
        }
    }

    /// The stream's geometry and its picture buffers (by picture index); `None` before the
    /// first SRC_CHANGE was answered.
    pub fn picture_blocks(&self) -> Option<(Geometry, &[Block])> {
        Some((self.geometry?, &self.pictures))
    }

    fn allocate(&mut self, io: &mut dyn Io, g: Geometry) -> Result<(), Error> {
        let count = g.pictures().min(self.cfg.max_pictures);
        let mut a = Allocs(Vec::new());
        let r = (|| {
            let mv = a.take(io, g.mv_size(), PAGE, "motion vectors")?;
            let mut pics = Vec::new();
            for _ in 0..count {
                pics.push(a.take(io, g.picture_size(), PAGE, "pictures")?);
            }
            Ok((mv, pics))
        })();
        let (mv, pics) = match r {
            Ok(v) => v,
            Err(e) => {
                a.free_all(io);
                return Err(e);
            }
        };
        io.mem_fill(mv.pa, mv.size, 0);
        for b in &pics {
            io.mem_fill(b.pa, b.size, 0);
        }
        self.mv = Some(mv);
        self.pictures = pics;
        self.geometry = Some(g);
        Ok(())
    }

    /// The resume step: canvases, the motion-vector buffer, the configuration word.
    fn answer(&mut self, io: &mut dyn Io, g: Geometry) -> Result<(), Error> {
        let mv = self.mv.ok_or(Error::Closed)?;
        for (k, b) in self.pictures.iter().enumerate() {
            let k = k as u8;
            let (y, uv) = canvas::picture(k);
            let (ey, euv) = g.canvases(b.pa);
            io.canvas(y, ey);
            io.canvas(uv, euv);
            io.write(ANC0_CANVAS_ADDR.plus(k as u32), canvas::anc_word(k));
        }
        io.write(AV_SCRATCH_1, mv.pa);
        io.write(AV_SCRATCH_4, mv.pa + g.mv_size());
        self.book.configure(self.pictures.len());
        io.write(AV_SCRATCH_0, g.config_word(self.pictures.len() as u32));
        Ok(())
    }

    fn frames_ready(&mut self, io: &mut dyn Io, n: u32) -> Result<(), Error> {
        if n > protocol::MAX_FRAMES {
            return Err(Error::TooManyFrames(n));
        }
        self.stats.error_count += io.read(AV_SCRATCH_D) as u64;
        io.write(AV_SCRATCH_D, 0);
        for i in 0..n {
            let status = io.read(AV_SCRATCH_1.plus(i));
            let high = io.read(AV_SCRATCH_A.plus(i / 2));
            let f = protocol::frame(status, high, i);
            io.trace("frame", status, high);
            let ts = self.stamps.find(f.offset);
            if ts.is_none() {
                self.stats.unmatched_stamps += 1;
            }
            if self.draining && ts == Some(EOS_STAMP) {
                // The end-of-stream sequence's own picture (in the scratch block, its index
                // maybe one the client holds): everything of the stream is out.
                self.ended = true;
                continue;
            }
            self.book.decoded(f, ts).map_err(Error::Book)?;
            self.stats.pictures += 1;
            if f.error {
                self.stats.flagged += 1;
            }
        }
        io.write(AV_SCRATCH_0, 0);
        Ok(())
    }

    /// Returns pictures waiting to be recycled while AV_SCRATCH_7 or 8 is free (else later:
    /// at the next interrupt or release, never by polling).
    pub fn pump_recycle(&mut self, io: &mut dyn Io) {
        while let Some(k) = self.book.to_recycle() {
            let slot = if io.read(AV_SCRATCH_7) == 0 {
                AV_SCRATCH_7
            } else if io.read(AV_SCRATCH_8) == 0 {
                AV_SCRATCH_8
            } else {
                self.stats.recycle_waits += 1;
                return;
            };
            io.write(slot, protocol::recycle_value(k));
            io.trace("recycle", k as u32, slot.off);
            self.book.recycled();
            self.stats.recycled += 1;
        }
    }

    /// The next decoded picture, now the caller's.
    pub fn take(&mut self) -> Option<Picture> {
        let g = self.geometry?;
        let r = self.book.take()?;
        let b = self.pictures[r.frame.index as usize];
        Some(Picture {
            index: r.frame.index,
            pa: b.pa,
            size: b.size,
            luma_offset: 0,
            chroma_offset: g.luma_size(),
            pitch: g.pitch(),
            luma_lines: g.luma_lines(),
            chroma_lines: g.chroma_lines(),
            width: g.width(),
            height: g.height(),
            coded_width: g.mb_w * 16,
            coded_height: g.mb_h * 16,
            timestamp: r.timestamp,
            offset: r.frame.offset,
            error: r.frame.error,
            structure: r.frame.structure,
        })
    }

    /// Gives picture `index` back for the firmware to reuse.
    pub fn release(&mut self, io: &mut dyn Io, index: u8) -> Result<(), Error> {
        self.book.release(index).map_err(Error::Book)?;
        if self.powered && self.error.is_none() {
            self.pump_recycle(io);
        }
        Ok(())
    }

    /// From now on a SRC_CHANGE, or a quiet decoder, means the end of the stream.
    pub fn start_drain(&mut self, io: &mut dyn Io) {
        self.draining = true;
        self.last_event_us = io.now_us();
    }

    pub fn set_ended(&mut self) {
        self.ended = true;
    }

    /// The register values of [`DUMP`] (only while powered: an access to a powered-down block
    /// may hang the bus).
    pub fn dump(&self, io: &mut dyn Io, out: &mut Vec<(Reg, u32)>) {
        if self.powered {
            for &r in DUMP {
                out.push((r, io.read(r)));
            }
        }
    }

    /// [`Session::stop`], keeping the picture buffers and the motion-vector buffer for the next
    /// session of the stream ([`Session::start_with`]); everything else is freed. `None` when
    /// the stream's size was not known yet (and nothing was kept from before).
    pub fn stop_keeping(&mut self, io: &mut dyn Io) -> Option<Kept> {
        let k = match (self.geometry, self.mv.take()) {
            (Some(geometry), Some(mv)) => Some(Kept {
                geometry,
                mv,
                pictures: core::mem::take(&mut self.pictures),
            }),
            (_, mv) => {
                self.mv = mv;
                self.kept.take()
            }
        };
        self.stop(io);
        k
    }

    /// Waits (sleeping, at most `dma_timeout_us`) until the bits `busy` of `r` read clear. What
    /// does not finish is traced and the stop goes on: the port is closed before the isolation
    /// in any case.
    fn wait_idle(&self, io: &mut dyn Io, r: Reg, busy: u32) {
        let t0 = io.now_us();
        loop {
            let v = io.read(r);
            if v & busy == 0 {
                return;
            }
            if io.now_us() - t0 > self.cfg.dma_timeout_us {
                io.trace("stop: DMA still busy", r.off, v);
                return;
            }
            io.sleep_us(20);
        }
    }

    /// Stops the processor, powers the decoder down and frees every buffer (B.3 "Stop").
    pub fn stop(&mut self, io: &mut dyn Io) {
        if self.powered {
            io.write(PARSER_INT_ENABLE, 0);
            if self.in_flight.take().is_some() {
                io.write(PARSER_FETCH_CMD, 0);
            }
            io.write(PARSER_INT_STATUS, 0xFFFF);
            io.write(MPSR, 0);
            io.write(CPSR, 0);
            // Not Linux's (Fuchsia's `StopDecoding` and the vendor driver's): the processors'
            // own DMA engines finish before anything is reset.
            self.wait_idle(io, IMEM_DMA_CTRL, IMEM_DMA_BUSY);
            self.wait_idle(io, LMEM_DMA_CTRL, IMEM_DMA_BUSY);
            // And the local memory's outstanding write responses (Amlogic's own V4L2 driver).
            self.wait_idle(io, WRRSP_LMEM, WRRSP_PENDING);
            io.write(ASSIST_MBOX1_MASK, 0);
            io.write(DOS_SW_RESET0, 1 << 12 | 1 << 11);
            io.write(DOS_SW_RESET0, 0);
            let _ = io.read(DOS_SW_RESET0);
            // Not Linux's either (Fuchsia's `PowerOff`, the vendor's `dec_dmc_port_ctrl`): the
            // decoder's request port at the memory controller is closed, and transactions already
            // granted get a moment to complete, before the isolation cuts the interface. Isolating
            // with a transaction in flight hung the memory controller, and with it every CPU, on
            // the board (`docs/bpi-m5-display-video.md`, "The freeze").
            io.modify(DMC_REQ_CTRL, DMC_REQ_VDEC, 0);
            io.sleep_us(DMC_DRAIN_US);
            io.modify(AO_RTI_GEN_PWR_ISO0, 0, PWR_VDEC_1);
            io.write(DOS_MEM_PD_VDEC, 0xFFFF_FFFF);
            io.modify(AO_RTI_GEN_PWR_SLEEP0, 0, PWR_VDEC_1);
            io.modify(HHI_VDEC_CLK_CNTL, VDEC_CLK_GATE, 0);
            if !self.gates_were_on[1] {
                io.gate(Gate::Dos, false);
            }
            if !self.gates_were_on[0] {
                io.gate(Gate::Parser, false);
            }
            self.powered = false;
        }
        let mut blocks: Vec<Block> = Vec::new();
        blocks.extend([self.fifo, self.workspace, self.sei, self.ext]);
        let fifo_alloc = layout::align(self.fifo.size, PAGE);
        blocks[0].size = fifo_alloc;
        blocks.extend(self.mv.take());
        blocks.extend(self.packet.take());
        blocks.extend(self.eos_scratch.take());
        blocks.append(&mut self.pictures);
        for b in blocks {
            if b.size != 0 {
                io.free(b.pa, b.size);
            }
        }
        if let Some(k) = self.kept.take() {
            k.free(io);
        }
        self.fifo.size = 0;
        self.workspace.size = 0;
        self.sei.size = 0;
        self.ext.size = 0;
        self.stamps.clear();
        self.geometry = None;
        self.book = Book::new();
        self.ended = true;
    }
}
