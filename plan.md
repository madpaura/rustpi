# RustPi: hardware plan for the Raspberry Pi 3

What the Pi 3 Model B has that RustPi does not use yet, grouped by area, with what each gives and
a rough effort (small: about a day, medium: a few days, large: a week or more of agent work).

**Supported today (0.8.0 and after):** CPU (4 cores at 1.2 GHz, SMP), display (HVS planes, page
flips, hardware cursor, resolution switching), SD card, USB host (keyboards, mice, sticks,
hubs), wired Ethernet, WiFi (WPA2), Bluetooth LE input (keyboards, mice), hardware H.264 decode
with AAC sound, sound over HDMI and the headphone jack, hardware RNG, watchdog, GPIO, PWM, I2C,
SPI.

## Top picks

1. **CPU frequency scaling + the undervoltage warning**: small, everyday benefit.
2. **HDMI CEC**: the TV remote drives the Video app and the desktop.
3. **Camera + hardware JPEG/H.264 encode**: reuses the firmware media path built for playback.
4. **UART for programs + I2C real-time clock**: small, completes the header work.
5. **Pi 3 Model B+ support**: doubles the hardware RustPi runs on.

## Media (VideoCore firmware services over VCHIQ/MMAL, already used for playback)

| Feature | What it gives | Effort |
|---|---|---|
| Camera (CSI-2 port, Pi Camera v1/v2) | Photos and live preview; a Camera app | medium |
| Hardware H.264 encode | Screen or camera recording to MP4 at little CPU | **done** (`vcenc`) |
| Hardware JPEG decode/encode | Fast photo viewing, thumbnails, camera stills | **done**: `vibe_rt::vcodec`, JPEG wallpapers and thumbnails |
| HDMI CEC | The TV remote drives the desktop and the Video app; the TV switches input at boot | small–medium |
| Composite video out (3.5 mm jack) | Old TVs | small |

## Bluetooth and wireless

| Feature | What it gives | Effort |
|---|---|---|
| Bluetooth audio (A2DP) | Headphones and speakers (**staged**: see below) | large |
| Bluetooth classic keyboards and mice (BR/EDR HID) | Many Bluetooth keyboards are classic, not LE; shares A2DP's groundwork | medium (after A2DP phase 1) |
| Bluetooth serial (SPP) | Microcontrollers, phones | small (after A2DP phase 1) |
| WiFi hotspot (access-point mode) | The Pi as a hotspot, for setup or headless use | medium |
| WiFi power saving | Less power and heat when idle | small |

### Staged: Bluetooth audio (A2DP)

Assessed on 2026-12-10, not started. The stack is LE only (HID over GATT, LE pairing; classic
stops at inquiry scanning), and sound goes only through the firmware's audio service. The
BCM43430A1 is Bluetooth 4.1, so LE Audio is not possible; A2DP over classic Bluetooth is.

1. Classic connections (create/accept, role switch, encryption), Secure Simple Pairing (Just
   Works, link keys stored like the LE bonds), L2CAP dynamic channels with configuration.
2. SDP (find the headset's sink, answer its queries), AVDTP (discover, configure, open, start,
   media packets), an SBC encoder written from scratch (in userspace with NEON: the kernel is
   softfloat; tested against ffmpeg's SBC). Test tones first.
3. Integration: a Bluetooth output in `vibe_rt::audio` and Settings → Sound, classic pairing in
   Settings → Bluetooth, the Video app delaying pictures by the A2DP latency (150–250 ms).
4. Optional: AVRCP (headset buttons: play/pause, volume).

About 1.5–2 weeks. Caveat: on the Pi 3 Bluetooth audio stutters while 2.4 GHz WiFi is busy
(fine on Ethernet). Before starting: which headset or speaker to test with, and WiFi or
Ethernet during the tests.

## The header and buses (on top of GPIO, PWM, I2C, SPI)

| Feature | What it gives | Effort |
|---|---|---|
| UART for programs (GPIO 14/15 or the mini UART) | GPS modules, microcontrollers, serial sensors | **done** |
| HAT EEPROM (ID pins, GPIO 0/1) | Recognise a plugged-in HAT and set it up | small |
| I2C real-time clock (DS3231 and similar) | The right time without a network | **done** (`rtc`) |
| I2S/PCM audio | DAC HATs (HiFiBerry and others), I2S microphones | medium |
| 1-Wire | DS18B20 temperature sensors | small |
| DMA engine | SPI/I2C without CPU per byte, faster SD card, fast memory copies | **started**: the driver, SD card reads (writes behind `sddmawrite` until checked on a card); SPI and 50 MHz SD high speed to do |
| SPI TFT displays (ILI9341 and similar) | Small screens on the header | **started**: the 3.5" ILI9486 + XPT2046 touch board as the display (`spilcd=35a`, docs/spi-lcd.md), not yet seen on a board; SPI by DMA, other panels, HDMI alongside to do |
| I2C repeated start | Devices that refuse a stop between a write and a read | small |

## USB devices (the host controller works; these are new device classes)

| Feature | What it gives | Effort |
|---|---|---|
| USB serial (FTDI, CP210x, CH340, CDC-ACM) | Arduinos, 3D printers, serial consoles | **done** (`uart -p N`; real adapters untested) |
| USB gamepads (HID) | Games, robot control | small |
| USB touchscreens (HID digitizer) | Touch displays over USB | small–medium |
| Isochronous transfers in the DWC2 host driver | Needed by USB audio and webcams | large |
| USB audio (after isochronous) | Microphones, USB sound cards (the Pi 3 has no audio input) | medium |
| USB webcams, UVC (after isochronous) | Cameras without the CSI port | medium |

## Displays and input

| Feature | What it gives | Effort |
|---|---|---|
| Official 7" touchscreen (DSI through the firmware) and its touch controller | A Pi tablet: touch on the desktop | medium |
| Screen rotation and overscan | Portrait displays, TVs that crop the picture | small |

## Power, thermal and system

| Feature | What it gives | Effort |
|---|---|---|
| CPU frequency scaling (lower when idle) | Cooler and less power | **done** |
| Undervoltage and throttling warnings on screen | Know when the power supply is weak | **done** |
| ACT/PWR LED control | The green LED as disk activity or a heartbeat | **done** (`led`, `actled=`) |
| Shutdown button on a GPIO | A clean power-off from a button | **done** (`powerbutton=`; a real press untested) |
| USB boot and network boot | Boot without an SD card (the Pi 3 B supports both) | **done**: both booted on the bench Model B with a bootcode-only card (USB: the release image on a stick, `/data` on it; network: PC cabled to the Pi) |

## Other boards on the same chip family

| Board | What differs | Effort |
|---|---|---|
| Pi 3 Model B+ | Faster Ethernet (LAN7515), dual-band WiFi/Bluetooth (CYW43455, 5 GHz) | **written, untested**: see below |
| Pi 3 A+, Pi Zero 2 W | No Ethernet; the WiFi of the B+ (A+) or a CYW43436 (Zero 2 W) | small–medium after the B+ |

### Model B+: experimental (2026-12-10)

Written without a board, from the chips' Linux drivers; the same card image boots both models.

- Done: the B+'s device tree on the card and its WiFi/Bluetooth firmware in the image (pinned,
  `firmware/rpi`); the WiFi driver finds the chip's cores in its enumeration ROM (checked on the
  Model B: same addresses as before, WiFi joins) and boots a Cortex-R4 chip (the 43455) as well
  as the Cortex-M3 one; the Bluetooth patch and flow control by board; a LAN7800 Ethernet driver
  (`kernel/src/drivers/usb/lan78xx.rs`, framing host-tested in `vibe_usb::lan78xx`); `hwinfo`
  says `board.support experimental`; a tester's guide (`docs/rpi3-b-plus.md`).
- Untested on hardware: all of the above on a B+. Cheapest real check without a B+: a LAN7800
  USB adapter (`0424:7800`) on the Model B exercises the Ethernet driver.
- Not done: 5 GHz channel lists (the firmware's defaults, from the CLM, apply), the 43455's
  save/restore power states, PoE HAT fan, the B+'s 1.4 GHz thermal soft limit (the firmware
  handles it).

## To do

- A real press of the power button (`powerbutton=PIN`) on the board.
- The Model B+ code on a B+ (or the LAN7800 driver with a USB adapter on the Model B).
- SD card: DMA writes by default (`sddmawrite`, checked in QEMU only), 50 MHz high speed (CMD6
  status read failed with a CRC error on the test card).
- USB boot: the first try on the bench Model B stayed blank and a later one booted; the cause of the
  blank try (stick wake-up time, port, Ethernet plugged in) is not known.
