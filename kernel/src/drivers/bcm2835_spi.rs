//! BCM2835 SPI masters for `object::bus` (`SPI_*`): SPI0 (`brcm,bcm2835-spi` at 0x7e204000:
//! SCLK GPIO 11, MOSI 10, MISO 9, CE0 8, CE1 7) on every Pi, and on the Pi 4 SPI3..=6 (the
//! `spiN` aliases; MISO, MOSI, SCLK on GPIO 1-3, 5-7, 13-15, 19-21, alternate function 3, the
//! tree's `spiN_pins`). The Pi 4's tree drives their chip selects as plain GPIO outputs
//! (`spiN_cs_pins`: 0/24, 4/25, 12/26, 18/27), and so does this driver. Interrupt-driven, full
//! duplex: the 64-byte FIFOs are kept fed and drained from the controller's interrupt (one line
//! shared by the SPIs: each handler looks at its own) while the caller sleeps.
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
    /// The core clock to divide (`None`: as the firmware measures it now, one mailbox call per
    /// transfer). A driver that sends many transfers passes the core clock's maximum
    /// (`bcm2835_clk::core_clock_max_hz`), so its bus never runs faster than `hz`.
    pub core_hz: Option<u32>,
}

struct Xfer {
    tx: Vec<u8>,
    rx: Vec<u8>,
    /// Bytes clocked in so far (kept in `rx` only with `keep_rx`).
    rx_len: usize,
    keep_rx: bool,
    tx_pos: usize,
    base: u32,
    active: bool,
}

impl Xfer {
    const IDLE: Xfer = Xfer {
        tx: Vec::new(),
        rx: Vec::new(),
        rx_len: 0,
        keep_rx: false,
        tx_pos: 0,
        base: 0,
        active: false,
    };
}

pub struct Spi {
    regs: MmioRegion,
    xfer: SpinLock<Xfer>,
    done: Event,
    serial: Mutex<()>,
    /// Chip selects driven as GPIO outputs (SPI3..=6); `None`: the controller's own (SPI0).
    soft_cs: Option<[u32; 2]>,
}

/// Buses 0..=6 (1 and 2 are the auxiliary SPIs, another controller: not offered).
static BUSES: [Once<Option<Spi>>; 7] = [
    Once::new(),
    Once::new(),
    Once::new(),
    Once::new(),
    Once::new(),
    Once::new(),
    Once::new(),
];

/// Bus `n`'s pins: the controller's (alternate function) and the chip selects (CE0, CE1) when
/// they are GPIO outputs.
pub struct Pins {
    pub data: &'static [u32],
    pub function: crate::drivers::bcm2835_gpio::Function,
    pub cs: Option<[u32; 2]>,
}

/// The header pins of bus `n`: SPI0 everywhere, SPI3..=6 on the Pi 4.
pub fn pins(n: u8) -> Option<Pins> {
    use crate::drivers::bcm2835_gpio::Function::{Alt0, Alt3};
    let (data, function, cs): (&'static [u32], _, _) = match n {
        0 => (&[7, 8, 9, 10, 11], Alt0, None),
        3 => (&[1, 2, 3], Alt3, Some([0, 24])),
        4 => (&[5, 6, 7], Alt3, Some([4, 25])),
        5 => (&[13, 14, 15], Alt3, Some([12, 26])),
        6 => (&[19, 20, 21], Alt3, Some([18, 27])),
        _ => return None,
    };
    Some(Pins { data, function, cs })
}

/// Bus `n`, set up on first use (`None`: no such bus on this board).
pub fn get(n: u8) -> Option<&'static Spi> {
    let p = pins(n)?;
    let slot = &BUSES[n as usize];
    if let Some(s) = slot.get() {
        return s.as_ref();
    }
    let fdt = dtb::get();
    // `status` deliberately not checked: the firmware's tree has the SPIs "disabled" unless
    // `dtparam=spi=on` or an overlay (Linux's pin choices); opening a bus takes its pins.
    // Pi-only compatible.
    let node = if n == 0 {
        fdt.find_compatible("brcm,bcm2835-spi").find(|node| {
            fdt.translate_reg(node).next().is_some_and(|(pa, _)| pa & 0xff_ffff == 0x20_4000)
        })
    } else {
        fdt.alias(&alloc::format!("spi{n}"))
            .and_then(|path| fdt.find_path(path))
            .filter(|node| node.is_compatible("brcm,bcm2835-spi"))
    };
    let spi = node.as_ref().and_then(|n| {
        let (pa, _) = fdt.translate_reg(n).next()?;
        let regs = mm::ioremap(pa as usize, 0x20).ok()?;
        Some(Spi {
            regs,
            xfer: SpinLock::new(Xfer::IDLE),
            done: Event::new(),
            serial: Mutex::new(()),
            soft_cs: p.cs,
        })
    });
    let s = slot.set(spi).unwrap_or_else(|_| slot.get().expect("set"));
    if let (Some(spi), Some(node)) = (s, node) {
        let ctx = spi as *const Spi as usize;
        match dtb::irq_spec(fdt, &node, 0).map(|sp| (sp.intid, irq::register_shared(sp, on_irq, ctx))) {
            Some((i, Ok(()))) => info!("spi: SPI{}, interrupt {}", n, i),
            Some((i, Err(_))) => warn!("spi: SPI{}: interrupt {} not shareable", n, i),
            None => warn!("spi: SPI{}: no interrupt described", n),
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
        self.run(setup, tx, true).map(|(_, rx)| rx)
    }

    /// Clocks `tx` out, dropping what comes in (a display's pixels); gives `tx` back as it was,
    /// so its memory serves the next transfer.
    pub fn write(&self, setup: Setup, tx: Vec<u8>) -> Result<Vec<u8>, ()> {
        self.run(setup, tx, false).map(|(tx, _)| tx)
    }

    fn run(&self, setup: Setup, tx: Vec<u8>, keep_rx: bool) -> Result<(Vec<u8>, Vec<u8>), ()> {
        let _g = self.serial.lock();
        let len = tx.len();
        if len == 0 {
            return Ok((tx, Vec::new()));
        }
        let core = setup
            .core_hz
            .or_else(bcm2835_clk::core_clock_measured_hz)
            .unwrap_or(CORE_HZ);
        let div = divider(core, setup.hz);
        let r = &self.regs;
        r.write32(CLK, div);
        let mut base = (setup.cs as u32 & 1) | if setup.mode & 1 != 0 { CS_CPHA } else { 0 } | if setup.mode & 2 != 0 { CS_CPOL } else { 0 };
        if setup.cs_high {
            base |= CS_CSPOL | CS_CSPOL0 << (setup.cs & 1);
        }
        // GPIO chip selects: the selected one active for the whole transfer (the others are
        // left inactive by `SPI_OPEN` and every transfer's end).
        let soft = self.soft_cs.map(|cs| cs[(setup.cs & 1) as usize]);
        if let Some(pin) = soft {
            crate::drivers::bcm2835_gpio::write(pin, setup.cs_high);
        }
        self.done.reset();
        {
            let mut x = self.xfer.lock();
            let rx = if keep_rx { Vec::with_capacity(len) } else { Vec::new() };
            *x = Xfer { tx, rx, rx_len: 0, keep_rx, tx_pos: 0, base, active: true };
            r.write32(CS, base | CS_CLEAR);
            r.write32(CS, base | CS_TA);
            while x.tx_pos < len && r.read32(CS) & CS_TXD != 0 {
                r.write32(FIFO, x.tx[x.tx_pos] as u32);
                x.tx_pos += 1;
            }
            r.write32(CS, base | CS_TA | CS_INTD | CS_INTR);
        }
        let hz = (core / div).max(1) as u64;
        let timeout = Duration::from_micros(len as u64 * 8 * 1_000_000 / hz * 2) + Duration::from_millis(50);
        let finished = self.done.wait_timeout(timeout);
        let mut x = self.xfer.lock();
        if let Some(pin) = soft {
            crate::drivers::bcm2835_gpio::write(pin, !setup.cs_high);
        }
        if !finished || x.active {
            x.active = false;
            r.write32(CS, base | CS_CLEAR);
            *x = Xfer::IDLE;
            return Err(());
        }
        let done = core::mem::replace(&mut *x, Xfer::IDLE);
        Ok((done.tx, done.rx))
    }

    /// GPIO chip selects (`None` for SPI0's own).
    pub fn soft_cs(&self) -> Option<[u32; 2]> {
        self.soft_cs
    }
}

/// The clock the divider gives for `hz` from a core clock of `core` Hz (at most `hz`).
pub fn clock_at(core: u32, hz: u32) -> u32 {
    core / divider(core, hz)
}

/// The CLK divider for `hz`: even, at least 2, rounded up so the clock never exceeds `hz`.
fn divider(core: u32, hz: u32) -> u32 {
    core.div_ceil(hz.max(1)).clamp(2, 65534).next_multiple_of(2)
}

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is a `Spi` in `BUSES`, a static `Once` that is never cleared.
    let s = unsafe { &*(ctx as *const Spi) };
    let r = &s.regs;
    let mut x = s.xfer.lock();
    if !x.active {
        r.write32(CS, r.read32(CS) & !(CS_INTD | CS_INTR));
        return;
    }
    let len = x.tx.len();
    while x.rx_len < len && r.read32(CS) & CS_RXD != 0 {
        let b = r.read32(FIFO) as u8;
        if x.keep_rx {
            x.rx.push(b);
        }
        x.rx_len += 1;
    }
    while x.tx_pos < len && r.read32(CS) & CS_TXD != 0 {
        r.write32(FIFO, x.tx[x.tx_pos] as u32);
        x.tx_pos += 1;
    }
    if x.rx_len >= len && r.read32(CS) & CS_DONE != 0 {
        x.active = false;
        r.write32(CS, x.base);
        s.done.set();
    }
}
