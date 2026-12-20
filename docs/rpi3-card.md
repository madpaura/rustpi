# RustPi SD card options

The default, from the [README](../README.md#quick-start): `cargo xtask rpi3-image` and
`cargo xtask rpi3-flash /dev/sdX` give a card that is RustPi's alone. This page is for everything
else.

## What is on the card

| Partition | Contents |
|---|---|
| 1, FAT32, 128 MiB, label `RUSTPI` | the Pi's boot firmware (`bootcode.bin`, `start.elf`, `fixup.dat`, `bcm2710-rpi-3-b.dtb`, `overlays/`), `config.txt`, `cmdline.txt`, `kernel8.img` (the kernel), `system.img` (all programs, read-only, loaded into RAM at boot) |
| 2, type `0xda`, rest of the card | `/data`: the persistent vibe-fs volume (settings, saved WiFi network, Bluetooth pairings, SSH keys, your files). 64 MiB in the image; the first boot extends it to the end of the card and formats it. |

The boot partition can be read and edited on any computer. The data partition cannot (it is
vibe-fs); `cargo xtask disk --image FILE ls /` reads a copy of it taken with `dd`.

## Boot options (`cmdline.txt`)

One line, on the boot partition. The image's:

```
deftheme=dark wallpaper=rustpi bootanim data=mmc0p2 bt=on
```

| Option | Effect |
|---|---|
| `data=mmc0p2` | `/data` on the card's second partition. `data=sda`: on a USB stick instead (a blank stick is formatted, one with files on it is never touched). `data=none`: no `/data` (nothing is kept across reboots). |
| `bt=on` / `bt=off` | Bluetooth on or off. |
| `deftheme=dark`, `wallpaper=rustpi`, `bootanim` | the RustPi look; the theme is only a default (Settings wins). |
| `theme=light`, `kbd=fr`, `tz=330`, `scale=150`, `res=1280x720` | force a setting for this boot only (normally set in Settings). |
| `net=off` | no network. |
| `tcptx=256` | every TCP connection's send buffer in KiB (16..4096, default 64). |
| `spilcd=35a` | the 3.5" 480x320 touch screen on the header as the screen, instead of HDMI (experimental; settings: [spi-lcd.md](spi-lcd.md)). |

`config.txt` is the firmware's: `gpu_mem=128` leaves the video decoder room for 1080p; keep
`arm_64bit=1`, `kernel_address=0x200000`, `initramfs system.img followkernel` and
`dtoverlay=disable-bt` (the serial console on GPIO14/15).

## Sharing a card with Raspberry Pi OS

RustPi can live next to Raspberry Pi OS on its card, choosing which one starts at the next boot.
Nothing of Raspberry Pi OS is replaced or deleted: RustPi's files carry a `vibeos-` prefix and a
small script swaps `config.txt`. `/data` is then on a USB stick (`data=sda`): plug in a blank one,
or one used by RustPi before.

```sh
cargo xtask rpi3-sd ~/rustpi-card --alongside --release
# card in this PC, Raspberry Pi OS's boot partition mounted at /media/$USER/bootfs:
~/rustpi-card/vibeos-card.sh /media/$USER/bootfs install    # copy RustPi's files (boot unchanged)
~/rustpi-card/vibeos-card.sh /media/$USER/bootfs vibeos     # next boot: RustPi
~/rustpi-card/vibeos-card.sh /media/$USER/bootfs rpios      # next boot: Raspberry Pi OS again
~/rustpi-card/vibeos-card.sh /media/$USER/bootfs status
```

From Raspberry Pi OS itself the boot partition is `/boot/firmware`: copy `~/rustpi-card` there
(or to a USB stick) and run the same script with `sudo`.

## Other ways to write the image

- **Raspberry Pi Imager** (Windows, macOS, Linux): "Choose OS" → "Use custom" →
  `rustpi-rpi3b.img.gz` (from a release, or `target/vibeos/release/` after `rpi3-image`). Skip
  "OS customisation": RustPi does not read it.
- **balenaEtcher**: "Flash from file", the same file.
- **dd** (what `rpi3-flash` runs after its checks):
  `gunzip -c rustpi-rpi3b.img.gz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress`.

## Serial console

A 3.3 V USB-serial adapter on GPIO14 (TXD, pin 8), GPIO15 (RXD, pin 10) and GND (pin 6), at
115200 8N1, shows the kernel log from the first line and then a shell. Never connect a 5 V
adapter.
