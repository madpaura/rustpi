//! BCM2835 SPI0 master (`brcm,bcm2835-spi` at 0x7e204000: SCLK GPIO 11, MOSI 10, MISO 9, CE0 8,
//! CE1 7), for `object::bus` (`SPI_*`). Interrupt-driven, full duplex: the 64-byte FIFOs are
//! kept fed and drained from the controller's interrupt while the caller sleeps.
//!
//! With TA clear, writes to the FIFO register go to DLEN/CS instead (the DMA mode's way of
//! setting them), so a transfer sets TA first and only then writes data.

use alloc::vec::Vec;
use core::time::Duration;

use crate::drivers::bcm2835_clk;
use crate::dtb;
use crate::irq;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Event, Mutex, Once, SpinLock};
use crate::{info, warn};

const CS: usize = 0x00;
const FIFO: usize = 0x04;
const CLK: usize = 0x08;

const CS_CPHA: u32 = 1 << 2;
const CS_CPOL: u32 = 1 << 3;
const CS_CLEAR: u32 = 0b11 << 4;
const CS_CSPOL: u32 = 1 << 6;
const CS_TA: u32 = 1 << 7;
const CS_INTD: u32 = 1 << 9;
const CS_INTR: u32 = 1 << 10;
const CS_DONE: u32 = 1 << 16;
const CS_RXD: u32 = 1 << 17;
const CS_TXD: u32 = 1 << 18;
/// CSPOL0, CSPOL1: per chip select polarity.
const CS_CSPOL0: u32 = 1 << 21;

const CORE_HZ: u32 = 250_000_000;

/// A transfer's settings.
#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub hz: u32,
    /// 0..=3: CPOL in bit 1, CPHA in bit 0.
    pub mode: u8,
    pub cs_high: bool,
    /// Chip select 0 or 1.
    pub cs: u8,
}

struct Xfer {
    tx: Vec<u8>,
    rx: Vec<u8>,
    tx_pos: usize,
    base: u32,
    active: bool,
}

pub struct Spi {
    regs: MmioRegion,
    xfer: SpinLock<Xfer>,
    done: Event,
    serial: Mutex<()>,
}

static SPI0: Once<Option<Spi>> = Once::new();

pub fn get() -> Option<&'static Spi> {
    if let Some(s) = SPI0.get() {
        return s.as_ref();
    }
    let fdt = dtb::get();
    // `status` deliberately not checked: the firmware's tree has SPI0 "disabled" unless
    // `dtparam=spi=on` (Linux's pin choice); opening the bus takes its pins. Pi-only compatible.
    let node = fdt.find_compatible("brcm,bcm2835-spi").next();
    let spi = node.as_ref().and_then(|n| {
        let (pa, _) = fdt.translate_reg(n).next()?;
        let regs = mm::ioremap(pa as usize, 0x20).ok()?;
        Some(Spi {
            regs,
            xfer: SpinLock::new(Xfer { tx: Vec::new(), rx: Vec::new(), tx_pos: 0, base: 0, active: false }),
            done: Event::new(),
            serial: Mutex::new(()),
        })
    });
    let s = SPI0.set(spi).unwrap_or_else(|_| SPI0.get().expect("set"));
    if let (Some(spi), Some(n)) = (s, node) {
        match dtb::irq_spec(&fdt, &n, 0).map(|sp| (sp.intid, irq::register_spec(sp, on_irq, spi as *const Spi as usize))) {
            Some((i, Ok(()))) => info!("spi: SPI0, interrupt {}", i),
            Some((i, Err(_))) => warn!("spi: interrupt {} already taken", i),
            None => warn!("spi: no interrupt described"),
        }
    }
    s.as_ref()
}

impl Spi {
    /// The clock the divider gives for `hz` (at most `hz`).
    pub fn actual_hz(hz: u32) -> u32 {
        let core = bcm2835_clk::core_clock_measured_hz().unwrap_or(CORE_HZ);
        core / divider(core, hz)
    }

    /// Clocks `tx` out while reading as many bytes in.
    pub fn transfer(&self, setup: Setup, tx: Vec<u8>) -> Result<Vec<u8>, ()> {
        let _g = self.serial.lock();
        let len = tx.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        let core = bcm2835_clk::core_clock_measured_hz().unwrap_or(CORE_HZ);
        let r = &self.regs;
        r.write32(CLK, divider(core, setup.hz));
        let mut base = (setup.cs as u32 & 1) | if setup.mode & 1 != 0 { CS_CPHA } else { 0 } | if setup.mode & 2 != 0 { CS_CPOL } else { 0 };
        if setup.cs_high {
            base |= CS_CSPOL | CS_CSPOL0 << (setup.cs & 1);
        }
        self.done.reset();
        {
            let mut x = self.xfer.lock();
            *x = Xfer { tx, rx: Vec::with_capacity(len), tx_pos: 0, base, active: true };
            r.write32(CS, base | CS_CLEAR);
            r.write32(CS, base | CS_TA);
            while x.tx_pos < len && r.read32(CS) & CS_TXD != 0 {
                r.write32(FIFO, x.tx[x.tx_pos] as u32);
                x.tx_pos += 1;
            }
            r.write32(CS, base | CS_TA | CS_INTD | CS_INTR);
        }
        let hz = Spi::actual_hz(setup.hz).max(1) as u64;
        let timeout = Duration::from_micros(len as u64 * 8 * 1_000_000 / hz * 2) + Duration::from_millis(50);
        let finished = self.done.wait_timeout(timeout);
        let mut x = self.xfer.lock();
        if !finished || x.active {
            x.active = false;
            r.write32(CS, base | CS_CLEAR);
            return Err(());
        }
        Ok(core::mem::take(&mut x.rx))
    }
}

/// The CLK divider for `hz`: even, at least 2, rounded up so the clock never exceeds `hz`.
fn divider(core: u32, hz: u32) -> u32 {
    core.div_ceil(hz.max(1)).clamp(2, 65534).next_multiple_of(2)
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the `Spi` in `SPI0`, a static `Once` that is never cleared.
    let s = unsafe { &*(ctx as *const Spi) };
    let r = &s.regs;
    let mut x = s.xfer.lock();
    if !x.active {
        r.write32(CS, r.read32(CS) & !(CS_INTD | CS_INTR));
        return;
    }
    let len = x.tx.len();
    while x.rx.len() < len && r.read32(CS) & CS_RXD != 0 {
        let b = r.read32(FIFO) as u8;
        x.rx.push(b);
    }
    while x.tx_pos < len && r.read32(CS) & CS_TXD != 0 {
        r.write32(FIFO, x.tx[x.tx_pos] as u32);
        x.tx_pos += 1;
    }
    if x.rx.len() >= len && r.read32(CS) & CS_DONE != 0 {
        x.active = false;
        r.write32(CS, x.base);
        s.done.set();
    }
}
