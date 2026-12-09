//! GPIO: `GPIO_OPEN`, `GPIO_CONFIG`, `GPIO_READ`, `GPIO_WRITE`, `GPIO_WATCH`, `GPIO_EVENTS`,
//! `GPIO_INFO` (`vibe_abi::sys`, `vibe_abi::gpio`). No right is needed to take a header pin
//! (the user chose open access); the driver keeps the pins it and the firmware use.

use alloc::sync::Arc;

use vibe_abi::{gpio as gabi, rights, sys};

use super::{Error, SysResult};
use crate::drivers::bcm2835_gpio as gpio;
use crate::object::gpio::GpioPin;
use crate::proc::{self, usercopy};

/// Rights of a pin handle.
const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::GPIO_OPEN => open(a[0]),
        sys::GPIO_CONFIG => config(hv(a[0])?, a[1], a[2]),
        sys::GPIO_READ => read(hv(a[0])?),
        sys::GPIO_WRITE => write(hv(a[0])?, a[1]),
        sys::GPIO_WATCH => watch(hv(a[0])?, a[1]),
        sys::GPIO_EVENTS => events(hv(a[0])?, a[1]),
        sys::GPIO_INFO => info(a[0]),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

/// The pin behind handle `h`, if it has `need`.
fn pin(h: u32, need: u32) -> Result<Arc<GpioPin>, Error> {
    let (o, r) = proc::current().with_handles(|t| t.get(h).map(|e| (e.obj.clone(), e.rights)))?;
    let p = crate::object::downcast::<GpioPin>(o).ok_or(Error::WRONG_TYPE)?;
    if r & need != need {
        return Err(Error::ACCESS);
    }
    Ok(p)
}

fn open(n: u64) -> SysResult {
    if !gpio::present() {
        return Err(Error::UNSUPPORTED);
    }
    let n = u32::try_from(n).ok().filter(|&n| n < gabi::PINS).ok_or(Error::INVALID)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    // Take first, check second (a bus taking the pin marks it first, then checks owners).
    if !gpio::take(n) {
        return Err(Error::BUSY);
    }
    if gpio::on_bus(n) {
        gpio::untake(n);
        return Err(Error::BUSY);
    }
    if gpio::reserved(n) {
        gpio::untake(n);
        return Err(Error::ACCESS);
    }
    // From here the object owns the pin: dropping it (also on an error below) gives it back.
    let o = GpioPin::new(n);
    p.add_handle(o, RIGHTS).map(u64::from)
}

fn config(h: u32, mode: u64, pull: u64) -> SysResult {
    let p = pin(h, rights::WRITE)?;
    let pull = match pull {
        gabi::PULL_NONE => gpio::Pull::None,
        gabi::PULL_DOWN => gpio::Pull::Down,
        gabi::PULL_UP => gpio::Pull::Up,
        _ => return Err(Error::INVALID),
    };
    let output = match mode {
        gabi::MODE_INPUT => false,
        gabi::MODE_OUTPUT => true,
        _ => return Err(Error::INVALID),
    };
    gpio::set_pull(p.pin..=p.pin, pull);
    gpio::set_output(p.pin, output);
    Ok(0)
}

fn read(h: u32) -> SysResult {
    let p = pin(h, rights::READ)?;
    Ok(gpio::level(p.pin) as u64)
}

fn write(h: u32, level: u64) -> SysResult {
    let p = pin(h, rights::WRITE)?;
    if level > 1 {
        return Err(Error::INVALID);
    }
    gpio::write(p.pin, level == 1);
    Ok(0)
}

fn watch(h: u32, edges: u64) -> SysResult {
    let p = pin(h, rights::READ)?;
    if edges & !(gabi::EDGE_RISING | gabi::EDGE_FALLING) != 0 {
        return Err(Error::INVALID);
    }
    p.clear_readable();
    let _ = gpio::take_edges(p.pin);
    if !gpio::set_edges(p.pin, edges & gabi::EDGE_RISING != 0, edges & gabi::EDGE_FALLING != 0) {
        return Err(Error::UNSUPPORTED);
    }
    Ok(0)
}

fn events(h: u32, out: u64) -> SysResult {
    let p = pin(h, rights::READ)?;
    p.clear_readable();
    let (count, last_ns) = gpio::take_edges(p.pin);
    let ev = gabi::GpioEvents { count, level: gpio::level(p.pin) as u32, last_ns };
    usercopy::write_user(out as usize, &ev)?;
    Ok(count as u64)
}

fn info(n: u64) -> SysResult {
    if !gpio::present() {
        return Err(Error::UNSUPPORTED);
    }
    let n = u32::try_from(n).ok().filter(|&n| n < gabi::PINS).ok_or(Error::INVALID)?;
    let mut f = gpio::function(n) as u64 & gabi::INFO_FUNCTION;
    if gpio::level(n) {
        f |= gabi::INFO_LEVEL;
    }
    if gpio::reserved(n) {
        f |= gabi::INFO_RESERVED;
    }
    if gpio::owned(n) {
        f |= gabi::INFO_OWNED;
    }
    Ok(f)
}
