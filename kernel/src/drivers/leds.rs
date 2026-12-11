//! The board's ACT (green) and PWR (red) LEDs, from the device tree's `gpio-leds` node.
//!
//! Where each LED is wired differs: on the Pi 3 Model B, ACT is the firmware's *virtual* GPIO 0
//! (`brcm,bcm2835-virtgpio`: a page we share with the firmware, which polls it; one 32-bit
//! word per line holding an enable count and a disable count, Linux's `gpio-bcm-virt`) and PWR
//! is line 7 of the firmware's GPIO expander (`raspberrypi,firmware-gpio`, a mailbox call); on
//! the B+, ACT is plain GPIO 29 and PWR expander line 2 (active low).
//!
//! Modes ([`vibe_abi::led`]): off, on, disk activity (on while blocks move, plus 50 ms), a
//! heartbeat, or "keep" (left as the firmware set it). Defaults: ACT shows disk activity (as
//! Linux's `mmc0` trigger), PWR is kept; `actled=` / `pwrled=` on the command line
//! (`off|on|disk|heartbeat|keep`) and the `LED` syscall change them. One `leds` thread switches
//! them: it sleeps until a change is due, so an idle machine with the disk-activity LED costs no
//! wake-ups (a heartbeat costs four a second, only while chosen).

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use core::time::Duration;

use vibe_abi::led as m;

use super::bcm2835_mbox as mbox;
use crate::drivers::virtio::dma::DmaBuf;
use crate::sync::{Event, Once};
use crate::{dtb, info, sched, warn};

/// How long the disk-activity LED stays lit after the last block moved.
const DISK_HOLD: Duration = Duration::from_millis(50);
/// Heartbeat: on 70 ms, off 140 ms, on 70 ms, off the rest of 1.2 s.
const BEAT: [(bool, u64); 4] = [(true, 70), (false, 140), (true, 70), (false, 920)];

enum Wire {
    /// Firmware virtual GPIO `n`: word `n` of the shared page.
    Virtual(usize),
    /// Firmware expander line.
    Expander(u32),
    Gpio(u32),
}

struct Led {
    wire: Wire,
    active_low: bool,
    mode: AtomicU8,
    /// What was last written (`None` until the first write).
    lit: core::cell::Cell<Option<bool>>,
}

// SAFETY: `lit` is only touched by the `leds` thread; the rest is atomics.
unsafe impl Sync for Led {}

struct Leds {
    /// `[ACT, PWR]` (absent ones `None`).
    leds: [Option<Led>; 2],
    /// The virtual GPIO page and its enable/disable counts, if a virtual LED exists.
    virt: Option<(DmaBuf, core::cell::Cell<[u32; 2]>)>,
}

// SAFETY: as `Led`: the cells belong to the `leds` thread.
unsafe impl Sync for Leds {}

static LEDS: Once<Leds> = Once::new();
static WAKE: Event = Event::new();
/// When blocks last moved (ns since boot), for the disk mode.
static LAST_IO: AtomicU64 = AtomicU64::new(0);
static ANY_DISK: AtomicBool = AtomicBool::new(false);

/// A block device moved data (SD card, USB storage): lights a disk-activity LED.
pub fn activity() {
    if !ANY_DISK.load(Ordering::Relaxed) {
        return;
    }
    let now = crate::time::now_ns();
    let before = LAST_IO.swap(now, Ordering::AcqRel);
    // Wake the thread only when the LED is (about to be) dark: a busy disk wakes nothing.
    if now.saturating_sub(before) > DISK_HOLD.as_nanos() as u64 / 2 {
        WAKE.set();
    }
}

fn parse_mode(s: &str) -> Option<u8> {
    Some(match s {
        "off" => m::MODE_OFF,
        "on" => m::MODE_ON,
        "disk" => m::MODE_DISK,
        "heartbeat" => m::MODE_HEARTBEAT,
        "keep" => m::MODE_KEEP,
        _ => return None,
    })
}

pub fn mode_name(mode: u8) -> &'static str {
    match mode {
        m::MODE_OFF => "off",
        m::MODE_ON => "on",
        m::MODE_DISK => "disk",
        m::MODE_HEARTBEAT => "heartbeat",
        _ => "keep",
    }
}

/// Late init: finds the LEDs, applies the command line, starts the thread.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("gpio-leds").next() else {
        return;
    };
    let mut leds: [Option<Led>; 2] = [None, None];
    let mut need_virt = false;
    for child in node.children() {
        let slot = match child.prop_str("label") {
            Some("ACT") => 0,
            Some("PWR") => 1,
            _ => continue,
        };
        let Some(g) = child.prop("gpios").filter(|g| g.len() >= 12) else { continue };
        let cell = |i: usize| u32::from_be_bytes([g[4 * i], g[4 * i + 1], g[4 * i + 2], g[4 * i + 3]]);
        let (ph, pin, flags) = (cell(0), cell(1), cell(2));
        let Some(ctl) = fdt.find_phandle(ph) else { continue };
        let wire = if ctl.is_compatible("brcm,bcm2835-virtgpio") {
            need_virt = true;
            Wire::Virtual(pin as usize)
        } else if ctl.is_compatible("raspberrypi,firmware-gpio") {
            Wire::Expander(pin)
        } else if ctl.is_compatible("brcm,bcm2835-gpio") || ctl.is_compatible("brcm,bcm2711-gpio") {
            Wire::Gpio(pin)
        } else {
            continue;
        };
        if matches!(wire, Wire::Virtual(n) if n >= 2) {
            continue;
        }
        let default = if slot == 0 { m::MODE_DISK } else { m::MODE_KEEP };
        let arg = if slot == 0 { "actled" } else { "pwrled" };
        let mode = crate::bootargs::value(arg).and_then(parse_mode).unwrap_or(default);
        leds[slot] = Some(Led {
            wire,
            active_low: flags & 1 != 0,
            mode: AtomicU8::new(mode),
            lit: core::cell::Cell::new(None),
        });
    }
    if leds.iter().all(Option::is_none) {
        return;
    }
    let virt = if need_virt { virtual_page() } else { None };
    if need_virt && virt.is_none() {
        warn!("leds: the firmware took no virtual GPIO page: ACT is not ours");
        leds[0] = leds[0].take().filter(|l| !matches!(l.wire, Wire::Virtual(_)));
    }
    let l = LEDS.call_once(|| Leds { leds, virt });
    let describe = |i: usize| {
        l.leds[i].as_ref().map_or("absent", |x| mode_name(x.mode.load(Ordering::Relaxed)))
    };
    info!("leds: ACT {}, PWR {}", describe(0), describe(1));
    crate::hwinfo::set("leds.act", describe(0));
    crate::hwinfo::set("leds.pwr", describe(1));
    refresh_disk_flag(l);
    if sched::spawn("leds", run).is_err() {
        warn!("leds: cannot start the thread");
    }
}

/// Shares a page with the firmware for its virtual GPIOs (`SET_GPIO_VIRTBUF`).
fn virtual_page() -> Option<(DmaBuf, core::cell::Cell<[u32; 2]>)> {
    const TAG_SET_GPIO_VIRTBUF: u32 = 0x0004_8020;
    let fdt = dtb::get();
    let page = DmaBuf::new(4096)?;
    let node = fdt.find_compatible("brcm,bcm2835-virtgpio").next()?;
    let bus = dtb::dma_address(fdt, &node, page.pa(0).as_u64())? as u32;
    crate::arch::cpu::dcache_clean_poc(page.va(0), 4096);
    let mut msg = [0u32; 16];
    let n = mbox::build(&mut msg, &[(TAG_SET_GPIO_VIRTBUF, &[bus])]).ok()?;
    mbox::property(&mut msg[..n]).ok()?;
    match mbox::find_any(&msg[..n], TAG_SET_GPIO_VIRTBUF) {
        // The firmware answers 0 when it took the page.
        Some([0, ..]) | Some([]) => Some((page, core::cell::Cell::new([0; 2]))),
        _ => None,
    }
}

fn refresh_disk_flag(l: &Leds) {
    let any = l.leds.iter().flatten().any(|x| x.mode.load(Ordering::Relaxed) == m::MODE_DISK);
    ANY_DISK.store(any, Ordering::Release);
}

/// Drives LED `led` (thread context): only when it changes.
fn write(l: &Leds, led: &Led, on: bool) {
    if led.lit.get() == Some(on) {
        return;
    }
    let level = on != led.active_low;
    match led.wire {
        Wire::Virtual(n) => {
            let Some((page, counts)) = &l.virt else { return };
            // Enable count in the high half, disable count in the low half: lit while they
            // differ by one (Linux's gpio-bcm-virt).
            let mut c = counts.get();
            let (mut en, mut dis) = ((c[n] >> 16) as u16, c[n] as u16);
            if level {
                en = en.wrapping_add(1);
            } else {
                dis = dis.wrapping_add(1);
            }
            if en.wrapping_sub(dis) > 1 {
                // Back in step (a first write while the firmware's state was unknown).
                dis = en.wrapping_sub(level as u16);
            }
            c[n] = (en as u32) << 16 | dis as u32;
            counts.set(c);
            page.write::<u32>(4 * n, c[n]);
            crate::arch::cpu::dcache_clean_poc(page.va(4 * n), 4);
        }
        Wire::Expander(pin) => {
            if let Err(e) = mbox::set_expander_gpio(pin, level) {
                warn!("leds: expander line {}: {:?}", pin, e);
                return;
            }
        }
        Wire::Gpio(pin) => {
            super::bcm2835_gpio::set_output(pin, true);
            super::bcm2835_gpio::write(pin, level);
        }
    }
    led.lit.set(Some(on));
}

fn run() {
    let Some(l) = LEDS.get() else { return };
    let start = crate::time::now_ns();
    loop {
        WAKE.reset();
        let now = crate::time::now_ns();
        let mut next: Option<u64> = None;
        let mut soon = |at: u64| next = Some(next.map_or(at, |n| n.min(at)));
        for led in l.leds.iter().flatten() {
            let on = match led.mode.load(Ordering::Acquire) {
                m::MODE_OFF => false,
                m::MODE_ON => true,
                m::MODE_DISK => {
                    let until = LAST_IO.load(Ordering::Acquire) + DISK_HOLD.as_nanos() as u64;
                    let lit = LAST_IO.load(Ordering::Acquire) != 0 && now < until;
                    if lit {
                        soon(until);
                    }
                    lit
                }
                m::MODE_HEARTBEAT => {
                    let period: u64 = BEAT.iter().map(|b| b.1).sum::<u64>() * 1_000_000;
                    let mut t = (now - start) % period;
                    let mut on = false;
                    for (lit, ms) in BEAT {
                        let d = ms * 1_000_000;
                        if t < d {
                            on = lit;
                            soon(now + (d - t));
                            break;
                        }
                        t -= d;
                    }
                    on
                }
                _ => continue, // keep
            };
            write(l, led, on);
        }
        match next {
            Some(at) => {
                let wait = Duration::from_nanos(at.saturating_sub(crate::time::now_ns()).max(1_000_000));
                WAKE.wait_timeout(wait);
            }
            None => WAKE.wait(),
        }
    }
}

/// `LED`: LED `which` (`led::ACT`, `led::PWR`) to `mode` (`led::MODE_*`, or `led::QUERY` to
/// leave it); returns the mode it had. `NOT_FOUND`: no such LED on this board.
pub fn set(which: u32, mode: u32) -> Result<u8, crate::object::Error> {
    use crate::object::Error;
    let l = LEDS.get().ok_or(Error::NOT_FOUND)?;
    let led = l.leds.get(which as usize).and_then(Option::as_ref).ok_or(Error::NOT_FOUND)?;
    let old = led.mode.load(Ordering::Acquire);
    if mode != m::QUERY {
        let mode = u8::try_from(mode).ok().filter(|&x| x <= m::MODE_KEEP).ok_or(Error::INVALID)?;
        led.mode.store(mode, Ordering::Release);
        if mode == m::MODE_KEEP {
            led.lit.set(None);
        }
        refresh_disk_flag(l);
        crate::hwinfo::set(if which == m::ACT { "leds.act" } else { "leds.pwr" }, mode_name(mode));
        WAKE.set();
    }
    Ok(old)
}
