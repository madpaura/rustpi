//! I2C, SPI and PWM: `I2C_OPEN` .. `PWM_SET` (`vibe_abi::sys`, `vibe_abi::bus`). Like GPIO, no
//! right is needed; a bus or channel is one handle's at a time and holds its header pins.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use vibe_abi::{bus as babi, rights, sys};

use super::{Error, SysResult};
use crate::drivers::bcm2835_gpio::{self as gpio, Function, PinError};
use crate::drivers::{bcm2835_i2c as i2c, bcm2835_pwm as pwm, bcm2835_spi as spi, bcm2835_uart1 as uart};
use crate::object::KernelObject;
use crate::object::bus::{I2cBus, PWM_PINS, PwmChannel, SpiBus, UART_PINS, UartPort};
use crate::proc::{self, usercopy};

const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::I2C_OPEN => i2c_open(a[0], a[1]),
        sys::I2C_CONFIG => i2c_config(hv(a[0])?, a[1]),
        sys::I2C_TRANSFER => i2c_transfer(hv(a[0])?, a[1], a[2], a[3], a[4], a[5]),
        sys::SPI_OPEN => spi_open(a[0], a[1]),
        sys::SPI_CONFIG => spi_config(hv(a[0])?, a[1], a[2]),
        sys::SPI_TRANSFER => spi_transfer(hv(a[0])?, a[1], a[2], a[3], a[4]),
        sys::PWM_OPEN => pwm_open(a[0]),
        sys::PWM_SET => pwm_set(hv(a[0])?, a[1], a[2]),
        sys::UART_OPEN => uart_open(a[0], a[1]),
        sys::UART_CONFIG => uart_config(hv(a[0])?, a[1]),
        sys::UART_READ => uart_read(hv(a[0])?, a[1], a[2]),
        sys::UART_WRITE => uart_write(hv(a[0])?, a[1], a[2]),
        sys::UART_PENDING => uart_pending(hv(a[0])?),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

/// The object behind `h` if it is a `T` and the handle has `need`.
fn get<T: KernelObject>(h: u32, need: u32) -> Result<Arc<T>, Error> {
    let (o, r) = proc::current().with_handles(|t| t.get(h).map(|e| (e.obj.clone(), e.rights)))?;
    let o = crate::object::downcast::<T>(o).ok_or(Error::WRONG_TYPE)?;
    if r & need != need {
        return Err(Error::ACCESS);
    }
    Ok(o)
}

fn pin_error(e: PinError) -> Error {
    match e {
        PinError::Busy => Error::BUSY,
        PinError::Access => Error::ACCESS,
    }
}

fn room() -> Result<(), Error> {
    if proc::current().with_handles(|t| t.has_room(1)) { Ok(()) } else { Err(Error::LIMIT) }
}

// ---- I2C ------------------------------------------------------------------------------------------

fn i2c_open(bus: u64, flags: u64) -> SysResult {
    let n = u8::try_from(bus).ok().filter(|_| flags == 0);
    let Some((n, (pins, function))) = n.and_then(|n| Some((n, i2c::pins(n)?))) else {
        return Err(if i2c::get(1).is_none() { Error::UNSUPPORTED } else { Error::INVALID });
    };
    if i2c::get(n).is_none() {
        // Bus 1 is on every Pi; the others only on the Pi 4.
        return Err(if i2c::get(1).is_none() { Error::UNSUPPORTED } else { Error::INVALID });
    }
    room()?;
    gpio::take_for_bus(&pins, function).map_err(pin_error)?;
    if n != 1 {
        // The Pi 4's tree pulls these up (bus 1 has resistors on the board).
        gpio::set_pull(pins[0]..=pins[0], gpio::Pull::Up);
        gpio::set_pull(pins[1]..=pins[1], gpio::Pull::Up);
    }
    proc::current().add_handle(I2cBus::new(n, pins), RIGHTS).map(u64::from)
}

fn i2c_config(h: u32, hz: u64) -> SysResult {
    let b = get::<I2cBus>(h, rights::WRITE)?;
    if !(babi::I2C_MIN_HZ..=babi::I2C_MAX_HZ).contains(&hz) {
        return Err(Error::INVALID);
    }
    b.hz.store(hz as u32, Ordering::Release);
    Ok(0)
}

fn i2c_transfer(h: u32, addr: u64, wbuf: u64, wlen: u64, rbuf: u64, rlen: u64) -> SysResult {
    let b = get::<I2cBus>(h, rights::READ | rights::WRITE)?;
    let (wlen, rlen) = (wlen as usize, rlen as usize);
    if addr > 0x7f || (wlen == 0 && rlen == 0) || wlen > babi::MAX_TRANSFER || rlen > babi::MAX_TRANSFER {
        return Err(Error::INVALID);
    }
    let write = if wlen > 0 { usercopy::copy_vec_from_user(wbuf as usize, wlen, babi::MAX_TRANSFER)? } else { alloc::vec::Vec::new() };
    if rlen > 0 {
        usercopy::check_range(rbuf as usize, rlen)?;
    }
    let dev = i2c::get(b.bus).ok_or(Error::UNSUPPORTED)?;
    let read = dev.transfer(addr as u8, b.hz.load(Ordering::Acquire), write, rlen).map_err(|e| match e {
        i2c::Error::Nack => Error::NOT_FOUND,
        i2c::Error::Timeout => Error::TIMED_OUT,
    })?;
    if rlen > 0 {
        usercopy::copy_to_user(rbuf as usize, &read)?;
    }
    Ok(read.len() as u64)
}

// ---- SPI ------------------------------------------------------------------------------------------

fn spi_open(bus: u64, flags: u64) -> SysResult {
    let n = u8::try_from(bus).ok().filter(|_| flags == 0);
    let Some((n, p)) = n.and_then(|n| Some((n, spi::pins(n)?))) else {
        return Err(if spi::get(0).is_none() { Error::UNSUPPORTED } else { Error::INVALID });
    };
    if spi::get(n).is_none() {
        // SPI0 is on every Pi; the others only on the Pi 4.
        return Err(if spi::get(0).is_none() { Error::UNSUPPORTED } else { Error::INVALID });
    }
    room()?;
    gpio::take_for_bus(p.data, p.function).map_err(pin_error)?;
    let mut all = p.data.to_vec();
    if let Some(cs) = p.cs {
        // GPIO chip selects: outputs, inactive (high: the default active-low polarity).
        for pin in cs {
            gpio::write(pin, true);
        }
        if let Err(e) = gpio::take_for_bus(&cs, Function::Output) {
            gpio::give_back(p.data);
            return Err(pin_error(e));
        }
        all.extend_from_slice(&cs);
    }
    proc::current().add_handle(SpiBus::new(n, all), RIGHTS).map(u64::from)
}

fn spi_config(h: u32, hz: u64, mode: u64) -> SysResult {
    let b = get::<SpiBus>(h, rights::WRITE)?;
    if !(babi::SPI_MIN_HZ..=babi::SPI_MAX_HZ).contains(&hz) || mode & !(3 | babi::SPI_CS_HIGH) != 0 {
        return Err(Error::INVALID);
    }
    b.hz.store(hz as u32, Ordering::Release);
    b.mode.store(mode as u32, Ordering::Release);
    Ok(u64::from(spi::Spi::actual_hz(hz as u32)))
}

fn spi_transfer(h: u32, cs: u64, tx: u64, rx: u64, len: u64) -> SysResult {
    let b = get::<SpiBus>(h, rights::READ | rights::WRITE)?;
    let len = len as usize;
    if cs > 1 || len == 0 || len > babi::MAX_TRANSFER {
        return Err(Error::INVALID);
    }
    let dev = spi::get(b.bus).ok_or(Error::UNSUPPORTED)?;
    let out = if tx != 0 { usercopy::copy_vec_from_user(tx as usize, len, babi::MAX_TRANSFER)? } else { alloc::vec![0; len] };
    if rx != 0 {
        usercopy::check_range(rx as usize, len)?;
    }
    let mode = b.mode.load(Ordering::Acquire);
    let setup = spi::Setup { hz: b.hz(), mode: (mode & 3) as u8, cs_high: mode as u64 & babi::SPI_CS_HIGH != 0, cs: cs as u8, core_hz: None };
    let got = dev.transfer(setup, out).map_err(|()| Error::TIMED_OUT)?;
    if rx != 0 {
        usercopy::copy_to_user(rx as usize, &got)?;
    }
    Ok(got.len() as u64)
}

// ---- PWM ------------------------------------------------------------------------------------------

fn pwm_open(ch: u64) -> SysResult {
    let dev = pwm::get().ok_or(Error::UNSUPPORTED)?;
    if ch > 1 {
        return Err(Error::INVALID);
    }
    room()?;
    let ch = ch as u32;
    if !pwm::take(ch) {
        return Err(Error::BUSY);
    }
    // Taken first, then the firmware's audio checked (VC_OPEN of `AUDS` counts, then checks).
    if crate::object::vc_service::audio_open() {
        pwm::give_back(ch);
        return Err(Error::BUSY);
    }
    if let Err(e) = gpio::take_for_bus(&[PWM_PINS[ch as usize]], Function::Alt5) {
        pwm::give_back(ch);
        return Err(pin_error(e));
    }
    dev.start_clock();
    dev.set(ch, 0, 0);
    proc::current().add_handle(PwmChannel::new(ch), RIGHTS).map(u64::from)
}

fn pwm_set(h: u32, period_ns: u64, duty_ns: u64) -> SysResult {
    let c = get::<PwmChannel>(h, rights::WRITE)?;
    let dev = pwm::get().ok_or(Error::UNSUPPORTED)?;
    if period_ns == 0 {
        dev.set(c.ch, 0, 0);
        return Ok(0);
    }
    if !(babi::PWM_MIN_PERIOD_NS..=babi::PWM_MAX_PERIOD_NS).contains(&period_ns) || duty_ns > period_ns {
        return Err(Error::INVALID);
    }
    // The Pi 4's faster PWM clock (10.8 MHz) holds a little less than the ABI's 400 s.
    let period = u32::try_from(dev.ticks(period_ns)).map_err(|_| Error::INVALID)?;
    dev.set(c.ch, period, dev.ticks(duty_ns) as u32);
    Ok(0)
}

// ---- UART -----------------------------------------------------------------------------------------

fn uart_open(port: u64, flags: u64) -> SysResult {
    if flags & !vibe_abi::uart::OPEN_HEADER != 0 {
        return Err(Error::INVALID);
    }
    if flags & vibe_abi::uart::OPEN_HEADER != 0 && port != 1 {
        return header_uart_open(port);
    }
    let port = if flags & vibe_abi::uart::OPEN_HEADER != 0 { 0 } else { port };
    if port != 0 {
        // A USB serial adapter.
        room()?;
        let n = usize::try_from(port).map_err(|_| Error::INVALID)?;
        let dev = crate::drivers::usb::serial::take(n).map_err(|busy| if busy { Error::BUSY } else { Error::NOT_FOUND })?;
        let o = UartPort::new(dev, &[]);
        crate::drivers::serial::SerialPort::start(dev, 115_200, &o.signals);
        return proc::current().add_handle(o, RIGHTS).map(u64::from);
    }
    let dev = uart::get().ok_or(Error::UNSUPPORTED)?;
    room()?;
    if !uart::take() {
        return Err(Error::BUSY);
    }
    if let Err(e) = gpio::take_for_bus(&UART_PINS, Function::Alt5) {
        // Not started: just give the port back.
        dev.release_unstarted();
        return Err(pin_error(e));
    }
    let o = UartPort::new(dev, &UART_PINS);
    dev.start(115_200, &o.signals);
    proc::current().add_handle(o, RIGHTS).map(u64::from)
}

/// `UART_OPEN(n, OPEN_HEADER)` for the Pi 4's PL011s (UART2..=5).
fn header_uart_open(n: u64) -> SysResult {
    use crate::drivers::bcm2711_pl011 as pl011;
    use crate::drivers::serial::SerialPort;
    if !gpio::present() {
        return Err(Error::UNSUPPORTED);
    }
    let n = u8::try_from(n).map_err(|_| Error::INVALID)?;
    let (Some(pins), Some(dev)) = (pl011::pins(n), pl011::get(n)) else {
        // UART0 drives Bluetooth (or the console); 2..=5 exist on the Pi 4 only.
        return Err(Error::INVALID);
    };
    room()?;
    if !dev.take() {
        return Err(Error::BUSY);
    }
    if let Err(e) = gpio::take_for_bus(&pins, Function::Alt4) {
        dev.release_unstarted();
        return Err(pin_error(e));
    }
    // RXD pulled up (idle high), as the Pi 4's tree does.
    gpio::set_pull(pins[1]..=pins[1], gpio::Pull::Up);
    let o = UartPort::new(dev, &pins);
    dev.start(115_200, &o.signals);
    proc::current().add_handle(o, RIGHTS).map(u64::from)
}

/// The port behind handle `h`, unless its device went away.
fn port(h: u32, need: u32) -> Result<Arc<UartPort>, Error> {
    let o = get::<UartPort>(h, need)?;
    if o.port.gone() {
        return Err(Error::PEER_CLOSED);
    }
    Ok(o)
}

fn uart_config(h: u32, baud: u64) -> SysResult {
    let o = port(h, rights::WRITE)?;
    if !(vibe_abi::uart::MIN_BAUD..=vibe_abi::uart::MAX_BAUD).contains(&baud) {
        return Err(Error::INVALID);
    }
    Ok(u64::from(o.port.set_baud(baud as u32)))
}

fn uart_read(h: u32, buf: u64, cap: u64) -> SysResult {
    let o = port(h, rights::READ)?;
    let cap = (cap as usize).min(vibe_abi::uart::QUEUE);
    let mut tmp = alloc::vec![0u8; cap];
    let n = o.port.read(&mut tmp);
    if n == 0 && cap > 0 {
        return Err(Error::SHOULD_WAIT);
    }
    usercopy::copy_to_user(buf as usize, &tmp[..n])?;
    Ok(n as u64)
}

fn uart_write(h: u32, buf: u64, len: u64) -> SysResult {
    let o = port(h, rights::WRITE)?;
    let len = (len as usize).min(vibe_abi::uart::QUEUE);
    let data = usercopy::copy_vec_from_user(buf as usize, len, vibe_abi::uart::QUEUE)?;
    let n = o.port.write(&data);
    if n == 0 && len > 0 {
        return Err(Error::SHOULD_WAIT);
    }
    Ok(n as u64)
}

fn uart_pending(h: u32) -> SysResult {
    let o = port(h, rights::READ)?;
    Ok(o.port.pending() as u64)
}
