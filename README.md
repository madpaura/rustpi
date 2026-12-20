# RustPi

**vibeOS on the Raspberry Pi 3 and 4**: an operating system for the Raspberry Pi, written from scratch in Rust.

![The RustPi desktop on a Raspberry Pi 3 Model B](docs/media/rustpi-desktop.png)

RustPi is a port of [vibeOS](https://github.com/DimitriFourny/vibeOS) (upstream, MIT) to real
hardware: a Raspberry Pi 3 Model B (BCM2837, four Cortex-A53 cores, 1 GiB). It boots from its
own SD card (or over the network) to a full desktop with WiFi, Bluetooth, USB, SSH and
hardware-decoded 1080p video, and gives your programs the 40-pin header: GPIO, PWM, I2C, SPI and UART.
Like vibeOS, it uses no third-party code (the Pi's own closed firmware files aside). The port was
written by **Claude Opus 5.5** in Claude Code, directed and tested on the bench Pi by Vishwa.

The **Raspberry Pi 4 Model B** (BCM2711, four Cortex-A72 cores) runs the same desktop, with its
own drivers for PCIe USB, gigabit Ethernet, the newer WiFi/Bluetooth chip and display hardware, and
hardware **H.265** (HEVC) decoding up to 4K60: see [On the Raspberry Pi 4](#on-the-raspberry-pi-4).

A further board family is being added: the **Banana Pi BPI-M5 and BPI-M2 Pro** (Amlogic S905X3,
four Cortex-A55 cores) boot from their own SD card to the same desktop, with a USB keyboard and
mouse, wired Ethernet and persistent storage: see [On the Banana Pi](#on-the-banana-pi).

- [Videos](#videos)
- [On the Pi](#on-the-pi): boot times, performance, hardware support
- [On the Raspberry Pi 4](#on-the-raspberry-pi-4): boot, H.265 decoding, hardware support
- [On the Banana Pi](#on-the-banana-pi): the BPI-M5 and BPI-M2 Pro, what works so far
- [Getting started](#getting-started): install from the release image, or build from source
- [Development](#development): QEMU, the JTAG loop, tests
- [Bluetooth audio, remote desktop, 4K](#bluetooth-audio-remote-desktop-4k): headphones, speakers, RDP, 4K and a second screen
- [GPIO, PWM, I2C, SPI, UART, LEDs](docs/gpio.md): the header from the shell and from your own programs
- [A 3.5" touch screen on the header](docs/spi-lcd.md) (experimental)
- [Booting from the network or a USB stick](docs/rpi3-boot.md)
- [The port in numbers](#the-port-in-numbers)
- [Releases](#releases)

## Videos

| [![Trailer (2:30)](docs/media/rustpi-video-trailer.jpg)](https://youtu.be/5s2JxWBVrAY) | [![Full demo (11:41)](docs/media/rustpi-video-demo.jpg)](https://youtu.be/K5FAeUllJmw) |
|---|---|
| **[Trailer](https://youtu.be/5s2JxWBVrAY)** (2:30): from first boot to HD video | **[Full demo](https://youtu.be/K5FAeUllJmw)** (11:41): every feature, in chapters |

Also as a [one-minute Short](https://youtube.com/shorts/V4m-hCZXhvA). Video clips in the demos:
Big Buck Bunny and Sintel, © Blender Foundation (CC BY 3.0).

<p align="center">
  <img src="docs/media/rustpi-boot.gif" alt="The RustPi boot animation: the cog, the raspberry, the wordmark" width="480">
</p>

## On the Pi

### Boot

Measured on the bench Pi 3B booted from its card (kernel entry = 0; RustPi 0.9.0, the WiFi row 0.7.1):

| Milestone | Time |
|---|---|
| All four CPUs online | 0.09 s |
| Kernel ready, first program running | 0.98 s |
| Desktop on screen | **1.8 s** (2.6 s in 0.7.1; 5.8 s with a 4K PNG photo as wallpaper, 1.8 s more for a 12 MP JPEG) |
| WiFi joined (saved network), address by DHCP | 5.3 s, 6.5 s |

### Performance

Measured with `bench` (release build, RustPi 0.9.0, Raspberry Pi 3 Model B Rev 1.2; the disk and
network rows on 0.7.1: disk numbers depend mostly on the card or stick). Run it yourself: `bench` in
a terminal, or the Benchmark app.

| Area | Measurement | Result |
|---|---|---|
| CPU | SHA-256, 1 core / 4 cores together | 38.4 MB/s / 155 MB/s (4.04× scaling) |
| CPU | inflate (gzip decompression), 1 core | 72.7 MB/s |
| CPU | sort 1M u32 keys, 1 core | 9.08 Mkeys/s |
| Memory | read / fill / copy 64 MiB, 1 core | 1.96 / 1.52 / 0.90 GB/s |
| Memory | load latency L1 / L2 / RAM | 5.83 / 17.5 / 193 ns |
| System | null system call | 216 ns |
| System | channel round trip, across CPUs | 8.57 µs |
| System | thread start + join / process start + exit + wait | 28 µs / 0.07 ms |
| Disk | sequential read / write + sync (USB 2.0 stick as `/data`) | 30.6 / 6.78 MB/s |
| Disk | create 1000 files of 1 KiB | 16,573 files/s |
| Network | TCP loopback | 62.5 MB/s, 10,012 connections/s |
| Network | TCP over WiFi to a PC: download / upload | 28.0 / 17.9 Mbit/s |
| Crypto | ChaCha20-Poly1305 (TLS, SSH) / AES-128-GCM | 73.5 / 18.4 MB/s |
| Crypto | X25519 / Ed25519 sign / Ed25519 verify | 1916 / 1675 / 1554 ops/s |
| Graphics | window blend, full frame: scalar / NEON | 61.3 / 117 Mpx/s |
| Graphics | translucent fill, full frame: scalar / NEON | 99.5 / 221 Mpx/s |
| Video | H.264 decode on the VideoCore | two 1080p videos at once, zero copies |
| Video | H.264 / JPEG encode on the VideoCore | 60 frames of 640×360 in 2.3 s / 1280×720 in 0.2 s |
| Pictures | JPEG decode on the VideoCore | 1280×720 in 97 ms; a 12 MP photo as the wallpaper in 1.8 s |
| Power | ARM clock idle / busy (on demand) | 600 MHz / 1.2 GHz, back up as soon as a CPU has work |
| Disk | SD card reads by DMA vs by the CPU | +12 % sequential, +15 % random, the CPU asleep meanwhile |

### Hardware support

Every driver below was written for this port, in Rust:

| Area | Support |
|---|---|
| CPU | 4 × Cortex-A53, clock on demand (600 MHz idle, 1.2 GHz busy), spin-table SMP, BCM2836 interrupt controllers, watchdog reset and power-off, an under-voltage and throttling warning on the panel |
| Display | HVS hardware planes with page flips and a hardware cursor, HDMI modes from EDID (switched live up to 1920×1080), UI scale 100–200 % |
| Video and sound | VCHIQ and MMAL: H.264 decoded by the VideoCore and shown on video planes (zero copy, several videos at once); H.264 and JPEG encoded and JPEG decoded by the VideoCore (JPEG wallpapers); AAC decoded in Rust; sound to HDMI or the headphone jack |
| USB | DWC2 host controller with split transactions through the LAN9514 hub: keyboards, mice (HID), USB sticks (mass storage), serial adapters (FTDI, CP210x, CH340/CH341, CDC-ACM) |
| Wired network | the on-board LAN9514 Ethernet (the B+'s LAN7515 or a LAN7800 USB adapter: experimental); network boot |
| WiFi | the on-board BCM43430 over SDIO: scan, WPA2 join, the saved network rejoined at boot, interrupt driven |
| Bluetooth | the BCM43430A1 over the PL011 UART: Bluetooth LE keyboards and mice (HID over GATT), pairing, reconnect; headphones and speakers (A2DP: the Pi 4's code, not yet tried on a Pi 3) |
| Storage | SD card (SDHOST), read by DMA at 25 MHz: the persistent `/data` volume on the card's second partition, sized to the card at first boot; or boot from a USB stick, `/data` on it |
| Header | GPIO 2–27 with edge interrupts, PWM 0/1, I2C bus 1, SPI0, the mini UART: commands and Rust libraries for each ([docs/gpio.md](docs/gpio.md)); a 3.5" 480×320 SPI touch screen as the display (`spilcd=35a`, experimental: [docs/spi-lcd.md](docs/spi-lcd.md)) |
| LEDs and power | ACT and PWR LEDs (off, on, disk activity, heartbeat), a power button on any header pin |
| Clock and entropy | NTP, a DS3231/DS1307 clock chip on I2C if fitted, hardware random number generator |
| Tools | `hwinfo`, `wifi`, `bt`, `dmesg`, `htop`, `bench`, plus everything vibeOS has: shell, TLS 1.3 `curl`/`wget`, editor, files, system monitor, SSH server, ... |

![A tour: System Monitor, htop, a download, Files and the theme switch](docs/media/rustpi-desktop-tour.gif)

## On the Raspberry Pi 4

New in 0.10.0. Everything below was seen on a bench **Raspberry Pi 4 Model B** (4 GB, revision
1.5), booted over the network with `/data` on a USB stick, and from the release card image. A
Pi 4 boots the card with its boot EEPROM's default order (SD card first); one set to try the
network first (`BOOT_ORDER=0xf12`, for network boot) waits for the network before it falls
back to the card. The port's notes, with what the board showed:
[docs/rpi4-port.md](docs/rpi4-port.md); the network-boot loop: [docs/rpi4-netboot.md](docs/rpi4-netboot.md).

### Boot

Measured on the bench Pi 4 (release card image from the SD card, kernel entry = 0):

| Milestone | Time |
|---|---|
| All four CPUs online | 0.14 s |
| USB keyboard and mouse (VL805 over PCIe) | 0.88 s |
| `/data` mounted (the SD card's data partition) | 1.01 s |
| Desktop on screen | **1.7 s** (2.0 s booted over the network) |
| Ethernet link, address by DHCP | 3.4 s, 6.7 s |

### Performance

Measured with `bench` (release build, RustPi 0.10.0, Raspberry Pi 4 Model B Rev 1.5, 4 GB; `/data`
on a USB 2.0 stick, the network over WiFi, as in the Pi 3's table). The Pi 3's numbers in brackets.

| Area | Measurement | Result |
|---|---|---|
| CPU | SHA-256, 1 core / 4 cores together | 67.7 / 273 MB/s, 4.03× scaling (38.4 / 155) |
| CPU | inflate (gzip decompression), 1 core | 133 MB/s (72.7) |
| CPU | sort 1M u32 keys, 1 core | 15.0 Mkeys/s (9.08) |
| Memory | read / fill / copy 64 MiB, 1 core | 3.97 / 3.16 / 2.24 GB/s (1.96 / 1.52 / 0.90) |
| Memory | load latency L1 / L2 / RAM | 8.67 / 19.5 / 170 ns (5.83 / 17.5 / 193) |
| System | null system call | 316 ns (216) |
| System | channel round trip, across CPUs | 11.0 µs (8.57) |
| System | thread start + join / process start + exit + wait | 24.9 µs / 0.05 ms (28 µs / 0.07 ms) |
| Disk | sequential read / write + sync (USB 2.0 stick as `/data`) | 32.6 / 7.33 MB/s (30.6 / 6.78) |
| Disk | create 1000 files of 1 KiB | 30,258 files/s (16,573) |
| Network | TCP loopback | 154 MB/s, 16,614 connections/s (62.5 MB/s, 10,012) |
| Network | TCP over WiFi to a PC: download / upload | 42.3 / 23.6 Mbit/s (28.0 / 17.9) |
| Crypto | ChaCha20-Poly1305 (TLS, SSH) / AES-128-GCM | 110 / 32.4 MB/s (73.5 / 18.4) |
| Crypto | X25519 / Ed25519 sign / Ed25519 verify | 3270 / 2819 / 2611 ops/s (1916 / 1675 / 1554) |
| Graphics | window blend, full frame: scalar / NEON | 138 / 266 Mpx/s (61.3 / 117) |
| Graphics | translucent fill, full frame: scalar / NEON | 191 / 349 Mpx/s (99.5 / 221) |
| Video | H.265 on the HEVC block, 1080p / 4K | 3.3 / 13.8 ms a picture (below) |
| Power | ARM clock idle / busy (on demand) | 600 MHz / 1.5 GHz |

System calls and channel round trips are slower than on the Pi 3 despite the faster core; why is
not known yet.

### H.265

The BCM2711 has a separate H.265 decoder block, which the firmware does not offer: RustPi drives
it itself. A new bitstream parser (`libs/hevc`, from the H.265 specification) reads what the
block needs; the kernel checks every command list sent to the block and supplies every memory
address; the pictures go straight onto the display's video planes. Every frame of the test
streams (Main and Main 10, B-frames, wavefronts, weighted prediction, scaling lists, 1080p, 4K) is
identical to ffmpeg's decode.

| Picture | The block alone |
|---|---|
| 1920×1080 (the Sintel trailer, x265) | 3.3 ms (306 pictures/s) |
| 3840×2160 | 13.8 ms (76 pictures/s) |

The Video app plays H.265 MP4 files: two 1080p videos at once, or 4K60 fullscreen (each
picture's size within what the display can scale: a 4K picture in a small window is drawn by the
compositor and is not smooth). The block is shared: every program may use it, a picture at a time.

### Hardware support

| Area | Support |
|---|---|
| CPU | 4 × Cortex-A72, clock on demand (600 MHz idle, 1.5 GHz busy), GIC-400, watchdog reset |
| Display | HVS5: page flips, hardware cursor, video planes (several at once, within the display's per-line budget), modes from EDID switched live, the screen on either HDMI port; 2560×1440 and 3840×2160 modes (4K60 on HDMI 0, 4K30 on HDMI 1; seen on a 4K monitor, video playback in a 4K mode not yet right, below); experimental (tested on QEMU, not yet on a board): a second monitor on HDMI 1, the desktop extended across both screens or mirrored (Settings → Display → Screens) |
| Video and sound | H.265 Main/Main 10 on the HEVC block (above); H.264 decode, H.264/JPEG encode and JPEG decode by the VideoCore; sound to the HDMI port with the screen, to Bluetooth headphones and speakers, or to a remote desktop client |
| USB | the BCM2711's PCIe root complex and the VL805's xHCI: keyboards, mice, hubs, card readers, USB sticks and disks (FAT32/exFAT under `/media`, below), serial adapters; USB 3 devices at SuperSpeed on the blue ports (SuperSpeed hubs: experimental) |
| Wired network | GENET v5 with the BCM54213PE PHY; network boot |
| WiFi | the CYW43455 over SDIO: scan, WPA2 join, the saved network rejoined at boot |
| Bluetooth | the CYW43455 over the PL011 UART: LE keyboards and mice, pairing; classic Bluetooth with Secure Simple Pairing: headphones and speakers (A2DP, SBC) |
| Storage | SD card (EMMC2, ADMA2); a USB stick as `/data` |
| Header | GPIO with the BCM2711's pull registers, PWM, I2C, SPI, the mini UART; ACT/PWR LEDs; hardware random numbers (RNG200); experimental (tested on QEMU, not yet on a board): UART2–5, I2C3–6, SPI3–6 |
| Not yet | video planes on the second screen, 8 GB boards (no change needed, not yet tried), the camera, the headphone jack (not checked), writes to the SD card's data partition (not yet checked on the board) |

## USB disks

New in 0.10.0, on every board: a USB stick, disk or card reader formatted by another computer is
mounted as soon as it is plugged in, at `/media/<its label>`. FAT32 (and FAT12/16) and exFAT are
read and written by a new filesystem library (`libs/fat`, checked against Linux's `fsck` after
every kind of change); NTFS and Linux filesystems are left alone, and nothing is ever formatted
without asking. The Files app lists each disk in its sidebar and shows **Eject** (write
everything out, then "can be removed safely") and **Format…** (FAT32 or exFAT, with a name);
the shell has `eject` and `format`, and `df` lists the disks. A disk that also holds `/data` (the
card image on a stick) cannot be ejected while RustPi runs. Seen on the Pi 4 with USB 2 and USB 3
sticks and a card reader behind a hub; the Pi 3 uses the same code over its USB 2 controller.

## Bluetooth audio, remote desktop, 4K

New in 0.11.0, checked on the Pi 4:

- **Bluetooth headphones and speakers.** Settings → Bluetooth pairs them (classic Bluetooth,
  Secure Simple Pairing; earbuds that also advertise Bluetooth LE are paired on their classic
  side, where audio lives) and Settings → Sound → *Bluetooth* plays to them. Sound is encoded
  as SBC by a new codec library (`libs/sbc`, every frame checked against ffmpeg's decoder) and
  sent over A2DP; the Video app's picture keeps time with the headset's reported delay.
- **Remote desktop (RDP).** Settings → Remote Login → *Remote Desktop* lets Windows 11's
  Remote Desktop Connection or Remmina see and control the Pi's desktop over TLS 1.3, with a
  password, the clipboard both ways and, with Settings → Sound → *Remote desktop*, the Pi's
  sound on the client's speakers. Videos are not sent (the client sees their sound but not
  their picture). Setup, client settings and limits: [docs/remote-desktop.md](docs/remote-desktop.md).

New in 0.12.0:

- **Smooth window drags over remote desktop**: a dragged window is sent as a copy the client
  makes of the pixels it already has, plus only the tiles that changed, its shadow left out
  until it is dropped (checked on the Pi 4 with Remmina over WiFi).
- **4K and a second screen on the Pi 4**: 2560×1440 and 3840×2160 display modes (seen on a 4K
  monitor), and a second monitor on HDMI 1 with the desktop extended or mirrored, Settings →
  Display → Screens (experimental: tested on QEMU, not yet on a board).
- `tcptx=KiB` on the kernel command line sets the TCP send buffer (default 64).

Known issue: video playback with the display in a 4K mode is not right yet (the same monitor at
a lower resolution plays fine).

## On the Banana Pi

![The RustPi desktop with the Banana Pi's wallpaper (a QEMU screenshot at the board's 1280×720)](docs/media/rustpi-banana-desktop.png)

The Banana Pi **BPI-M5** and **BPI-M2 Pro** (Amlogic S905X3: four Cortex-A55 cores, 4 GiB and
2 GiB) are RustPi's second board family, and a work in progress. Everything below was seen on a
bench BPI-M2 Pro, booted with the BPI-M5's bootloader and device tree (same SoC and wiring); a
BPI-M5 itself has not been tried yet. The boards start through mainline U-Boot and
Amlogic's signed boot chain, which RustPi cannot ship: the card image takes them from an Armbian
image you download ([the guide](docs/bpi-m5.md)). On these boards the cog holds a banana:
wallpaper, logo and boot animation follow the board.

### Boot

Measured on the bench BPI-M2 Pro (release build, kernel entry = 0, kernel and system image
loaded by U-Boot):

| Milestone | Time |
|---|---|
| All four CPUs online | 0.08 s |
| SD card ready, eMMC ready | 0.22 s, 0.37 s |
| `/data` mounted, first program running | 0.84 s |
| Desktop on screen | **1.6 s** |
| USB keyboard and mouse (behind the on-board hub) | 2.7 s |
| Ethernet link, address by DHCP | 16.7 s, 24.5 s on the bench's two-pair cable: the PHY tries gigabit for 14 s before it settles on 100 Mbit/s |

### Hardware support

| Area | Support |
|---|---|
| CPU | 4 × Cortex-A55, PSCI SMP, GICv2, the Amlogic UART as the serial console |
| Display | the SoC's video output unit, taking over the HDMI picture U-Boot set up (a fixed mode: plug the screen in before power-on): tear-free page flips on the vertical-sync interrupt, frames started just before it; one scaled video plane under the desktop; software cursor |
| Video | H.264 on the SoC's hardware decoder (with Amlogic's microcode), pictures shown on the video plane with no copy: 1080p30 films in the Video app without a late picture, about 1 % of a CPU; no sound yet, pictures 256 pixels wide or less do not decode |
| USB | a new xHCI driver on the SoC's DWC3 controller, at USB 2 speeds: the on-board hub, keyboards and mice behind it; USB sticks, external hubs and hot plugging are proven on QEMU's xHCI and not yet tried on the board |
| Wired network | the on-board Ethernet (DesignWare GMAC, RTL8211F PHY): DHCP, DNS, NTP, HTTP and HTTPS downloads; seen at 100 Mbit/s, gigabit not yet |
| Storage | SD card: the persistent `/data` volume on the card's second partition, sized to the card at first boot; the on-board eMMC is found and read (it is only written if it carries a vibeOS data partition) |
| Clock and entropy | NTP (no RTC driver), the SoC's hardware random number generator |
| Not yet | WiFi and Bluetooth (the M2 Pro's RTL8821CU), sound, the header's GPIO and buses, USB 3 speed, live resolution switching |

As on the Pi, the real board found what no emulator could: an SD controller that hangs the bus
unless its clock register is the first one written after a reset, and a PHY that quietly gives
up gigabit on a cable that cannot carry it. This part was written the same way as the rest (Claude
Opus 5.5 agents in Claude Code, coordinated by Claude Fable 5.2) and tested on the bench board
over its serial console. The hardware facts, with their sources and what the board showed:
[the port](docs/bpi-m5-port.md), [USB](docs/bpi-m5-usb.md),
[Ethernet and SD/eMMC](docs/bpi-m5-net-mmc.md).

## Getting started

### What you need

- A **Raspberry Pi 4 Model B** takes its own image (`rustpi-X.Y.Z-rpi4b.img.gz`, new in 0.10.0;
  see [On the Raspberry Pi 4](#on-the-raspberry-pi-4)).
- A **Raspberry Pi 3 Model B** (the **B+** boots the same card with experimental drivers for its
  WiFi, Bluetooth and Ethernet, not yet run on one: [docs/rpi3-b-plus.md](docs/rpi3-b-plus.md); other
  models are not supported yet)
  - Or, work in progress, a **Banana Pi BPI-M5 or BPI-M2 Pro** (see
    [On the Banana Pi](#on-the-banana-pi)). There is no release image for it:
    `cargo xtask bpi-m5-image --bootloader Armbian_...Bananapim5...img.xz` makes the card image,
    with the bootloader taken from an Armbian image you downloaded (or `bpi-m5-sd` for a card
    that already boots U-Boot): [BPI-M5 guide](docs/bpi-m5.md)
- The same image also boots from a **USB stick**, and the boot files can come over the
  **network** (on the Model B, with a small bootcode-only card): [docs/rpi3-boot.md](docs/rpi3-boot.md)
- A microSD card of 1 GB or more (everything on it is erased)
- An HDMI screen, and a USB keyboard and mouse (Bluetooth ones can be paired later)

### Install from the release image

1. Download `rustpi-<version>-rpi3b.img.gz` (Pi 3) or `rustpi-<version>-rpi4b.img.gz` (Pi 4)
   from the [latest release](https://github.com/madpaura/rustpi/releases/latest).
2. Write it to the card with [Raspberry Pi Imager](https://www.raspberrypi.com/software/)
   ("Choose OS" → "Use custom") or [balenaEtcher](https://etcher.balena.io/). Skip the Imager's
   OS customisation: RustPi does not use it.
3. Put the card in the Pi and power it on.

### Build from source

Linux (on macOS, build the image, then write it with the Imager):

```sh
# 1. Rust: https://rustup.rs (the pinned toolchain and targets install themselves), plus a C
#    linker for the build tool (Debian/Ubuntu: sudo apt install build-essential).
git clone https://github.com/madpaura/rustpi.git && cd rustpi

# 2. Build the card image: target/vibeos/release/rustpi-rpi3b.img (and .img.gz).
cargo xtask rpi3-image

# 3. Write it to the card. `lsblk` shows which device is the card; this checks that it is a
#    removable, unmounted disk and asks before erasing it.
cargo xtask rpi3-flash /dev/sdX

# Pi 4: build target/vibeos/release/rustpi-rpi4b.img and write that one instead.
cargo xtask rpi4-image
cargo xtask rpi3-flash /dev/sdX --image target/vibeos/release/rustpi-rpi4b.img
```

### First boot

After the rainbow screen and the boot animation you get the desktop, a few seconds after power-on.
The first boot also makes the card's data partition fill the card and formats it as `/data` (a
few seconds more). There is no login.

- **WiFi:** Settings → Network → WiFi; the network is joined again at every boot. Ethernet works
  as soon as a cable is in.
- **Bluetooth keyboard or mouse:** Settings → Bluetooth (with the USB keyboard and mouse), Scan,
  Pair. Paired devices reconnect by themselves.
- **Videos and sound:** the Video app plays H.264 `.mp4` files up to 1080p with AAC sound, on the
  Pi's hardware decoder (on the Banana Pi: its own decoder, without sound yet). Copy them to
  `/data`, for example over SSH:
  `ssh vibe@PI-ADDRESS 'cat > /data/movie.mp4' < movie.mp4`. Settings → Sound picks the headphone
  jack or HDMI.
- **SSH:** Settings → Remote Login (public-key login: paste your `ssh-ed25519` key there).
- **Benchmarks:** the Benchmark app, or `bench` in a terminal.
- **Time zone, theme, wallpaper, resolution, keyboard layout:** Settings.

### Updating

Flash the new image (this erases `/data`). To keep `/data`, run
`cargo xtask rpi3-sd DIR --release` and copy `kernel8.img` and `system.img` from `DIR` over the
ones on the card's boot partition.

### Troubleshooting

| Symptom | What to do |
|---|---|
| Rainbow screen, nothing else | The card's boot partition lacks a file: write the image again. |
| Black screen, green LED blinking a pattern | The Pi cannot read the card: try another card or reader. |
| Settings → Storage says "No disk attached" | `cmdline.txt` on the boot partition must say `data=mmc0p2,sda2`. |
| WiFi lists no networks | The WiFi firmware is missing from the build: see [firmware/rpi](firmware/rpi/README.md). |
| Anything else | Connect a 3.3 V USB-serial adapter to GPIO14/15 and GND (115200 8N1): the kernel log and a shell. |

More: [sharing a card with Raspberry Pi OS, `/data` on a USB stick, the boot options](docs/rpi3-card.md).

## Development

Most work happens in QEMU, and the Pi itself is driven over JTAG: the card is written once,
and every new kernel goes straight into RAM.

```sh
cargo xtask run --board rpi3        # the Pi's kernel and drivers on QEMU's raspi3b
cargo xtask test                    # kernel self-tests, then the userspace suite
cargo xtask rpi3-jtag boot --system # build, load kernel + system image over JTAG, follow the log
cargo xtask rpi3-jtag log           # the kernel log of a running (or crashed) board
cargo xtask rpi3-jtag gdb -batch -ex bt   # gdb on the live board
```

The JTAG adapter is an FT232H breakout wired to the Pi's GPIO header (config:
[`xtask/jtag/rpi3-ft232h.cfg`](xtask/jtag/rpi3-ft232h.cfg)). Debug builds can also stream the
screen and take mouse and keyboard input over the network (`cargo xtask capture`,
`cargo xtask input`), so a change can be checked on the board without touching it.

**GPIO, PWM, I2C, SPI.** Programs can use the 40-pin header: `gpio set 17 1`, `gpio wait 27
falling`, `pwm set 0 1000 25`, `i2c scan`, `spi xfer 0x9f 0 0 0`, or the `vibe_rt::gpio`,
`pwm`, `i2c` and `spi` libraries (edges that wake a waiting program without polling, exact
hardware PWM, interrupt-driven I2C and SPI transfers). See the programmer's guide,
[docs/gpio.md](docs/gpio.md).

**Banana Pi.** There is no QEMU model of its SoC and no JTAG set-up: the loop is the serial
console and the network. `reboot` in the serial shell, a key at U-Boot's countdown, then U-Boot
loads the new kernel and system image over TFTP and starts them, with the SoC's watchdog armed so
that a kernel that hangs resets the board by itself
([how](docs/bpi-m5-net-mmc.md#loading-a-test-kernel-without-touching-the-card)). The pure halves
of its drivers are host-tested (`cargo test -p vibe-mmc -p vibe-gmac -p vibe-usb`), and
`cargo xtask run --usb` puts the xHCI driver on QEMU's `virt` machine.

Details: [docs/development.md](docs/development.md) (QEMU, JTAG, firmware, releases) and the
port's notes, decisions and measurements in [docs/rpi3-port.md](docs/rpi3-port.md). The rules
every change follows are in [CLAUDE.md](CLAUDE.md).

## The port in numbers

From the first commit of the port (5 December 2026) to 0.7.1:

| | |
|---|---|
| Commits | 64 |
| Commits that changed the kernel | 40 (10 of them changed nothing but the kernel) |
| Bug fixes | 12: 10 in the kernel, 2 in the JTAG tool |
| Bug fixes that were purely kernel changes | 2: flushing the TLB when leaving the boot identity map; one USB control transfer at a time per device |
| Lines changed: kernel / everything else | 16.8k / 35.2k |
| First boot on the board to hardware HD video | 31 hours |

Most hardware bugs showed up only on the real board, never in QEMU: USB host registers written
before the controller switched to host mode, stale TLB entries from the boot identity map, an SD
controller that needed its stop command first, WiFi credits, USB DMA races.

## Releases

All on the [releases page](https://github.com/madpaura/rustpi/releases), each with a card image:

| Version | Highlights |
|---|---|
| 0.13.0 | Banana Pi BPI-M5 / BPI-M2 Pro (work in progress, by Onur Kizmaz): **the display** on the SoC's video output unit (tear-free page flips on the vertical sync, a scaled video plane) and **H.264 hardware decoding**, films in the Video app at 1080p30 with no copy; stall detection with the SoC watchdog (`wdt=`); DHCP starts over when the link comes up |
| 0.12.0 | **Smooth window drags over remote desktop** (screen-to-screen copies, only changed tiles, no shadow while dragging); the Pi 4's **4K display modes**; experimental: a second monitor on HDMI 1, extended or mirrored; `tcptx=` boot option; known issue: video playback in a 4K mode |
| 0.11.0 | **Bluetooth headphones and speakers** (classic Bluetooth, A2DP, an SBC encoder in Rust; dual-mode earbuds paired on their classic side); a **remote desktop (RDP) server** for Windows 11 and Remmina: the desktop mirrored, keyboard and mouse, clipboard, sound on the client; a "Remote desktop" sound output |
| 0.10.0 | **Raspberry Pi 4 Model B** (its own card image): PCIe USB with USB 3 SuperSpeed, gigabit Ethernet, WiFi and Bluetooth (CYW43455), HVS5 display with video planes, HDMI sound, the header; **H.265 decoding** on the Pi 4's HEVC block (Main, Main 10, up to 4K60, several videos at once, bit-exact with ffmpeg); **USB disks**: FAT32 and exFAT read and written, mounted under `/media` on plug, Eject and Format in Files; experimental: SuperSpeed hubs, the Pi 4's UART2–5, I2C3–6 and SPI3–6 |
| 0.9.1 | USB-stick boot confirmed on the Model B; video controls over the picture, the picture in step with resize drags, no flicker, several videos per window; desktop accent colour; experimental window animations on the display's planes; Banana Pi BPI-M5 / BPI-M2 Pro (work in progress); UDP reassembly; apps started with the desktop (`/data/etc/autostart`) |
| 0.9.0 | USB-stick and network boot; desktop in 1.8 s; WiFi and wired icons in the top bar (WiFi on/off); CPU clock on demand, power warning; SD card by DMA; header PWM, I2C, SPI, UART; USB serial adapters; clock chip; hardware H.264/JPEG encoding, JPEG wallpapers; LEDs, power button; Pi 3 B+ (experimental) |
| 0.8.0 | Bay desktop (top bar, app dock, menus, Control Centre, app icons, frosted glass); Ember wallpaper; GPIO for programs (`gpio`, `vibe_rt::gpio`) |
| 0.7.1 | the desktop in 2.6 s; JTAG cards; gdb leaves the Pi running |
| 0.7.0 | wallpapers and slideshow, the Benchmark app, USB and network fixes |
| 0.6.x | one card image with the firmware in the repository; hardware video with sound; single-window apps |
| 0.4.0 – 0.5.0 | HVS display: tear-free page flips, hardware cursor, resolution switching |
| 0.2.0 – 0.3.0 | standalone boot from the card; faster JTAG loading |
| 0.1.0 | first release, booted over JTAG: USB, Ethernet, WiFi, the RustPi look |

---

*Below: the upstream vibeOS README.*

# vibeOS

An operating system for arm64, written from scratch in Rust — by language models.

![The vibeOS desktop: terminal, system monitor and calculator](docs/screenshots/desktop.png)

vibeOS is an experiment: can today's LLMs build a complete operating system, with a graphical
desktop, and keep it small and fast? The code here was written by **Claude Opus 5.5** agents,
organised and checked by **Claude Fable 5.2** acting as coordinator (briefs, code review,
verification in QEMU, merges and a few small integration fixes). No code was written by hand:
the human part was direction — what to build next, and the decisions the models asked for.
It took four days (30 November – 3 December 2026).

It boots in QEMU (`virt` machine) and uses no third-party code at all: the kernel, the
libraries, the programs and the build tool depend only on Rust's `core`, `alloc` and, on the
host, `std`.

## How light it is

Measured on the release build, QEMU with HVF on Apple Silicon, 1 CPU, 512 MiB of RAM:

| | |
|---|---|
| Kernel image | 739 KiB |
| Whole system image (42 programs, fonts, CA roots) | 10.8 MiB |
| Kernel entry to the first desktop frame on screen | 10 ms |
| RAM in use, idle desktop | 11 MiB |
| RAM in use with terminal, system monitor and calculator open | 30 MiB |
| Third-party crates | 0 |
| Lines of Rust | about 259,000 (kernel 34k, libraries 141k, programs 68k, build tool 14k) |

Nothing polls and nothing spins: idle CPUs sleep in `wfi`, the scheduler is tickless, and
I/O is driven by interrupts and events. The compositor redraws only damaged rectangles.

## What is inside

**Kernel** — a small monolithic kernel with a handle-based object model (processes, threads,
memory objects, channels, files, sockets; rights on every handle).
- Preemptive SMP scheduler with per-CPU run queues, fair-share virtual runtime and work
  stealing.
- Virtual memory with W^X everywhere, a buddy allocator and a slab heap with per-CPU caches.
- Hardware found through the device tree: PL011, GICv2/v3, ARM generic timer, PSCI, PL031,
  virtio (gpu, input, blk, net, rng) over MMIO or PCI with MSI-X.
- Two boot paths: QEMU `-kernel`, or UEFI with its own loader on a GPT disk image.

**Storage and network**
- A persistent copy-on-write filesystem, tested with power cuts at random moments.
- An IPv4 stack: Ethernet, ARP, ICMP, UDP, TCP, DHCP, loopback; DNS resolver in userspace.
- Cryptography from scratch, constant time where it matters: SHA-2, HMAC, HKDF, ChaCha20-Poly1305,
  AES-GCM, X25519, Ed25519, ECDSA and RSA verification. Tested against published vectors
  (Wycheproof, NIST CAVP, RFCs).
- A TLS 1.3 client with X.509 path validation, and an SSH-2 server (`ssh` into the guest with
  a stock OpenSSH client).

**Desktop**
- A userspace compositor with shared-memory surfaces and damage tracking; windows that move,
  resize, tile, maximise and minimise; light and dark themes; UI scaling from 100 % to 200 %.
- A 2D graphics library with a TrueType rasteriser, and a widget toolkit on top of it.
- Apps: Terminal, Files, Editor, Calculator, System Monitor, Settings, About, a widget gallery.

**Command line**
- A bash-like shell: `if`/`while`/`for`/`case`, functions, `$(...)`, `$((...))`, `[[ ]]`,
  here-documents, pipelines, redirections with a separate error stream, `set -euo pipefail`.
- Tools: `grep`, `sed`, `sort`, `uniq`, `cut`, `tr`, `head`, `tail`, `wc`, `find`, `diff`,
  `patch`, `tar`, `gzip`, `unzip`, `curl`, `wget`, `nc`, `ping`, `host`, `ifconfig` and more.
  Regular expressions run in linear time.
- `web` reads a web page as plain text (no browser).

**An agent inside the OS** — `/bin/agent` is a coding and operations agent that runs in the
guest: it talks to a model over HTTPS (Anthropic or DeepSeek API), reads and edits files,
runs shell commands and fetches web pages, asking before each action. The API key lives in a
protected secret store that no path-taking system call can reach.

## Screenshots

| | |
|---|---|
| ![Launcher](docs/screenshots/launcher.png) | ![Files and the editor, tiled](docs/screenshots/files-editor.png) |
| The launcher | Files and the editor, tiled side by side |
| ![Settings and About](docs/screenshots/settings.png) | ![Desktop](docs/screenshots/desktop.png) |
| Settings and About | Terminal, System Monitor, Calculator |

## Build and run

You need the Rust toolchain (the version is pinned in `rust-toolchain.toml`; `rustup` installs
it on first use) and `qemu-system-aarch64`. Development and testing happened on macOS on Apple
Silicon, where QEMU uses HVF; elsewhere add `--tcg` for software emulation.

```sh
cargo xtask run                   # boot to the desktop in a QEMU window
cargo xtask run --theme dark      # ... with the dark theme
cargo xtask run --headless        # serial console only: a shell in your terminal
cargo xtask run --ssh --ssh-key KEY.pub    # an ed25519 public key; then: ssh -p 2222 vibe@127.0.0.1
cargo xtask screenshot out.png    # boot headless and save the screen
```

Options worth knowing: `--release`, `--smp N`, `--mem MB`, `--res 1920x1200`, `--scale 150`,
`--kbd fr`, `--uefi`, `--bus pci`. `cargo xtask` without arguments lists everything.

## Tests

```sh
cargo xtask test      # boot headless: kernel self-tests, then the userspace suite
cargo xtask e2e       # boot headless: check screen pixels and injected input end to end
cargo xtask fstest    # persistence across reboots and power cuts
cargo test -p vibe-gfx    # host unit tests of a pure library (same for the others)
```

There are about 1,000 host unit tests, 150 kernel self-tests, a userspace suite that runs in
the guest and end-to-end tests that drive the desktop with injected mouse and keyboard input
and compare pixels. All of it is hermetic: the network tests talk to small servers that the
build tool starts on the host's loopback address, and nothing reaches the Internet.

## How it was made

The coordinator model never wrote features itself. For each piece of work it wrote a brief,
started one or more Opus agents in their own git worktree, read their diff, and ran the full
matrix in QEMU before merging: HVF and software emulation, debug and release builds, 1 to 8
CPUs, both boot paths, both virtio buses. Security-sensitive and core changes (scheduler,
memory, cryptography, TLS, SSH, the secret store) went to a second, independent agent whose
job was to break them with tests, and its findings went back to the author.

[`CLAUDE.md`](CLAUDE.md) is the contract every agent worked from: the hard rules (no
third-party crates, stable Rust, no busy-waiting, `unsafe` confined and justified), the
architecture, and what each part guarantees and does not guarantee. It is the best place to
start reading.

## Limits

This is a demonstration, not a product.

- It runs on QEMU's `virt` machine only. No real hardware has been tried.
- IPv4 only; TLS 1.3 client only; no sound; no web browser; one user and no file permissions.
- The cryptography follows the constructions of audited libraries and is heavily tested, but
  it has not been audited itself. Do not trust it with real secrets.
- The shell is bash-like, not bash: no arrays, and variables are never split into words.

## Licence

The code is under the [MIT licence](LICENSE), except `libs/hevc-rpi` (the Pi 4 H.265 block's
command lists, which follow Linux's `hevc_dec` driver): **GPL-2.0-or-later**, see
[libs/hevc-rpi/COPYING.md](libs/hevc-rpi/COPYING.md). The programs that link it, `/bin/video` and
`/bin/hevcdec`, are therefore GPL-2.0-or-later as a whole; the kernel and every other program stay
MIT. The GPL's text: [libs/hevc-rpi/LICENSE-GPL-2.0](libs/hevc-rpi/LICENSE-GPL-2.0), and
`/licenses/GPL-2.0.txt` in the system image. The fonts baked into the image, Lato and Source
Code Pro, are under the SIL Open Font License 1.1 (see `assets/fonts`). The Raspberry Pi 3's
firmware files in `firmware/rpi` (boot, WiFi, Bluetooth) are Broadcom's, Cypress's and Raspberry
Pi's, under their own licences (see [firmware/rpi/README.md](firmware/rpi/README.md)). The video
decoder microcode in `firmware/amlogic` is Amlogic's, under its own licence (see
[firmware/amlogic/README.md](firmware/amlogic/README.md)).
