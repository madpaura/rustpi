//! GPIO (`vibe_rt::gpio`): on a machine without a controller (QEMU `virt`) every call fails
//! cleanly; on a Raspberry Pi (QEMU `raspi3b`, the board) the stack is exercised on a free
//! header pin without wiring: pulls, outputs, ownership, the reserved pins, and edges where
//! the interrupt is described.

use vibe_rt::error::Error;
use vibe_rt::gpio::{self, Edges, Level, Pin, Pull};
use vibe_rt::time::{Duration, Instant, sleep};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test { name: "gpio::pins", f: pins },
    Test { name: "gpio::buses", f: buses },
    Test { name: "gpio::usb_serial", f: usb_serial },
    Test { name: "hevc::refusals", f: hevc_refusals },
];

/// USB serial adapters (`UART_OPEN` port 1 and up): none on `virt`; on QEMU `raspi3b` xtask
/// plugs in an FTDI whose line loops back, so what is sent comes back.
fn usb_serial() {
    use vibe_rt::uart::Uart;
    // Plugged-in devices are found a few seconds after boot (the hub's ports one by one): on a
    // Raspberry Pi, give the adapter that long. `virt` has no USB.
    let wait_until = Instant::now() + Duration::from_secs(if gpio::available() { 8 } else { 0 });
    let mut opened = Uart::open_port(1, 115_200);
    while matches!(opened, Err(Error::NOT_FOUND)) && Instant::now() < wait_until {
        sleep(Duration::from_millis(250));
        opened = Uart::open_port(1, 115_200);
    }
    let port = match opened {
        Ok(p) => p,
        Err(Error::NOT_FOUND) => {
            vibe_rt::println!("  skipped: no USB serial adapter");
            return;
        }
        Err(e) => {
            check!(false, "open: {:?}", e);
            return;
        }
    };
    check!(matches!(Uart::open_port(1, 9600), Err(Error::BUSY)));
    check!(matches!(Uart::open_port(9, 9600), Err(Error::NOT_FOUND)));
    // The FTDI's divider: 3 MHz / 26.
    check_eq!(port.baud(), 115_384);
    // What comes back must be the data in order and unchanged. On QEMU the packet that ends
    // an IN's wait (QEMU's FTDI NAKs while it has nothing, where a real FTDI answers every
    // 16 ms with status bytes) does not reach us: the first 62-byte packet can be missing, so
    // the check allows that one leading packet (seen on QEMU 10; the cause, the emulated
    // controller or the driver, is not isolated; Ethernet takes the same path on a Pi without
    // losing frames).
    let data: alloc::vec::Vec<u8> = (0..3000u32).map(|i| (i * 7 + 3) as u8).collect();
    check!(port.write_all(&data).is_ok());
    let mut got = alloc::vec::Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buf = [0u8; 512];
    while got.len() < data.len() {
        match port.read(&mut buf, Some(deadline)) {
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(Error::TIMED_OUT) => break,
            Err(e) => {
                check!(false, "read after {} bytes: {:?}", got.len(), e);
                return;
            }
        }
    }
    let skipped = data.len().saturating_sub(got.len());
    check!(skipped == 0 || skipped == 62, "{} of {} bytes came back", got.len(), data.len());
    check!(got[..] == data[skipped..], "the bytes that came back differ (after {} missing)", skipped);
    drop(port);
    check!(Uart::open_port(1, 9600).is_ok(), "open again after close");
}

/// I2C, SPI and PWM: refused cleanly without a controller; on a Raspberry Pi, a bus holds its
/// pins (a GPIO open of one is `BUSY`, a second open of the bus too) and gives them back.
fn buses() {
    use vibe_rt::i2c::I2c;
    use vibe_rt::pwm::Pwm;
    use vibe_rt::spi::Spi;
    use vibe_rt::uart::Uart;
    if !gpio::available() {
        check!(matches!(I2c::open(), Err(Error::UNSUPPORTED)));
        check!(matches!(Spi::open(), Err(Error::UNSUPPORTED)));
        check!(matches!(Pwm::open(0), Err(Error::UNSUPPORTED)));
        check!(matches!(I2c::open_bus(3), Err(Error::UNSUPPORTED)));
        check!(matches!(Spi::open_bus(6), Err(Error::UNSUPPORTED)));
        check!(matches!(Uart::open_header(2, 9600), Err(Error::UNSUPPORTED)));
        return;
    }
    // A bus that exists on no Pi: INVALID, or UNSUPPORTED where the tree has no such
    // controller at all (QEMU `raspi3b`'s generated tree has no I2C or SPI).
    let no_i2c = matches!(I2c::open().map(drop), Err(Error::UNSUPPORTED));
    let no_spi = matches!(Spi::open().map(drop), Err(Error::UNSUPPORTED));
    let missing = |none: bool| Some(if none { Error::UNSUPPORTED } else { Error::INVALID });
    for n in [2, 7] {
        let r = I2c::open_bus(n).err();
        check!(r == missing(no_i2c), "I2C{}: {:?}", n, r);
    }
    let r = Spi::open_bus(1).err();
    check!(r == missing(no_spi), "SPI1: {:?}", r);
    for n in [0, 6] {
        let r = Uart::open_header(n, 9600).err();
        check!(r == Some(Error::INVALID), "UART{}: {:?}", n, r);
    }
    match I2c::open_bus(3) {
        Ok(bus) => {
            check!(matches!(I2c::open_bus(3), Err(Error::BUSY)));
            check!(matches!(Pin::open(4), Err(Error::BUSY)));
            check!(matches!(Uart::open_header(3, 9600), Err(Error::BUSY)));
            check!(matches!(Spi::open_bus(4), Err(Error::BUSY)));
            drop(bus);
            check!(gpio::info(5).is_ok_and(|i| !i.reserved));
        }
        Err(e) => check!(Some(e) == missing(no_i2c), "I2C3: {:?}", e),
    }
    match Spi::open_bus(6) {
        Ok(spi) => {
            check!(matches!(Pin::open(18), Err(Error::BUSY)), "CE0 held");
            check!(matches!(Pin::open(27), Err(Error::BUSY)), "CE1 held");
            check!(matches!(Pin::open(20), Err(Error::BUSY)), "MOSI held");
            drop(spi);
            check!(gpio::info(18).is_ok_and(|i| !i.reserved));
            check!(gpio::info(21).is_ok_and(|i| !i.reserved));
        }
        Err(e) => check!(Some(e) == missing(no_spi), "SPI6: {:?}", e),
    }
    match Uart::open_header(5, 9600) {
        Ok(u) => {
            check!(matches!(Uart::open_header(5, 9600), Err(Error::BUSY)));
            check!(matches!(Pin::open(13), Err(Error::BUSY)));
            drop(u);
            check!(gpio::info(12).is_ok_and(|i| !i.reserved));
        }
        Err(e) => check!(e == Error::INVALID, "UART5: {:?}", e),
    }
    if let Ok(bus) = I2c::open() {
        check!(matches!(I2c::open(), Err(Error::BUSY)));
        check!(matches!(Pin::open(2), Err(Error::BUSY)));
        check!(bus.set_speed(5).is_err());
        drop(bus);
        check!(gpio::info(2).is_ok_and(|i| !i.reserved));
        let p = Pin::open(3).expect("GPIO 3 back");
        check!(matches!(I2c::open(), Err(Error::BUSY)));
        drop(p);
    }
    if let Ok(p) = Pwm::open(1) {
        check!(matches!(Pwm::open(1), Err(Error::BUSY)));
        check!(matches!(Pwm::open(2), Err(Error::INVALID)));
        check!(p.set(100, 200).is_err());
        drop(p);
        check!(gpio::info(19).is_ok_and(|i| !i.reserved));
    }
}

fn pins() {
    if !gpio::available() {
        check!(matches!(Pin::open(17), Err(Error::UNSUPPORTED)));
        check!(matches!(gpio::info(17), Err(Error::UNSUPPORTED)));
        vibe_rt::println!("utest gpio: no controller (not a Raspberry Pi): checked the refusals");
        return;
    }
    // Out of range, and pins the system keeps (the SD card's, not a header pin).
    check!(matches!(Pin::open(54), Err(Error::INVALID)));
    check!(matches!(Pin::open(48), Err(Error::ACCESS)));
    check!(matches!(Pin::open(0), Err(Error::ACCESS)));
    check!(gpio::info(48).is_ok_and(|i| i.reserved));
    // A free header pin (21, else the first one): a JTAG card keeps 22..=27.
    let free = |n: u32| gpio::info(n).is_ok_and(|i| !i.reserved && !i.owned);
    let Some(n) = core::iter::once(21).chain(gpio::FIRST..=gpio::LAST).find(|&n| free(n)) else {
        vibe_rt::println!("utest gpio: no free header pin");
        return;
    };
    let pin = Pin::open(n).expect("a free pin");
    check!(gpio::info(n).is_ok_and(|i| i.owned && !i.reserved));
    check!(matches!(Pin::open(n), Err(Error::BUSY)));
    pin.set_output(Level::High).expect("output");
    check_eq!(pin.read(), Ok(Level::High));
    pin.set_low().expect("low");
    check_eq!(pin.read(), Ok(Level::Low));
    check_eq!(gpio::info(n).map(|i| i.function), Ok(1));
    pin.set_input(Pull::Up).expect("input");
    sleep(Duration::from_millis(2));
    check_eq!(gpio::info(n).map(|i| i.function), Ok(0));
    match pin.watch(Edges::BOTH) {
        Ok(()) => {
            pin.set_output(Level::Low).expect("output");
            for _ in 0..6 {
                let _ = pin.toggle();
                sleep(Duration::from_micros(200));
            }
            check_eq!(pin.events().map(|e| e.count), Ok(6));
            check_eq!(pin.wait(Some(Instant::after(Duration::from_millis(30)))), Err(Error::TIMED_OUT));
        }
        Err(e) => check_eq!(e, Error::UNSUPPORTED),
    }
    let _ = pin.set_input(Pull::None);
    drop(pin);
    // Given back: free again, and another open works.
    check!(gpio::info(n).is_ok_and(|i| !i.owned));
    check!(Pin::open(n).is_ok());
}

/// The H.265 decoder (`HEVC_OPEN`): only the Raspberry Pi 4 has the block. Elsewhere it is
/// `UNSUPPORTED` with the media right, `ACCESS` without; `HEVC_DECODE` on another kind of
/// handle is `WRONG_TYPE`.
fn hevc_refusals() {
    use vibe_rt::abi::{hevc, rights};
    use vibe_rt::handle::AsHandle;
    let Some(res) = crate::t_polish::resource() else {
        check!(false, "no resource handle");
        return;
    };
    let Ok(plain) = res.duplicate(rights::BASIC) else {
        check!(false, "duplicate the resource");
        return;
    };
    check!(matches!(vibe_rt::hevc::Decoder::open(&plain), Err(Error::ACCESS)));
    let media = res.info().is_ok_and(|i| i.rights & rights::MEDIA != 0);
    match vibe_rt::hevc::Decoder::open(res) {
        Err(Error::UNSUPPORTED) if media => {}
        Err(Error::ACCESS) if !media => {}
        Ok(_) if media => vibe_rt::println!("utest hevc: a decoder block is here (a Raspberry Pi 4)"),
        r => check!(false, "hevc_open (media right: {}): {:?}", media, r.err()),
    }
    let job = hevc::Job::default();
    let r = vibe_rt::sys::hevc_decode(res.as_handle().raw(), &job);
    check!(matches!(r, Err(Error::WRONG_TYPE)), "{:?}", r);
}
