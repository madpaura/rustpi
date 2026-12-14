# Raspberry Pi 4 port: plan

RustPi on the Raspberry Pi 4 Model B (BCM2711, 4x Cortex-A72). This file is the plan and the
record of what the board showed; it changes as the port goes.

**Decisions (2026-12-12):** the Pi 4's closed firmware files join the Pi 3's under `firmware/rpi/`
(hard rule 1 covers both); one card image per model (`rustpi-<version>-rpi4b.img.gz` next to the
Pi 3's); 4 GB boards first.

## The bench board

- Raspberry Pi 4 Model B Rev 1.5, 4 GB (revision code `c03115`), bootloader EEPROM of
  2026-11-17, VL805 firmware in the EEPROM.
- **JTAG works** with the Pi 3's FT232H wiring (same header pins, `enable_jtag_gpio=1`):
  OpenOCD 0.12 with `xtask/jtag/rpi4-ft232h.cfg` finds the DAP `0x4ba00477` and the four
  Cortex-A72 cores (6 breakpoints, 4 watchpoints each); halting and resuming a core under Linux
  works.
- QEMU 10 has a `raspi4b` machine (revision 1.5): GIC-400, timer, UART, mailbox; useful for the
  first milestone and for CI.

## What the board showed (M0, 2026-12-12)

- **RustPi boots on the Pi 4 over JTAG** (`cargo xtask rpi4-jtag boot --system`): 3903 MiB of RAM
  (both of the firmware's ranges: below the 1 GiB hole and 3 GiB above it), the GIC-400 with 256
  lines, the generic timer at 54 MHz, 4 CPUs through the spin table, init and the shell.
  The same kernel boots QEMU `raspi4b` to the desktop (`cargo xtask run --board rpi4`).
- Two kernel fixes were needed: the interrupt controller is the one the root's
  `interrupt-parent` names (the BCM2711 tree keeps a BCM2836 local controller node), and the GIC's
  registers go through `/soc`'s `ranges` (bus 0x40041000 = physical 0xff841000).
- **The firmware starts a kernel in 64-bit mode only if it looks like one:** Raspberry Pi OS's
  `start4.elf` started a bare stub, and one with a minimal arm64 header (4 KiB image size in a
  104-byte file), in AArch32 Hyp mode despite `arm_64bit=1` (a 32-bit armstub at 0). With a
  header like the kernel's (image size = file size, flags 0xa) and our pinned firmware it starts
  in AArch64, at the 2 MiB-aligned 0x200000 whatever `kernel_address` says.
- The JTAG stub lives on the Raspberry Pi OS card, next to its files (`rpi4-jtag card`,
  `vibeos-card.sh BOOTDIR jtag|rpios`), with vibeOS's own `start4.elf`/`fixup4.dat`/device tree
  through `start_file`/`fixup_file`/`device_tree`.
- JTAG at 1 MHz (4 MHz gives sticky DAP errors on flying leads): loading kernel + system image
  (16.8 MiB) takes about 230 s.
- **Next blocker (M1): DMA address limits.** `/soc`'s `dma-ranges` maps only the first 1 GiB for
  the VideoCore and the legacy DMA masters; the mailbox's request buffer landed at 0xfaf3a000, so
  every firmware call fails (no clock, no framebuffer: "display: none"). `DmaBuf` must allocate
  below the bus's limit.

## PCIe, USB and entropy (M1, 2026-12-13)

- **PCIe** (`kernel/src/drivers/pci/brcmstb.rs`): the BCM2711 root complex is not ECAM: its own
  config space is its first 4 KiB of registers, the VL805 behind it is reached through
  `EXT_CFG_INDEX`/`EXT_CFG_DATA`. Bring-up as Linux's `pcie-brcmstb`: reset, SerDes, bus
  interface, inbound BAR2, outbound window 0, root port as a bridge, PERST# released; the link
  comes up gen 2 x1. INTx through the GIC (SPI 143 = INTID 175); MSI not used.
- **RAM sits at PCIe 0x4_0000_0000**, not 0: the firmware's tree says
  `dma-ranges = <0x02000000 0x4 0x0 0x0 0x0 0x1 0x0>`. A device's DMA address is the physical
  address plus that (`PciDevice::dma_offset`); with offset 0 the VL805 latched host system
  errors and its event writes vanished.
- **Not cache-coherent** (no `dma-coherent`): the xHCI driver's non-coherent path (the Banana
  Pi's) is used (`PciDevice::dma_coherent`).
- **VL805 firmware**: the board keeps it in the bootloader's EEPROM, and our PCIe reset clears
  it from the chip; mailbox tag 0x00030058 with the function's address makes the VideoCore load
  it again before the xHCI driver starts.
- USB: the VL805's USB 2 root port leads to a VIA hub (2109:3431); keyboards and mice behind it
  work (HID).
- **Entropy**: `brcm,bcm2711-rng200` (`drivers/bcm2711_rng200.rs`): warm-up 256 Kibit, FIFO
  read, a health-test lockout restarts it. The CSPRNG seeds from it.

## SD card (EMMC2)

- `drivers/bcm2711_emmc2.rs`: the slot is the BCM2711's EMMC2, a standard SDHCI 3.0 (not the Pi
  3's SDHOST; GPIO 48-53 are not involved). 32-bit register accesses only, ADMA2 into a 64 KiB
  bounce buffer below the DMA limit, Auto CMD12, interrupt-driven. Base clock from the
  firmware (clock 12: 100 MHz on the bench board); 4-bit, high speed at 50 MHz.
- On the bench board: a 64 GB SDXC card read at 19 MB/s (`sdbench`: 32 MiB twice, identical).
  Writes by ADMA2 are not yet checked on the board (the bench card has no 0xDA partition: it
  is only ever read); QEMU checks them by programmed I/O.
- QEMU `raspi4b`: its EMMC2 model has no ADMA2 (the driver then uses the data port) and `if=sd`
  plugs the card elsewhere, so xtask attaches it with
  `-device sd-card,bus=/generic-sdhci/sd-bus` (EMMC2 is the first generic SDHCI).

## Ethernet (GENET v5)

- `drivers/genet.rs`: `brcm,bcm2711-genet-v5` at 0xfd580000 with a BCM54213PE PHY at MDIO
  address 1, `rgmii-rxid`. Register model of Linux's and U-Boot's `bcmgenet`. The descriptors
  live on the chip (three words each, 256 per direction), so only the frame buffers are in RAM.
  Ring 16 is the default ring. The hardware's producer/consumer indices cannot be reset to 0:
  the driver starts from where it finds them and tracks the descriptor position on its own.
- The PHY's interrupt is not wired: the link is read once a second (as Linux does on the Pi 4,
  and as `dwmac`). For `rgmii-rxid` the PHY skews RXC (AUXCTL misc shadow) and does not delay
  GTXCLK (shadow 0x03); the MAC's own transmit delay stays on (`ID_MODE_DIS` clear).
- On the bench board: gigabit link, DHCP, a 1920x1080 `capture` in 0.6 s, `bench net` 147 Mbit/s
  down / 185 up with the PC on WiFi (the PC's link is the limit there).
- **The MAC is in reset after a cold boot from the SD card** (2026-12-13): `SYS_RBUF_FLUSH_CTRL`
  bit 1 (Linux: `umac_sw_rst`, a "bad default") holds it, and its registers then answer with a
  bus error. The driver used to flush the transmit FIFO (`UMAC_TX_FLUSH`) before resetting the
  MAC: harmless after a network boot (the bootloader had used the controller), but from the card
  the write raised an SError. The kernel runs with SErrors masked, so it was taken by the next
  program to enter userspace: init (or the compositor) was killed, the screen stayed on the
  firmware's splash, at random-looking moments (1 boot in 3 after a power-on, every boot after a
  watchdog reset). Found by checking `ISR_EL1.A` (an SError pending) at every log line and
  between the driver's steps; now nothing of the MAC is touched before the reset bit is clear
  (15 of 15 card boots fine, 0 before).

## WiFi (CYW43455)

- The same chip as the 3 B+ on the same Arasan SDIO controller (GPIO 34-39). Two bugs the B+
  had too, found here: the CR4 bank-info register is at 0x44, not 0x48 (the RAM came out as
  64 KiB instead of 800), and the core is now halted before it is sized, as Linux does.
- The Pi 4 needs its own calibration file (`brcmfmac43455-sdio.raspberrypi,4-model-b.txt`): with
  the B+'s `boardflags3` the firmware runs but the chip's HT clock never comes up.
- The SDIO controller shares its interrupt (GIC SPI 126) with EMMC2: `irq::register_shared`,
  and each handler checks its own controller's status first.
- The firmware must have its own WPA supplicant (`idsup` in its feature string): the driver
  joins with `sup_wpa`. linux-firmware's 7.45.286 (20261124) dropped it (`sup_wpa` refused,
  -23 "unsupported"), so the 43455 firmware is pinned to 7.45.234 (snapshot 20250317).
- On the bench board: joined the home network saved on a RustPi USB stick's `/data` in 2 s,
  DHCP over WiFi, pings and a screen capture over it; the boot scan (`wifiscan`) found 8
  networks.

## Bluetooth (CYW43455)

- The B+'s path (BCM4345C0 patch, CTS/RTS on GPIO 30/31, the PL011 on GPIO 32/33), with
  `bt=on`. Not GPIO 43: on the Pi 4 it is the boot EEPROM's SPI chip select (`SPIFLASH_CE_N`),
  where the Pi 3 has the chip's 32 kHz clock.
- The address is the firmware's (`local-bd-address` in the tree's Bluetooth node, which the
  Pi 4's firmware fills), else the Pi 3's derivation from the serial number.
- On the bench board: patched to Bluetooth 5.0 at 921600 baud, ready in 1.4 s; pairing a
  device not yet checked.

## VCHIQ and the VideoCore's codecs

- `brcm,bcm2711-vchiq`: the same doorbells and slot protocol (version 8); slots and fragments
  stay below the 1 GiB the VideoCore's 32-bit view reaches (`mm::dma`).
- **Bulk pagelists are 36-bit on the BCM2711** (Linux's `use_36bit_addrs`): each run is
  (physical address >> 4) | (pages - 1), at most 256 pages, with plain physical addresses, so
  user buffers anywhere in RAM work. With the Pi 3's 32-bit form the firmware read and wrote
  the wrong memory: the encoders made valid-looking streams from garbage, the JPEG started
  with zeros. The pagelist's own address in the bulk message stays a 32-bit bus address.
- On the bench board, `vcenc test`: H.264 60 frames of 640x360 in 0.8 s, JPEG 1280x720 encoded
  in 33 ms and decoded in 42 ms with a mean luma difference of 0. Sound (the `AUDS` service)
  and the Video app are not yet checked; the HVS5 (video planes) is not driven: the Video app
  falls back to converting pictures itself.

## HVS5 (page flips and the hardware cursor)

`bcm2835_hvs.rs` drives the BCM2711's HVS5 (`brcm,bcm2711-hvs`, `disabled` in the firmware's
tree: the firmware set the mode and runs the channel; the driver takes its list pointer, as
on the Pi 3). What differs from the Pi 3's HVS, read over JTAG from the firmware's own list:

- List memory starts at byte 0x4000 of the HVS window (0x2000 on the Pi 3); the firmware's list
  sits at word 4.
- `DISPCTRLn` holds the width in bits 28:16 (23:12 on the Pi 3), the height in 11:0.
- Planes are 8 words, not 7: control 0 (unity in bit 15, pixel order and alpha/RGB expansion
  0x5800, format), position 0 (y in 29:16, x in 13:0), control 2 (alpha mode in 31:30,
  premultiplied in bit 29, a 12-bit plane alpha in 15:4), the source size, context, pointer,
  pointer context, pitch. The firmware's screen plane: `0x4800d807 0 0x4000fff0 0x04380780
  ctx ptr ctx 0x1e00`.
- The screen's PixelValve is the enabled one of PixelValve 2 (HDMI0) and 4 (HDMI1) showing
  the screen; the HDMI PixelValves move two pixels a clock (active width 960 for 1920).
  PixelValves 1 and 4 share an interrupt line.
- The scanout buffers come from below the DMA limit (`Framebuffer::new_dma`): the HVS reads
  RAM through the 0xC0000000 alias of the first GiB.
- On the bench board (HDMI1, 1920x1080): channel 0 on our lists, flips completing, the cursor
  plane where the pointer is; the picture and pointer checked on the monitor.
- Video planes (scaled YUV pictures, the animations' ARGB planes) with the HVS5's words from
  Linux's vc4 driver (`vc4_plane_mode_set`, generation 5): control 0 with alpha and RGB
  expansion, position 0 without alpha, control 2 (the alpha mode: fixed for YUV, pipeline and
  premultiplied for ARGB; a 12-bit plane alpha), the source size without alpha bits; line
  memory in 128-byte steps of 4 pixels a word, allocations of 64 words. The scaler (PPF/TPZ),
  colour-matrix and filter-kernel words are the Pi 3's. On the bench board the Sintel trailer
  (1080p H.264) plays zero copy: drawing 0.135 ms a picture instead of about 10 ms, 1 late in
  120; the picture checked on the monitor.
- Sound: the firmware's audio service (`AUDS`) numbers the Pi 4's destinations 0 automatic,
  1 headphones, 2 HDMI0, 3 HDMI1 (as Raspberry Pi's Linux driver does), and its automatic
  choice does not follow a monitor on HDMI1 (silence on the bench board). The HVS driver
  records the screen's port (`display.hdmi_port`, from its PixelValve) and `vibe_rt::audio`
  sends HDMI and automatic there; the trailer's AAC sound checked on the monitor.
- **Plane budget**: the HVS5 drops HDMI over and over (the monitor goes off and on, the mouse
  seems stuck) when its planes read more than it can fetch. Its status bits do not show it
  (the firmware, which keeps the HVS's interrupts, clears them; "output buffer low" is set
  even for the bare desktop), so the budget is calibrated by eye: bytes the planes read per
  output line (a plane reads its whole source while drawing its own lines, so a small window
  over a 1080p picture costs most): two 1080p videos at about 2:1 (11.8 KB) steady; three at
  2:1 (17.7 KB) or two at about 4:1 (21 KB) drop out. Limit 12.5 KB. The kernel places
  planes from the top and stops at the first that does not fit; the compositor draws the
  videos left out itself (`user/compositor/src/videodraw.rs`: their current picture scaled
  into the window's transparent area, under the client's controls, not into the areas of
  videos stacked above), so every video shows; those cost CPU and may drop frames.
- **Why the fallback is slow, and two ways to fix it** (not done yet; the user chose to keep
  it for now). The compositor reads the picture from VideoCore memory (`VC_BUFFER`), which it
  maps non-cacheable: about 50 MB/s on the Pi 4 with 8-byte loads (NEON's 64-byte loads were
  three times slower). A row of a 1080p picture's three planes costs about 75 us, so a
  960x540 video drawn this way takes about 40 ms a frame (the compositor's log says so every
  ten seconds), and the compositor, one thread, keeps up with one such video at most.
  1. *The app draws its own picture* (preferred): the compositor tells the client its video
     has no plane (a new `vibe_proto` event); the Video app switches that video to its CPU
     path, which already exists for displays without planes: the VideoCore copies each
     picture into ordinary cached memory by DMA (bulk transfer) and the app scales it into
     its window on its own thread (about 10 ms for 1080p measured earlier). Smooth, costs
     a core per such video, leaves the compositor alone. Work: the event, `vibe_app`, and
     switching the decoder's output between zero-copy and copied buffers mid-stream (the
     app's `reformat` path re-creates the output buffers).
  2. *Cached reads in the compositor*: the kernel maps `VC_BUFFER` VMOs cacheable for a
     reader that asks (a `vm_map` flag) and the reader cleans and invalidates the rows it is
     about to read (`DC CIVAC`, allowed at EL0 with `SCTLR_EL1.UCI`), roughly ten times
     faster. Smaller change, but an ABI flag, a window where a line fetched speculatively
     between the invalidate and the read is stale (a rare wrong pixel), and all fallback
     drawing still on the compositor's one thread.
- `gpu_mem=256` on the Pi 4 (card and network boot): the Pi 3's 128 MiB leave room for three
  1080p decoders (about 35 MiB each); the fourth was refused.
- Mode switches take the Pi 3's path (the firmware sets the timing, the driver checks the
  channel and the PixelValve): 1920x1080 -> 1280x720 in 0.2 s and back in 0.3 s on the bench
  board, both checked on the monitor.

## HEVC (H.265) decoding

The Pi 4's firmware has no H.265 decoder for us: H.265 runs on a separate block
(`brcm,bcm2711-hevc-dec`, `codec@7eb10000`, registers and an interrupt controller) driven
from the ARM side. Linux's driver (`drivers/media/platform/raspberrypi/hevc_dec`, GPL-2.0, Raspberry
Pi Ltd, from the Cedrus driver's structure) is the only description of it; it is read for reference,
not copied into MIT code. There is no H.265 encoder on the Pi 4 (the firmware's H.264
encoder stays the only one). Plan:

1. **`vibe-hevc`** (done, MIT, from the H.265 specification): everything the block wants from
   the bitstream, which it does not parse itself: parameter sets, slice headers (with the
   slice data's offset counted in escaped bytes: the block reads the bitstream with its
   emulation prevention bytes), reference picture sets, POC, reference lists, output order.
   Checked element by element against ffmpeg's `trace_headers` on x265 streams; what x265
   never writes (tiles, long-term references, predicted RPS sets, list modification) on
   streams written bit by bit in `tests/synthetic.rs`; damaged headers on 30 000 mutations.
2. **The block** (done, 2026-12-13): bit-exact on the board. The kernel side is MIT
   (`kernel/src/drivers/hevc_dec.rs`, syscalls `HEVC_OPEN`/`HEVC_DECODE`): it owns the block
   (firmware clock 11 at its maximum while a program holds it), the intermediate buffers
   (prediction units, coefficients: grown and phase 1 run again when the block says they ran
   out) and every physical address. Userspace sends a phase-1 command list that the kernel checks
   against `vibe_abi::hevc::check` (a register whitelist; the bitstream named by an offset into a
   `VC_BUFFER`, bounded) and picture buffers that are `VC_BUFFER` VMOs whose size it checks
   against the picture. The lists are built by **`vibe-hevc-rpi`**, which follows Linux's driver
   closely and is therefore a **separate GPL-2.0-or-later crate** (decision of 2026-12-13;
   `libs/hevc-rpi/COPYING.md`): only programs that link it (`/bin/hevcdec`, later the Video app)
   are GPL; the kernel is not. Its `session` module is the whole decoding loop (parameter sets,
   POC, DPB slots, output order) as a pure library: x265 streams run through it on the host and
   every job passes the kernel's check.

   Checked on the bench board with `/bin/hevcdec test` (launcher "H.265 check"; it decodes every
   file in `/data/hevc` and writes one SHA-256 per output frame): every frame of eight x265
   streams identical to ffmpeg's decode (all-intra, P, B, wavefronts, 1920x1080, weighted
   prediction, signalled scaling lists, Main 10; 285 frames). Speed of the block alone:
   247 pictures/s at 1080p, 2000 to 5000 at 320x240 (the test pattern; real video is harder).
   Not covered by those streams: tiles, long-term references, several slices without wavefronts
   (x265 writes none of them; the parser's synthetic tests cover the headers).
3. **Playback** (done, 2026-12-13): `DISPLAY_VIDEO` takes SAND pictures (`VIDEO_SAND8`,
   `VIDEO_SAND10`) and the HVS5 scans them out as they are (vc4's `HVS_PIXEL_FORMAT_H264` and
   `YCBCR_10BIT`, tiling 128B, both pitch words the column height, the chroma pointer at its
   rows); the compositor's CPU fallback reads them too. The Video app plays H.265 MP4
   (`user/video/src/hevc.rs`): one picture per sample through the session, the slots mapped
   onto a pool of `VC_BUFFER`s that grows while the window still holds a slot's old buffer
   (12 for the Sintel trailer). Pictures a bump outputs are queued *before* the picture that
   takes their slot is decoded (first version: after, which overwrote them: half the frames
   came late). On the bench board: the Sintel trailer re-encoded with x265 (1080p24, CRF 24,
   AAC sound) at 24 pictures/s, none late, 3.5 ms per picture on the block (Main 10: 3.9 ms);
   every one of its 1253 frames identical to ffmpeg's (`hevcdec`). Seeking works. Not checked
   from here: how the picture looks (screen captures do not include video planes).
4. **Several videos at once** (2026-12-13): the block is shared, not given to one program:
   any number of decoder handles, a picture at a time (the kernel's lock covers both phases),
   the clock up while one is open; the intermediate buffers are sized for each picture (a 4K
   video after a small one). Two Video windows (the 8-bit and the Main 10 trailer) each played
   at 24 pictures/s, none late. **4K60**: the block decodes 3840x2160 in 13.8 ms (76 pictures/s
   alone; 182 frames identical to ffmpeg's), so a 4K60 clip played fullscreen at 60 pictures/s
   (3 late in 300) while a 1080p24 video went on in another window: about 90 % of the
   block's time. In a small window a 4K picture is over the HVS5's per-line budget (it reads
   the whole source for a few output lines) and falls back to the compositor, which is far too
   slow at 4K: fullscreen it (or any window at least half the picture's size) fits.

## Card image

`cargo xtask rpi4-image` writes `target/vibeos/<profile>/rustpi-rpi4b.img` and `.img.gz`: the
Pi 3 card's layout (`rpi3card::card`: FAT32 boot partition at 4 MiB, a blank 0xDA data
partition behind it, grown to the card's end at first boot) with the Pi 4's firmware
(`start4.elf`, `fixup4.dat`, `bcm2711-rpi-4-b.dtb`, `overlays/disable-bt.dtbo`), its own
`config.txt` and the Pi 3's command line (`data=mmc0p2,sda2 bt=on`). Write it with
`cargo xtask rpi3-flash /dev/sdX --image target/vibeos/release/rustpi-rpi4b.img`. Checked in
QEMU `raspi4b` (the image enlarged to 512 MiB on EMMC2: partition grown, `/data` formatted and
mounted), and on the bench board (2026-12-13, the 0.10.0 image on a 64 GB card): boots to the
desktop. That board's EEPROM tries the network first (`BOOT_ORDER=0xf12`, for network boot): with
no TFTP server it shows the bootloader's screen until the SD card is chosen, then boots it. With
the default order (SD first) the card boots straight away.

## Network boot (the development loop)

`cargo xtask rpi4-netboot --serial a9345682` builds the kernel and system image into
`target/vibeos/release/tftp-rpi4` (with the board's serial-number directory) and prints the
`dnsmasq` command that serves it; `cargo xtask rpi4-jtag reset` then reboots the board into it,
and `rpi4-jtag log` reads the kernel's log (JTAG stays enabled in the netboot `config.txt`).

The bench board's EEPROM (set from Raspberry Pi OS with `rpi-eeprom-config --apply`; the
original is `vibeos-eeprom-boot.conf.orig` on the card): `BOOT_ORDER=0xf12` (network, then the SD
card), `DHCP_TIMEOUT=5000`, a fixed address and the TFTP server (`CLIENT_IP=192.168.68.111`,
`SUBNET`, `GATEWAY`, `TFTP_IP=192.168.68.100`, the PC). Why fixed: the PC is on WiFi and the
router does not pass the Pi's DHCP broadcasts from its wired ports to WiFi (proxy DHCP never
heard them), and with the router's DHCP the bootloader gave up within its timeout. With no
TFTP server running, the board boots the SD card (the JTAG stub) about 5 s later.

TFTP is one block per round trip: over WiFi the 15 MiB system image takes about 46 s, a whole
cycle about a minute (JTAG: about 4 minutes). A wired PC would be several times faster.

## Priorities

P0: boots to a kernel log. P1: a usable desktop (storage, USB input, display, Ethernet).
P2: parity with the Pi 3. P3: beyond the Pi 3. Sizes: S days, M about a week, L more.
"Reuse" means existing code covers most of it.

### 1. Build, boot and tooling
- **P0 S** Pi 4 firmware: `start4.elf`, `fixup4.dat`, `bcm2711-rpi-4-b.dtb` (no `bootcode.bin`: the
  EEPROM boots), pinned in `firmware/rpi/fetch.sh` with the Pi 3's.
- **P0 S** `config.txt` for the Pi 4: 64-bit, kernel address, GIC, UART, initramfs.
- **P0 M** xtask: the `rpi3-*` commands for the Pi 4 too (`sd`, `jtag` with a Pi 4 stub card,
  `image`, `flash`).
- **P0 S** `--board rpi4` on QEMU `raspi4b`.

### 2. Core platform
- **P0 reuse** GIC-400 (the GICv2 driver), the generic timer (54 MHz), secondary CPUs through the
  firmware's spin table (as on the Pi 3).
- **P0 S** Memory: two RAM ranges on 4 GB boards (below and above the 1 GB hole); the firmware's
  reservations.
- **P1 M** DMA address limits: some devices reach only the first 1 GB (legacy DMA, VCHIQ, the
  WiFi SDIO controller), PCIe 3 GB. The frame allocator has no such limits today: an allocation
  below a limit, or bounce buffers. Cross-cutting.
- **P1 S** Watchdog, reset and power-off (`brcm,bcm2711-pm`, the Pi 3's block).
- **P2 S** CPU clock governor and the under-voltage warning (firmware mailbox, as on the Pi 3).
- **P3 M (built blind)** 8 GB boards: RAM above 4 GB, 32-bit DMA devices. Audited: RAM comes from
  the device tree's ranges, every device with an address limit allocates below it (`mm::dma`, the
  lowest window: 1 GB on the Pi 4) and everything else may live anywhere; the whole QEMU suite passes
  with 8 GiB (`--mem 8192`). Not yet seen on an 8 GB board.
- **P3 M (built blind)** Dual HDMI and 4K: the second port as a second HVS instance
  (`bcm2835_hvs::register_second`, `max_framebuffers=2`, `hdmi1=off`), the desktop extended or
  mirrored (CLAUDE.md, "Several screens"); 2560x1440 and 3840x2160 at 30/60 Hz in the EDID table,
  `hdmi_enable_4kp60=1` (port 0), port 1 capped at 340 MHz (4K30). Board checks to do: a monitor on
  each port (log lines `hvs: display 1 on HDMI 1`), 4K60 on port 0, the video budget at 1440p and 4K.

### 3. Debugging and testing
- **P0 done** JTAG (above).
- **P0 S** `rpi4-jtag boot/log/gdb`.
- **P0 S** Serial console on the header (pins 8/10/6, a 3.3 V USB-serial adapter); the mini UART's
  clock is the Pi 4's core clock.
- **P1 S** Screen capture and remote input for checks on the board.

### 4. Storage
- **P1 M** SD card: EMMC2 (`brcm,bcm2711-emmc2`), a standard SDHCI on `vibe-mmc`, DMA within its
  address limit. Early boots load `system.img` through the firmware.
- **P1 reuse** USB sticks, once USB works.
- **P2 S** Booting from a USB stick (the EEPROM does it); `/data` on the stick.

### 5. USB and input
- **P1 L** BCM2711 PCIe root complex (`brcm,bcm2711-pcie`): not ECAM; reset, link, outbound and
  inbound windows, configuration access through its index registers, interrupts.
- **P1 S** After a PCIe reset, the firmware call that reloads the VL805's firmware.
- **P1 M** USB on the VL805's xHCI: the existing xHCI driver (QEMU, Banana Pi), then keyboards,
  mice, hubs and storage as today.
- **P3 M** USB 3 SuperSpeed hubs and devices; the USB-C port in host mode.

### 6. Display
- **P1 S-M** Firmware framebuffer (mailbox) with a software cursor, on HDMI0.
- **P2 L** HVS5: page flips without tearing, hardware cursor, video planes (the Video app's zero
  copy).
- **P2 S** Mode switching and EDID through the firmware.
- **P3 M** Both HDMI outputs, 4K.

### 7. Networking
- **P1 M-L** Ethernet: GENET v5 MAC and the BCM54213PE PHY: a pure library plus a kernel driver,
  like `vibe-gmac`.
- **P2 S-M** WiFi CYW43455 on the SDIO controller: the B+ code path (never run on a board) and the
  Pi 4's NVRAM file.
- **P2 S** Bluetooth: `BCM4345C0.hcd` is already in `firmware/rpi/brcm`.

### 8. Header and board I/O
- **P1 S** Hardware random numbers: `brcm,bcm2711-rng200`. Without it SSH and HTTPS fail closed.
- **P1 S** GPIO: the BCM2711's pull registers (`GPIO_PUP_PDN_CNTRL`) instead of the GPPUD
  sequence; edge interrupts through the GIC.
- **P2 S** I2C, SPI, PWM, mini UART: the Pi 3's blocks; clock dividers, the PWM/audio exclusion.
- **P2 S** LEDs: ACT on GPIO 42, PWR through the firmware; power button and clock chip carry over.
- **P3 S** The extra UARTs and I2C/SPI buses; CEC.

### 9. Media
- **P2 S-M** VCHIQ on the BCM2711 (slots below 1 GB: needs the DMA limits).
- **P2 M** Hardware H.264 decode and sound (the firmware's services); video through the CPU path
  until HVS5.
- **P3 S** Camera, encoders, JPEG decode.

### 10. System and apps
- **P1 S** `hwinfo` board table (revision codes, support level); branding for "Raspberry Pi 4".
- **P2 S** Settings pages that assume Pi 3 hardware (sound outputs, network devices).
- **P2 S** Benchmarks and boot times for the README.

### 11. Docs and release
- **P0 S** This file; the Pi 4 in `CLAUDE.md`'s platform section.
- **P1 S** `docs/rpi4.md` (user guide); the README's hardware table.
- **P2 S** The Pi 4 card image in the release workflow (experimental at first).

## Milestones

| | Goal | Contents |
|---|---|---|
| M0 (done) | Kernel log on the Pi 4 and QEMU `raspi4b` | firmware, tooling, GIC, timer, SMP, memory, mailbox, UART |
| M1 (done) | Desktop with keyboard and mouse | framebuffer, PCIe + xHCI, SD card, RNG, GPIO |
| M2 (Ethernet, WiFi: done) | Network and a release | Ethernet, header parity, LEDs, card image (experimental) |
| M3 (WiFi, Bluetooth, codecs, HVS5, sound: up) | Pi 3 parity | WiFi, Bluetooth, sound, video, HVS5 |
| M4 (USB 3, extra buses: up; 8 GB, dual HDMI: built, not seen) | Beyond | 8 GB, USB 3, dual HDMI, extra buses |
