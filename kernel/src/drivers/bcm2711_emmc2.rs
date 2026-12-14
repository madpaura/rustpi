//! The Raspberry Pi 4's SD card slot: the BCM2711's EMMC2 controller (`brcm,bcm2711-emmc2`), a
//! standard SD Host Controller 3.0, as a [`vibe_mmc::Host`]. The protocol (initialisation,
//! transfers, recovery, the MBR rule and the grow) is `vibe-mmc`'s; the card is registered by
//! [`super::mmc`] as on the Pi 3 (`mmc0`, data partitions of type 0xDA writable).
//!
//! - **Registers**: every access is 32-bit (Broadcom's iProc SDHCI does not take 8- or 16-bit
//!   writes; Linux emulates them), so the transfer mode and the command are written together.
//! - **Data**: ADMA2 with 32-bit descriptors into one 64 KiB bounce buffer below the machine's
//!   DMA limit (the controller is not cache-coherent: cleaned before a write, cleaned and
//!   invalidated around a read). A multi-block transfer ends with Auto CMD12, which this
//!   controller needs for multi-block reads (Linux's `SDHCI_QUIRK_MULTIBLOCK_READ_ACMD12`).
//! - **Waiting**: the controller's interrupt (command complete, transfer complete, errors)
//!   wakes the caller; none is polled.
//! - **Not done**: UHS (1.8 V signalling: the card stays at 3.3 V, where the firmware leaves
//!   it), card-detect (the tree says `broken-cd`: a missing card is found by its silence).

use alloc::boxed::Box;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use vibe_mmc::{Buf, Command, Error, Request, Resp};

use super::mmc::{self, CardHost, MmcCard, Policy};
use crate::arch::aarch64::cpu;
use crate::mm::mmio::MmioRegion;
use crate::mm::{self, PhysAddr, frame};
use crate::sync::WaitQueue;
use crate::time::Instant;
use crate::{dtb, info, sched, warn};

const BLKSIZECNT: usize = 0x04;
const ARG: usize = 0x08;
const CMDTM: usize = 0x0c;
const RESP0: usize = 0x10;
const DATA: usize = 0x20;
const STATUS: usize = 0x24;
/// Host control 1 (7:0), power control (15:8), block gap (23:16), wake-up (31:24).
const CONTROL0: usize = 0x28;
/// Clock control (15:0), timeout control (19:16), software reset (26:24).
const CONTROL1: usize = 0x2c;
const INTERRUPT: usize = 0x30;
const IRPT_MASK: usize = 0x34;
const IRPT_EN: usize = 0x38;
const CAPS: usize = 0x40;
const ADMA_ADDR: usize = 0x58;

const STATUS_CMD_INHIBIT: u32 = 1 << 0;
const STATUS_DAT_INHIBIT: u32 = 1 << 1;

const C0_4BIT: u32 = 1 << 1;
const C0_HIGH_SPEED: u32 = 1 << 2;
const C0_ADMA2_32: u32 = 2 << 3;
const C0_POWER_33V: u32 = (7 << 9) | (1 << 8);

const C1_CLK_INTLEN: u32 = 1 << 0;
const C1_CLK_STABLE: u32 = 1 << 1;
const C1_CLK_EN: u32 = 1 << 2;
const C1_DATA_TIMEOUT_MAX: u32 = 0xe << 16;
const C1_SRST_ALL: u32 = 1 << 24;
const C1_SRST_CMD: u32 = 1 << 25;
const C1_SRST_DAT: u32 = 1 << 26;

const INT_CMD_DONE: u32 = 1 << 0;
const INT_XFER_DONE: u32 = 1 << 1;
const INT_WRITE_RDY: u32 = 1 << 4;
const INT_READ_RDY: u32 = 1 << 5;
const INT_ERROR: u32 = 1 << 15;
const INT_CMD_TIMEOUT: u32 = 1 << 16;
const INT_CMD_CRC: u32 = 1 << 17;
const INT_CMD_END_BIT: u32 = 1 << 18;
const INT_CMD_INDEX: u32 = 1 << 19;
const INT_DATA_TIMEOUT: u32 = 1 << 20;
const INT_DATA_CRC: u32 = 1 << 21;
const INT_DATA_END_BIT: u32 = 1 << 22;
const INT_AUTO_CMD: u32 = 1 << 24;
const INT_ADMA: u32 = 1 << 25;
/// Every error bit (16..31) and the two completions; card insert/remove are left out.
const INT_WANTED: u32 = 0xffff_0000 | INT_CMD_DONE | INT_XFER_DONE | INT_WRITE_RDY | INT_READ_RDY;
/// Capabilities: ADMA2 supported.
const CAPS_ADMA2: u32 = 1 << 19;

const TM_DMA: u32 = 1 << 0;
const TM_BLKCNT_EN: u32 = 1 << 1;
const TM_AUTO_CMD12: u32 = 1 << 2;
const TM_READ: u32 = 1 << 4;
const TM_MULTI: u32 = 1 << 5;
const CMD_RSP_136: u32 = 1 << 16;
const CMD_RSP_48: u32 = 2 << 16;
const CMD_RSP_48_BUSY: u32 = 3 << 16;
const CMD_CRC_CHECK: u32 = 1 << 19;
const CMD_INDEX_CHECK: u32 = 1 << 20;
const CMD_DATA: u32 = 1 << 21;

/// ADMA2 descriptor attributes: valid, end, action "transfer data".
const ADMA_VALID: u64 = 1 << 0;
const ADMA_END: u64 = 1 << 1;
const ADMA_TRAN: u64 = 2 << 4;
/// Bytes per descriptor (a length field of 0 meaning 64 KiB is not trusted).
const ADMA_CHUNK: usize = 32 * 1024;

const BOUNCE_ORDER: usize = 4;
const BOUNCE: usize = 4096 << BOUNCE_ORDER;
const MAX_BLOCKS: u32 = (BOUNCE / 512) as u32;

const WAIT_CMD: Duration = Duration::from_millis(500);
/// A write's busy can last long on a slow card (the SD specification allows 250 ms per block,
/// and an erase before it).
const WAIT_DATA: Duration = Duration::from_secs(3);

const CONFIG: vibe_mmc::Config = vibe_mmc::Config {
    max_hz: 50_000_000,
    bus_width: 4,
    high_speed: true,
    read_scr: true,
    op_cond_timeout_ms: 1000,
    op_cond_period_us: 1000,
    mmc_rca: 1,
};

/// Shared with the interrupt handler.
struct IrqState {
    regs: MmioRegion,
    /// INTERRUPT bits the handler took since the request started.
    seen: AtomicU32,
    wq: WaitQueue,
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the address of an `IrqState` leaked at registration (never freed).
    let s = unsafe { &*(ctx as *const IrqState) };
    let st = s.regs.read32(INTERRUPT);
    if st != 0 {
        // Level-triggered: clear what is pending (write one to clear) before returning.
        s.regs.write32(INTERRUPT, st);
        s.seen.fetch_or(st, Ordering::AcqRel);
        s.wq.wake_all();
    }
}

pub struct Emmc2 {
    regs: MmioRegion,
    irq: &'static IrqState,
    base_hz: u32,
    control0: u32,
    /// ADMA2 (else programmed I/O through the data port).
    adma: bool,
    bounce_pa: PhysAddr,
    bounce_va: usize,
    bounce_bus: u32,
    desc_pa: PhysAddr,
    desc_va: usize,
    desc_bus: u32,
}

// SAFETY: the bounce buffer and the descriptor page are owned by this value; MMIO regions are
// plain addresses.
unsafe impl Send for Emmc2 {}

impl Drop for Emmc2 {
    fn drop(&mut self) {
        frame::free_order(self.bounce_pa, BOUNCE_ORDER);
        frame::free_order(self.desc_pa, 0);
    }
}

/// Polls `cond` for at most `timeout`: a short spin, then 100 us sleeps (only for the
/// controller's own handshakes: clock stable, reset done, inhibit bits).
fn settle(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        let waited = start.elapsed();
        if waited > timeout {
            return cond();
        }
        if waited > Duration::from_micros(50) {
            sched::sleep(Duration::from_micros(100));
        } else {
            core::hint::spin_loop();
        }
    }
}

impl Emmc2 {
    fn reset(&mut self, bits: u32) -> bool {
        let r = self.regs;
        r.write32(CONTROL1, r.read32(CONTROL1) | bits);
        settle(Duration::from_millis(100), || {
            r.read32(CONTROL1) & bits == 0
        })
    }

    /// Powers the bus at 3.3 V, 1-bit, ADMA2, interrupts on, identification clock.
    fn start(&mut self) -> bool {
        if !self.reset(C1_SRST_ALL) {
            warn!("emmc2: the controller's reset did not complete");
            return false;
        }
        let r = self.regs;
        self.control0 = C0_POWER_33V | if self.adma { C0_ADMA2_32 } else { 0 };
        r.write32(CONTROL0, self.control0);
        r.write32(IRPT_MASK, INT_WANTED);
        r.write32(IRPT_EN, INT_WANTED);
        r.write32(INTERRUPT, u32::MAX);
        self.clock(400_000) > 0
    }

    /// Sets the card clock to at most `hz` (10-bit divided clock: base / 2N, N = 0 the base);
    /// above 25 MHz the host drives high-speed timing. Returns the rate set, 0 if the clock
    /// never stabilised.
    fn clock(&mut self, hz: u32) -> u32 {
        let r = self.regs;
        let c1 = r.read32(CONTROL1) & !(0xffff | 0xf << 16);
        r.write32(CONTROL1, c1);
        let hz = hz.max(1);
        let n = if self.base_hz <= hz {
            0
        } else {
            self.base_hz.div_ceil(2 * hz).min(0x3ff)
        };
        let actual = if n == 0 {
            self.base_hz
        } else {
            self.base_hz / (2 * n)
        };
        let div = ((n & 0xff) << 8) | ((n >> 8) & 0x3) << 6;
        let c1 = c1 | div | C1_CLK_INTLEN | C1_DATA_TIMEOUT_MAX;
        r.write32(CONTROL1, c1);
        if !settle(Duration::from_millis(20), || {
            r.read32(CONTROL1) & C1_CLK_STABLE != 0
        }) {
            warn!("emmc2: the clock did not stabilise at {} Hz", actual);
            return 0;
        }
        r.write32(CONTROL1, c1 | C1_CLK_EN);
        if actual > 25_000_000 {
            self.control0 |= C0_HIGH_SPEED;
        } else {
            self.control0 &= !C0_HIGH_SPEED;
        }
        r.write32(CONTROL0, self.control0);
        actual
    }

    /// Waits for the interrupt bits `want` (or an error); returns the bits seen.
    fn wait_for(&self, want: u32, timeout: Duration) -> u32 {
        let s = self.irq;
        let done = |st: u32| st & want == want || st & INT_ERROR != 0;
        s.wq.wait_timeout(|| done(s.seen.load(Ordering::Acquire)), timeout);
        s.seen.load(Ordering::Acquire)
    }

    /// After an error: the command and data lines reset, the status cleared.
    fn recover(&mut self) {
        self.reset(C1_SRST_CMD | C1_SRST_DAT);
        self.regs.write32(INTERRUPT, u32::MAX);
    }

    fn run(
        &mut self,
        c: &Command,
        data: Option<&mut vibe_mmc::Data<'_>>,
    ) -> Result<[u32; 4], Error> {
        let r = self.regs;
        let busy = c.resp.busy();
        let inhibit = STATUS_CMD_INHIBIT
            | if data.is_some() || busy {
                STATUS_DAT_INHIBIT
            } else {
                0
            };
        if !settle(Duration::from_millis(100), || {
            r.read32(STATUS) & inhibit == 0
        }) {
            warn!(
                "emmc2: CMD{}: lines still busy ({:#x})",
                c.index,
                r.read32(STATUS)
            );
            self.recover();
            return Err(Error::Controller(r.read32(STATUS)));
        }
        let mut word = (c.index as u32) << 24
            | match c.resp {
                Resp::None => 0,
                Resp::R2 => CMD_RSP_136 | CMD_CRC_CHECK,
                Resp::R3 => CMD_RSP_48,
                Resp::R1b => CMD_RSP_48_BUSY | CMD_CRC_CHECK | CMD_INDEX_CHECK,
                Resp::R1 | Resp::R6 | Resp::R7 => CMD_RSP_48 | CMD_CRC_CHECK | CMD_INDEX_CHECK,
            };
        let mut len = 0;
        let mut read = false;
        if let Some(d) = &data {
            len = d.len();
            let bs = d.block_size as usize;
            if len == 0 || len > BOUNCE || bs == 0 || bs > 2048 || !len.is_multiple_of(bs) {
                return Err(Error::Unsupported(
                    "a transfer larger than the bounce buffer",
                ));
            }
            let blocks = (len / bs) as u32;
            match &d.buf {
                Buf::Write(src) => {
                    // SAFETY: the bounce buffer is ours, BOUNCE bytes in the direct map; `src`
                    // holds `len` <= BOUNCE bytes.
                    unsafe {
                        core::ptr::copy_nonoverlapping(src.as_ptr(), self.bounce_va as *mut u8, len)
                    };
                    cpu::dcache_clean_poc(self.bounce_va, len);
                }
                Buf::Read(_) => {
                    read = true;
                    cpu::dcache_clean_inval_poc(self.bounce_va, len);
                }
            }
            if self.adma {
                self.descriptors(len);
                r.write32(ADMA_ADDR, self.desc_bus);
                word |= TM_DMA;
            }
            r.write32(BLKSIZECNT, blocks << 16 | bs as u32);
            word |= CMD_DATA | TM_BLKCNT_EN;
            if read {
                word |= TM_READ;
            }
            if blocks > 1 {
                word |= TM_MULTI;
            }
        }
        self.irq.seen.store(0, Ordering::Release);
        r.write32(ARG, c.arg);
        // A multi-block request carries its stop as Auto CMD12 (see the module's notes).
        let multi = word & TM_MULTI != 0;
        if multi {
            word |= TM_AUTO_CMD12;
        }
        r.write32(CMDTM, word);
        if let (Some(d), false) = (&data, self.adma) {
            self.pio(len, d.block_size as usize, read);
        }
        let want = if data.is_some() || busy {
            INT_CMD_DONE | INT_XFER_DONE
        } else {
            INT_CMD_DONE
        };
        let st = self.wait_for(
            want,
            if data.is_some() || busy {
                WAIT_DATA
            } else {
                WAIT_CMD
            },
        );
        if let Some(e) = status_error(st, want, c.resp) {
            let quiet = matches!(c.index, 1 | 5 | 8 | 41 | 55);
            if !quiet || data.is_some() {
                warn!(
                    "emmc2: CMD{} arg {:#x}: {:?} (interrupt {:#x})",
                    c.index, c.arg, e, st
                );
            }
            self.recover();
            return Err(e);
        }
        let rsp = [
            r.read32(RESP0),
            r.read32(RESP0 + 4),
            r.read32(RESP0 + 8),
            r.read32(RESP0 + 12),
        ];
        if let Some(d) = data
            && let Buf::Read(dst) = &mut d.buf
        {
            // Lines loaded speculatively during the transfer are dropped before the copy.
            cpu::dcache_clean_inval_poc(self.bounce_va, len);
            // SAFETY: as in the write path, reversed; the transfer is complete.
            unsafe {
                core::ptr::copy_nonoverlapping(self.bounce_va as *const u8, dst.as_mut_ptr(), len)
            };
        }
        Ok(match c.resp {
            Resp::None => [0; 4],
            // The controller keeps bits 127..8 (no CRC), shifted down by 8: back into place.
            Resp::R2 => [
                rsp[0] << 8,
                rsp[1] << 8 | rsp[0] >> 24,
                rsp[2] << 8 | rsp[1] >> 24,
                rsp[3] << 8 | rsp[2] >> 24,
            ],
            _ => [rsp[0], 0, 0, 0],
        })
    }

    /// Moves `len` bytes between the bounce buffer and the buffer data port, a block each time
    /// the controller says it is ready (no ADMA2: QEMU's model). Stops at the first error; the
    /// caller's wait then reports it.
    fn pio(&self, len: usize, bs: usize, read: bool) {
        let ready = if read { INT_READ_RDY } else { INT_WRITE_RDY };
        let s = self.irq;
        let words = self.bounce_va as *mut u32;
        for b in 0..len / bs {
            let st = self.wait_for(ready, WAIT_DATA);
            if st & ready == 0 || st & INT_ERROR != 0 {
                return;
            }
            s.seen.fetch_and(!ready, Ordering::AcqRel);
            for i in b * bs / 4..(b + 1) * bs / 4 {
                // SAFETY: `i` < len / 4 <= BOUNCE / 4: inside the bounce buffer, ours.
                unsafe {
                    if read {
                        words.add(i).write(self.regs.read32(DATA));
                    } else {
                        self.regs.write32(DATA, words.add(i).read());
                    }
                }
            }
        }
    }

    /// The ADMA2 table for `len` bytes of the bounce buffer.
    fn descriptors(&mut self, len: usize) {
        let table = self.desc_va as *mut u64;
        let n = len.div_ceil(ADMA_CHUNK);
        for i in 0..n {
            let size = (len - i * ADMA_CHUNK).min(ADMA_CHUNK) as u64;
            let addr = self.bounce_bus as u64 + (i * ADMA_CHUNK) as u64;
            let end = if i + 1 == n { ADMA_END } else { 0 };
            // SAFETY: the descriptor page is ours; at most BOUNCE / ADMA_CHUNK (2) entries.
            unsafe {
                table
                    .add(i)
                    .write_volatile(ADMA_VALID | ADMA_TRAN | end | size << 16 | addr << 32)
            };
        }
        cpu::dcache_clean_poc(self.desc_va, n * 8);
    }
}

/// What the interrupt bits of a finished (or timed-out) request mean.
fn status_error(st: u32, want: u32, resp: Resp) -> Option<Error> {
    if st & INT_CMD_TIMEOUT != 0 {
        return Some(Error::NoResponse);
    }
    if st & (INT_CMD_CRC | INT_CMD_END_BIT | INT_CMD_INDEX) != 0 && resp.crc() {
        return Some(Error::ResponseCrc);
    }
    if st & (INT_DATA_CRC | INT_DATA_END_BIT) != 0 {
        return Some(Error::DataCrc);
    }
    if st & INT_DATA_TIMEOUT != 0 {
        return Some(if want & INT_XFER_DONE != 0 && !resp.busy() {
            Error::DataTimeout
        } else {
            Error::Busy
        });
    }
    if st & (INT_AUTO_CMD | INT_ADMA) != 0
        || (st & INT_ERROR != 0
            && st & 0xffff_0000 & !(INT_CMD_CRC | INT_CMD_END_BIT | INT_CMD_INDEX) != 0)
    {
        return Some(Error::Controller(st));
    }
    if st & want != want {
        return Some(if want & INT_XFER_DONE != 0 {
            Error::DataTimeout
        } else {
            Error::NoResponse
        });
    }
    None
}

impl vibe_mmc::Host for Emmc2 {
    fn request(&mut self, req: Request<'_>) -> Result<[u32; 4], Error> {
        let Request { cmd, data, stop } = req;
        match data {
            Some(mut d) => {
                super::leds::activity();
                let multi = d.blocks() > 1;
                let r = self.run(&cmd, Some(&mut d));
                // A single-block request with a stop (none is made today) still gets it.
                if !multi && let Some(s) = stop {
                    self.run(&s, None)?;
                }
                r
            }
            None => {
                let r = self.run(&cmd, None)?;
                if let Some(s) = stop {
                    self.run(&s, None)?;
                }
                Ok(r)
            }
        }
    }

    fn set_clock(&mut self, hz: u32) -> u32 {
        self.clock(hz)
    }

    fn set_bus_width(&mut self, bits: u8) {
        if bits >= 4 {
            self.control0 |= C0_4BIT;
        } else {
            self.control0 &= !C0_4BIT;
        }
        self.regs.write32(CONTROL0, self.control0);
    }

    fn delay_us(&mut self, us: u32) {
        sched::sleep(Duration::from_micros(us as u64));
    }

    fn now_us(&mut self) -> u64 {
        Instant::now().as_nanos() / 1000
    }

    fn max_blocks(&self) -> u32 {
        MAX_BLOCKS
    }
}

/// No write fence beyond the block devices' own (as the Pi 3's SDHOST, see [`super::mmc`]).
impl CardHost for Emmc2 {}

/// The DMA offset of the controller's bus (bus address = physical + offset), from its parent's
/// `dma-ranges` (`emmc2bus` maps RAM 1:1 on the Pi 4).
fn bus_offset(fdt: &vibe_fdt::Fdt<'_>, node: &dtb::Node) -> Option<i64> {
    let Some(bus) = fdt.parent_of(node) else {
        return Some(0);
    };
    match dtb::dma_windows(fdt, &bus) {
        Ok(None) => Some(0),
        Ok(Some(w)) => w
            .iter()
            .find(|&&(_, cpu, _)| cpu == 0)
            .map(|&(bus, cpu, _)| bus as i64 - cpu as i64),
        Err(()) => None,
    }
}

/// Boot argument `sdbench`: reads 32 MiB twice (512 MiB into the card, past a boot partition)
/// and logs the rate and whether both reads gave the same bytes.
fn bench(card: &MmcCard<Emmc2>) {
    let mut buf = alloc::vec![0u8; BOUNCE];
    let at = if card.info.blocks > (1 << 20) + (64 << 11) {
        1 << 20
    } else {
        0
    };
    let chunks = (32usize << 20) / buf.len();
    let mut run = || -> Option<(u64, u64)> {
        let t = Instant::now();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for k in 0..chunks {
            card.read(at + (k * MAX_BLOCKS as usize) as u64, &mut buf)
                .ok()?;
            for &b in buf.iter() {
                h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
        Some((t.elapsed().as_micros() as u64, h))
    };
    let (a, b) = (run(), run());
    let rate = |r: Option<(u64, u64)>| r.map_or(0, |(us, _)| (32u64 << 20) / us.max(1));
    info!(
        "emmc2: bench 32 MiB at block {}: {} MB/s, {} MB/s (with checksum), data {}",
        at,
        rate(a),
        rate(b),
        match (a, b) {
            (Some((_, x)), Some((_, y))) if x == y => "identical",
            (Some(_), Some(_)) => "DIFFERENT",
            _ => "unread (an error)",
        }
    );
}

/// Late-init stage `emmc2`: the Pi 4's SD card, registered as `mmc0`. Silent elsewhere.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_available("brcm,bcm2711-emmc2").next() else {
        return;
    };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("emmc2: controller without a translatable reg");
        return;
    };
    let Ok(regs) = mm::ioremap(pa as usize, 0x100) else {
        warn!("emmc2: cannot map {:#x}", pa);
        return;
    };
    let Some(spec) = dtb::irq_spec(fdt, &node, 0) else {
        warn!("emmc2: no interrupt in the tree");
        return;
    };
    let Some(offset) = bus_offset(fdt, &node) else {
        warn!("emmc2: its bus's dma-ranges cannot be read");
        return;
    };
    // The controller's base clock: the firmware's EMMC2 clock, else what the capabilities say.
    let caps_hz = ((regs.read32(CAPS) >> 8) & 0xff) * 1_000_000;
    let base_hz = super::bcm2835_clk::emmc2_clock_hz()
        .or((caps_hz > 0).then_some(caps_hz))
        .unwrap_or(100_000_000);
    // DMA memory: below the machine's limit and the controller's 32-bit reach.
    let limit = (mm::dma::limit().unwrap_or(usize::MAX) as u64).min(1 << 32);
    let limit = (limit as i64 - offset.max(0)) as usize;
    let Some(bounce) = frame::alloc_order_below(BOUNCE_ORDER, limit) else {
        warn!("emmc2: no 64 KiB block for the bounce buffer");
        return;
    };
    let Some(desc) = frame::alloc_order_below(0, limit) else {
        frame::free_order(bounce, BOUNCE_ORDER);
        warn!("emmc2: no page for the descriptors");
        return;
    };
    let s: &'static IrqState = Box::leak(Box::new(IrqState {
        regs,
        seen: AtomicU32::new(0),
        wq: WaitQueue::new(),
    }));
    let mut host = Emmc2 {
        regs,
        irq: s,
        base_hz,
        control0: 0,
        adma: regs.read32(CAPS) & CAPS_ADMA2 != 0,
        bounce_pa: bounce,
        bounce_va: bounce.to_virt().as_usize(),
        bounce_bus: (bounce.as_u64() as i64 + offset) as u32,
        desc_pa: desc,
        desc_va: desc.to_virt().as_usize(),
        desc_bus: (desc.as_u64() as i64 + offset) as u32,
    };
    // Interrupts stay off at the controller until `start` enables them.
    regs.write32(IRPT_EN, 0);
    // Shared with the WiFi's SDIO controller on the Pi 4 (both are GIC SPI 126).
    if let Err(e) = crate::irq::register_shared(spec, on_irq, s as *const IrqState as usize) {
        warn!("emmc2: interrupt {}: {:?}", spec.intid, e);
        return;
    }
    let t = Instant::now();
    if !host.start() {
        return;
    }
    let card = match vibe_mmc::init::init_sd(&mut host, &CONFIG, &mut |_| {}) {
        Ok(c) => c,
        Err(e) if e.no_card() => {
            info!("emmc2: no card");
            return;
        }
        Err(e) => {
            warn!("emmc2: card not usable: {}", e);
            return;
        }
    };
    let blocks = card.blocks;
    crate::hwinfo::set(
        "storage.sd_card",
        &alloc::format!("{} MiB ({})", blocks / 2048, card.kind_name()),
    );
    info!(
        "emmc2: card of {} MiB ({}), ready in {} ms (base clock {} MHz, capabilities {:#x}, {})",
        blocks / 2048,
        card.kind_name(),
        t.elapsed().as_millis(),
        base_hz / 1_000_000,
        regs.read32(CAPS),
        if host.adma { "ADMA2" } else { "programmed I/O" }
    );
    let card = alloc::sync::Arc::new(MmcCard::new(host, card, "mmc0", "sd", 0));
    if crate::bootargs::has("sdbench") {
        let c = card.clone();
        let _ = sched::spawn("sd-bench", move || bench(&c));
    }
    mmc::register(
        card,
        Policy {
            writes: true,
            grow: true,
            retries: 1,
        },
    );
}
