# RustPi on the Raspberry Pi 3 Model B+ (experimental)

RustPi is developed and tested on the Raspberry Pi 3 **Model B**. The **Model B+** has the same
processor (BCM2837B0) but a different wireless chip and Ethernet chip, so it has its own drivers.
Those drivers were written from the chips' Linux drivers and have **not been run on a B+ yet**.
If you have a B+, a test report helps a lot.

## What differs from the Model B, and what RustPi does about it

| Part | Model B (tested) | Model B+ (experimental) |
|---|---|---|
| Processor | BCM2837, 1.2 GHz | BCM2837B0, 1.4 GHz: the firmware reports the rate and the clock governor uses it |
| Device tree | `bcm2710-rpi-3-b.dtb` | `bcm2710-rpi-3-b-plus.dtb`: on the card; the firmware picks it by itself |
| WiFi | BCM43430 (Cortex-M3 inside, 2.4 GHz) | CYW43455 (Cortex-R4 inside, 2.4 and 5 GHz): the driver reads where the chip's cores are from the chip itself, then loads `brcmfmac43455-sdio.*` at the chip's RAM base |
| Bluetooth | BCM43430A1, patch `BCM43430A1.hcd` | the 43455's Bluetooth half, patch `BCM4345C0.hcd`, with the UART's flow control lines |
| Ethernet | LAN9514 (100 Mbit/s, driver `smsc95xx`) | LAN7515: a hub plus a LAN7800 gigabit chip (driver `lan78xx`; about 300 Mbit/s over USB 2.0) |

Everything else (display, video, sound, USB, SD card, GPIO and the buses) is the same hardware
and the same code.

The firmware files are committed under `firmware/rpi3/` with their licences (see its README).
One card image boots both boards: `cargo xtask rpi3-image` (or the release download).

## Testing a B+

1. Write the card image as for a Model B (`cargo xtask rpi3-flash /dev/sdX`, or Raspberry Pi
   Imager with `rustpi-rpi3b.img.gz`). Plug in a keyboard, a mouse, an HDMI display and an
   Ethernet cable.
2. Boot. Open **Terminal** from the launcher and run:

   ```sh
   hwinfo
   dmesg -g wifi
   dmesg -g eth
   dmesg -g bt
   dmesg -w
   ```

   `hwinfo` should say `board.support  experimental`; `dmesg -w` lists every warning and error.
3. Try each part:
   - **Ethernet**: `ifconfig` shows `eth0` with an address; `ping -c 3 1.1.1.1`.
   - **WiFi**: Settings → WiFi, join a 2.4 GHz network, then a 5 GHz one.
   - **Bluetooth**: Settings → Bluetooth, pair a Bluetooth LE keyboard or mouse.
   - **Speed**: `bench net --peer HOST:5201` against `cargo xtask bench-peer` on a computer.

## Sending a report

The kernel log holds what is needed. Any of these works:

- **Over SSH**, once any network works: Settings → Remote Login, turn it on and add your public
  key, then from your computer:
  `ssh vibe@ADDRESS 'hwinfo; dmesg' > rustpi-b-plus.txt`
- **Over a serial adapter** (3.3 V, GPIO 14 = TXD, GPIO 15 = RXD, GND; 115200 8N1): change
  `bt=on` to `bt=off` in the card's `cmdline.txt` (Bluetooth uses that UART otherwise), boot, and
  save the console output.
- **Photos** of the terminal running the commands above, when nothing else works.

Please include the board's revision line from `hwinfo` (`board.revision_code`) and what you
tried. Lines that start with `wifi: cores:` and `wifi: ... CPU, RAM` show what the driver found
inside the wireless chip, which is the first thing to look at when WiFi fails.

## Without a B+

- **Ethernet**: a USB adapter with a LAN7800 chip (often sold as "USB 3.0 gigabit Ethernet",
  check for `0424:7800`) uses the same driver on a Model B: plug it in and look for
  `eth: LAN78xx` in `dmesg`. It is `eth1` there: the Model B's own Ethernet stays `eth0` and
  carries the network, since it was there first.
- **The Raspberry Pi 3 A+** has the B+'s wireless chip and no Ethernet; the **Pi Zero 2 W** has
  a CYW43436, a relative of the Model B's chip that may need its own firmware files. Neither is
  tested; `hwinfo` reports both as experimental.
