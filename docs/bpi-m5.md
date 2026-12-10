# RustPi on the Banana Pi BPI-M5 (work in progress)

The Banana Pi BPI-M5 (Amlogic S905X3: four Cortex-A55 cores, 4 GiB) is RustPi's second board.
The same card runs the **BPI-M2 Pro** (same SoC and wiring, 2 GiB, booted with the BPI-M5's
bootloader and device tree). The port is young: this page gets a build onto the board and tells
you what to expect.

**What works** (seen on a BPI-M2 Pro): the kernel log and a shell on the serial console, all
four cores and, with HDMI plugged in at power-on, the desktop on the screen with the Banana
Pi's own look (the banana in the cog: wallpaper, logo, boot animation). The display driver
takes over the picture U-Boot set up, in U-Boot's mode (no resolution switch yet), and shows
each frame in the vertical blanking, so nothing tears; the pointer is drawn by the desktop.
`vpu=off` on the command line goes back to drawing straight into U-Boot's framebuffer, and
`vpu=test` shows a five-second flip test at start-up (the whole screen alternates dark red
and dark blue: strong flicker). **USB**: the on-board hub and, behind it, a wireless keyboard and mouse
receiver (a full-speed device through the hub's transaction translator) are found and
registered as keyboard and mouse; external hubs, USB sticks and hot plugging are proven on QEMU's
controller and not yet tried on the board. USB 2 speeds only.
**Storage** (seen on the board): the SD slot (`mmc0`) and the on-board eMMC (`mmc1`) are found
and read; the card image carries a data partition that becomes `/data` at first boot (grown to
the end of the card, then formatted: about a second on a 16 GB card), and what is written there
is still there after a reboot. The rest of the card (boot chain, boot partition) and an eMMC
without such a partition are never written.
**Ethernet** (`eth0`, seen on the board at 100 Mbit/s): address by DHCP, name resolution, the
clock from NTP, HTTP and HTTPS downloads. The link is reported one to two seconds after boot on
a cable that carries gigabit; on one that does not (two pairs), the PHY tries gigabit first and
falls back to 100 Mbit/s by itself, about 15 s after boot. Gigabit itself has not been seen on
the board yet. `dwmac=off` leaves the port alone.
**Videos** (seen on a BPI-M2 Pro, HDMI 1280x720): the launcher's **Video** plays H.264 MP4 films
up to 1920x1080 on the SoC's hardware decoder, shown by the display's video plane: 720p30 and
1080p30 at their rate with no picture dropped, with pause and seek, and almost no CPU (see
[Playing a film](#playing-a-film)). No sound: the board has no sound driver yet. The decoder keeps
64 MiB of memory aside from boot on (`vdec=off` frees it, `vdec=mem:N` sizes it in MiB);
`vdec=test` runs a few seconds of decoding checks at start-up and logs `vdec: test PASS`.
**Not yet:** WiFi, sound, the real-time clock (the time comes from the network).
Each of these needs a driver of its own.

Where this page says "expected", look and tell us what you see. The hardware and boot facts
behind it (device-tree nodes, registers, U-Boot's behaviour, with their sources, and what the
board showed) are in [bpi-m5-port.md](bpi-m5-port.md), [bpi-m5-usb.md](bpi-m5-usb.md) and
[bpi-m5-net-mmc.md](bpi-m5-net-mmc.md).

There are two ways onto the board:

1. **[Write a card image](#way-1-write-a-card-image)** (the usual one): `cargo xtask
   bpi-m5-image` makes one `.img` file that you write to a microSD card with balenaEtcher, Rufus
   or Raspberry Pi Imager, as you would write Armbian. It needs the board's bootloader, which you
   supply from an Armbian image you downloaded.
2. **[Copy files onto an existing card](#way-2-files-on-a-card-that-already-boots-u-boot)** that
   already boots mainline U-Boot (an Armbian card): `cargo xtask bpi-m5-sd`. Nothing else on that
   card changes, so its own Linux stays there.

## What you need

- A **Banana Pi BPI-M5**, its power supply (5 V, USB-C).
- A **3.3 V USB-serial adapter** on the 3-pin debug header **CON2**: pin 1 GND, pin 2 RX (the
  board receives: wire it to the adapter's TX), pin 3 TX (to the adapter's RX). 115200 baud, 8N1,
  no flow control. Leave the adapter's power pin unconnected. The header is expected to be at
  3.3 V (the UART pins sit in the SoC's always-on 3.3 V domain; the schematic was not checked):
  measure the idle TX pin against GND before connecting if you can, and never use a 5 V adapter.
  Which end is pin 1: see the silkscreen next to the header.
- A **microSD card** (any size from 256 MB; everything on it is erased when you write the
  image) and a card reader.
- **The board's bootloader**, which RustPi cannot ship: Amlogic's signed boot chain (BL2, the
  secure firmware BL30/BL31) and mainline U-Boot, closed parts that are not in this repository.
  The easy source is an **Armbian image for the BPI-M5** (`Armbian_..._Bananapim5_....img.xz`
  from armbian.com): `bpi-m5-image` takes the bootloader out of it. Banana Pi's own Android or
  Ubuntu images with their 2015 vendor U-Boot are not expected to work. (Way 2 instead needs a
  card that already boots mainline U-Boot on the BPI-M5, such as that Armbian image written to a
  card.)
- For a picture: an **HDMI** screen, plugged in **before** power-on. U-Boot sets the screen up
  once, at start-up (it looks for the screen for about a second and does not notice one plugged
  in later), and RustPi draws into the picture U-Boot left. It takes the screen's first mode
  that is progressive and between 640x480 and 1920x1200; a 4K screen may get 1080p or nothing.

## The boot order: eMMC first

The BPI-M5's boot ROM tries the on-board **eMMC before the SD card**. If the eMMC holds a
bootloader (boards ship with Android on it), the board boots that and never reads the card.
The serial console tells you which one runs: the vendor bootloader prints `U-Boot 2015.01`, a
mainline one a recent version (`U-Boot 2024.07`, ...). Ways around it:

| Way | Destructive? |
|---|---|
| The eMMC holds **mainline U-Boot** already (Armbian installed to eMMC, say). Its distro boot scans the SD card (`mmc0`) before the eMMC (`mmc1`), so a card with RustPi's `extlinux.conf` still wins. | No. Check with `mmc list` at the U-Boot prompt which number the SD card has. |
| **USB boot mode** for one boot: hold **SW4** (next to the 40-pin header) at power-on and load U-Boot over the USB-C port from a PC with `pyamlboot`. | No, but needs the U-Boot binary on the PC and is fiddly. |
| An HDMI "boot from SD" dongle (an EEPROM answering at I2C 0x52 with `boot@SDC` at offset 0xF8). | No; rare hardware, not tested. |
| **Erase the eMMC's bootloader**: from Android, `fastboot erase bootloader`, `bootloader-boot0`, `bootloader-boot1`; or at the vendor U-Boot prompt (press Esc at power-on) `amlmmc erase 1`. The boot ROM then finds nothing on the eMMC and goes on to the card. | **Yes**: Android on the eMMC no longer boots until it is flashed again (Banana Pi's USB burning tool). |
| **Write mainline U-Boot to the eMMC** (Armbian's "install to eMMC" does). | **Yes**: replaces what was on the eMMC. |

`printenv boot_source` at the U-Boot prompt says where the boot ROM found U-Boot (expected `sd`
when it came from the card; the value comes from the ROM, U-Boot only reports it).

## Way 1: write a card image

### Get the bootloader file

`bpi-m5-image --bootloader FILE` copies the bootloader out of `FILE`, which can be any of:

- **The Armbian image for the BPI-M5 you downloaded**, as it is: the `.img.xz` (xtask reads
  it through the host's `xz -dc`, Debian/Ubuntu package `xz-utils`, and stops after the first
  few megabytes) or the decompressed `.img`. Any recent Armbian BPI-M5 image will do: only its
  bootloader is used, never its Linux.
- **A dump of the start of a card that boots the BPI-M5**, for example made on the board while it
  runs its own Linux from that card:

  ```sh
  lsblk                                   # the SD card is mmcblk0 or mmcblk1: the one with your root partition
  sudo dd if=/dev/mmcblk1 of=bpi-m5-head.bin bs=1M count=4
  ```

  The first 4 MiB hold the whole bootloader on an Armbian card (it ends at about 1.1 MiB; the
  partition starts at 4 MiB). A dump cut inside the bootloader is refused.
- **A bare `u-boot.bin.sd.bin`** as U-Boot's own build for the board produces it
  (`doc/board/amlogic/bananapi-m5.rst` in U-Boot's sources).

A file that holds no BPI-M5 bootloader is refused before anything is built: a card image whose
partition starts too early or holds no Amlogic boot chain in front of it (a Raspberry Pi image,
say), a GPT disk, a file without the Amlogic header at byte 0x210, one too short to hold the
whole chain, `u-boot.bin` without its SD sector, or a `.gz`/`.zip` (decompress those first).

The image you make **contains that bootloader** (Amlogic's BL2/BL30/BL31 and U-Boot, as built by
Armbian or whoever built your file). It is for your own use: those parts are not RustPi's, are
not in this repository, and come under their makers' terms.

### Build the image

```sh
cargo xtask bpi-m5-image --bootloader ~/Downloads/Armbian_26.11.3_Bananapim5_trixie_current_6.18.65_minimal.img.xz
```

(On a Windows PC with the build in WSL, the Downloads folder is `/mnt/c/Users/NAME/Downloads`.)
It builds the kernel and the system image (dev profile; `--release` for the release one; `--append`
and the desktop options as for `bpi-m5-sd`, [below](#the-kernel-command-line)) and writes
`target/vibeos/<profile>/rustpi-bpi-m5.img` (196 MiB) and `rustpi-bpi-m5.img.gz` beside it
(`-o FILE` writes elsewhere). It reports what it took from your file and the layout:

| Where | What | From |
|---|---|---|
| sector 0, bytes 0..440 | the bootloader's boot code | your file |
| sector 0, bytes 440..512 | disk signature `RPM5`, the partition table (two entries), 0x55AA | RustPi |
| sector 1 (byte 512) to the end of the chain (about 1.1 MiB on Armbian's) | Amlogic's boot chain and U-Boot | your file |
| then zeros up to 4 MiB | | |
| partition 1, from 4 MiB, 128 MiB | FAT32, label `RUSTPI`, bootable: `extlinux/extlinux.conf`, `rustpi/Image`, `rustpi/system.img`, `README.txt` | RustPi |
| partition 2, after it, 64 MiB | type 0xDA (vibeOS data), blank: the first boot grows it to the end of the card and formats it as `/data` | RustPi |

The image's `extlinux/extlinux.conf` names the files with absolute paths, `/rustpi/Image` and
`/rustpi/system.img`, which U-Boot reads from the partition's root (the way-2 files use
`../rustpi/...` instead, so that they also work under `/boot/`). Keep `rustpi\` at the root of
the `RUSTPI` drive when you update.

Nothing of your file's partition table or partitions goes into the image. The partition starts
at the first 4 MiB boundary after the bootloader (4 MiB for Armbian's). Windows shows only the
`RUSTPI` drive; the data partition has no file system a PC knows.

### Write it to a card

- **Windows**: balenaEtcher ("Flash from file", choose `rustpi-bpi-m5.img.gz` or `.img`, then the
  card), Raspberry Pi Imager ("Choose OS" -> "Use custom", then the card) or Rufus (choose the
  `.img`). From WSL the file is under `\\wsl.localhost\Ubuntu\home\...\target\vibeos\debug\`;
  copy it to a Windows folder first if the tool does not open it there. If Windows ever offers
  to format the card, say **Cancel**.
- **Linux**: `lsblk` to find the card (`/dev/sdX` or `/dev/mmcblkN`, the whole disk, not a
  partition), unmount it, then
  `sudo dd if=rustpi-bpi-m5.img of=/dev/sdX bs=4M conv=fsync status=progress`.
- **macOS**: `diskutil list` to find it, `diskutil unmountDisk /dev/diskN`, then
  `sudo dd if=rustpi-bpi-m5.img of=/dev/rdiskN bs=4m`.

Then put the card in the board, plug HDMI in, connect the serial console and power on
([what it should show](#boot-and-what-the-serial-console-should-show); the eMMC must not hold a
bootloader: [the boot order](#the-boot-order-emmc-first)).

### Update RustPi later

No need to write the card again. Build new files (`cargo xtask bpi-m5-sd DIR`, or
`bpi-m5-image` again and take them from its output), insert the card into your PC: the
**`RUSTPI`** drive Windows Explorer (or macOS, or Linux) shows is the boot partition. Copy the
new `rustpi\Image` and `rustpi\system.img` over the old ones (and `extlinux\extlinux.conf` if you
changed the command line), eject the card, done. The bootloader stays as it is.

U-Boot keeps **no saved environment** on this card: mainline's `bananapi-m5_defconfig` selects no
environment storage, so U-Boot starts with its built-in settings every time and `saveenv` at its
prompt writes nothing (`Saving Environment to nowhere... not possible`). Settings for RustPi
belong in `extlinux.conf`. (Armbian's U-Boot is built from that configuration; whether Armbian
changes it was not checked. The image keeps everything in front of 4 MiB exactly as in your file,
so it is no worse off than the Armbian card itself.)

### Not tried on a board yet

The image's layout follows U-Boot's documented way of writing the bootloader (440 bytes into
sector 0, the rest from sector 1) and was checked against Armbian's image byte for byte, but no
card made this way has been booted yet. To check on the bench: that the boot ROM starts U-Boot
from it (the U-Boot banner on the serial console), that distro boot finds
`/extlinux/extlinux.conf` on the FAT partition (`Scanning mmc 0:1...`, `Found
/extlinux/extlinux.conf`), and the points in [what to check](#what-to-check-on-the-bench).

## Way 2: files on a card that already boots U-Boot

This needs a card that boots mainline U-Boot on the BPI-M5 already (an Armbian card), and a way
to write to its boot filesystem. On an Armbian card that is the first (and only) partition,
**ext4**: a Linux PC mounts it; Windows and macOS do not, and WSL 2's `wsl --mount` is documented
not to take SD card readers. From any PC the easy way is to leave the card in the board, boot its
own Linux and copy the files over the network
([below](#over-the-network-with-the-card-in-the-board)).

### Build

```sh
cargo xtask bpi-m5-sd ~/rustpi-m5            # dev profile; add --release for the release one
```

It builds the kernel and the system image and writes:

```
~/rustpi-m5/
  extlinux/extlinux.conf   what U-Boot reads
  rustpi/Image             the kernel (a Linux arm64 Image, as U-Boot's booti wants)
  rustpi/system.img        all programs, loaded into RAM as the initrd
  README.txt               these copy and removal steps, short
```

### The kernel command line

The kernel command line (the `append` line of `extlinux.conf`, for both ways) is

```
hosttz=MIN deftheme=dark wallpaper=banana bootanim data=mmc0p2
```

`hosttz=` is this PC's time zone (a default: the board has no clock to keep one), the next three
are the RustPi look with the Banana Pi's wallpaper (the desktop also recognises the board by its
model, so logo, boot animation and texts are the Banana Pi's whatever this word says; a card
made before this still says `wallpaper=rustpi` and keeps the raspberry wallpaper until that word
is changed), and `data=mmc0p2` puts `/data` on the card's second partition: the image's data
partition (MBR type 0xDA), which the first boot grows to the end of the card and formats. A card
of way 2 (your Armbian card) has no such partition: the kernel says `no such device ... no /data`
and boots without one; it never writes anything else on a card. `--append mmc=ro` keeps even the
data partition read-only (a first boot you only want to look at); `--append data=sda` puts the
data volume on a USB stick instead (a blank one is formatted). Nothing names Bluetooth or a
network device.
The usual options add to it: `--append "debug"` (more kernel log), `--kbd fr`, `--theme light`,
`--res`, `--scale`, `--tz`. Edit the `append` line on the card afterwards just as well (one line,
no `$`: U-Boot would expand it).

### Copy to the card

Copy the two directories **`extlinux/` and `rustpi/`, side by side**, onto the card's boot
filesystem, either at its root or under `/boot/`. On an Armbian card (one ext4 partition; set
`MNT` to where your computer mounted it):

```sh
ls $MNT/boot/extlinux        # "No such file or directory"? good. Something there? move it aside:
# sudo mv $MNT/boot/extlinux $MNT/boot/extlinux.orig
sudo cp -r ~/rustpi-m5/extlinux ~/rustpi-m5/rustpi $MNT/boot/
sync
```

Why this works and wins over the card's own system: U-Boot's distro boot looks on the card's
bootable partition (else partition 1) for `/extlinux/extlinux.conf`, then `/boot.scr`, then
`/boot/extlinux/extlinux.conf`, then `/boot/boot.scr`, and starts the first it finds. Armbian
starts from `/boot/boot.scr`, so RustPi's `/boot/extlinux/extlinux.conf` comes first. The paths
inside `extlinux.conf` are relative to its own directory (`../rustpi/Image`), which is why the
same files work at the root and under `/boot/`. One catch: a `boot.scr` or `extlinux.conf` at
the **root** is found before anything under `/boot/`; if the card has one, put RustPi's
directories at the root as well.

#### Over the network, with the card in the board

No card reader and no ext4 support needed (this is the way from a Windows PC, where the build
runs in WSL): boot the card's own Linux on the board with Ethernet connected, and copy from the
PC (`USER@BOARD` is the login and address of the board's Linux):

```sh
scp -r ~/rustpi-m5/extlinux ~/rustpi-m5/rustpi USER@BOARD:/tmp/
ssh -t USER@BOARD 'sudo cp -r /tmp/extlinux /tmp/rustpi /boot/ && sync && sudo reboot'
```

The board then restarts into RustPi. To get back into the card's Linux for the next copy while
RustPi's `extlinux.conf` is in place, stop U-Boot's countdown on the serial console and start
the card's script by hand: `load mmc 0:1 ${scriptaddr} /boot/boot.scr; source ${scriptaddr}`.

While developing it is handier the other way round: copy only `rustpi/` (not `extlinux/`), so
the card keeps starting its own Linux, and start RustPi from the U-Boot prompt with the four
commands of [Boot by hand](#boot-by-hand-from-the-u-boot-prompt).

## Boot, and what the serial console should show

Open the adapter at 115200 8N1 (`picocom -b 115200 /dev/ttyUSB0`, PuTTY, ...), plug HDMI in,
then power on. In order (exact wording varies with the U-Boot version):

1. **U-Boot**: `U-Boot 2024.07 ... bpi-m5`, `Model: Banana Pi BPI-M5`, `DRAM: ...`, a few
   device lines, then `Hit any key to stop autoboot`. With HDMI connected, U-Boot's logo and
   console show on the screen too.
2. **Distro boot finds RustPi**: `Scanning mmc 0:1...`, `Found /boot/extlinux/extlinux.conf`,
   `Retrieving file: /boot/extlinux/extlinux.conf`, the label (`1: RustPi (vibeOS)`),
   `Retrieving file: /boot/extlinux/../rustpi/Image`, the same for `system.img`, then
   `append: hosttz=... deftheme=dark ... data=none`. On a card written from the image the files
   are at the partition's root and its `extlinux.conf` names them with absolute paths:
   `Found /extlinux/extlinux.conf`, `Retrieving file: /rustpi/Image`.
3. **booti**: `Moving Image from 0x8080000 to 0x8200000, end=...` (the kernel is moved to the
   next 2 MiB boundary), lines about the ramdisk and the device tree being loaded or relocated,
   then `Starting kernel ...`.
4. **RustPi**: its first line names the build, the exception level (EL2 is expected), where the
   kernel and the device tree are, and the command line:
   `RustPi 0.x.y (commit), vibeOS ...: entered at EL2, kernel at 0x8200000, DTB at 0x..., bootargs "..."`.
   Then the kernel log, then a shell prompt. On the screen: the boot animation, then the
   desktop.

### When it stops

| What you see | What it means | What to try |
|---|---|---|
| **Nothing at all** on the serial console | Wiring, voltage or speed; or the boot ROM found no bootloader (eMMC wiped and the card without U-Boot). | Swap RX and TX; check GND; 115200 8N1; check the card boots its own system first (for an image card: write the Armbian image you took the bootloader from to a card and see whether that one boots). U-Boot's logo on HDMI tells you whether U-Boot runs at all. |
| `U-Boot 2015.01` and Android starts | The vendor bootloader on the eMMC: see [the boot order](#the-boot-order-emmc-first). | |
| U-Boot runs, but the card's own system starts | U-Boot did not find RustPi's `extlinux.conf` before the card's `boot.scr`. | Look for `Found ...extlinux.conf` in the log. Check the location (a `boot.scr` at the root wins over `/boot/`), the name `extlinux/extlinux.conf` and that the card is the device scanned (`Scanning mmc 0:1`). |
| U-Boot prints **`EXTLINUX FAILED: continuing...`** | It found the file but could not boot from it. The lines just before say why: `Retrieving file: ...` followed by an error means a file is missing or in the wrong place (keep `extlinux/` and `rustpi/` side by side); `Bad Linux ARM64 Image magic!` means `Image` is damaged or not RustPi's. | Boot by hand (below) to see each step's result. Then U-Boot goes on to the card's own system. |
| **`Starting kernel ...` and nothing after** | U-Boot handed over; the kernel printed nothing. Either it does not find or drive this board's serial port (it reads the device tree's `stdout-path`, `serial0` = the `amlogic,meson-ao-uart` at 0xFF80_3000) or it stopped before its console came up (memory layout, device tree). | Check the build has the BPI-M5 support of your branch. Look at the tree U-Boot passes: at the prompt, `fdt addr ${fdtcontroladdr}; fdt print /chosen; fdt print /aliases`. Try the card's own DTB instead (below). A picture on HDMI that changes after `Starting kernel` means the kernel runs and only the serial port is the problem. |
| Kernel log, but **no picture** | U-Boot found no screen at power-on (plugged in later, or no mode it accepts), or the tree has no simple-framebuffer the kernel accepts. | Plug HDMI in before power-on; U-Boot's own logo should show first. The kernel log says which display it found. |

## Boot by hand from the U-Boot prompt

For debugging, stop the countdown (any key at `Hit any key to stop autoboot`) and run the steps
one at a time. First find the card and the files:

```
=> mmc list                      (the SD card is expected to be mmc 0)
=> part list mmc 0
=> ls mmc 0:1 /boot/rustpi       (or ls mmc 0:1 /rustpi on an image card, or if you copied to the root)
```

The commands below use the `/boot/` paths of way 2; on a card written from the image, leave
`/boot` out (`/rustpi/Image`, `/extlinux/extlinux.conf`).

Then load and start (load `system.img` last: `${filesize}` is the size of the last file loaded):

```
=> load mmc 0:1 ${kernel_addr_r} /boot/rustpi/Image
=> load mmc 0:1 ${ramdisk_addr_r} /boot/rustpi/system.img
=> setenv bootargs deftheme=dark wallpaper=banana bootanim data=none debug
=> booti ${kernel_addr_r} ${ramdisk_addr_r}:${filesize} ${fdtcontroladdr}
```

On this SoC family `kernel_addr_r` is 0x08080000 and `ramdisk_addr_r` 0x13000000
(`printenv kernel_addr_r ramdisk_addr_r` to check); `booti` moves the kernel to 0x08200000 and
needs the `:size` after a plain (non-U-Boot) ramdisk. `${fdtcontroladdr}` is U-Boot's own device
tree; to try the card's instead, load it first and pass `${fdt_addr_r}`:

```
=> load mmc 0:1 ${fdt_addr_r} /boot/dtb/${fdtfile}      (Armbian: amlogic/meson-sm1-bananapi-m5.dtb)
=> booti ${kernel_addr_r} ${ramdisk_addr_r}:${filesize} ${fdt_addr_r}
```

(Load the DTB before `system.img`, or `${filesize}` is the DTB's.) To test the extlinux file
itself: `sysboot mmc 0:1 any ${scriptaddr} /boot/extlinux/extlinux.conf`. To go on with the
normal boot: `run distro_bootcmd` or `boot`.

## Which device tree

RustPi takes its whole hardware description, its command line and the location of `system.img`
from the device tree U-Boot hands over. `extlinux.conf` has **no `fdt` or `fdtdir` line**, so
U-Boot passes **its own** tree (`fdtcontroladdr`): it is built from the same upstream BPI-M5
source as Linux's, it is always there whatever the card holds, and it matches the U-Boot that
fills it in. Before the jump U-Boot completes it: the RAM size, its firmware reservations, the
initrd location, the command line, and the HDMI (or composite) `simple-framebuffer` node in
`/chosen` with the picture's address and size (only when it set a screen up). `stdout-path`
(`serial0:115200n8`) and `/reserved-memory` come from the source tree.

U-Boot's tree differs from Linux's in a few places (no `mmc*` aliases, its own MMC compatible,
extra `reg` entries for the video and HDMI blocks, the Ethernet PHY reset). To boot with the
card's Linux DTB instead, add one line to the label in `extlinux.conf`:

```
	fdtdir /boot/dtb/
```

U-Boot then loads `/boot/dtb/${fdtfile}` (`amlogic/meson-sm1-bananapi-m5.dtb` on an Armbian card;
the path is from the partition's root) and falls back to its own tree if that file is missing.
`fdt /boot/dtb/amlogic/meson-sm1-bananapi-m5.dtb` names one file instead, but a missing file then
fails the whole label. The card's DTB must carry the `/chosen` framebuffer nodes for a picture
(recent Linux trees do; `fdt print /chosen` after loading it shows them, still `disabled` until
U-Boot fills them in at `booti`). Remove the line to go back.

## Playing a film

Put the film on the card's data partition (`/data`, for instance `/data/videos/`; over the
network: `wget` or `curl` from a shell, or SSH), then start **Video** from the launcher. It asks
for a file (it opens in `/data/videos`); the film starts at once. `video FILE` from the terminal
does not work: the app needs the launcher's `media` capability.

- A click on the picture or Space plays and pauses; Left and Right go back and forward 10 s, the
  slider anywhere; a double click or F fills the screen (the controls hide), Escape comes back;
  the folder button opens another film (the picture pauses and hides while the dialog is up).
- During a seek the picture area goes black for a moment (about 0.1 s at 720p, 0.25 s at 1080p):
  the decoder restarts, and the buffer on screen could be written meanwhile.
- The sound track is not played (no sound driver yet): the pictures follow the clock instead.

What plays: H.264 (AVC) in MP4/MOV/M4V, Baseline, Main and High profile, 8-bit 4:2:0, from 258 to
1920 pixels wide and up to 1088 lines, B pictures included (what phones, cameras and ffmpeg's
`libx264` make by default). What does not, with the reason in the window's status line: H.265,
VP9, AV1 and other codecs (not an H.264 film); High 10, 4:2:2 and 4:4:4 profiles; anything larger
than 1920x1088 (4K, 1440p); pictures 256 pixels wide or less (the decoder does not decode them:
an open problem); films whose picture size changes midway; a film whose pictures do not fit in
the 64 MiB the decoder keeps (a 1080p film with many reference pictures: `vdec=mem:96` makes room).
One film at a time on the whole machine: a second Video window says the decoder is in use.

Measured on the BPI-M2 Pro (release build, HDMI 1280x720, the window 960x540): a 720p30 High
profile film decodes at 300 pictures a second when nothing waits for it (3.3 ms each), a 1080p30
one at 141 (7.1 ms); played, both hold 30.00 pictures a second, none dropped or late, a seek shows
its first picture after 0.12 s (720p) or 0.25 s (1080p), and the whole machine is 1 % busy (the
app 0.5 % of one core, the desktop 0.3 %). Without the video plane (`vpu=off`) the app converts
and draws each picture itself: 720p still plays at its rate, at half a core.

## Back to the card's own system

A card written from the image holds RustPi only: write the Armbian image (or any other) to it
again. On a way-2 card: delete `extlinux/` and `rustpi/` from where you copied them (or rename `extlinux/` to anything
else), and rename `extlinux.orig/` back if you moved one aside. Nothing else on the card was
changed; the next boot starts the card's system as before. For one boot only, stop the countdown
and run the card's script by hand (`load mmc 0:1 ${scriptaddr} /boot/boot.scr; source
${scriptaddr}` on Armbian).

## What to check on the bench

These were taken from U-Boot's and Linux's sources and Banana Pi's documents, not seen on a
board yet:

- CON2's voltage (3.3 V expected) and pin order.
- That a card written from `bpi-m5-image` boots at all: the bootloader bytes are Armbian's, put
  where U-Boot's documentation puts them (440 bytes in sector 0, the rest from sector 1; Armbian
  itself writes 442 into sector 0), but no such card has been tried. If U-Boot does not start
  from it while the Armbian card does, report it.
- That U-Boot's distro boot takes the image's FAT32 partition (bootable flag set, type 0x0c) and
  finds `/extlinux/extlinux.conf` there.
- That the SD card is `mmc 0` in U-Boot and that `Scanning mmc 0:1` finds the files.
- Way 2 only: that U-Boot's FAT and ext4 readers take the `../rustpi/...` paths (read from their
  source; the manual boot above works without them, with paths from the partition's root). The
  image card's `extlinux.conf` uses absolute paths (`/rustpi/Image`) and does not depend on it.
- The framebuffer U-Boot reports (`fdt print /chosen` is only filled in at `booti`; the kernel log
  shows what it got) and that the picture stays up after the jump.
- The exception level at kernel entry (EL2 expected) and that the first kernel line appears.
