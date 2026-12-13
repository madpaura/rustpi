# Network boot on the Raspberry Pi 4 (the development loop)

How the bench Pi 4 boots RustPi from the PC over the network, step by step, what each setting is
for, and what to do when it does not boot. The port's plan and findings: `docs/rpi4-port.md`.

## Why

Loading a build over JTAG takes about 4 minutes (16.8 MiB at 1 MHz). Writing a card means
moving it between the Pi and the PC every time. Over the network the Pi fetches each new build
by itself on a reset: about a minute per cycle over WiFi, no hands needed.

## What happens on a reset

```
PC (192.168.68.100, WiFi)                         Pi 4 (192.168.68.111, Ethernet)
                                                  1. reset (cargo xtask rpi4-jtag reset)
                                                  2. bootloader in the EEPROM reads its config:
                                                     BOOT_ORDER=0xf21 -> the SD card, then
                                                     the network (take the card out)
                                                  3. Ethernet link up; fixed address .111,
                                                     no DHCP (CLIENT_IP, SUBNET, GATEWAY)
dnsmasq (TFTP, port 69)  <---  TFTP read  ----    4. asks TFTP_IP (.100) for
   tftp-rpi4/                                        a9345682/start4.elf (its serial number)
   a9345682 -> .        ----  start4.elf  --->    5. starts the GPU firmware, which fetches the
   start4.elf, fixup4.dat                            rest the same way: config.txt, fixup4.dat,
   config.txt, cmdline.txt                           the device tree, overlays/disable-bt.dtbo,
   bcm2711-rpi-4-b.dtb                               cmdline.txt, kernel8.img, system.img
   overlays/disable-bt.dtbo
   kernel8.img, system.img                        6. starts kernel8.img on the ARM at 0x200000
                                                     (64-bit), system.img as the initrd
                                                  7. RustPi boots: console, desktop on HDMI
```

- **The bootloader** lives in the board's EEPROM, not on the card. It decides where to boot from
  (`BOOT_ORDER`) and, for the network, how to reach the server.
- **The serial number** (`a9345682`, the last 8 hex digits of `Serial` in `/proc/cpuinfo`) is the
  directory the bootloader asks for. `rpi4-netboot --serial` makes it a link to the folder
  itself, so the files live in one place.
- **`config.txt`** of the network boot (written by xtask) loads `kernel8.img` 64-bit with
  `system.img` behind it, keeps the JTAG pins on (so `rpi4-jtag log` works), and puts the PL011
  on GPIO 14/15 as the console (`dtoverlay=disable-bt`).
- **"Early terminate" / "failed sending"** lines in dnsmasq's log are normal: the firmware first
  asks for a file's size, aborts, then fetches it.

## The EEPROM settings on the bench board

```
[all]
BOOT_UART=0
WAKE_ON_GPIO=1
POWER_OFF_ON_HALT=0
NET_INSTALL_AT_POWER_ON=1
BOOT_ORDER=0xf21            # the SD card (1), then network (2), then start again (f)
DHCP_TIMEOUT=5000           # give up on the network after 5 s when nothing answers
TFTP_IP=192.168.68.100      # the PC
CLIENT_IP=192.168.68.111    # the Pi's own address, fixed: no DHCP in the bootloader
SUBNET=255.255.255.0
GATEWAY=192.168.68.1
```

The first four lines were there before; the original is saved as `vibeos-eeprom-boot.conf.orig`
(in `~/personal/rustpi-backup/rpi4-bench-bootfs-2026-12-13`, a copy of the old Raspberry Pi OS
card's boot partition). `BOOT_ORDER` digits are read right to left.

Until 2026-12-13 the order was `0xf12` (network first), which made a RustPi card wait for the
network (the bootloader's screen) whenever no TFTP server answered. Now the card boots by itself
and **network boot needs the card out**. The change was made without Raspberry Pi OS, by the
bootloader's self-update: `pieeprom.upd` (the board's EEPROM image with its configuration) and
`pieeprom.sig` (its SHA-256, `ts:` a timestamp newer than the installed one, `target-soc: 2711`)
in the boot partition of the card it boots; it writes the EEPROM, then restarts. The files
used: `~/personal/rustpi-backup/rpi4-eeprom-sd-first-2026-12-13` (the previous update with
`0xf12` changed to `0xf21`, nothing else).

### Why a fixed address instead of the usual proxy DHCP

The usual way (and `rpi3-netboot`'s) is *proxy DHCP*: the Pi broadcasts a DHCP request, the
router gives it an address, and dnsmasq on the PC adds "boot from this PC". That needs the PC to
hear the Pi's broadcast. Here the PC is on WiFi and the router does not pass broadcasts from its
wired ports to WiFi: a packet capture on the PC saw nothing during a reset. With `TFTP_IP` the
Pi still asked the router for an address, but the bootloader gave up within its timeout (the
router checks an address before offering it). A fixed address removes DHCP from the bootloader
entirely: it talks to the PC at once, with ordinary (routed) packets, which do reach WiFi.

Keep the PC at 192.168.68.100: reserve that address for the PC in the router. If it changes, the
Pi asks the old address, gets nothing, and boots the SD card instead.

## Using it

```sh
cargo xtask rpi4-netboot --serial a9345682   # build; refresh target/vibeos/release/tftp-rpi4;
                                             # prints the dnsmasq command
sudo dnsmasq --no-daemon --port=0 --interface=wlo1 --bind-dynamic --user=$USER \
  --enable-tftp --tftp-single-port \
  --tftp-root=$PWD/target/vibeos/release/tftp-rpi4      # TFTP only, no DHCP; leave it running
cargo xtask rpi4-jtag reset                  # the Pi reboots into the new build
cargo xtask rpi4-jtag log --release          # its kernel log (after the boot: RAM keeps the
                                             # previous boot's log until the new kernel starts)
```

dnsmasq serves the folder as it is on disk, so after a rebuild a reset is enough. Stop it with
Ctrl-C when done (it answers TFTP requests from anything on the network that asks).

Speed: TFTP sends one block and waits for its acknowledgement, so over WiFi the 15 MiB system
image takes about 46 s and a cycle about a minute. With the PC on a cable it would take a
fraction of that.

## When it does not boot from the network

First: is a card in the slot? The board boots it before trying the network. With no card, the
bootloader keeps trying the network.

| What you see | Cause | Fix |
|---|---|---|
| Nothing in dnsmasq's log | dnsmasq not running, the PC's address changed, or a firewall | check `ip addr` shows 192.168.68.100; `ufw` off or `allow proto udp from 192.168.68.0/24 to any port 69` |
| Requests, then "file not found" | the folder lacks the serial-number link or a file | run `rpi4-netboot --serial a9345682` again |
| The kernel log is the previous boot's | read before the new kernel started | read again a few seconds later |

## Going back

- **Raspberry Pi OS:** write it to a card with Raspberry Pi Imager (the bench card now holds
  RustPi) and boot it: it comes first.
- **The original EEPROM settings:** from Raspberry Pi OS,
  `sudo rpi-eeprom-config --apply vibeos-eeprom-boot.conf.orig` (from the backup), then reboot.
