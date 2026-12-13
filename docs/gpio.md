# GPIO, PWM, I2C and SPI on RustPi: a programmer's guide

RustPi lets programs use the Raspberry Pi 3's 40-pin header: read buttons and sensors, drive
LEDs and relays, wait for edges without polling, make exact PWM waveforms, and talk to I2C and
SPI devices. This guide covers the wiring, the commands (`gpio`, `pwm`, `i2c`, `spi`), the Rust
libraries (`vibe_rt::gpio`, `pwm`, `i2c`, `spi`), how to build and run your own program on the
Pi, and how it all works underneath.

- [The header and pin numbers](#the-header-and-pin-numbers)
- [Electrical rules](#electrical-rules)
- [Try it from the shell](#try-it-from-the-shell)
- [The Rust library](#the-rust-library-vibe_rtgpio)
- [Examples](#examples)
- [PWM](#pwm)
- [I2C](#i2c)
- [SPI](#spi)
- [UART](#uart) (and [USB serial adapters](#usb-serial-adapters))
- [The board's LEDs](#the-boards-leds), [a power button](#a-power-button)
- [A real-time clock](#a-real-time-clock)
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
     GPIO 2 / I2C SDA   (3) (4)  5V
     GPIO 3 / I2C SCL   (5) (6)  GND
                GPIO 4  (7) (8)  GPIO 14 / TXD       [system]
                   GND  (9) (10) GPIO 15 / RXD       [system]
               GPIO 17 (11) (12) GPIO 18 / PWM 0
               GPIO 27 (13) (14) GND
               GPIO 22 (15) (16) GPIO 23
                   3V3 (17) (18) GPIO 24
   GPIO 10 / SPI MOSI  (19) (20) GND
    GPIO 9 / SPI MISO  (21) (22) GPIO 25
   GPIO 11 / SPI SCLK  (23) (24) GPIO 8 / SPI CE0
                   GND (25) (26) GPIO 7 / SPI CE1
        GPIO 0 / ID_SD (27) (28) GPIO 1 / ID_SC  [not available]
                GPIO 5 (29) (30) GND
                GPIO 6 (31) (32) GPIO 12
               GPIO 13 (33) (34) GND
       GPIO 19 / PWM 1 (35) (36) GPIO 16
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

Everything else is free, first come first served: one program owns a pin at a time. Opening
the I2C bus, the SPI bus or a PWM channel takes its pins too (below); they are free again when
the bus or channel is closed.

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

## PWM

Two hardware PWM channels: **channel 0 on GPIO 18** (header pin 12) and **channel 1 on GPIO 19**
(pin 35). The waveform comes from the PWM controller, not the CPU, so it is exact and does not
jitter, in steps of 104 ns (a 9.6 MHz clock), from 208 ns periods (4.8 MHz) to 400 s.

```sh
pwm set 0 1000 25          # 1 kHz, high 25 % of the time: a dimmed LED on GPIO 18
pwm set 1 25000 60 -t 10   # 25 kHz at 60 % for 10 s: a 4-pin PC fan's speed
pwm servo 0 1500           # a hobby servo centred (50 Hz, 1.5 ms pulse)
pwm test                   # checks the duty cycle on GPIO 18, nothing connected
```

A channel runs while its owner runs: closing it stops it, so `pwm set` keeps running until
Ctrl-C (or `-t SECONDS`). In a program:

```rust
use vibe_rt::pwm::Pwm;

let led = Pwm::open(0)?;            // channel 0, GPIO 18, stopped
led.set_frequency(1000, 25)?;       // 1 kHz, 25 % duty
led.set(1_000_000, 250_000)?;       // the same in nanoseconds: period, high time
let servo = Pwm::open(1)?;
servo.set_servo_us(1200)?;          // 50 Hz, 1.2 ms
led.stop()?;                        // the pin low
```

| | |
|---|---|
| `Pwm::open(ch)` | Channel 0 or 1, stopped. |
| `set(period_ns, duty_ns)` | High for `duty_ns` of every `period_ns`. |
| `set_frequency(hz, duty_percent)` | The same from a frequency and a percentage. |
| `set_servo_us(us)` | A servo's 50 Hz pulse, about 1000 to 2000 µs. |
| `stop()` | Off, the pin low. Dropping the `Pwm` does the same and frees the pin. |
| `pin()`, `channel()` | |

**The headphone jack.** On the Pi 3 the same PWM hardware makes the sound on the 3.5 mm jack.
RustPi keeps them apart: `Pwm::open` fails with `BUSY` while a program plays sound (the Video
app), and sound cannot start while a channel is open. Sound over HDMI is affected the same
way, since the system cannot tell which output a program will use.

An LED on a PWM pin needs its resistor as always. A servo or a fan takes its power from 5 V
and only its signal wire from the PWM pin (and a common GND).

## I2C

The header's I2C bus (bus 1): **SDA on GPIO 2** (header pin 3), **SCL on GPIO 3** (pin 5). The
Pi has 1.8 kΩ pull-up resistors on both lines, so a device connects with four wires: 3V3, GND,
SDA, SCL. Use 3.3 V devices (or a level shifter).

```sh
i2c scan                   # which addresses answer, as a map
i2c get 0x76 0xd0          # register 0xd0 of the device at 0x76 (a BME280 answers 0x60)
i2c get 0x76 0xf7 8        # 8 registers from 0xf7 on
i2c set 0x76 0xf4 0x27     # write a register
i2c read 0x48 2            # raw bytes
i2c write 0x3c 0x00 0xaf   # raw bytes (an SSD1306 display: command 0xaf, display on)
i2c -s 400000 scan         # at 400 kHz (fast mode); the default is 100 kHz
```

Numbers are hex with `0x`, or decimal. Exit status 1 means no device answered. In a program:

```rust
use vibe_rt::error::Error;
use vibe_rt::i2c::I2c;

let bus = I2c::open()?;                       // 100 kHz
bus.set_speed(400_000)?;
if bus.probe(0x76)? {
    let id = bus.read_reg(0x76, 0xd0)?;       // write the register number, read one byte
    bus.write_reg(0x76, 0xf4, 0x27)?;
    let mut raw = [0u8; 8];
    bus.read_regs(0x76, 0xf7, &mut raw)?;     // 8 registers from 0xf7 on
}
match bus.read(0x50, &mut [0u8; 4]) {
    Err(Error::NOT_FOUND) => { /* nothing at 0x50 */ }
    other => { other?; }
}
```

| | |
|---|---|
| `I2c::open()` | Bus 1 at 100 kHz. |
| `set_speed(hz)` | 10 kHz to 1 MHz (100 000 standard, 400 000 fast). |
| `write(addr, bytes)`, `read(addr, buf)` | Raw transfers to a 7-bit address. |
| `write_read(addr, write, read)` | A write, then a read. |
| `read_reg`, `read_regs`, `write_reg` | Devices with 8-bit register numbers (most sensors). |
| `probe(addr)`, `scan()` | Who answers. |

A transfer nobody acknowledges fails with `NOT_FOUND`; a device that holds the clock low too
long, with `TIMED_OUT`. Transfers are up to 4096 bytes each way.

**No repeated start.** `write_read` sends a stop between the write and the read: the Pi's I2C
controller has no repeated start of its own. Almost every sensor accepts that; a few devices
want a repeated start (some fuel gauges, some EEPROMs on multi-master buses) and need it done
another way.

## SPI

SPI0: **SCLK GPIO 11** (pin 23), **MOSI GPIO 10** (pin 19), **MISO GPIO 9** (pin 21), and two
chip selects, **CE0 GPIO 8** (pin 24) and **CE1 GPIO 7** (pin 26), so two devices can share the
bus. Every transfer is full duplex: as many bytes come in on MISO as go out on MOSI, with the
chosen chip select active from the first byte to the last.

```sh
spi xfer 0x01 0x80 0x00              # 3 bytes to the device on CE0, prints the 3 that came back
spi -s 500000 -m 0 -c 1 xfer 0x9f 0 0 0   # 500 kHz, mode 0, CE1: a flash chip's JEDEC id
spi test                             # timing, and with a wire from MOSI to MISO: the data
```

Defaults: 1 MHz, mode 0, CE0. In a program:

```rust
use vibe_rt::spi::{Mode, Spi};

let spi = Spi::open()?;
let hz = spi.configure(1_000_000, Mode::Mode0)?;   // returns the clock you really get
// An MCP3008 ADC on CE0: read channel 0 (10 bits).
let mut rx = [0u8; 3];
spi.transfer(0, &[0x01, 0x80, 0x00], &mut rx)?;
let value = ((rx[1] as u16 & 0x03) << 8) | rx[2] as u16;
spi.write(1, &[0xae])?;                            // to CE1, ignoring what comes back
let data = spi.read(1, 16)?;                       // 16 bytes in, zeros out
```

| | |
|---|---|
| `Spi::open()` | SPI0, mode 0, 1 MHz. |
| `configure(hz, mode)` | 4 kHz to 32 MHz (rounded down to what the divider gives; returns it), modes 0 to 3 (clock polarity and phase: check your device's datasheet). |
| `configure_cs(hz, mode, cs_high)` | The same with active-high chip selects. |
| `transfer(cs, tx, rx)` | Full duplex on chip select 0 or 1, `tx` and `rx` the same length. |
| `write(cs, tx)`, `read(cs, len)` | One direction (the other sends zeros or is dropped). |

Transfers are up to 4096 bytes. Long ones at high speeds have short gaps between bytes while
the FIFO is refilled; SPI devices do not mind.

**The core clock.** I2C and SPI clocks are divided from the Pi's core clock, which the Pi 3
runs at up to 400 MHz. RustPi asks the firmware for the measured rate before each transfer, so
the speed you set is the speed on the wire.

## UART

A serial port on the header: **TXD on GPIO 14** (header pin 8), **RXD on GPIO 15** (pin 10),
8 data bits, no parity, 1 stop bit, 300 to 1 000 000 baud, 3.3 V levels. Cross the wires: the
Pi's TXD to the device's RX, RXD to its TX, plus GND. A 5 V device needs a level shifter, an
RS-232 port a converter (MAX3232).

```sh
uart -b 9600 listen          # print what a GPS module sends, until Ctrl-C
uart send hello              # "hello" and a newline at 115200
uart test                    # the baud rate checked by timing; with TXD wired to RXD, the data
```

```rust
use vibe_rt::uart::Uart;
use vibe_rt::time::{Duration, Instant};

let mut port = Uart::open(115_200)?;
port.write_all(b"AT\r\n")?;
let mut buf = [0u8; 64];
let n = port.read(&mut buf, Some(Instant::after(Duration::from_secs(1))))?;  // TIMED_OUT if silent
port.set_baud(9600)?;
port.flush()?;                // wait until everything queued has gone out
```

| | |
|---|---|
| `Uart::open(baud)` | The port at `baud`, 8N1. |
| `read(buf, deadline)`, `try_read(buf)` | Received bytes (a 4 KiB queue fills while you are busy). |
| `write_all(data)`, `flush()` | Sending (a 4 KiB queue; `flush` waits until it is on the wire). |
| `set_baud(baud)`, `baud()` | The rate the divider gives, within a few percent. |

The port is the Pi's **mini UART**. Its baud rate is divided from the core clock, which the Pi 3
changes with the CPU's speed, so **while a port is open the CPU stays at full speed** (1.2 GHz)
and the rate holds. The full UART belongs to Bluetooth, which is on by default; with Bluetooth
off (`bt=off`) GPIO 14/15 carry the serial console instead and the port refuses to open
(`ACCESS`).

### The Raspberry Pi 4's extra buses (experimental)

The Pi 4 has more controllers on the same header pins, opened by number (each takes its pins
while open; pins are shared between them, so I2C3, UART3 and SPI4 cannot be open at once). They
work on QEMU; they have not yet been tried on a board.

| Bus | Pins (BCM GPIO) | Shell | Library |
|---|---|---|---|
| UART2 / 3 / 4 / 5 | TXD/RXD 0/1, 4/5, 8/9, 12/13 | `uart -u 2 send hello` | `Uart::open_header(2, 115_200)` |
| I2C3 / 4 / 5 / 6 | SDA/SCL 4/5, 8/9, 12/13, 22/23 (internal pull-ups on) | `i2c -b 3 scan` | `I2c::open_bus(3)` |
| SPI3 / 4 / 5 / 6 | MISO/MOSI/SCLK 1-3, 5-7, 13-15, 19-21; CE0/CE1 0/24, 4/25, 12/26, 18/27 | `spi -b 6 test` | `Spi::open_bus(6)` |

The extra SPIs' chip selects are ordinary GPIO outputs the kernel drives around each transfer
(as Linux does on the Pi 4). The PL011 UARTs run from a fixed 48 MHz clock, so unlike the mini
UART they do not hold the CPU at full speed. A loopback test needs one wire: GPIO 0 to GPIO 1
(header pins 27 and 28) for `uart -u 2 test`, GPIO 20 to GPIO 19 (pins 38 and 35) for
`spi -b 6 test`.

### USB serial adapters

A USB serial cable or board is a serial port too, with the same commands and library: **port
1** is the first one plugged in, **2** the next, and so on (`hwinfo` lists them as
`serial.usb1`...). Supported: FTDI cables (FT232R, FT2232, FT232H, FT-X), Silicon Labs CP210x,
WCH CH340/CH341, and CDC-ACM boards (Arduino Uno/Leonardo/Mega, Raspberry Pi Pico, most
microcontroller boards). No wiring to the header, no level shifter: the adapter does that.

```sh
uart -p 1 -b 9600 listen     # an Arduino's Serial.println at 9600
uart -p 1 send hello
```

```rust
let port = Uart::open_port(1, 115_200)?;    // NOT_FOUND: no adapter with that number
```

Opening a CDC-ACM board raises DTR, which resets an Arduino Uno: wait about two seconds before
expecting its first line. An adapter unplugged while open makes every call fail with
`PEER_CLOSED`. Rates: FTDI and CH340 give the closest their dividers can (within 3 % up to
460800 baud), CP210x and CDC-ACM the rate asked.

## A real-time clock

The Pi has no clock that runs without power: at boot the time comes from the network (`ntp`).
A **DS3231** (or DS1307) module on the I2C pins keeps it instead: VCC to 3V3 (pin 1), GND, SDA
to pin 3, SCL to pin 5.

```sh
rtc          # the chip's time and the system's
rtc set      # writes the system's time into the chip
```

At boot `init` runs `rtc --boot` before the network comes up: if a chip at address 0x68 holds a
valid time, the system clock is set from it at once. `ntp` then keeps correcting it from the
network and writes each correction back into the chip. The I2C bus is free for your programs
again as soon as `rtc` has read the time. `rtc=off` on the kernel command line skips it.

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

## The board's LEDs

The green **ACT** LED shows disk activity by default and the red **PWR** LED stays as the
firmware set it. Change them from the shell or a program (until the next boot), or for every
boot with `actled=` / `pwrled=` in the card's `cmdline.txt`:

```sh
led                     # both, and their modes
led act heartbeat       # off | on | disk | heartbeat | keep
led pwr off
```

```rust
vibe_rt::led::set(vibe_rt::led::ACT, vibe_rt::led::MODE_HEARTBEAT)?;
```

## A power button

A push button between a header pin and ground powers RustPi off cleanly (as `poweroff`: `/data`
is written out first) when `powerbutton=PIN` is on the kernel command line (the card's
`cmdline.txt`). Hold it for a tenth of a second. GPIO 3 (pin 5, ground next to it on pin 6) is
the usual choice: a halted Pi 3 also starts again when GPIO 3 is pulled low, so one button turns
it off and on. While it is the power button, that pin is not available to programs: GPIO 3 is
I2C's SDA, so no I2C (nor the clock chip) then. A button to 3.3 V instead: `powerbutton=PIN,high`.

## Errors

Calls return `vibe_rt::Result`. The errors you can see:

| Error | When |
|---|---|
| `Error::UNSUPPORTED` | No GPIO controller (not a Raspberry Pi), or `watch` where the interrupt is not available (QEMU). |
| `Error::NOT_FOUND` | I2C: nothing acknowledged (no device at that address, or it refused a byte). |
| `Error::INVALID` | No such pin (54 and above), or an invalid argument. |
| `Error::ACCESS` | Not a header pin (0, 1, 28 and above), or the system uses it (a driver's or a JTAG card's). |
| `Error::BUSY` | Another program has the pin, bus or channel; a bus holds one of the pins; PWM while sound plays. |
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
- **Buses.** `I2C_OPEN`, `SPI_OPEN` and `PWM_OPEN` (syscalls 173 to 180) give a handle that holds
  the bus's pins (switched to the controller's function; a GPIO handle on one of them makes the
  open `BUSY`, and the other way round). I2C and SPI transfers are interrupt-driven: the
  controller's interrupt feeds and drains its FIFO while the caller sleeps, bounded by a
  timeout. PWM programs the controller and its clock (the 19.2 MHz crystal halved) and needs no
  CPU after that. Drivers: `kernel/src/drivers/bcm2835_i2c.rs`, `bcm2835_spi.rs`,
  `bcm2835_pwm.rs`; objects `kernel/src/object/bus.rs`; libraries `libs/rt/src/i2c.rs`,
  `spi.rs`, `pwm.rs`; commands `user/i2c`, `user/spi`, `user/pwm`.
- **Syscalls** (`libs/abi`, `sys::GPIO_*`, 166 to 172): `GPIO_OPEN(pin)`,
  `GPIO_CONFIG(h, mode, pull)`, `GPIO_READ(h)`, `GPIO_WRITE(h, level)`, `GPIO_WATCH(h, edges)`,
  `GPIO_EVENTS(h, *GpioEvents)`, `GPIO_INFO(pin)`. Source: `kernel/src/drivers/bcm2835_gpio.rs`,
  `kernel/src/object/gpio.rs`, `kernel/src/syscall/gpio.rs`, `libs/rt/src/gpio.rs`,
  `user/gpio/src/main.rs`.

## Limits

- One I2C bus (bus 1, 7-bit addresses, no repeated start), one SPI bus (SPI0, up to 4096 bytes a
  transfer, no DMA), two PWM channels on fixed pins (18 and 19), one UART (the mini UART: no
  parity or hardware flow control). No 1-Wire yet.
- PWM and the headphone jack's sound exclude each other (they share the hardware).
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
pwm test         # 25/50/75/0/100 % duty, measured by sampling GPIO 18 (nothing connected)
i2c scan         # with nothing connected: no device answers (exit 1)
uart test        # the baud rate from the time 1000 bytes take; with TXD wired to RXD, the data
rtc              # with no chip connected: "no clock chip at 0x68" (exit 1)
spi test         # a 4 KiB transfer's time against the clock; with MOSI wired to MISO, the data
```

`gpio test` drives its pin, so run it only on a pin with nothing connected. The userspace
test suite (`cargo xtask test`) checks the refusals on QEMU `virt` and, on a Raspberry Pi, the
whole stack on a free pin, GPIO 21 if it can (`gpio::pins` in `user/tests/src/t_gpio.rs`).
