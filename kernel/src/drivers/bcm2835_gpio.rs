//! BCM2835 GPIO (`brcm,bcm2835-gpio`). Drivers route pins to their peripherals with
//! [`set_function`] (the SD card's to SDHOST, the WiFi chip's to the Arasan SDHCI, Bluetooth's
//! UART), which also reserves them. Programs get the 40-pin header's other pins through
//! `object::gpio` (`GPIO_OPEN`): one owner per pin, levels, outputs, pulls, and edges counted by
//! the controller's bank-0 interrupt (pins 0..=27), which signals the owner's handle.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::dtb;
use crate::irq;
use crate::mm::mmio::MmioRegion;
use crate::object::SignalState;
use crate::sync::{Event, Once, SpinLock};
use crate::{info, mm, warn};

/// GPFSEL0..5: three bits per pin, ten pins per register.
const GPFSEL0: usize = 0x00;
const PINS: u32 = 54;

/// Pin functions (the 3-bit codes are not in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Function {
    Input = 0b000,
    Output = 0b001,
    Alt0 = 0b100,
    Alt1 = 0b101,
    Alt2 = 0b110,
    Alt3 = 0b111,
    Alt4 = 0b011,
    Alt5 = 0b010,
}

static GPIO: Once<MmioRegion> = Once::new();
/// The BCM2711's (Raspberry Pi 4) controller: pulls through `GPIO_PUP_PDN_CNTRL`, not GPPUD.
static BCM2711: Once<bool> = Once::new();

/// The controller's node: the Pi 2/3's `brcm,bcm2835-gpio` or the Pi 4's `brcm,bcm2711-gpio`
/// (the same block, with new pull registers; its tree names only the new compatible).
pub fn node(fdt: &dtb::Fdt) -> Option<dtb::Node<'_>> {
    fdt.find_available("brcm,bcm2835-gpio")
        .next()
        .or_else(|| fdt.find_available("brcm,bcm2711-gpio").next())
}

fn is_bcm2711() -> bool {
    *BCM2711.call_once(|| {
        let fdt = dtb::get();
        node(fdt).is_some_and(|n| n.is_compatible("brcm,bcm2711-gpio"))
    })
}

fn regs() -> Option<&'static MmioRegion> {
    if let Some(r) = GPIO.get() {
        return Some(r);
    }
    let fdt = dtb::get();
    let node = node(fdt)?;
    let (pa, _) = fdt.translate_reg(&node).next()?;
    let r = match mm::ioremap(pa as usize, 0x100) {
        Ok(r) => r,
        Err(_) => {
            warn!("gpio: cannot map {:#x}", pa);
            return None;
        }
    };
    Some(GPIO.set(r).unwrap_or_else(|_| GPIO.get().expect("set")))
}

/// Serialises read-modify-writes of the function and edge-enable registers (drivers at boot,
/// programs at any time, from any CPU).
static RMW: SpinLock<()> = SpinLock::new(());
/// Pins a driver routed with [`set_function`]: never given to programs.
static CLAIMED: AtomicU64 = AtomicU64::new(0);
/// Pins a program's handle owns.
static OWNED: AtomicU64 = AtomicU64::new(0);
/// Pins a bus (I2C, SPI, PWM) took for a program, until it gives them back.
static BUS: AtomicU64 = AtomicU64::new(0);

fn bit(pin: u32) -> u64 {
    1u64 << pin
}

fn write_function(r: &MmioRegion, pin: u32, f: u32) {
    let _g = RMW.lock();
    let off = GPFSEL0 + (pin / 10) as usize * 4;
    let shift = (pin % 10) * 3;
    let v = r.read32(off) & !(0b111 << shift);
    r.write32(off, v | f << shift);
}

/// Sets the function of each pin in `pins` for a driver, which reserves them. Returns false
/// without a GPIO controller (not a Raspberry Pi) or for a pin out of range. Thread context.
pub fn set_function(pins: core::ops::RangeInclusive<u32>, f: Function) -> bool {
    let Some(r) = regs() else { return false };
    for pin in pins {
        if pin >= PINS {
            return false;
        }
        CLAIMED.fetch_or(bit(pin), Ordering::AcqRel);
        write_function(r, pin, f as u32);
    }
    true
}

// ---- pins for programs (`object::gpio`) -------------------------------------------------------

const GPSET0: usize = 0x1c;
const GPCLR0: usize = 0x28;
const GPLEV0: usize = 0x34;
const GPEDS0: usize = 0x40;
const GPREN0: usize = 0x4c;
const GPFEN0: usize = 0x58;

/// Is there a GPIO controller?
pub fn present() -> bool {
    regs().is_some()
}

/// The pin's 3-bit function code.
pub fn function(pin: u32) -> u32 {
    let Some(r) = regs().filter(|_| pin < PINS) else { return 0 };
    (r.read32(GPFSEL0 + (pin / 10) as usize * 4) >> ((pin % 10) * 3)) & 0b111
}

/// Would `GPIO_OPEN` refuse `pin`? Not a header pin, a driver's, or set to an alternate
/// function by someone else (the firmware: a JTAG card's pins).
pub fn reserved(pin: u32) -> bool {
    !(vibe_abi::gpio::FIRST..=vibe_abi::gpio::LAST).contains(&pin)
        || (CLAIMED.load(Ordering::Acquire) | BUS.load(Ordering::Acquire)) & bit(pin) != 0
        || function(pin) > 1
}

/// A bus (I2C, SPI, PWM) a program opened has `pin`.
pub fn on_bus(pin: u32) -> bool {
    pin < PINS && BUS.load(Ordering::Acquire) & bit(pin) != 0
}

/// Undoes [`take`] when the pin turned out to be reserved (nothing else was set up).
pub fn untake(pin: u32) {
    OWNED.fetch_and(!bit(pin), Ordering::AcqRel);
}

/// Why a bus could not take its pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinError {
    /// A GPIO handle or another bus has one.
    Busy,
    /// A driver or the firmware uses one.
    Access,
}

/// Takes `pins` for a bus and gives them function `f`. Marks them first, then checks for a
/// GPIO owner (whose `GPIO_OPEN` takes first and checks second): of two racing, one loses.
pub fn take_for_bus(pins: &[u32], f: Function) -> Result<(), PinError> {
    let mask = pins.iter().fold(0u64, |m, &p| m | bit(p));
    let prev = BUS.fetch_or(mask, Ordering::AcqRel);
    if prev & mask != 0 {
        // Another bus has one of them: undo only the bits this call added.
        BUS.fetch_and(!(mask & !prev), Ordering::AcqRel);
        return Err(PinError::Busy);
    }
    let r = if OWNED.load(Ordering::Acquire) & mask != 0 {
        Err(PinError::Busy)
    } else if CLAIMED.load(Ordering::Acquire) & mask != 0 || pins.iter().any(|&p| function(p) > 1) {
        Err(PinError::Access)
    } else {
        Ok(())
    };
    if r.is_err() {
        BUS.fetch_and(!mask, Ordering::AcqRel);
        return r;
    }
    if let Some(regs) = regs() {
        for &p in pins {
            write_function(regs, p, f as u32);
        }
    }
    Ok(())
}

/// Gives a bus's pins back, as inputs.
pub fn give_back(pins: &[u32]) {
    if let Some(regs) = regs() {
        for &p in pins {
            write_function(regs, p, Function::Input as u32);
        }
    }
    let mask = pins.iter().fold(0u64, |m, &p| m | bit(p));
    BUS.fetch_and(!mask, Ordering::AcqRel);
}

pub fn owned(pin: u32) -> bool {
    pin < PINS && OWNED.load(Ordering::Acquire) & bit(pin) != 0
}

/// Takes `pin` for one handle: false if another has it.
pub fn take(pin: u32) -> bool {
    OWNED.fetch_or(bit(pin), Ordering::AcqRel) & bit(pin) == 0
}

/// Gives `pin` back: no more edges, no watcher. Mode and level stay.
pub fn release(pin: u32) {
    set_edges(pin, false, false);
    set_watcher(pin, None);
    OWNED.fetch_and(!bit(pin), Ordering::AcqRel);
}

/// Input or output (a program's pin: does not reserve it).
pub fn set_output(pin: u32, output: bool) {
    if let Some(r) = regs() {
        write_function(r, pin, if output { Function::Output } else { Function::Input } as u32);
    }
}

pub fn level(pin: u32) -> bool {
    let Some(r) = regs().filter(|_| pin < PINS) else { return false };
    r.read32(GPLEV0 + (pin / 32) as usize * 4) & (1 << (pin % 32)) != 0
}

/// Sets the level the pin drives as an output (GPSET/GPCLR: no read-modify-write).
pub fn write(pin: u32, high: bool) {
    let Some(r) = regs().filter(|_| pin < PINS) else { return };
    let base = if high { GPSET0 } else { GPCLR0 };
    r.write32(base + (pin / 32) as usize * 4, 1 << (pin % 32));
}

/// Edges seen per pin since the owner last read them, and the time of the last one.
struct Edges {
    count: AtomicU32,
    last_ns: AtomicU64,
}

#[allow(clippy::declare_interior_mutable_const)]
const NO_EDGES: Edges = Edges { count: AtomicU32::new(0), last_ns: AtomicU64::new(0) };
static EDGES: [Edges; PINS as usize] = [NO_EDGES; PINS as usize];

/// Each owner's signal state, so the interrupt can assert `READABLE` on it.
static WATCHERS: SpinLock<[usize; PINS as usize]> = SpinLock::new([0; PINS as usize]);

/// Sets (or clears) the signal state the interrupt raises for `pin`. The owner clears it
/// (here, under the lock the interrupt takes) before it goes away.
pub fn set_watcher(pin: u32, s: Option<&SignalState>) {
    if pin < PINS {
        WATCHERS.lock()[pin as usize] = s.map_or(0, |s| s as *const SignalState as usize);
    }
}

/// Kernel drivers' events, set by the interrupt on an edge of their pin (an `&'static Event`
/// as an address; 0: none).
static KERNEL_EVENTS: [AtomicUsize; 32] = [const { AtomicUsize::new(0) }; 32];

/// Has the interrupt set `ev` on every edge [`set_edges`] enables on `pin` (bank 0), for a
/// kernel driver that owns the pin; `None` stops it.
pub fn set_kernel_event(pin: u32, ev: Option<&'static Event>) {
    if let Some(slot) = KERNEL_EVENTS.get(pin as usize) {
        slot.store(ev.map_or(0, |e| e as *const Event as usize), Ordering::Release);
    }
}

/// The edges since the last call and the time of the last one; resets the count.
pub fn take_edges(pin: u32) -> (u32, u64) {
    let e = &EDGES[pin.min(PINS - 1) as usize];
    (e.count.swap(0, Ordering::AcqRel), e.last_ns.load(Ordering::Acquire))
}

/// The bank-0 interrupt, registered on the first watch: `Some(true)` once it is in place.
static IRQ: Once<bool> = Once::new();

fn irq_ready() -> bool {
    if let Some(ok) = IRQ.get() {
        return *ok;
    }
    let fdt = dtb::get();
    let ok = node(fdt)
        .and_then(|n| dtb::irq_spec(fdt, &n, 0))
        .is_some_and(|spec| match irq::register_spec(spec, on_irq, 0) {
            Ok(()) => {
                info!("gpio: edge interrupt {}", spec.intid);
                true
            }
            Err(_) => {
                warn!("gpio: interrupt {} already taken", spec.intid);
                false
            }
        });
    *IRQ.set(ok).unwrap_or_else(|_| IRQ.get().expect("set"))
}

/// Detects rising and/or falling edges on `pin` (both false: none). False when edges cannot be
/// detected (no interrupt described).
pub fn set_edges(pin: u32, rising: bool, falling: bool) -> bool {
    let Some(r) = regs().filter(|_| pin < PINS) else { return false };
    if (rising || falling) && !irq_ready() {
        return false;
    }
    let (off, m) = ((pin / 32) as usize * 4, 1u32 << (pin % 32));
    let _g = RMW.lock();
    for (reg, on) in [(GPREN0, rising), (GPFEN0, falling)] {
        let v = r.read32(reg + off);
        r.write32(reg + off, if on { v | m } else { v & !m });
    }
    // An edge latched before this call is not one the new watch asked for.
    r.write32(GPEDS0 + off, m);
    true
}

/// Bank 0's edges: count and stamp each, wake its owner, acknowledge them.
fn on_irq(_intid: u32, _ctx: usize) {
    let Some(r) = regs() else { return };
    let seen = r.read32(GPEDS0);
    if seen == 0 {
        return;
    }
    r.write32(GPEDS0, seen);
    let now = crate::time::now_ns();
    let watchers = WATCHERS.lock();
    for pin in 0..32u32 {
        if seen & (1 << pin) == 0 {
            continue;
        }
        let e = &EDGES[pin as usize];
        // Saturating: a stuck-bouncing input cannot wrap the count.
        if e.count.load(Ordering::Acquire) < u32::MAX {
            e.count.fetch_add(1, Ordering::AcqRel);
        }
        e.last_ns.store(now, Ordering::Release);
        let k = KERNEL_EVENTS[pin as usize].load(Ordering::Acquire);
        if k != 0 {
            // SAFETY: `k` is an `&'static Event` (`set_kernel_event`).
            unsafe { &*(k as *const Event) }.set();
        }
        let w = watchers[pin as usize];
        if w != 0 {
            // SAFETY: `w` is the owner's `SignalState`, which `set_watcher(pin, None)` removes
            // under this lock before the owner is dropped, so it is alive here.
            unsafe { &*(w as *const SignalState) }.update(0, vibe_abi::signals::READABLE);
        }
    }
}

/// GPPUD / GPPUDCLK0..1: the pull-up/down sequence (set the control, clock it into the pins,
/// release).
const GPPUD: usize = 0x94;
const GPPUDCLK0: usize = 0x98;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Pull {
    None = 0,
    Down = 1,
    Up = 2,
}

/// BCM2711 `GPIO_PUP_PDN_CNTRL_REG0..3`: two bits per pin, 16 pins per register.
const PUP_PDN_CNTRL0: usize = 0xe4;

/// Sets the pull resistor of each pin in `pins` (BCM2835 sequence: control, wait 150 cycles,
/// clock the pins, wait, release; BCM2711: its two bits per pin). Thread context.
pub fn set_pull(pins: core::ops::RangeInclusive<u32>, pull: Pull) -> bool {
    let Some(r) = regs() else { return false };
    if is_bcm2711() {
        // The BCM2711's encoding differs from GPPUD's: 0 none, 1 up, 2 down.
        let v = match pull {
            Pull::None => 0,
            Pull::Up => 1,
            Pull::Down => 2,
        };
        let _g = RMW.lock();
        for p in pins {
            if p >= PINS {
                return false;
            }
            let off = PUP_PDN_CNTRL0 + (p / 16) as usize * 4;
            let shift = (p % 16) * 2;
            r.write32(off, (r.read32(off) & !(3 << shift)) | (v << shift));
        }
        return true;
    }
    let wait = || {
        // 150 cycles of the GPIO clock: a few microseconds is plenty.
        let t = crate::time::Instant::now();
        while t.elapsed() < core::time::Duration::from_micros(5) {
            core::hint::spin_loop();
        }
    };
    let (mut lo, mut hi) = (0u32, 0u32);
    for p in pins {
        if p >= PINS {
            return false;
        }
        if p < 32 {
            lo |= 1 << p;
        } else {
            hi |= 1 << (p - 32);
        }
    }
    r.write32(GPPUD, pull as u32);
    wait();
    r.write32(GPPUDCLK0, lo);
    r.write32(GPPUDCLK0 + 4, hi);
    wait();
    r.write32(GPPUD, 0);
    r.write32(GPPUDCLK0, 0);
    r.write32(GPPUDCLK0 + 4, 0);
    true
}
