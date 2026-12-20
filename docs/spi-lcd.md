# A 3.5" touch screen on the header (experimental)

RustPi can use the common **"3.5inch RPi Display"** as its screen: a 480×320 panel that plugs
onto the first 26 pins of the Raspberry Pi's header, with a resistive touch screen. It is sold
as Waveshare's 3.5" (A) and under many other names. You can recognise it by the back of the
board: "3.5inch RPi Display", "480x320 Pixel", "XPT2046 Touch Controller", and a row of 74HC
chips. Linux knows it as the `waveshare35a` (or `tft35a`) overlay.

The driver is written from Linux's overlay and drivers and the chips' datasheets. It has not yet
been seen working on a board: the options below are there for boards that differ (colours,
orientation, touch calibration). Tell us what yours does. The one board tried so far (on a Pi 3)
stayed white with RustPi and with Linux's own driver (`dtoverlay=piscreen`) alike, its touch
screen working: a panel side that takes no commands, a fault of that board.

## Turning it on

1. Power the Pi off and plug the display onto the header: its socket covers pins 1 to 26, the
   end of the header away from the USB ports, and the screen lies over the Pi.
2. Add `spilcd=35a` to the line in `cmdline.txt` on the card's boot partition (the `RUSTPI`
   FAT partition: any computer can edit it):

   ```
   deftheme=dark wallpaper=rustpi bootanim data=mmc0p2 bt=on spilcd=35a
   ```

3. Boot. The desktop shows on the small screen, in landscape. Touch moves the pointer and a
   tap clicks; a press held while moving drags.

The panel is then the only screen: HDMI is not used while `spilcd=` is set (take the option out
to get HDMI back). Nothing in `config.txt` needs to change; the overlays Linux uses for this
board are not needed.

It works on the Raspberry Pi 3 and the Raspberry Pi 4 (the header is the same). On a Pi 4 that
has a JTAG adapter on GPIO 22 to 27, take the adapter off: the display uses GPIO 24 and 25.

## Options

Settings go after the model, separated by commas, with no spaces: `spilcd=35a,rotate=270,mhz=32`.

| Setting | Effect |
|---|---|
| `rotate=90` | the picture's rotation: `90` (the default) and `270` are landscape (480×320, upside down from each other), `0` and `180` portrait (320×480). |
| `mhz=16` | the bus clock in MHz (1 to 64, default 16, as on Linux). Higher is faster, until the picture breaks up: many of these boards manage 32. |
| `rgb` | red and blue are swapped on your board: this swaps them back. |
| `madctl=0x28` | the panel's own orientation byte, for a board that shows a mirror image whatever the rotation (try `0x68`, `0xa8`, `0xe8`; the rotation's touch calibration still applies). |
| `notouch` | leave the touch screen alone. |
| `touchlog` | write every touch to the log: the raw readings and the pixel they became (`dmesg`). |
| `cal=L:R:T:B` | the touch screen's raw readings at the left, right, top and bottom edges of the picture (0 to 4095 each). |
| `swapxy`, `noswapxy` | the touch screen's raw X reading follows the picture's Y (and Y the X), or not. |

### When touch points at the wrong place

With `touchlog` on, touch the screen near each edge and read the lines with `dmesg | grep touch`
in a terminal (or over SSH):

```
spilcd: touch x 3712 y 412 pressure 48 -> 452,282
```

`x` and `y` are the raw readings. If touching the left edge changes mostly `y`, the axes are
swapped (the default for landscape): left and right are then read from `y`, top and bottom from
`x`. Write the readings at the four edges into `cal=` in that order, with `swapxy` or `noswapxy`,
for example `spilcd=35a,touchlog,swapxy,cal=3900:250:300:3850`. A pair given high-to-low (here
left 3900, right 250) is fine: it means that reading falls as you move right.

## Speed

Every change on screen is sent over the bus: the driver sends only the parts that changed, 16
bits a pixel. At the default 16 MHz the whole screen takes about a fifth of a second, so a full
redraw is about 6 frames a second; the pointer, typing and small changes are much quicker.
`mhz=32` doubles that. A film's picture cannot use the hardware video planes here (they belong
to HDMI), so it moves only as fast as the bus allows.

## What the board needs from the Pi

| Pins | Use |
|---|---|
| GPIO 7–11 (SPI0) | the panel on chip select 0, the touch controller on chip select 1 |
| GPIO 24 | the panel's data/command line |
| GPIO 25 | the panel's reset |
| GPIO 17 | the touch controller's "pressed" line (an interrupt: nothing is read while the screen is not touched) |

While the display is on, these pins are the driver's: `spi` (bus 0) and `gpio` refuse them. The
header's other pins are left alone.

The log shows what happened at boot (`dmesg | grep spilcd`): the panel's settings and bus speed,
`panel started` once it is running, and a line saying why if something did not work (no SPI
controller, a bus transfer that did not finish, a touch line that stays low without a touch
controller answering).

### A white screen

The panel shows white with its backlight on and nothing written to it. `spilcd=35a,diag` tests
the wiring instead of starting the desktop: every 9 s it starts the panel with the next of eight
variants of the reset's and data/command line's polarity and the byte order (at 4 MHz, round and
round) and draws red bars, trial *n* *n* of them, logging which variant it is (`spilcd: diag`). Bars in any of them say which
one your board needs; white through all eight means the panel takes no commands. To check the
board without RustPi, boot Raspberry Pi OS with `dtoverlay=piscreen,speed=16000000,rotate=90`
in its `config.txt`: Linux's driver then shows its text console on the panel
(`fbcon=map:10` on its command line).
