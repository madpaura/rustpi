//! GPIO (`vibe_rt::gpio`): on a machine without a controller (QEMU `virt`) every call fails
//! cleanly; on a Raspberry Pi (QEMU `raspi3b`, the board) the stack is exercised on a free
//! header pin without wiring: pulls, outputs, ownership, the reserved pins, and edges where
//! the interrupt is described.

use vibe_rt::error::Error;
use vibe_rt::gpio::{self, Edges, Level, Pin, Pull};
use vibe_rt::time::{Duration, Instant, sleep};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[Test { name: "gpio::pins", f: pins }];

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
