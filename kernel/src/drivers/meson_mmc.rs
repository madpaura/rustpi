//! The Amlogic `meson-gx-mmc` SD/eMMC controller (v3 layout) of the Banana Pi BPI-M5 and
//! BPI-M2 Pro (S905X3): the microSD slot `mmc@ffe05000` (`mmc0`) and the on-board eMMC
//! `mmc@ffe07000` (`mmc1`). Late-init stage `meson-mmc`; silent on machines without the nodes.
//! The facts are `docs/bpi-m5-net-mmc.md` Part B (section numbers below are its).
//!
//! # Bring-up ([`bring_up`], every access through [`Io`] so the self-tests record it)
//! Nothing U-Boot left is relied on: the controller's registers as found are logged, then the
//! bus clock gate (HHI_GCLK_MPEG0 bit 25 / 26), the HHI clk0 at 24 MHz (crystal, /1: B.3; on
//! the bench U-Boot leaves exactly that, so normally nothing is written), the reset line
//! released and pulsed (Linux's `device_reset_optional`; `mmc=noreset` skips the pulse), the
//! pins checked and set only when not already on the SD/eMMC function (B.6), then the
//! controller quiesced (START 0, IRQ_EN 0, STATUS cleared), CFG = 0x0800_4890 (1 bit, 512-byte
//! blocks, no AUTO_CLK), ADJUST's resampling off, and the 400 kHz identification clock. The eMMC
//! then gets its hardware reset pulse on BOOT_12 (1 us low, 200 us). The signalling voltage is
//! never touched (3.3 V on the slot, 1.8 V fixed on the eMMC); card detect (GPIOC_6, low =
//! present) is honoured (`mmc=nocd` ignores it).
//!
//! # Commands and data (B.4)
//! Register mode, one descriptor: START 0, STATUS cleared, CFG.BLK_LEN for a data command,
//! CMD_CFG, CMD_DAT, CMD_RSP 0, a barrier, then CMD_ARG (which starts it). Completion is the
//! controller's interrupt (END_OF_CHAIN or an error bit, IRQ_EN 0x3FFF) with a timeout on every
//! wait; should the interrupt never come while STATUS shows the command finished, the driver
//! says so once and polls with sleeps from then on. Data goes through one 64 KiB bounce buffer
//! in ordinary cacheable RAM below 4 GiB: cleaned before a write, cleaned+invalidated before a
//! read and invalidated again after it (the controller is not cache-coherent). After an error:
//! START cleared, wait for the engine to go idle, STATUS cleared; the card is brought back to
//! `tran` by the caller (`vibe_mmc::io::recover`) and the transfer retried up to twice.
//!
//! # Writes (`super::mmc` has the general rule)
//! The controller itself refuses every CMD24/25 outside the ranges the registration allowed
//! (the 0xDA data partitions; sector 0 only during the grow), whatever asks. Nothing is
//! allowed with `mmc=ro`, nor on a card that failed the read self-check
//! (`vibe_mmc::io::self_check`: sector 0 read twice identically with its signature, 32 blocks
//! read in one request and one by one, identical).
//!
//! Boot options: `mmc=ro,hs,nocd,noreset,phase270,nosd,noemmc` (any subset, comma separated):
//! read-only; SD high speed up to the slot's `max-frequency` (35 MHz) instead of 25 MHz default
//! speed; ignore card detect; no controller reset pulse; U-Boot's CLOCK style (core phase 270°,
//! no ALWAYS_ON) instead of Linux's; leave the SD slot or the eMMC alone.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use vibe_fdt::{Fdt, Node};
use vibe_mmc::meson::{self, Clk0, StatusBits, Style, reg, status};
use vibe_mmc::{Buf, Command, Error, Request, Step};

use super::meson_clk::{self, Gate};
use super::meson_reset::{self, Line};
use super::meson_usb::{Fail, Io, Windows, check, update};
use super::mmc::{self, CardHost, MmcCard, Policy};
use crate::arch::cpu;
use crate::mm::frame;
use crate::mm::mmio::MmioRegion;
use crate::sync::WaitQueue;
use crate::time::Instant;
use crate::{bootargs, dtb, info, sched, warn};

/// U-Boot's tree says `amlogic,meson-sm1-mmc` only; Linux's `amlogic,meson-axg-mmc`.
pub const COMPATIBLES: [&str; 2] = ["amlogic,meson-axg-mmc", "amlogic,meson-sm1-mmc"];
const PINCTRL: &str = "amlogic,meson-g12a-periphs-pinctrl";
const HHI: &str = "amlogic,meson-gx-hhi-sysctrl";

/// Bounce buffer: 16 pages, 128 blocks per request.
const BOUNCE_ORDER: usize = 4;
const BOUNCE: usize = 4096 << BOUNCE_ORDER;
const MAX_BLOCKS: u32 = (BOUNCE / 512) as u32;
/// Waits for a completion: a command's own timeout (1 s / 4 s, CMD_CFG) and a margin.
const WAIT_CMD: Duration = Duration::from_millis(1500);
const WAIT_DATA: Duration = Duration::from_millis(5000);

/// Which controller: the facts the device tree does not name in a form read here (the clock
/// gate and clk0 come from the clock controller's IDs, the pins from pinctrl groups).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// `sd_emmc_b` at 0xFFE0_5000: the microSD slot.
    Sd,
    /// `sd_emmc_c` at 0xFFE0_7000: the eMMC.
    Emmc,
}

impl Slot {
    fn of(base: u64) -> Option<Slot> {
        match base {
            0xFFE0_5000 => Some(Slot::Sd),
            0xFFE0_7000 => Some(Slot::Emmc),
            _ => None,
        }
    }

    fn gate(self) -> Gate {
        match self {
            Slot::Sd => meson_clk::SD_EMMC_B,
            Slot::Emmc => meson_clk::SD_EMMC_C,
        }
    }

    fn clk0(self) -> Clk0 {
        match self {
            Slot::Sd => meson::CLK0_B,
            Slot::Emmc => meson::CLK0_C,
        }
    }

    fn what(self) -> &'static str {
        match self {
            Slot::Sd => "SD slot",
            Slot::Emmc => "eMMC",
        }
    }
}

/// One pin register change: at `region` + `offset`, the bits of `mask` set to `value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinWrite {
    region: Region,
    offset: u64,
    mask: u32,
    value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    Gpio = 0,
    Pull = 1,
    PullEn = 2,
    Mux = 3,
    Ds = 4,
}

const REGION_NAMES: [&str; 5] = ["gpio", "pull", "pull-enable", "mux", "ds"];

const fn pw(region: Region, reg: u64, mask: u32, value: u32) -> PinWrite {
    PinWrite {
        region,
        offset: reg * 4,
        mask,
        value,
    }
}

/// B.6, bank C: GPIOC_0..5 (D0..D3, CLK, CMD) function 1 (mux register 9 nibbles), pull-up on
/// all but CLK (pull/pull-enable register 1), drive code 3 (4 mA, ds register 1); GPIOC_6
/// (card detect) as a GPIO input (mux nibble 6 = 0, direction register 3 bit 6 = 1). The mux
/// register is what decides whether the rest is needed ([`PinSet::check`]).
const SD_PINS: PinSet = PinSet {
    check: &[
        pw(Region::Mux, 9, 0x0FFF_FFFF, 0x0011_1111),
        pw(Region::Gpio, 3, 1 << 6, 1 << 6),
    ],
    rest: &[
        pw(Region::PullEn, 1, 0x3F, 0x2F),
        pw(Region::Pull, 1, 0x3F, 0x2F),
        pw(Region::Ds, 1, 0xFFF, 0xFFF),
    ],
};

/// B.6, bank BOOT: BOOT_0..7 (D0..D7) function 1 (mux register 0), BOOT_8 (CLK), BOOT_10 (CMD),
/// BOOT_13 (DS) function 1 (mux register 1); pull-up on D0..D7 and CMD, none on CLK, pull-down
/// on DS; drive code 3. BOOT_12 (the reset line) is the pulse's ([`EMMC_RESET`]).
const EMMC_PINS: PinSet = PinSet {
    check: &[
        pw(Region::Mux, 0, 0xFFFF_FFFF, 0x1111_1111),
        pw(Region::Mux, 1, 0x00F0_0F0F, 0x0010_0101),
    ],
    rest: &[
        pw(Region::PullEn, 0, 0x25FF, 0x24FF),
        pw(Region::Pull, 0, 0x25FF, 0x04FF),
        pw(Region::Ds, 0, 0x0C33_FFFF, 0x0C33_FFFF),
    ],
};

struct PinSet {
    check: &'static [PinWrite],
    rest: &'static [PinWrite],
}

/// Card detect: GPIOC_6's input bit (gpio register 5, bit 6; 0 = a card).
const CD_INPUT: (u64, u32) = (5 * 4, 1 << 6);
/// The eMMC reset line BOOT_12: mux register 1 nibble 4, output register 1 and direction
/// register 0, bit 12 (B.8).
const EMMC_RESET: (u64, u32, u64, u64, u32) = (4, 0xF << 16, 4, 0, 1 << 12);

/// Everything the bring-up needs, from the device tree.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub slot: Slot,
    pub base: u64,
    pub len: u64,
    pub irq: Option<dtb::IrqSpec>,
    pub reset: Option<Line>,
    /// The HHI block `(address, size)`.
    pub hhi: (u64, u64),
    /// The pin bank's regions: gpio, pull, pull-enable, mux, ds.
    pub pins: [(u64, u64); 5],
    pub max_hz: u32,
    pub bus_width: u8,
    pub dma_base: u64,
}

fn translate_first(fdt: &Fdt<'_>, node: &Node<'_>) -> Option<(u64, u64)> {
    fdt.translate_reg(node).next()
}

/// The pin bank node (the `gpio-controller` child of the peripherals pin controller) and its
/// five regions by name.
fn pin_regions(fdt: &Fdt<'_>) -> Result<[(u64, u64); 5], Fail> {
    let ctrl = fdt
        .find_available(PINCTRL)
        .next()
        .ok_or_else(|| Fail::new("pins", "no peripherals pin controller in the tree"))?;
    let bank = ctrl
        .children()
        .find(|c| c.prop("gpio-controller").is_some())
        .ok_or_else(|| Fail::new("pins", "pin controller without a GPIO bank node"))?;
    let mut out = [(0u64, 0u64); 5];
    let mut found = [false; 5];
    for (name, r) in bank.prop_strs("reg-names").zip(fdt.translate_reg(&bank)) {
        if let Some(i) = REGION_NAMES.iter().position(|n| *n == name) {
            out[i] = r;
            found[i] = true;
        }
    }
    if let Some(i) = found.iter().position(|f| !f) {
        return Err(Fail::new(
            "pins",
            format!("the GPIO bank has no '{}' region", REGION_NAMES[i]),
        ));
    }
    Ok(out)
}

/// Reads the controller node `node` (one of [`COMPATIBLES`]).
pub fn parse<'a>(fdt: &'a Fdt<'a>, node: &Node<'a>) -> Result<Layout, Fail> {
    let (base, len) =
        translate_first(fdt, node).ok_or_else(|| Fail::new("node", "no translatable reg"))?;
    let slot = Slot::of(base).ok_or_else(|| {
        Fail::new(
            "node",
            format!(
                "{:#x} is not the SD (0xffe05000) or eMMC (0xffe07000) controller",
                base
            ),
        )
    })?;
    if len < 0x70 {
        return Err(Fail::new("node", format!("reg too small ({:#x})", len)));
    }
    let hhi = fdt
        .find_available(HHI)
        .next()
        .and_then(|n| translate_first(fdt, &n))
        .ok_or_else(|| Fail::new("clocks", "no HHI system controller in the tree"))?;
    let clk0 = slot.clk0();
    if (clk0.offset as u64) + 4 > hhi.1 {
        return Err(Fail::new("clocks", "the HHI block is too small for clk0"));
    }
    let reset = match meson_reset::resolve(fdt, node, None) {
        Ok(l) => Some(l),
        Err(meson_reset::ResetError::Spec(super::meson_usb::SpecError::Missing)) => None,
        Err(e) => return Err(Fail::new("resets", format!("{:?}", e))),
    };
    let pins = pin_regions(fdt)?;
    // Each pin register used must lie inside its region.
    let set = match slot {
        Slot::Sd => &SD_PINS,
        Slot::Emmc => &EMMC_PINS,
    };
    for w in set.check.iter().chain(set.rest) {
        if w.offset + 4 > pins[w.region as usize].1 {
            return Err(Fail::new("pins", "a pin register lies outside its region"));
        }
    }
    let dma_base = dtb::dma_address(fdt, node, 0)
        .ok_or_else(|| Fail::new("node", "no DMA address translation"))?;
    let default_hz = match slot {
        Slot::Sd => 50_000_000,
        Slot::Emmc => 52_000_000,
    };
    Ok(Layout {
        slot,
        base,
        len: len.min(reg::LEN as u64),
        irq: dtb::irq_spec(fdt, node, 0),
        reset,
        hhi,
        pins,
        max_hz: node.prop_u32("max-frequency").unwrap_or(default_hz),
        bus_width: match node.prop_u32("bus-width") {
            Some(8) => 8,
            Some(4) => 4,
            Some(_) => 1,
            None => 4,
        },
        dma_base,
    })
}

impl Layout {
    /// Every block the bring-up touches, for [`Windows::map`].
    pub fn windows(&self) -> Vec<(u64, u64)> {
        let mut v = vec![(self.base, self.len), self.hhi];
        v.extend_from_slice(&self.pins);
        if let Some(r) = self.reset {
            v.push(r.window);
        }
        v
    }

    fn pin(&self, region: Region, offset: u64) -> u64 {
        self.pins[region as usize].0 + offset
    }
}

/// The registers as the bring-up found them.
#[derive(Clone, Copy, Debug, Default)]
pub struct Found {
    pub clock: u32,
    pub cfg: u32,
    pub status: u32,
    pub irq_en: u32,
    pub start: u32,
    pub adjust: u32,
    pub clk0: u32,
    pub gate_was_on: bool,
    pub reset_level: Option<bool>,
    /// The pins were already on their function (nothing written to them).
    pub pins_ok: bool,
    /// Card detect: `Some(true)` = a card (GPIOC_6 low).
    pub card: Option<bool>,
}

/// Options from `mmc=`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub ro: bool,
    pub hs: bool,
    pub nocd: bool,
    pub noreset: bool,
    pub phase270: bool,
    pub nosd: bool,
    pub noemmc: bool,
}

impl Options {
    pub fn parse(v: Option<&str>) -> Options {
        let mut o = Options::default();
        for w in v.unwrap_or("").split(',') {
            match w {
                "ro" => o.ro = true,
                "hs" => o.hs = true,
                "nocd" => o.nocd = true,
                "noreset" => o.noreset = true,
                "phase270" => o.phase270 = true,
                "nosd" => o.nosd = true,
                "noemmc" => o.noemmc = true,
                _ => {}
            }
        }
        o
    }

    fn style(&self) -> Style {
        if self.phase270 {
            Style::UBootSm1
        } else {
            Style::Linux
        }
    }
}

/// The bring-up (see the module docs), up to the identification clock (and the eMMC's reset
/// pulse). Returns what it found.
pub fn bring_up(io: &mut dyn Io, l: &Layout, o: &Options) -> Result<Found, Fail> {
    let b = l.base;
    let r = |io: &mut dyn Io, off: usize| io.read(b + off as u64);
    let mut f = Found {
        clock: r(io, reg::CLOCK),
        cfg: r(io, reg::CFG),
        status: r(io, reg::STATUS),
        irq_en: r(io, reg::IRQ_EN),
        start: r(io, reg::START),
        adjust: r(io, reg::ADJUST),
        ..Found::default()
    };
    // B.10 1: the bus clock gate.
    f.gate_was_on = io
        .gate(l.slot.gate())
        .map_err(|e| Fail::new("clock gate", format!("{:?}", e)))?;
    // 2: clk0 at 24 MHz (mux 0 = crystal, divider field 0 = /1, gate on).
    let c0 = l.slot.clk0();
    let at = l.hhi.0 + c0.offset as u64;
    f.clk0 = io.read(at);
    if !c0.is_24mhz(f.clk0) {
        io.write(at, c0.at_24mhz(f.clk0));
    }
    check(io, "clk0")?;
    // 3: the reset line released, then one pulse.
    if let Some(line) = l.reset {
        let level = io.read(line.level);
        f.reset_level = Some(level & line.mask != 0);
        if level & line.mask == 0 {
            line.deassert(io);
        }
        if !o.noreset {
            line.pulse(io);
            io.delay_us(100);
        }
        check(io, "reset")?;
    }
    // The clock word is the first controller register written, before the configuration and
    // the START/interrupt registers, as in Linux's probe. On the bench (BPI-M2 Pro) the board
    // hung without a word when START, IRQ_EN, STATUS and CFG were written first after the
    // reset pulse: the pulse leaves CLOCK at its reset value, and a divider of 0 gives the
    // controller no clock of its own.
    let ident = meson::clock(400_000, o.style()).expect("400 kHz from 24 MHz");
    io.write(b + reg::CLOCK as u64, ident.word);
    io.delay_us(100);
    if io.verbose() {
        info!(
            "meson-mmc: {}: reset done, clock word {:#010x} written first",
            l.slot.what(),
            ident.word
        );
    }
    // 4: pins, only when not on their function already.
    let set = match l.slot {
        Slot::Sd => &SD_PINS,
        Slot::Emmc => &EMMC_PINS,
    };
    f.pins_ok = set
        .check
        .iter()
        .all(|w| io.read(l.pin(w.region, w.offset)) & w.mask == w.value);
    if !f.pins_ok {
        for w in set.check.iter().chain(set.rest) {
            update(io, l.pin(w.region, w.offset), w.mask, w.value);
        }
    }
    check(io, "pins")?;
    // 5: card detect.
    if l.slot == Slot::Sd {
        f.card = Some(io.read(l.pin(Region::Gpio, CD_INPUT.0)) & CD_INPUT.1 == 0);
    }
    // 6..9: CFG, stop, quiesce, ADJUST (the 400 kHz clock word is in already).
    io.write(b + reg::CFG as u64, meson::cfg_word(1, 9));
    io.write(b + reg::START as u64, 0);
    io.write(b + reg::IRQ_EN as u64, 0);
    io.write(b + reg::STATUS as u64, status::CLEAR);
    update(io, b + reg::ADJUST as u64, meson::ADJUST_ADJ_EN, 0);
    io.delay_us(10_000);
    // B.8: the eMMC's hardware reset, 1 us low then 200 us.
    if l.slot == Slot::Emmc {
        let (mux, mmask, out, dir, bit) = EMMC_RESET;
        let mux = l.pin(Region::Mux, mux);
        let out = l.pin(Region::Gpio, out);
        let dir = l.pin(Region::Gpio, dir);
        update(io, mux, mmask, 0);
        update(io, out, bit, bit);
        update(io, dir, bit, 0);
        update(io, out, bit, 0);
        io.delay_us(10);
        update(io, out, bit, bit);
        io.delay_us(200);
    }
    check(io, "controller")?;
    Ok(f)
}

// ---------------------------------------------------------------------------------------------
// Commands.

/// Register access by offset (the controller's block); recorded in the self-tests.
pub trait Regs {
    fn rd(&mut self, off: usize) -> u32;
    fn wr(&mut self, off: usize, v: u32);
}

impl Regs for MmioRegion {
    fn rd(&mut self, off: usize) -> u32 {
        self.read32(off)
    }
    fn wr(&mut self, off: usize, v: u32) {
        self.write32(off, v)
    }
}

/// Starts one command (B.4 steps 1..7): START 0, STATUS cleared, CFG.BLK_LEN for data,
/// CMD_CFG, CMD_DAT, CMD_RSP 0, a write barrier, CMD_ARG last (it starts the command).
pub fn issue(r: &mut dyn Regs, c: &Command, data: Option<(u32, bool, u32, u32)>) {
    r.wr(reg::START, 0);
    r.wr(reg::STATUS, status::CLEAR);
    let (word, dat) = match data {
        Some((blocks, write, blk_log2, addr)) => {
            let cfg = r.rd(reg::CFG);
            r.wr(
                reg::CFG,
                (cfg & !meson::cfg::BLK_LEN_MASK) | blk_log2 << meson::cfg::BLK_LEN_SHIFT,
            );
            (meson::cmd_cfg(c, Some((blocks, write))), addr)
        }
        None => (meson::cmd_cfg(c, None), 0),
    };
    r.wr(reg::CMD_CFG, word);
    r.wr(reg::CMD_DAT, dat);
    r.wr(reg::CMD_RSP, 0);
    // The descriptor before the kick (Device memory stores are ordered, but the bounce
    // buffer's cleaning must be complete too).
    cpu_wmb();
    r.wr(reg::CMD_ARG, c.arg);
}

#[inline(always)]
fn cpu_wmb() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: a barrier only.
    unsafe {
        core::arch::asm!("dsb st", options(nostack, preserves_flags))
    };
}

/// Shared with the interrupt handler.
struct IrqState {
    regs: MmioRegion,
    /// STATUS bits seen by the handler since the command started.
    seen: AtomicU32,
    count: AtomicU32,
    wq: WaitQueue,
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the address of an `IrqState` leaked at registration (never freed).
    let s = unsafe { &*(ctx as *const IrqState) };
    let st = s.regs.read32(reg::STATUS) & status::CLEAR;
    if st != 0 {
        // Level-triggered: clear what is pending before returning.
        s.regs.write32(reg::STATUS, st);
        s.seen.fetch_or(st, Ordering::AcqRel);
        s.count.fetch_add(1, Ordering::Relaxed);
        s.wq.wake_all();
    }
}

/// The last controller-level failure, for the log when initialisation stops.
#[derive(Clone, Copy, Debug)]
pub struct LastError {
    pub index: u8,
    pub status: u32,
    pub error: Error,
}

/// The controller as a `vibe-mmc` host.
pub struct Meson {
    regs: MmioRegion,
    name: &'static str,
    irq: Option<&'static IrqState>,
    /// The interrupt did not come once: poll from now on.
    polling: bool,
    style: Style,
    bounce_pa: crate::mm::PhysAddr,
    bounce_va: usize,
    bounce_bus: u32,
    block_addressed: bool,
    fence: Vec<(u64, u64)>,
    mbr_open: bool,
    hz: u32,
    pub last_error: Option<LastError>,
}

// SAFETY: the bounce buffer is owned by this value; MMIO regions are plain addresses.
unsafe impl Send for Meson {}

impl Meson {
    /// Waits for the command to finish (END_OF_CHAIN or an error bit); returns STATUS with
    /// what the interrupt handler saw.
    fn completion(&mut self, timeout: Duration) -> u32 {
        let done = |st: u32| st & (status::END_OF_CHAIN | status::ERRORS) != 0;
        let regs = self.regs;
        if let (Some(s), false) = (self.irq, self.polling) {
            let before = s.count.load(Ordering::Relaxed);
            let t = Instant::now();
            s.wq.wait_timeout(
                || done(s.seen.load(Ordering::Acquire) | regs.read32(reg::STATUS)),
                timeout,
            );
            let st = s.seen.swap(0, Ordering::AcqRel) | regs.read32(reg::STATUS);
            // Finished, but only seen when the wait ran out, the handler never having run:
            // the interrupt does not arrive. Poll from now on.
            if done(st) && s.count.load(Ordering::Relaxed) == before && t.elapsed() >= timeout / 2 {
                warn!(
                    "meson-mmc: {}: the controller's interrupt did not come (STATUS {}); polling from now on",
                    self.name,
                    StatusBits(st)
                );
                self.polling = true;
            }
            return st;
        }
        let start = Instant::now();
        loop {
            let st =
                regs.read32(reg::STATUS) | self.irq.map_or(0, |s| s.seen.swap(0, Ordering::AcqRel));
            if done(st) || start.elapsed() > timeout {
                return st;
            }
            let us = if start.elapsed() < Duration::from_millis(2) {
                100
            } else {
                1000
            };
            sched::sleep(Duration::from_micros(us));
        }
    }

    /// B.4 "after an error": stop the engine, wait for it to go idle, clear STATUS.
    fn quiesce(&mut self) {
        let r = self.regs;
        r.write32(reg::START, r.read32(reg::START) & !meson::START_DESC_BUSY);
        let start = Instant::now();
        while r.read32(reg::STATUS) & (status::BUSY | status::DESC_BUSY) != 0
            && start.elapsed() < Duration::from_millis(5)
        {
            sched::sleep(Duration::from_micros(100));
        }
        r.write32(reg::STATUS, status::CLEAR);
    }

    fn run(
        &mut self,
        c: &Command,
        data: Option<&mut Buf<'_>>,
        block_size: u32,
    ) -> Result<[u32; 4], Error> {
        let mut regs = self.regs;
        if let Some(s) = self.irq {
            s.seen.store(0, Ordering::Release);
        }
        let (dinfo, len) = match &data {
            Some(b) => {
                let len = match b {
                    Buf::Read(x) => x.len(),
                    Buf::Write(x) => x.len(),
                };
                let log2 = meson::blk_len_log2(block_size).ok_or(Error::Unsupported(
                    "a block size other than a power of two up to 512",
                ))?;
                if len > BOUNCE || len == 0 || !len.is_multiple_of(block_size as usize) {
                    return Err(Error::Unsupported(
                        "a transfer larger than the bounce buffer",
                    ));
                }
                let blocks = (len / block_size as usize) as u32;
                let write = matches!(b, Buf::Write(_));
                match b {
                    Buf::Write(src) => {
                        // SAFETY: the bounce buffer is ours, BOUNCE bytes, mapped in the direct
                        // map; `src` is a caller's buffer of `len` <= BOUNCE bytes.
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                src.as_ptr(),
                                self.bounce_va as *mut u8,
                                len,
                            )
                        };
                        cpu::dcache_clean_poc(self.bounce_va, len);
                    }
                    Buf::Read(_) => cpu::dcache_clean_inval_poc(self.bounce_va, len),
                }
                (Some((blocks, write, log2, self.bounce_bus)), len)
            }
            None => (None, 0),
        };
        issue(&mut regs, c, dinfo);
        let st = self.completion(if dinfo.is_some() { WAIT_DATA } else { WAIT_CMD });
        let err = meson::status_error(st, c, dinfo.is_some());
        let rsp = [
            regs.read32(reg::CMD_RSP),
            regs.read32(reg::CMD_RSP1),
            regs.read32(reg::CMD_RSP2),
            regs.read32(reg::CMD_RSP3),
        ];
        if let Some(e) = err {
            self.last_error = Some(LastError {
                index: c.index,
                status: st,
                error: e,
            });
            let quiet = matches!(c.index, 8 | 41 | 55 | 1) || c.index == 13;
            if dinfo.is_some() || c.index == 12 {
                warn!(
                    "meson-mmc: {}: CMD{} arg {:#x} failed: {:?}, STATUS {}",
                    self.name,
                    c.index,
                    c.arg,
                    e,
                    StatusBits(st)
                );
            } else if !quiet {
                crate::debug!(
                    "meson-mmc: {}: CMD{} arg {:#x}: {:?}, STATUS {}",
                    self.name,
                    c.index,
                    c.arg,
                    e,
                    StatusBits(st)
                );
            }
            self.quiesce();
            return Err(e);
        }
        if let Some(Buf::Read(dst)) = data {
            // Lines loaded speculatively during the DMA are dropped before the copy.
            cpu::dcache_clean_inval_poc(self.bounce_va, len);
            // SAFETY: as in the write path, reversed; the controller has finished (END_OF_CHAIN).
            unsafe {
                core::ptr::copy_nonoverlapping(self.bounce_va as *const u8, dst.as_mut_ptr(), len)
            };
        }
        self.regs.write32(reg::STATUS, status::CLEAR);
        crate::debug!(
            "meson-mmc: {}: CMD{} arg {:#x} -> {:#010x}",
            self.name,
            c.index,
            c.arg,
            rsp[0]
        );
        Ok(meson::response(rsp, c.resp))
    }

    /// Whether a write command's blocks lie inside what the registration allowed.
    fn write_allowed(&self, c: &Command, blocks: u32) -> bool {
        let lba = if self.block_addressed {
            c.arg as u64
        } else {
            c.arg as u64 / 512
        };
        let end = lba + blocks as u64;
        (self.mbr_open && lba == 0 && blocks == 1)
            || self.fence.iter().any(|&(s, n)| lba >= s && end <= s + n)
    }
}

impl Drop for Meson {
    fn drop(&mut self) {
        frame::free_order(self.bounce_pa, BOUNCE_ORDER);
    }
}

impl vibe_mmc::Host for Meson {
    fn request(&mut self, req: Request<'_>) -> Result<[u32; 4], Error> {
        let Request { cmd, data, stop } = req;
        let r = match data {
            Some(mut d) => {
                if matches!(cmd.index, 24 | 25)
                    && (!d.is_write() || !self.write_allowed(&cmd, d.blocks()))
                {
                    warn!(
                        "meson-mmc: {}: write CMD{} at {:#x} ({} blocks) refused: outside the writable partitions",
                        self.name,
                        cmd.index,
                        cmd.arg,
                        d.blocks()
                    );
                    return Err(Error::WriteProtected);
                }
                let bs = d.block_size;
                self.run(&cmd, Some(&mut d.buf), bs)
            }
            None => self.run(&cmd, None, 0),
        };
        let s = stop.map(|s| self.run(&s, None, 0));
        match (r, s) {
            (Err(e), _) => Err(e),
            (Ok(_), Some(Err(e))) => Err(e),
            (Ok(v), _) => Ok(v),
        }
    }

    fn set_clock(&mut self, hz: u32) -> u32 {
        let Some(c) = meson::clock(hz.max(400_000), self.style) else {
            return self.hz;
        };
        let r = self.regs;
        let start = Instant::now();
        while r.read32(reg::STATUS) & status::BUSY != 0
            && start.elapsed() < Duration::from_millis(10)
        {
            sched::sleep(Duration::from_micros(100));
        }
        let cfg = r.read32(reg::CFG);
        r.write32(reg::CFG, cfg | meson::cfg::STOP_CLOCK);
        r.write32(reg::CLOCK, c.word);
        r.write32(reg::CFG, cfg & !meson::cfg::STOP_CLOCK);
        self.hz = c.hz;
        info!(
            "meson-mmc: {}: clock {} kHz (CLOCK {:#010x})",
            self.name,
            c.hz / 1000,
            c.word
        );
        c.hz
    }

    fn set_bus_width(&mut self, bits: u8) {
        let r = self.regs;
        let cfg = r.read32(reg::CFG);
        r.write32(
            reg::CFG,
            (cfg & !meson::cfg::BUS_WIDTH_MASK) | meson::width_bits(bits),
        );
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

impl CardHost for Meson {
    fn attach(&mut self, card: &vibe_mmc::Card) {
        self.block_addressed = card.block_addressed;
    }
    fn allow_writes(&mut self, start: u64, len: u64) {
        self.fence.push((start, len));
    }
    fn allow_mbr(&mut self, open: bool) {
        self.mbr_open = open;
    }
}

// ---------------------------------------------------------------------------------------------
// The stage.

fn describe_clk0(c0: Clk0, v: u32) -> String {
    match c0.rate(v) {
        Some(_) if c0.is_24mhz(v) => format!("{:#010x} (24 MHz, crystal /1)", v),
        Some(hz) => format!("{:#010x} ({} kHz)", v, hz / 1000),
        None => format!("{:#010x} (gate off or unknown source)", v),
    }
}

fn log_step(name: &str, s: Step) {
    match s {
        Step::IfCond { v2 } => info!(
            "meson-mmc: {}: CMD8 {}",
            name,
            if v2 {
                "echoed 0x1aa: an SD 2.0 or later card"
            } else {
                "unanswered: an SD 1.x card"
            }
        ),
        Step::OpCond { ocr, tries, ms } => info!(
            "meson-mmc: {}: ready after {} tries ({} ms), OCR {:#010x}",
            name, tries, ms, ocr
        ),
        Step::Cid(_) => {}
        Step::Rca(rca) => info!("meson-mmc: {}: RCA {:#06x}", name, rca),
        Step::Csd { blocks, structure } => info!(
            "meson-mmc: {}: CSD structure {}, {} blocks ({} MiB)",
            name,
            structure,
            blocks,
            blocks / 2048
        ),
        Step::Selected => info!("meson-mmc: {}: selected (transfer state)", name),
        Step::Scr(s) => info!(
            "meson-mmc: {}: SCR: SD {}, 4-bit {}, CMD23 {}",
            name,
            s.version(),
            if s.four_bit() { "yes" } else { "no" },
            if s.cmd23 { "yes" } else { "no" }
        ),
        Step::ExtCsd(e) => info!(
            "meson-mmc: {}: EXT_CSD rev {}, {} sectors ({} MiB), card type {:#04x}, partition config {:#04x}, boot areas {} KiB each, RST_n function {}",
            name,
            e.rev,
            e.sectors,
            e.sectors / 2048,
            e.card_type,
            e.partition_config,
            e.boot_size_mult as u32 * 128,
            e.rst_n_function
        ),
        Step::HighSpeed(on) => info!(
            "meson-mmc: {}: high-speed timing {}",
            name,
            if on { "on" } else { "off" }
        ),
        Step::BusTest { width, ok } => info!(
            "meson-mmc: {}: {}-bit bus check {}",
            name,
            width,
            if ok { "passed" } else { "FAILED" }
        ),
        Step::BusWidth(w) => info!("meson-mmc: {}: {}-bit bus", name, w),
        Step::Clock { asked, got } => info!(
            "meson-mmc: {}: data clock {} kHz (asked {} kHz)",
            name,
            got / 1000,
            asked / 1000
        ),
    }
}

/// Late-init stage `meson-mmc`: the SD slot first (`mmc0`), then the eMMC (`mmc1`).
pub fn init() {
    let fdt = dtb::get();
    let mut nodes: Vec<Node<'static>> = Vec::new();
    for c in COMPATIBLES {
        for n in fdt.find_available(c) {
            if !nodes.iter().any(|m| m.name() == n.name()) {
                nodes.push(n);
            }
        }
    }
    if nodes.is_empty() {
        return;
    }
    let o = Options::parse(bootargs::value("mmc"));
    let mut layouts = Vec::new();
    for n in &nodes {
        match parse(fdt, n) {
            Ok(l) => layouts.push(l),
            Err(f) => warn!("meson-mmc: {}: not used ({}: {})", n.name(), f.step, f.why),
        }
    }
    layouts.sort_by_key(|l| l.slot != Slot::Sd);
    for (i, l) in layouts.iter().enumerate() {
        let skip = match l.slot {
            Slot::Sd => o.nosd,
            Slot::Emmc => o.noemmc,
        };
        if skip {
            info!(
                "meson-mmc: {} left alone (mmc=no{})",
                l.slot.what(),
                if l.slot == Slot::Sd { "sd" } else { "emmc" }
            );
            continue;
        }
        let name: &'static str = if i == 0 { "mmc0" } else { "mmc1" };
        let t = Instant::now();
        if let Err(f) = start(l, &o, name) {
            warn!(
                "meson-mmc: {} ({}): bring-up stopped at '{}': {}",
                name,
                l.slot.what(),
                f.step,
                f.why
            );
        }
        crate::debug!("meson-mmc: {} done in {} ms", name, t.elapsed().as_millis());
    }
}

fn start(l: &Layout, o: &Options, name: &'static str) -> Result<(), Fail> {
    let mut io = Windows::new();
    for (pa, len) in l.windows() {
        io.map(pa, len)?;
    }
    let regs = io.map(l.base, l.len)?;
    info!(
        "meson-mmc: {} ({}) at {:#x}, interrupt {}, max {} kHz, {}-bit, reset line {}{}",
        name,
        l.slot.what(),
        l.base,
        l.irq
            .map_or(String::from("none"), |i| format!("{}", i.intid)),
        l.max_hz / 1000,
        l.bus_width,
        l.reset
            .map_or(String::from("none"), |r| format!("{}", r.id)),
        if o.ro { ", mmc=ro: read-only" } else { "" }
    );
    let f = bring_up(&mut io, l, o)?;
    info!(
        "meson-mmc: {}: found CLOCK {:#010x} CFG {:#010x} STATUS {:#010x} IRQ_EN {:#010x} START {:#010x} ADJUST {:#010x}; HHI clk0 {}{}; clock gate {}; reset level {}; pins {}",
        name,
        f.clock,
        f.cfg,
        f.status,
        f.irq_en,
        f.start,
        f.adjust,
        describe_clk0(l.slot.clk0(), f.clk0),
        if l.slot.clk0().is_24mhz(f.clk0) {
            ""
        } else {
            " -> set to 24 MHz"
        },
        if f.gate_was_on {
            "was on"
        } else {
            "switched on"
        },
        match f.reset_level {
            Some(true) => "released",
            Some(false) => "was held, released",
            None => "n/a",
        },
        if f.pins_ok {
            "on their function as found"
        } else {
            "set (mux, pulls, drive)"
        }
    );
    if f.card == Some(false) {
        if o.nocd {
            info!(
                "meson-mmc: {}: card detect (GPIOC_6) says empty; mmc=nocd: trying anyway",
                name
            );
        } else {
            info!("meson-mmc: {}: no card (card detect GPIOC_6 high)", name);
            return Ok(());
        }
    } else if f.card == Some(true) {
        info!("meson-mmc: {}: card detect: a card is in the slot", name);
    }
    // The bounce buffer: cacheable, owned whole, its bus address below 4 GiB.
    let pa = frame::alloc_order(BOUNCE_ORDER)
        .ok_or_else(|| Fail::new("memory", "no 64 KiB block for the bounce buffer"))?;
    let bus = l
        .dma_base
        .checked_add(pa.as_u64())
        .filter(|b| b + BOUNCE as u64 <= 1 << 32);
    let Some(bus) = bus else {
        frame::free_order(pa, BOUNCE_ORDER);
        return Err(Fail::new(
            "memory",
            format!(
                "bounce buffer at {:#x} is beyond the controller's 32-bit reach",
                pa.as_u64()
            ),
        ));
    };
    let mut host = Meson {
        regs,
        name,
        irq: None,
        polling: false,
        style: o.style(),
        bounce_pa: pa,
        bounce_va: pa.to_virt().as_usize(),
        bounce_bus: bus as u32,
        block_addressed: false,
        fence: Vec::new(),
        mbr_open: false,
        hz: 400_000,
        last_error: None,
    };
    // The interrupt: END_OF_CHAIN and every error.
    match l.irq {
        Some(spec) => {
            let s: &'static IrqState = alloc::boxed::Box::leak(alloc::boxed::Box::new(IrqState {
                regs,
                seen: AtomicU32::new(0),
                count: AtomicU32::new(0),
                wq: WaitQueue::new(),
            }));
            match crate::irq::register_spec(spec, on_irq, s as *const IrqState as usize) {
                Ok(()) => {
                    host.irq = Some(s);
                    regs.write32(reg::IRQ_EN, status::IRQ_MASK);
                }
                Err(e) => warn!(
                    "meson-mmc: {}: interrupt {}: {:?}; polling",
                    name, spec.intid, e
                ),
            }
        }
        None => warn!("meson-mmc: {}: no interrupt in the tree; polling", name),
    }
    let cfg = match l.slot {
        Slot::Sd => vibe_mmc::Config {
            max_hz: l.max_hz.min(if o.hs { 50_000_000 } else { 25_000_000 }),
            bus_width: l.bus_width.min(4),
            high_speed: o.hs,
            read_scr: true,
            op_cond_timeout_ms: 2000,
            op_cond_period_us: 10_000,
            mmc_rca: 1,
        },
        Slot::Emmc => vibe_mmc::Config {
            max_hz: l.max_hz.min(52_000_000),
            bus_width: l.bus_width,
            high_speed: true,
            read_scr: false,
            op_cond_timeout_ms: 2000,
            op_cond_period_us: 4000,
            mmc_rca: 1,
        },
    };
    let t = Instant::now();
    let r = match l.slot {
        Slot::Sd => vibe_mmc::init::init_sd(&mut host, &cfg, &mut |s| log_step(name, s)),
        Slot::Emmc => vibe_mmc::init::init_mmc(&mut host, &cfg, &mut |s| log_step(name, s)),
    };
    let card = match r {
        Ok(c) => c,
        Err(e) => {
            let last = host.last_error.map_or(String::new(), |le| {
                format!(
                    "; last controller error CMD{} {:?}, STATUS {}",
                    le.index,
                    le.error,
                    StatusBits(le.status)
                )
            });
            if e.no_card() && l.slot == Slot::Sd {
                info!("meson-mmc: {}: no card answers ({}){}", name, e, last);
            } else {
                warn!(
                    "meson-mmc: {}: initialisation stopped at {}{}",
                    name, e, last
                );
            }
            return Ok(());
        }
    };
    info!(
        "meson-mmc: {}: {} {}, {} MiB, {}-bit at {} kHz{}, ready in {} ms",
        name,
        card.kind_name(),
        card.cid(),
        card.blocks / 2048,
        card.bus_width,
        card.clock_hz / 1000,
        if card.high_speed { " high speed" } else { "" },
        t.elapsed().as_millis()
    );
    crate::hwinfo::set(
        match l.slot {
            Slot::Sd => "storage.sd_card",
            Slot::Emmc => "storage.emmc",
        },
        &format!("{} MiB ({})", card.blocks / 2048, card.kind_name()),
    );
    // The fence: nothing is written before the read self-check passed, nor with mmc=ro.
    let mut scratch = vec![0u8; vibe_mmc::io::CHECK_SCRATCH];
    let checked = vibe_mmc::io::self_check(&mut host, &card, &mut scratch);
    let writes = match (o.ro, checked) {
        (true, Ok(())) => {
            info!(
                "meson-mmc: {}: read self-check passed; mmc=ro: nothing will be written",
                name
            );
            false
        }
        (_, Ok(())) => {
            info!(
                "meson-mmc: {}: read self-check passed (sector 0 twice, 32 blocks multi vs single)",
                name
            );
            true
        }
        (_, Err(vibe_mmc::io::CheckError::NoSignature)) => {
            info!(
                "meson-mmc: {}: no MBR signature in sector 0: the whole device stays read-only",
                name
            );
            false
        }
        (_, Err(e)) => {
            warn!(
                "meson-mmc: {}: read self-check FAILED ({:?}): the card stays read-only",
                name, e
            );
            false
        }
    };
    let retries = 2;
    let card = Arc::new(MmcCard::new(host, card, name, name, retries));
    mmc::register(
        card,
        Policy {
            writes,
            grow: writes,
            retries,
        },
    );
    Ok(())
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::drivers::meson_usb::testing::{Op, PH_RESET, Recorder, m5_tree};
    use vibe_fdt::tree::{cells, reg as dreg};

    fn tree(compat: &str) -> Vec<u8> {
        m5_tree(|t| {
            for (name, base, irq, rst, width) in [
                ("mmc@ffe05000", 0xFFE0_5000u64, 190u32, 45u32, 4u32),
                ("mmc@ffe07000", 0xFFE0_7000, 191, 46, 8),
            ] {
                let n = t.ensure("/soc").child_or_insert(name);
                n.set_str("compatible", compat);
                n.set_prop("reg", &dreg(2, 2, &[(base, 0x800)]));
                n.set_prop("interrupts", &cells(&[0, irq, 4]));
                n.set_prop("resets", &cells(&[PH_RESET, rst]));
                n.set_u32("bus-width", width);
                n.set_u32(
                    "max-frequency",
                    if width == 4 { 35_000_000 } else { 200_000_000 },
                );
            }
        })
    }

    fn layouts(blob: &[u8]) -> (Layout, Layout) {
        let f = Fdt::new(blob).unwrap();
        let mut v: Vec<Layout> = COMPATIBLES
            .iter()
            .flat_map(|c| f.find_available(c))
            .map(|n| parse(&f, &n).unwrap())
            .collect();
        v.sort_by_key(|l| l.slot != Slot::Sd);
        (v[0], v[1])
    }

    crate::ktest!(
        fn meson_mmc_layout_from_both_trees() {
            for compat in COMPATIBLES {
                let b = tree(compat);
                let (sd, emmc) = layouts(&b);
                assert_eq!((sd.slot, sd.base, sd.len), (Slot::Sd, 0xFFE0_5000, 0x800));
                assert_eq!(sd.irq.unwrap().intid, 222);
                assert_eq!(emmc.irq.unwrap().intid, 223);
                let r = sd.reset.unwrap();
                assert_eq!(
                    (r.id, r.pulse, r.level, r.mask),
                    (45, 0xFFD0_1008, 0xFFD0_1084, 1 << 13)
                );
                assert_eq!(emmc.reset.unwrap().mask, 1 << 14);
                assert_eq!(sd.hhi, (0xFF63_C000, 0x400));
                assert_eq!(sd.pins[Region::Mux as usize], (0xFF63_46C0, 0x40));
                assert_eq!(sd.pins[Region::Gpio as usize], (0xFF63_4440, 0x4C));
                assert_eq!((sd.max_hz, sd.bus_width), (35_000_000, 4));
                assert_eq!((emmc.max_hz, emmc.bus_width), (200_000_000, 8));
                assert_eq!(sd.dma_base, 0);
            }
            // The pin registers the fact sheet names.
            let b = tree(COMPATIBLES[1]);
            let (sd, emmc) = layouts(&b);
            assert_eq!(sd.pin(Region::Mux, SD_PINS.check[0].offset), 0xFF63_46E4);
            assert_eq!(sd.pin(Region::Gpio, CD_INPUT.0), 0xFF63_4454);
            assert_eq!(sd.pin(Region::Gpio, SD_PINS.check[1].offset), 0xFF63_444C);
            assert_eq!(sd.pin(Region::PullEn, SD_PINS.rest[0].offset), 0xFF63_4524);
            assert_eq!(sd.pin(Region::Pull, SD_PINS.rest[1].offset), 0xFF63_44EC);
            assert_eq!(sd.pin(Region::Ds, SD_PINS.rest[2].offset), 0xFF63_4744);
            assert_eq!(emmc.pin(Region::Mux, EMMC_RESET.0), 0xFF63_46C4);
            assert_eq!(emmc.pin(Region::Gpio, EMMC_RESET.2), 0xFF63_4444);
            assert_eq!(emmc.pin(Region::Gpio, EMMC_RESET.3), 0xFF63_4440);
            // Another controller (the SDIO one at 0xffe03000) is refused.
            let b = m5_tree(|t| {
                let n = t.ensure("/soc").child_or_insert("mmc@ffe03000");
                n.set_str("compatible", COMPATIBLES[0]);
                n.set_prop("reg", &dreg(2, 2, &[(0xFFE0_3000, 0x800)]));
            });
            let f = Fdt::new(&b).unwrap();
            let n = f.find_available(COMPATIBLES[0]).next().unwrap();
            assert_eq!(parse(&f, &n).err().unwrap().step, "node");
        }
    );

    /// The SD slot as the bench found it after U-Boot (2026-12-10, BPI-M2 Pro).
    const BENCH_SD: &[(u64, u32)] = &[
        (0xFFE0_5000, 0x0000_0354),
        (0xFFE0_5044, 0x0080_4891),
        (0xFFE0_5048, 0x01FF_0000),
        (0xFF63_C264, 0x0080_0000),
        (0xFF63_C25C, 0x0000_0080),
        (0xFFD0_1084, 0xFFFF_FFFF),
        (0xFF63_46E4, 0x0011_1111),
        (0xFF63_444C, 0xFFFF_FFFF),
        (0xFF63_4454, 0x0000_002F),
    ];

    crate::ktest!(
        fn meson_mmc_sd_bring_up_writes_the_checklist() {
            let b = tree(COMPATIBLES[1]);
            let (sd, _) = layouts(&b);
            let mut io = Recorder::new(BENCH_SD);
            let f = bring_up(&mut io, &sd, &Options::default()).unwrap();
            assert_eq!(
                (f.clock, f.cfg, f.status),
                (0x354, 0x0080_4891, 0x01FF_0000)
            );
            assert!(f.pins_ok && f.card == Some(true) && f.reset_level == Some(true));
            // B.10: gate; clk0 already 24 MHz (no write); reset pulse; CLOCK 0x1000_023C first
            // (Linux's order: the bench hung with it last); pins as found (no write); CFG
            // 0x0800_4890, START, IRQ_EN, STATUS, ADJUST, 10 ms.
            assert_eq!(
                io.ops,
                [
                    Op::Gate(0x140, 25),
                    Op::W(0xFFD0_1008, 1 << 13),
                    Op::D(100),
                    Op::W(0xFFE0_5000, 0x1000_023C),
                    Op::D(100),
                    Op::W(0xFFE0_5044, 0x0800_4890),
                    Op::W(0xFFE0_5040, 0),
                    Op::W(0xFFE0_504C, 0),
                    Op::W(0xFFE0_5048, 0xFFFF),
                    Op::W(0xFFE0_500C, 0),
                    Op::D(10_000),
                ]
            );
            // Pins elsewhere, clk0 from another source, a held reset, no card, U-Boot style.
            let mut io = Recorder::new(&[
                (0xFF63_C264, 0x0280_0A85),
                (0xFFD0_1084, 0xFFFF_DFFF),
                (0xFF63_46E4, 0x2222_2222),
                (0xFF63_4454, 0x40),
            ]);
            let o = Options {
                phase270: true,
                noreset: true,
                ..Options::default()
            };
            let f = bring_up(&mut io, &sd, &o).unwrap();
            assert!(!f.pins_ok && f.card == Some(false) && f.reset_level == Some(false));
            assert_eq!(io.value(0xFF63_C264), 0x0080_0A85);
            assert_eq!(io.value(0xFFD0_1084), 0xFFFF_FFFF);
            assert!(!io.ops.contains(&Op::W(0xFFD0_1008, 1 << 13)));
            assert_eq!(io.value(0xFF63_46E4), 0x2011_1111);
            assert_eq!(io.value(0xFF63_444C) & 0x40, 0x40);
            assert_eq!(io.value(0xFF63_4524) & 0x3F, 0x2F);
            assert_eq!(io.value(0xFF63_44EC) & 0x3F, 0x2F);
            assert_eq!(io.value(0xFF63_4744) & 0xFFF, 0xFFF);
            assert_eq!(io.value(0xFFE0_5000), 0x0000_033C);
        }
    );

    crate::ktest!(
        fn meson_mmc_emmc_bring_up_and_reset_pulse() {
            let b = tree(COMPATIBLES[1]);
            let (_, emmc) = layouts(&b);
            let mut io = Recorder::new(&[
                (0xFF63_C25C, 0x80),
                (0xFFD0_1084, 0xFFFF_FFFF),
                (0xFF63_46C0, 0x1111_1111),
                (0xFF63_46C4, 0x0011_0111),
                (0xFF63_4440, 0xFFFF_FFFF),
            ]);
            let f = bring_up(&mut io, &emmc, &Options::default()).unwrap();
            assert!(f.pins_ok && f.card.is_none());
            // The pulse ends the bring-up.
            assert_eq!(io.ops.last(), Some(&Op::D(200)));
            assert!(io.ops.contains(&Op::Gate(0x140, 26)));
            assert!(io.ops.contains(&Op::W(0xFFD0_1008, 1 << 14)));
            assert!(io.ops.contains(&Op::W(0xFFE0_7000, 0x1000_023C)));
            let pulse: Vec<Op> = io
                .ops
                .iter()
                .copied()
                .filter(|o| matches!(o, Op::W(0xFF63_4444, _) | Op::D(10) | Op::D(200)))
                .collect();
            assert_eq!(
                pulse,
                [
                    Op::W(0xFF63_4444, 1 << 12),
                    Op::W(0xFF63_4444, 0),
                    Op::D(10),
                    Op::W(0xFF63_4444, 1 << 12),
                    Op::D(200)
                ]
            );
            assert_eq!(io.value(0xFF63_46C4), 0x0010_0111);
            assert_eq!(io.value(0xFF63_4440) & (1 << 12), 0);
            assert_eq!(io.value(0xFF63_4444) & (1 << 12), 1 << 12);
        }
    );

    struct Rec(Vec<(usize, u32)>, u32);

    impl Regs for Rec {
        fn rd(&mut self, _off: usize) -> u32 {
            self.1
        }
        fn wr(&mut self, off: usize, v: u32) {
            self.0.push((off, v));
        }
    }

    crate::ktest!(
        fn meson_mmc_command_registers_in_order() {
            let mut r = Rec(Vec::new(), 0x0800_4891);
            issue(
                &mut r,
                &Command::new(17, 0x1234, vibe_mmc::Resp::R1),
                Some((1, false, 9, 0x0100_0000)),
            );
            assert_eq!(
                r.0,
                [
                    (0x40, 0),
                    (0x48, 0xFFFF),
                    (0x44, 0x0800_4891),
                    (0x50, 0x9104_CA01),
                    (0x58, 0x0100_0000),
                    (0x5C, 0),
                    (0x54, 0x1234),
                ]
            );
            // ACMD51's 8-byte block: BLK_LEN 3; CMD0 without data: no CFG write.
            let mut r = Rec(Vec::new(), 0x0800_4891);
            issue(
                &mut r,
                &Command::new(51, 0, vibe_mmc::Resp::R1),
                Some((1, false, 3, 0x40)),
            );
            assert_eq!(r.0[2], (0x44, 0x0800_4831));
            let mut r = Rec(Vec::new(), 0);
            issue(&mut r, &Command::new(0, 0, vibe_mmc::Resp::None), None);
            assert_eq!(
                r.0,
                [
                    (0x40, 0),
                    (0x48, 0xFFFF),
                    (0x50, 0x8001_A800),
                    (0x58, 0),
                    (0x5C, 0),
                    (0x54, 0)
                ]
            );
            assert_eq!(
                Options::parse(Some("ro,hs,phase270")),
                Options {
                    ro: true,
                    hs: true,
                    phase270: true,
                    ..Options::default()
                }
            );
            assert_eq!(Options::parse(None), Options::default());
        }
    );
}
