# Raspberry Pi 3 port — milestone 1: serial shell

Goal: the unchanged kernel + system image boot to the vibeOS shell on the serial console of a
Raspberry Pi 3 (BCM2837, 4x Cortex-A53, 1 GiB), first on QEMU `-M raspi3b`, then on the board.
No display, input, storage or network in this milestone (later: framebuffer, SDHCI, USB/DWC2,
USB Ethernet). The QEMU `virt` target must keep working exactly as before.

## Status (2026-12-05)

Milestone 1 works on QEMU `-M raspi3b` (`cargo xtask run --board rpi3 --headless`):
`irq: BCM2836 local + armctrl, 128 interrupt lines`, `smp: 4 CPUs online` (spin-table),
`bcm2835-rng: entropy source ready` + `random: CSPRNG seeded`, shell answers `uname`/`ps`/`mem`,
`time sleep 1` = 1.01 s, `poweroff` and `reboot` end QEMU through the PM watchdog.
`virt` unchanged: desktop screenshot identical, `cargo xtask test` reaches the same point as before
the port (25 tests, then the x86-TCG timing bound in `heap_survivors_stay_together`).
`cargo xtask test --board rpi3`: 39 tests pass, then a timing bound
(`console::tests::kernel_lines_dropped_in_irq_context_are_counted_and_reported`, 43 ms handler
under 4-CPU TCG on x86); GIC-only and virtio/display tests skip.
Not yet tried on a real board.

Milestone 2 (display, no input yet) works on QEMU: `drivers/bcm2835_mbox.rs` talks to the
VideoCore firmware over the mailbox property channel (interrupt driven, request buffer cleaned and
invalidated, bus address from `/soc` `dma-ranges`), `drivers/bcm2835_fb.rs` asks it for a 32-bit
framebuffer (`res=WxH`, else the display's size) that `lfb` registers as a fixed-mode display
(`display=bcm2835`). `cargo xtask screenshot --board rpi3 [--res 1280x800]` shows the desktop with
the right colours. Next: USB (DWC2 host controller, hubs, HID) for keyboard and mouse.

## What the Pi 3 changes (found in the code)

| # | Assumption in the code today | Pi 3 reality | Where |
|---|---|---|---|
| 1 | `Node::interrupts()` decodes 3-cell GIC specifiers | No GIC. Two controllers with 2-cell specifiers: `brcm,bcm2836-l1-intc` (per-core "local", at 0x4000_0000) and `brcm,bcm2836-armctrl-ic` (peripherals, chained into local IRQ 8). `interrupt-parent` is inherited from ancestors (`/soc`). | `libs/fdt/src/lib.rs:347` |
| 2 | `reg` addresses used as written (no `ranges`) | Peripherals are described at bus addresses 0x7E00_0000, translated by `/soc` `ranges` to 0x3F00_0000 | `libs/fdt/src/lib.rs:16` |
| 3 | Interrupt controller = GICv2/v3 enum | Need a third controller: IPIs via local mailboxes, timer via local per-core routing, devices via armctrl banks | `kernel/src/arch/aarch64/gic/`, `kernel/src/irq/mod.rs` |
| 4 | Secondary CPUs only via PSCI `CPU_ON` (`x0` = boot block) | `enable-method = "spin-table"`, `cpu-release-addr` 0xd8/0xe0/0xe8/0xf0; cores wait at **EL2** with no argument | `kernel/src/smp.rs:51`, `boot.rs` secondary path |
| 5 | Power off / reset via PSCI | No PSCI: BCM2835 PM watchdog (`brcm,bcm2835-pm-wdt`) for reset; "halt" partition for power off | `kernel/src/arch/aarch64/psci.rs` |
| 6 | Entropy from virtio-rng (CSPRNG fails closed without it) | `brcm,bcm2835-rng` at 0x7E10_4000 (no DT interrupt: read by sleeping, not spinning) | `kernel/src/drivers/entropy.rs` |
| 7 | Early console: UART below 1 GiB else fallback 0x0900_0000; boot maps block 0 as device only if RAM is not there | On the Pi, RAM **and** peripherals share block 0 (Normal mapping in early boot) and 0x0900_0000 is RAM: the fallback would scribble on RAM. Early console must stay silent (buffer) until the final `ioremap` | `kernel/src/console/mod.rs:831-869`, `boot.rs:177` |
| 8 | xtask boots `-M virt` with virtio devices | `-M raspi3b` (TCG only, 4 CPUs, 1 GiB), no virtio, needs `-dtb` | `xtask/src/qemu.rs` |

Unchanged and fine: Image header + `x0`=DTB entry, EL2→EL1 drop on CPU 0, initrd from
`/chosen linux,initrd-*`, generic timer (CNTFRQ from firmware), RAM from `/memory`, PL011 (the
driver does not touch the baud rate: firmware sets it), final direct map covers RAM only.

## Design decisions

- **Flat interrupt numbers** on the BCM2836/7 controller, so `irq::register`/handler table stay as is:
  `0..=15` IPIs (bits of local mailbox 0), `16 + n` local source *n* (0 CNTPS, 1 CNTPNS, 2 CNTHP,
  3 CNTV, 4-7 mailboxes, 8 GPU, 9 PMU), `32 + 32*bank + irq` for armctrl (bank 0 basic, 1 and 2 GPU).
  All level-triggered; `set_target` routes nothing (GPU interrupts go to core 0), `eoi` is a no-op,
  IPIs are acked by writing the mailbox clear register.
- **DT decoding**: `vibe-fdt` gains interrupt-parent resolution (walk ancestors, follow phandle),
  raw cells + `#interrupt-cells`, and `reg` translation through `ranges`. The kernel turns
  (parent controller, cells) into a flat interrupt number through the active controller. For a GIC
  parent the result is bit-identical to today.
- **Spin-table**: a small `spin_entry` that drops EL2→EL1, loads the boot-block address from one
  static slot (one CPU is started at a time; `start_cpu` already waits for it) and joins
  `secondary_entry`. Release = write entry PA to `cpu-release-addr`, clean to PoC, `dsb`, `sev`.
- **Power**: `power::off()/reset()` try PSCI, then the PM watchdog, then halt.
- **QEMU DTB**: xtask generates a Pi 3 device tree with `vibe-fdt`'s writer, laid out like the
  firmware's `bcm2710-rpi-3-b.dtb` (same compatibles, cells, `ranges`, chaining). Nothing
  third-party is committed or downloaded by xtask.

## Work items (Sonnet agents in git worktrees; coordinator integrates and verifies)

Wave 1 (parallel):
- **A — vibe-fdt**: `interrupt_parent`, raw interrupt cells, `reg` through `ranges`; host tests
  with a Pi-shaped tree. `cargo test -p vibe-fdt`.
- **D — xtask**: `--board rpi3` (common option): generated DTB, `-M raspi3b`, no virtio, `-no-reboot`,
  for `run --headless` and `screenshot`; `cargo xtask rpi3-sd DIR --firmware FWDIR` writes
  `kernel8.img`, `system.img`, `config.txt`, `cmdline.txt` and copies the user's firmware files.

Wave 2 (parallel, on top of A):
- **B — kernel interrupts**: `Gic` → controller enum with a `Bcm2836` variant; DT spec translation;
  timer and console use it; GIC-only self-tests skip on other controllers; early-console fix (#7).
- **C — kernel platform**: spin-table SMP, PM watchdog reset/power off, bcm2835 RNG driver.

## Acceptance

1. `cargo xtask run --board rpi3 --headless` on QEMU: kernel log shows the BCM2836 controller,
   4 CPUs online, RNG seeded; the shell prompt answers `uname`, `ps`, `mem`; `reboot` and
   `poweroff` end QEMU.
2. `virt` unchanged: `cargo xtask screenshot` shows the desktop; `cargo test -p vibe-fdt` and the
   other host tests pass; `cargo xtask test` behaves as before the port (on this x86 host it already
   fails a timing bound under TCG — compare against that baseline).
3. Real board (user): SD card from `cargo xtask rpi3-sd`, 3.3 V USB-serial on GPIO 14/15, 115200 8N1.

## Known risks for the real board (not visible in QEMU)

- QEMU ignores cache attributes: MMIO through a Normal mapping, missing cache maintenance and
  speculative reads of peripherals all "work" in QEMU, so they need checking on the board.
- *Fixed:* early boot mapped block 0 (RAM + peripherals) as one Normal, executable 1 GiB block.
  `arch::boot::restrict_early_map` now narrows the early blocks to RAM, the kernel and the DTB
  (2 MiB blocks, 4 KiB pages at the edges) first thing in `kmain`; checked with `at s1e1r` on
  raspi3b: the UART's direct-map address faults, RAM/kernel/DTB stay mapped. The window left is
  the few instructions between enabling the MMU and that call.
- Firmware load address: `config.txt` sets `kernel_address=0x200000` (the kernel needs 2 MiB alignment).
- The PL011 is wired to Bluetooth unless `dtoverlay=disable-bt` (needs `overlays/disable-bt.dtbo`).
- *Fixed:* Cortex-A53 erratum 843419: the kernel (`kernel/build.rs`) and user programs
  (`.cargo/config.toml`) link with `--fix-cortex-a53-843419`.

## Config for the SD card (FAT32 boot partition)

```
# config.txt
arm_64bit=1
kernel=kernel8.img
kernel_address=0x200000
initramfs system.img followkernel
enable_uart=1
dtoverlay=disable-bt
```
Firmware files from the Raspberry Pi firmware repository (`boot/`): `bootcode.bin`, `start.elf`,
`fixup.dat`, `bcm2710-rpi-3-b.dtb`, `overlays/disable-bt.dtbo`.

## Milestone 3 — input (USB keyboard and mouse)

On the Pi 3 every input device is USB: DWC2 OTG controller (host mode) -> on-board LAN9514
(high-speed hub with a transaction translator; also the Ethernet) -> keyboard/mouse, usually low
or full speed (so **split transactions** on the real board). QEMU `raspi3b` emulates the DWC2
(one root port, DMA mode, no splits); `-device usb-hub` + `usb-kbd` + `usb-tablet` behind it.

Layers:

| Layer | Where | What |
|---|---|---|
| `vibe-usb` (pure, host-tested) | `libs/usb` | setup packets, standard/hub/HID descriptors, port status, HID report-descriptor parser and report decoder -> evdev events, HID usage -> Linux key codes |
| DWC2 host controller | `kernel/src/drivers/usb/dwc2.rs` | power (mailbox), core reset, host mode, FIFOs, root port, channels in DMA mode, control / interrupt / bulk transfers, split transactions, errors and retries, IRQ-driven completion |
| USB core | `kernel/src/drivers/usb/core.rs` | a `usb` kernel thread: enumeration (reset, MPS0, address, descriptors, configuration), device/port tree, hot plug and unplug, class driver matching |
| Hub class | `kernel/src/drivers/usb/hub.rs` | hub descriptor, port power, status-change endpoint, port reset, TT info for splits |
| HID class | `kernel/src/drivers/usb/hid.rs` | report descriptor, SET_IDLE, interrupt-IN reports -> `input::publish` (keyboard, mouse, tablet) |
| xtask | `xtask/src/rpi3.rs`, `qemu.rs` | `usb@7e980000` node, `-device usb-hub/usb-kbd/usb-tablet`, screenshot input scripts on rpi3 |

Design notes:
- DMA buffers: the DWC2 does not snoop the ARM caches; buffers are cleaned before OUT, cleaned
  and invalidated around IN, handed over by bus address (`dma-ranges`).
- Idle cost: the DWC2 retries control/bulk NAKs in hardware, but a NAK on a periodic (interrupt)
  endpoint halts the channel. The driver re-issues it after `bInterval` with a one-shot kernel
  timer: one wakeup per interval per HID endpoint while idle (Linux's dwc2 has the same cost).
  SET_IDLE(0) keeps devices quiet between changes.
- Keyboard autorepeat stays in the compositor (`libs/wm/src/keymap.rs`).
- Not in this milestone: USB Ethernet (bulk transfers are implemented for it), mass storage,
  isochronous, keyboard LEDs.

Status (2026-12-05): works on QEMU `raspi3b` (`-device usb-hub,port=1 -device usb-kbd,port=1.1
-device usb-tablet,port=1.2`, added by xtask): the hub and both devices enumerate, the desktop
is driven end to end with injected input (`cargo xtask screenshot --board rpi3 --script ...`:
launcher click, typing `term` + Enter opens the Terminal, `uname -a` typed and run). Hot unplug
and replug (QEMU `device_del`/`device_add`, a whole hub included) remove and re-enumerate devices;
a relative `usb-mouse` registers as a mouse. Idle with three HID devices: 0 % CPU (polling every
10 ms). The key table matches keycodemapdb except usage 0x76, which follows Linux's
`hid_keyboard[]` (KEY_PROPS) rather than KEY_MENU.
Untested until a real board: split transactions (every device behind the LAN9514), the USB power
domain request to the firmware, low-speed devices, the FIFO sizes.
Cosmetic: `uname`, About and Settings say "QEMU virt" (hard-coded in userspace; needs the machine
model in the ABI).

## On the real board (2026-12-05)

Raspberry Pi 3 Model B Rev 1.2, booted over JTAG (FT232H + OpenOCD, `cargo xtask rpi3-jtag
boot`; card from `cargo xtask rpi3-sd OUT --jtag`): watchdog reset, core 0 parked in the stub
after 1.7 s, kernel loaded at ~233 KiB/s (4.8 s), log read over JTAG from `VIBEOS_LOG`.

Works: EL2 entry, early-map narrowing, MMU/caches, BCM2836 interrupts, 19.2 MHz timer,
spin-table SMP (4 CPUs), mailbox, firmware framebuffer (656x416 without HDMI), hardware RNG,
init + shell + compositor (~0.9 s), PM watchdog reset. USB: the LAN9514 hub and its Ethernet
function at high speed; a full-speed wireless keyboard + mouse receiver (25a7:fa10) hot-plugged
on hub port 4: enumeration and the periodic interrupt pipes through **split transactions**, and
the kernel input counter rising while typing / moving the mouse (read over JTAG).

Found only on hardware (fixed): host registers written before GINTSTS.CurMod lost (channel
interrupts never routed); firmware USB power-on slower than 500 ms; OpenOCD on this chip:
64-bit-wide reads wrong, long echoed reads truncated, faulting debugger reads move the core to
its exception vector, `phys` reads leave the MMU off unless the same session resumes.

Not yet tried: HDMI (needs a monitor at firmware boot), CPU cost of polling a 2 ms mouse through
split transactions, USB Ethernet.

## Next: SD card storage (planned, not started in code)

- Controller: SDHOST (`brcm,bcm2835-sdhost`, bus 0x7e202000, armctrl `<2 24>`); the Arasan SDHCI
  stays for WiFi. QEMU raspi3b routes the card to SDHOST when GPIO 48-53 are ALT0 (fsel 4).
- Register bits checked against QEMU's model: SDCMD WRITE 0x80, READ 0x40, NEW 0x8000, FAIL
  0x4000, BUSYWAIT 0x800; SDHSTS write-1-to-clear; IRQ on BUSY/BLOCK/SDIO(data) status bits.
- Plan: interrupt-signalled PIO (FIFO data interrupt + block/busy interrupts), SD init (CMD0/8,
  ACMD41, CMD2/3/9/7, ACMD6), SDHC addressing, MBR partitions.
- Safety: the raw card is registered read-only and is never a `/data` candidate (`fs::disk`
  formats any device whose superblock slots are zero); writes only through an explicitly
  identified vibeOS data area. Where that lives on the bench card (its FAT boot partition has
  ~426 MiB free; Raspberry Pi OS's root fills the rest) is the owner's choice: a data file on
  the FAT partition, or a partition made with a card reader.

## Storage and network on the real board (2026-12-05)

- SD card (SDHOST): the bench card (128 GB SDXC, FAT32 boot + Raspberry Pi OS root) is read,
  its partition table logged, and left untouched (registered read-only; no 0xDA partition).
  Multi-block reads needed the stop command before waiting for the controller (QEMU hid it).
- /data: on a USB stick (mass storage, SCSI over Bulk-Only; late-mounted when it appears),
  tested in QEMU; waits for a stick on the board.
- Wired Ethernet (LAN9514, smsc95xx): eth0 attached after boot, link up full duplex when the
  cable went in (no reboot), DHCP lease 192.168.68.108/24 from the home router, ping from the
  LAN 0% loss at ~2 ms, 1400-byte packets included. Boot with `rpi3-jtag boot --cmdline ""`
  (the JTAG card's cmdline.txt says net=off).
- Open: the first PHY read after bring-up times out once (later ones succeed; retried after
  1 s); no wall clock yet (no RTC, no NTP), so HTTPS fails closed.

## Standalone boot from the SD card (2026-12-05)

The bench Pi 3B boots RustPi from its own card, no PC, JTAG or Linux involved:
`cargo xtask rpi3-sd DIR --alongside --release` writes `vibeos-kernel8.img`,
`vibeos-system.img`, `config-vibeos.txt` and `cmdline-vibeos.txt` (plus `vibeos-card.sh`, which
installs them on the mounted boot partition and switches the next boot between `vibeos`, `jtag`
and `rpios`). Raspberry Pi OS stays on the card untouched; JTAG stays enabled for `rpi3-jtag log`.

Measured (kernel entry = 0): 4 CPUs 0.09 s, init 0.98 s, /data (USB stick) 1.76 s, WiFi joined
(saved network) 5.3 s, address 6.5 s, NTP, desktop after the boot animation 6.7 s. Since 0.7.0 the
animation ends once the desktop is ready (0.5 s to finish it): desktop at 2.6 s, or 5.8 s while a 4K
photo wallpaper decodes (dev build over JTAG).

Found on the way: the boot identity map's global TLB entries survived the switch to the empty
TTBR0; with the firmware's kernel address (0x200000, inside init's code range) init's first
instruction ran kernel bytes. Fixed by flushing on leaving the identity map (every CPU).
Over JTAG the kernel sits at 0x2000000 and QEMU keeps no stale entries, so neither showed it.
