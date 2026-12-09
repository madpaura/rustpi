//! BCM2835 BSC master for the header's I2C bus (bus 1: `brcm,bcm2835-i2c` at 0x7e804000, SDA
//! GPIO 2, SCL GPIO 3), for `object::bus` (`I2C_*`). Interrupt-driven: the 16-byte FIFO is
//! filled and drained from the controller's interrupt (shared by the three BSCs), and the caller
//! sleeps until the transfer is done or a timeout passes. A write followed by a read is two
//! transfers with a stop between them (the controller has no repeated start of its own).

use alloc::vec::Vec;
use core::time::Duration;

use crate::drivers::bcm2835_clk;
use crate::dtb;
use crate::irq;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Event, Mutex, Once, SpinLock};
use crate::{info, warn};

const C: usize = 0x00;
const S: usize = 0x04;
const DLEN: usize = 0x08;
const A: usize = 0x0c;
const FIFO: usize = 0x10;
const DIV: usize = 0x14;
const CLKT: usize = 0x1c;

const C_I2CEN: u32 = 1 << 15;
const C_INTR: u32 = 1 << 10;
const C_INTT: u32 = 1 << 9;
const C_INTD: u32 = 1 << 8;
const C_ST: u32 = 1 << 7;
const C_CLEAR: u32 = 0b11 << 4;
const C_READ: u32 = 1 << 0;

const S_CLKT: u32 = 1 << 9;
const S_ERR: u32 = 1 << 8;
const S_RXD: u32 = 1 << 5;
const S_TXD: u32 = 1 << 4;
const S_DONE: u32 = 1 << 1;

/// The bus clock if the firmware cannot tell the core clock (the Pi 3 with `enable_uart=1`).
const CORE_HZ: u32 = 250_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No acknowledge: nothing at the address, or it refused a byte.
    Nack,
    /// The device held the clock low too long, or the transfer never finished.
    Timeout,
}

/// One transfer in flight (filled and drained by the interrupt).
struct Xfer {
    buf: Vec<u8>,
    pos: usize,
    read: bool,
    active: bool,
    status: u32,
}

pub struct Bsc {
    regs: MmioRegion,
    xfer: SpinLock<Xfer>,
    done: Event,
    /// One transfer at a time (a duplicated handle may be used from two threads).
    serial: Mutex<()>,
}

static BUS1: Once<Option<Bsc>> = Once::new();

/// Bus 1, set up on first use (`None`: not a Raspberry Pi).
pub fn get() -> Option<&'static Bsc> {
    if let Some(b) = BUS1.get() {
        return b.as_ref();
    }
    let b = probe();
    let b = BUS1.set(b).unwrap_or_else(|_| BUS1.get().expect("set"));
    if let Some(bsc) = b {
        let spec = {
            let fdt = dtb::get();
            fdt.find_compatible("brcm,bcm2835-i2c").find(|n| is_bus1(&fdt, n)).and_then(|n| dtb::irq_spec(&fdt, &n, 0))
        };
        match spec.map(|s| (s.intid, irq::register_spec(s, on_irq, bsc as *const Bsc as usize))) {
            Some((n, Ok(()))) => info!("i2c: bus 1, interrupt {}", n),
            Some((n, Err(_))) => warn!("i2c: interrupt {} already taken", n),
            None => warn!("i2c: no interrupt described"),
        }
    }
    b.as_ref()
}

fn is_bus1(fdt: &dtb::Fdt, n: &dtb::Node) -> bool {
    fdt.translate_reg(n).next().is_some_and(|(pa, _)| pa & 0xff_ffff == 0x80_4000)
}

/// `status` deliberately not checked: the firmware's tree has bus 1 "disabled" unless
/// `dtparam=i2c_arm=on` (that is Linux's pin choice); programs open the bus on demand and take
/// its pins then. Only a Pi's tree has this compatible.
fn probe() -> Option<Bsc> {
    let fdt = dtb::get();
    let node = fdt.find_compatible("brcm,bcm2835-i2c").find(|n| is_bus1(&fdt, n))?;
    let (pa, _) = fdt.translate_reg(&node).next()?;
    let regs = mm::ioremap(pa as usize, 0x20).ok()?;
    Some(Bsc {
        regs,
        xfer: SpinLock::new(Xfer { buf: Vec::new(), pos: 0, read: false, active: false, status: 0 }),
        done: Event::new(),
        serial: Mutex::new(()),
    })
}

impl Bsc {
    /// Writes `write` to `addr` (if any), then reads `read_len` bytes from it (if any).
    pub fn transfer(&self, addr: u8, hz: u32, write: Vec<u8>, read_len: usize) -> Result<Vec<u8>, Error> {
        let _g = self.serial.lock();
        let core = bcm2835_clk::core_clock_measured_hz().unwrap_or(CORE_HZ);
        // The divider must be even; round up so the bus never runs faster than asked.
        let div = core.div_ceil(hz.max(1)).max(2).next_multiple_of(2);
        self.regs.write32(DIV, div);
        self.regs.write32(CLKT, 0x40);
        if !write.is_empty() {
            self.run(addr, hz, write, false)?;
        }
        if read_len > 0 {
            return self.run(addr, hz, alloc::vec![0; read_len], true);
        }
        Ok(Vec::new())
    }

    fn run(&self, addr: u8, hz: u32, buf: Vec<u8>, read: bool) -> Result<Vec<u8>, Error> {
        let len = buf.len();
        self.done.reset();
        {
            let mut x = self.xfer.lock();
            *x = Xfer { buf, pos: 0, read, active: true, status: 0 };
            let r = &self.regs;
            r.write32(C, C_CLEAR);
            r.write32(S, S_CLKT | S_ERR | S_DONE);
            r.write32(A, addr as u32);
            r.write32(DLEN, len as u32);
            if !read {
                while x.pos < len && r.read32(S) & S_TXD != 0 {
                    r.write32(FIFO, x.buf[x.pos] as u32);
                    x.pos += 1;
                }
            }
            let ints = if read { C_READ | C_INTR } else if x.pos < len { C_INTT } else { 0 };
            r.write32(C, C_I2CEN | C_ST | C_INTD | ints);
        }
        // Address and data, ~9 clocks a byte, then a generous margin for clock stretching.
        let bits = (len as u64 + 2) * 9;
        let timeout = Duration::from_micros(bits * 1_000_000 / hz.max(1) as u64 * 4) + Duration::from_millis(50);
        let finished = self.done.wait_timeout(timeout);
        let mut x = self.xfer.lock();
        if !finished || x.active {
            x.active = false;
            self.regs.write32(C, C_CLEAR);
            return Err(Error::Timeout);
        }
        if x.status & S_ERR != 0 {
            return Err(Error::Nack);
        }
        if x.status & S_CLKT != 0 {
            return Err(Error::Timeout);
        }
        Ok(core::mem::take(&mut x.buf))
    }
}

/// Fills or drains the FIFO; finishes the transfer when it is done or failed.
fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the `Bsc` in `BUS1`, a static `Once` that is never cleared.
    let b = unsafe { &*(ctx as *const Bsc) };
    let r = &b.regs;
    let mut x = b.xfer.lock();
    let s = r.read32(S);
    if !x.active {
        // Not ours (another BSC on the shared line) or late: just quiet ours.
        r.write32(C, r.read32(C) & !(C_INTR | C_INTT | C_INTD));
        return;
    }
    let len = x.buf.len();
    if x.read {
        while x.pos < len && r.read32(S) & S_RXD != 0 {
            let pos = x.pos;
            x.buf[pos] = r.read32(FIFO) as u8;
            x.pos += 1;
        }
    } else {
        while x.pos < len && r.read32(S) & S_TXD != 0 {
            r.write32(FIFO, x.buf[x.pos] as u32);
            x.pos += 1;
        }
        if x.pos >= len {
            r.write32(C, r.read32(C) & !C_INTT);
        }
    }
    if s & (S_DONE | S_ERR | S_CLKT) != 0 {
        x.status = s;
        x.active = false;
        r.write32(C, 0);
        r.write32(S, S_CLKT | S_ERR | S_DONE);
        b.done.set();
    }
}
