//! GPIO (`vibe_rt::gpio`): on a machine without a controller (QEMU `virt`) every call fails
//! cleanly; on a Raspberry Pi (QEMU `raspi3b`, the board) the stack is exercised on a free
//! header pin without wiring: pulls, outputs, ownership, the reserved pins, and edges where
//! the interrupt is described.

use vibe_rt::error::Error;
use vibe_rt::gpio::{self, Edges, Level, Pin, Pull};
use vibe_rt::time::{Duration, Instant, sleep};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[Test { name: "gpio::pins", f: pins }, Test { name: "gpio::buses", f: buses }];

/// I2C, SPI and PWM: refused cleanly without a controller; on a Raspberry Pi, a bus holds its
/// pins (a GPIO open of one is `BUSY`, a second open of the bus too) and gives them back.
fn buses() {
    use vibe_rt::i2c::I2c;
    use vibe_rt::pwm::Pwm;
    use vibe_rt::spi::Spi;
    if !gpio::available() {
        check!(matches!(I2c::open(), Err(Error::UNSUPPORTED)));
        check!(matches!(Spi::open(), Err(Error::UNSUPPORTED)));
        check!(matches!(Pwm::open(0), Err(Error::UNSUPPORTED)));
        return;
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
