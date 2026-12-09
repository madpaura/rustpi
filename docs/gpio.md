# GPIO on RustPi: a programmer's guide

RustPi lets programs use the Raspberry Pi 3's 40-pin header: read buttons and sensors, drive
LEDs and relays, wait for edges without polling. This guide covers the wiring, the `gpio`
command, the Rust library (`vibe_rt::gpio`), how to build and run your own program on the Pi,
and how it all works underneath.

- [The header and pin numbers](#the-header-and-pin-numbers)
- [Electrical rules](#electrical-rules)
- [Try it from the shell](#try-it-from-the-shell)
- [The Rust library](#the-rust-library-vibe_rtgpio)
- [Examples](#examples)
- [Building and running your program](#building-and-running-your-program)
- [Errors](#errors)
- [How it works](#how-it-works)
- [Limits](#limits)
- [Testing](#testing)

## The header and pin numbers

Pins are named by their **BCM number** (the chip's GPIO number), not by their position on the
header. Programs can use GPIO 2 to 27:

```
                 3V3  (1) (2)  5V
       GPIO 2 / SDA1  (3) (4)  5V
       GPIO 3 / SCL1  (5) (6)  GND
              GPIO 4  (7) (8)  GPIO 14 / TXD   [system]
                 GND  (9) (10) GPIO 15 / RXD   [system]
             GPIO 17 (11) (12) GPIO 18
             GPIO 27 (13) (14) GND
             GPIO 22 (15) (16) GPIO 23
                 3V3 (17) (18) GPIO 24
             GPIO 10 (19) (20) GND
              GPIO 9 (21) (22) GPIO 25
             GPIO 11 (23) (24) GPIO 8
                 GND (25) (26) GPIO 7
      GPIO 0 / ID_SD (27) (28) GPIO 1 / ID_SC  [not available]
              GPIO 5 (29) (30) GND
              GPIO 6 (31) (32) GPIO 12
             GPIO 13 (33) (34) GND
             GPIO 19 (35) (36) GPIO 16
             GPIO 26 (37) (38) GPIO 20
                 GND (39) (40) GPIO 21
```

`gpio info` prints every pin with its header position, mode, level and whether it is free.

**Pins the system keeps.** A program cannot open:

- GPIO 0 and 1 (the HAT ID EEPROM) and every pin off the header (the SD card, WiFi, ...).
- Pins a driver uses: Bluetooth's UART takes GPIO 14 and 15 when Bluetooth is on (`bt=on`).
- Pins the firmware set to another function. On a **JTAG card** (`rpi3-image --jtag`) GPIO 22
  to 27 carry the debug link; they show as `alt4` / `system` and are refused, so a program
  cannot cut the debugger off.

Everything else is free, first come first served: one program owns a pin at a time.

## Electrical rules

The Pi's GPIO pins are **3.3 V** and are **not 5 V tolerant**: 5 V on a pin can destroy the
chip.

- Drive an LED through a resistor (220 Ω to 1 kΩ): GPIO pin → resistor → LED anode, LED
  cathode → GND. A pin can source or sink about 16 mA; the whole header much less than that
  in total.
- A button: one side to the GPIO pin, the other to GND, and enable the pin's pull-up
  (`Pull::Up`). It reads 1 when released and 0 when pressed (a **falling** edge on press).
- Never connect two outputs together, or an output straight to GND or 3V3.
- Relays and motors need a transistor or a driver board, never a GPIO pin directly.

## Try it from the shell

The `gpio` command uses the same library, from a Terminal, the serial console or SSH:

```sh
gpio info                 # every header pin: header position, mode, level, free/in use/system
gpio info 17              # just one
gpio set 17 1             # drive GPIO 17 high (header pin 11): an LED there lights up
gpio set 17 0
gpio toggle 17
gpio blink 17 250 10      # 10 blinks, 250 ms on and 250 ms off (no count: until Ctrl-C)
gpio get 27 up            # GPIO 27 as an input with its pull-up: prints 1, or 0 while pressed
gpio wait 27 falling 30   # wait up to 30 s for a press; exit 0 pressed, 1 timed out
gpio watch 27 both        # print every edge with its time until Ctrl-C
gpio test                 # check the whole stack on a free pin (GPIO 21), nothing connected
```

`gpio set` leaves the pin driving after the command exits, so `gpio set 17 1` keeps the LED
on. Exit status: 0 done, 1 timed out (or a test failed), 2 usage error or the pin could not be
had. That makes scripts simple:

```sh
#!/bin/sh
# A doorbell: light the LED on GPIO 17 for 2 s on every press of the button on GPIO 27.
while true; do
    gpio wait 27 falling || continue
    gpio set 17 1
    sleep 2
    gpio set 17 0
done
```

## The Rust library: `vibe_rt::gpio`

Every RustPi program links `vibe-rt`, so the library is always there:

```rust
use vibe_rt::gpio::{self, Edges, Level, Pin, Pull};
```

### Opening a pin

| | |
|---|---|
| `Pin::open(n)` | Takes GPIO `n` as it is, without changing its mode. |
| `Pin::input(n, pull)` | Takes it as an input with `Pull::Up`, `Pull::Down` or `Pull::None`. |
| `Pin::output(n, level)` | Takes it as an output starting at `level`. The level is set before the pin starts driving, so there is no glitch. |

A `Pin` owns the pin until it is dropped. When it is dropped (or the program exits, or
crashes) the pin is released: it **keeps its mode and level** (an LED stays lit) but stops
watching edges, and another program can open it.

### Reading and writing

| | |
|---|---|
| `pin.read() -> Level` | The level on the pin; an output reads what it drives. |
| `pin.is_high() -> bool` | |
| `pin.write(level)`, `set_high()`, `set_low()` | The level an output drives. |
| `pin.toggle() -> Level` | Drives the opposite of what it reads; returns the new level. |
| `pin.set_input(pull)`, `pin.set_output(level)` | Switches the mode of a pin you already own. |
| `pin.number()` | Its BCM number. |

`Level` is `Level::Low` or `Level::High`; `Level::from(bool)`, `!level` and `level.is_high()`
convert.

### Edges and waiting

| | |
|---|---|
| `pin.watch(Edges::RISING / FALLING / BOTH / NONE)` | Starts (or stops) detecting edges. Edges seen before are forgotten. |
| `pin.events() -> Events` | The edges since the last call, without waiting. |
| `pin.wait(deadline) -> Events` | Sleeps until an edge, or until `deadline` (`Err(Error::TIMED_OUT)`). `None` waits forever. |
| `pin.wait_debounced(deadline, debounce)` | Like `wait`, but swallows the edges within `debounce` after the first: one press of a bouncing switch is one event. |

`Events` holds `count` (edges since the last call), `level` (the level now) and `last` (when
the last edge happened, an `Instant`). Waiting costs nothing: the thread sleeps and the GPIO
interrupt wakes it. Edges are never lost while you are busy: they are counted, and the next
`wait` or `events` returns at once with the count.

A `Pin` is a handle (`AsHandle`). It becomes `READABLE` when a watched edge happened, so it
can join `vibe_rt::handle::wait_many` with sockets, timers and channels, or a GUI app's event
loop.

### Looking without owning

| | |
|---|---|
| `gpio::available() -> bool` | Is there a GPIO controller (a Raspberry Pi, not QEMU `virt`)? |
| `gpio::info(n) -> Info` | Any pin's `function` (`function_name()`: `input`, `output`, `alt0`..`alt5`), `level`, `reserved` (the system's) and `owned` (a program has it). |
| `gpio::FIRST`, `gpio::LAST` | 2 and 27: the pins programs can open. |
| `gpio::error_text(e)` | A short explanation of a GPIO error, for messages. |

## Examples

### Blink an LED

LED and resistor on GPIO 17 (header pin 11) to GND.

```rust
#![no_std]
#![no_main]

use vibe_rt::gpio::{Level, Pin};
use vibe_rt::time::{Duration, sleep};

vibe_rt::entry!(main);

fn main() -> i32 {
    let Ok(led) = Pin::output(17, Level::Low) else {
        vibe_rt::println!("blink: GPIO 17 is not available");
        return 2;
    };
    for _ in 0..10 {
        let _ = led.set_high();
        sleep(Duration::from_millis(300));
        let _ = led.set_low();
        sleep(Duration::from_millis(300));
    }
    0
}
```

### A button that toggles the LED

Button between GPIO 27 (header pin 13) and GND; LED on GPIO 17.

```rust
#![no_std]
#![no_main]

use vibe_rt::gpio::{Edges, Level, Pin, Pull};
use vibe_rt::time::Duration;

vibe_rt::entry!(main);

fn main() -> i32 {
    let (Ok(led), Ok(button)) = (Pin::output(17, Level::Low), Pin::input(27, Pull::Up)) else {
        vibe_rt::println!("toggle: GPIO 17 or 27 is not available");
        return 2;
    };
    if button.watch(Edges::FALLING).is_err() {
        return 2;
    }
    loop {
        // One press, however much the contacts bounce.
        if button.wait_debounced(None, Duration::from_millis(20)).is_ok() {
            let _ = led.toggle();
        }
    }
}
```

### Waiting with a timeout

```rust
use vibe_rt::error::Error;
use vibe_rt::time::{Duration, Instant};

match button.wait(Some(Instant::after(Duration::from_secs(10)))) {
    Ok(ev) => vibe_rt::println!("pressed ({} edges)", ev.count),
    Err(Error::TIMED_OUT) => vibe_rt::println!("nobody pressed it"),
    Err(e) => vibe_rt::println!("gpio: {}", vibe_rt::gpio::error_text(e)),
}
```

### Several pins at once

Wait on two buttons (and anything else: sockets, timers) with one call:

```rust
use vibe_rt::abi::signals;
use vibe_rt::handle::{wait_item, wait_many};

let (a, b) = (Pin::input(5, Pull::Up)?, Pin::input(6, Pull::Up)?);
a.watch(Edges::FALLING)?;
b.watch(Edges::FALLING)?;
let mut items = [wait_item(&a, signals::READABLE), wait_item(&b, signals::READABLE)];
loop {
    wait_many(&mut items, None)?;
    if a.events()?.count > 0 {
        vibe_rt::println!("A");
    }
    if b.events()?.count > 0 {
        vibe_rt::println!("B");
    }
}
```

### Measuring time between edges

`Events::last` is the time of the last edge, taken in the interrupt handler, so it is
accurate to microseconds even if your program was busy:

```rust
button.watch(Edges::FALLING)?;
let t0 = button.wait(None)?.last;
let t1 = button.wait(None)?.last;
if let (Some(t0), Some(t1)) = (t0, t1) {
    let ms = (t1.as_nanos() - t0.as_nanos()) / 1_000_000;
    vibe_rt::println!("{ms} ms between presses");
}
```

## Building and running your program

A RustPi program is a `no_std` Rust binary on `vibe-rt`, built for `aarch64-unknown-none`.

### The quick loop: copy it to the Pi

1. Make a crate in the workspace, for example `user/blink/`:

   ```toml
   # user/blink/Cargo.toml
   [package]
   name = "blink"
   version.workspace = true
   edition.workspace = true

   [[bin]]
   name = "blink"
   test = false
   bench = false

   [dependencies]
   vibe-rt = { workspace = true }
   ```

   and put the program in `user/blink/src/main.rs` (the examples above are complete files).

2. Build just that program:

   ```sh
   cargo build -p blink --target aarch64-unknown-none --release
   ```

   The executable is `target/aarch64-unknown-none/release/blink`.

3. Copy it to the Pi over SSH (Settings → Remote Login, with your key added) and run it:

   ```sh
   ssh vibe@PI-ADDRESS 'mkdir /data/bin'
   ssh vibe@PI-ADDRESS 'cat > /data/bin/blink' < target/aarch64-unknown-none/release/blink
   ssh vibe@PI-ADDRESS /data/bin/blink
   ```

   or run `/data/bin/blink` from a Terminal on the Pi. Programs on `/data` run from their path;
   no permission bits are needed. Ctrl-C stops them.

### In the system image

Every crate in `user/` is built into the system image as `/bin/<name>`. `cargo xtask
rpi3-image` (then `rpi3-flash`), or `cargo xtask rpi3-jtag boot --system` on a JTAG card, puts
your program on the Pi next to the others, and you run it by name (`blink`).

### Trying it without a Pi

`cargo xtask run --board rpi3` boots RustPi on QEMU's Raspberry Pi 3 model, which has the GPIO
controller: `set`, `get`, `info` and ownership work. QEMU does not model the pull resistors or
the GPIO interrupt, so pulls read 0 and `watch` returns `UNSUPPORTED`. On QEMU's default
`virt` machine there is no GPIO at all: every call returns `UNSUPPORTED`, which a program
should handle (`gpio::available()`).

## Errors

Calls return `vibe_rt::Result`. The errors you can see:

| Error | When |
|---|---|
| `Error::UNSUPPORTED` | No GPIO controller (not a Raspberry Pi), or `watch` where the interrupt is not available (QEMU). |
| `Error::INVALID` | No such pin (54 and above), or an invalid argument. |
| `Error::ACCESS` | Not a header pin (0, 1, 28 and above), or the system uses it (a driver's or a JTAG card's). |
| `Error::BUSY` | Another program has the pin open. |
| `Error::TIMED_OUT` | `wait` reached its deadline. |

`gpio::error_text(e)` gives a one-line explanation for messages.

## How it works

```
your program ── vibe_rt::gpio::Pin ── syscalls GPIO_* ── kernel GpioPin object
                                                               │
                         bcm2835_gpio driver: GPFSEL, GPSET/GPCLR, GPLEV, pulls,
                         edge detect (GPREN/GPFEN), bank-0 interrupt → count, timestamp, wake
```

- **Kernel object.** `GPIO_OPEN` creates a `GpioPin` handle (`BASIC | READ | WRITE`) for one
  pin, if it is free. The kernel records the owner; dropping the last handle releases the
  pin (edges off, mode and level kept). Handles can be duplicated or passed over a channel
  like any other, so a helper process can be handed a pin.
- **Reads and writes** go straight to the controller's registers (`GPLEV`, `GPSET`, `GPCLR`:
  no read-modify-write, so pins never disturb each other). Mode changes and edge enables are
  serialised by a lock.
- **Edges.** `watch` enables the controller's rising/falling edge detection for the pin. The
  controller's bank-0 interrupt (GPIO 0 to 27) counts each edge per pin, stamps its time and
  asserts `READABLE` on the owner's handle, which wakes any waiter. `events` reads and resets
  the count. Nothing polls.
- **Access.** No right is needed: any program can open a free header pin. The driver keeps
  every pin that a driver routed (SD card, WiFi, Bluetooth) or that the firmware set to an
  alternate function (JTAG), and only one handle owns a pin.
- **Syscalls** (`libs/abi`, `sys::GPIO_*`, 166 to 172): `GPIO_OPEN(pin)`,
  `GPIO_CONFIG(h, mode, pull)`, `GPIO_READ(h)`, `GPIO_WRITE(h, level)`, `GPIO_WATCH(h, edges)`,
  `GPIO_EVENTS(h, *GpioEvents)`, `GPIO_INFO(pin)`. Source: `kernel/src/drivers/bcm2835_gpio.rs`,
  `kernel/src/object/gpio.rs`, `kernel/src/syscall/gpio.rs`, `libs/rt/src/gpio.rs`,
  `user/gpio/src/main.rs`.

## Limits

- Plain digital input and output only. No PWM, I2C, SPI or 1-Wire yet (the pins can still be
  bit-banged from a program, within the timing a scheduled thread gets).
- Edges are counted, not queued: `events` tells how many happened and when the last one was,
  not each one's time.
- One owner per pin. To share a pin between programs, pass its handle over a channel.
- A released pin keeps driving its level. Set it back to an input (`set_input(Pull::None)`)
  before you drop it if that matters.
- Pull resistors are about 50 kΩ: fine for buttons, too weak to drive anything.

## Testing

```sh
gpio test        # on the Pi: pulls, output read-back, ownership, edges and waking (GPIO 21)
gpio test 5      # on another free pin
```

`gpio test` drives its pin, so run it only on a pin with nothing connected. The userspace
test suite (`cargo xtask test`) checks the refusals on QEMU `virt` and, on a Raspberry Pi, the
whole stack on a free pin, GPIO 21 if it can (`gpio::pins` in `user/tests/src/t_gpio.rs`).
