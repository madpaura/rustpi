# Booting RustPi from an SD card, a USB stick or the network

RustPi's card image (`cargo xtask rpi3-image`, or `rustpi-rpi3b.img.gz` from a release) boots
the same way from all three. Its command line says `data=mmc0p2,sda2`: `/data` is the card's
data partition when the board booted from a card, else the USB stick's.

| From | Model B+ | Model B |
|---|---|---|
| SD card | yes | yes |
| USB stick, no card | yes (built in) | needs the boot bit set, or a bootcode-only card; not yet working on the bench board (below) |
| Network, no card | yes (built in) | the same |

## USB stick

1. Write the image to the stick, as you would to a card (Linux; it checks the device and asks
   before erasing):

   ```sh
   cargo xtask rpi3-flash /dev/sdX
   ```

2. Take the SD card out, put the stick in any USB port, power on. A Pi 3 looks for a stick for a
   few seconds before it starts, so the first picture comes later than from a card.
3. At the first boot the stick's data partition grows to fill the stick (it is only done while
   that partition is still blank and last) and is formatted as `/data`.

**Status on the Model B (December 2026):** with a bootcode-only card and a Transcend JetFlash 2 GB
stick, the screen stays blank: the firmware never loads `start.elf` from the stick. The same card
boots over the network, and the stick's image is good. Some sticks do not work with the Pi 3's USB
boot: try another, and tell us which one works.

## The Model B: letting it boot without a card

A Model B's boot ROM only tries USB and the network once a bit in its one-time-programmable
memory (OTP) is set. Two ways:

- **A bootcode-only card (nothing permanent).** A card holding just the firmware's first stage,
  `bootcode.bin`, which then boots from USB or the network. The card stays in; everything else
  comes from the stick or the network.

  ```sh
  cargo xtask rpi3-image --bootcode-only        # target/vibeos/rustpi-bootcode-only.img
  cargo xtask rpi3-flash /dev/sdX --image target/vibeos/rustpi-bootcode-only.img
  ```

- **Setting the boot bit (permanent).** A card image whose `config.txt` carries
  `program_usb_boot_mode=1` sets the bit at its first boot. It cannot be undone; the board keeps
  booting from a card first whenever one is in. Remove the line from the card's `config.txt`
  afterwards.

  ```sh
  cargo xtask rpi3-image --program-usb-boot
  ```

## Network

The firmware asks for its files over TFTP after a DHCP exchange. `rpi3-netboot` puts the files
in a directory and prints the command that serves them with `dnsmasq` in *proxy* mode: your
router keeps handing out addresses, and dnsmasq only tells the Pi where to boot from.

```sh
cargo xtask rpi3-netboot                 # files in target/vibeos/release/tftp
sudo dnsmasq --no-daemon --port=0 ...    # the command it prints (root: DHCP and TFTP ports)
```

- The Pi's **Ethernet** cable must be on the same network as the PC's interface (the default
  route's, or `--interface NAME`). WiFi cannot network-boot.
- A Model B needs the boot bit or a bootcode-only card, as for USB.
- `/data` comes from a USB stick holding the RustPi image if one is plugged in (`sda2`); without
  one there is no `/data` (settings are not kept).
- The system image is about 16 MB: expect a few more seconds than from a card.

- A firewall on the PC (`ufw`) must let the Pi reach it: `sudo ufw allow proto udp from
  192.168.68.0/24 to any port 67,69,4011` (your network instead of 192.168.68.0/24); remove the
  rule afterwards. TFTP stays on port 69 (`--tftp-single-port`).

Stop dnsmasq with Ctrl-C when done: while it runs it answers every Pi that asks to boot.
