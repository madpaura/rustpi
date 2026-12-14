# Raspberry Pi 3 and 4 firmware

Closed-source files from Broadcom, Cypress and Raspberry Pi that a Raspberry Pi 3 Model B (and,
experimentally, a Model B+: `docs/rpi3-b-plus.md`) and a Raspberry Pi 4 Model B (port in
progress: `docs/rpi4-port.md`) need
and that RustPi cannot replace. They are committed here, unmodified, so that `cargo xtask
rpi3-image` works from a fresh clone with no downloads. They are **not** part of RustPi's own
code (which uses no third-party code at all) and are not covered by its MIT licence: each set
comes with its own licence, which allows redistribution.

| Files | What | Source (pinned) | Licence |
|---|---|---|---|
| `boot/bootcode.bin`, `boot/start.elf`, `boot/fixup.dat` | the GPU's boot firmware: loads `config.txt`, the kernel and the system image | [raspberrypi/firmware](https://github.com/raspberrypi/firmware) `1.20260915` | `boot/LICENCE.broadcom` |
| `boot/bcm2710-rpi-3-b.dtb`, `boot/overlays/disable-bt.dtbo` | the board's device tree, which the firmware completes and hands to the kernel | the same | GPL-2.0, built from [raspberrypi/linux](https://github.com/raspberrypi/linux) `arch/arm/boot/dts` |
| `brcm/brcmfmac43430-sdio.bin`, `.clm_blob` | the WiFi chip's firmware (7.45.98.118) and regulatory data | [linux-firmware](https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git) `20261124`, `cypress/cyfmac43430-sdio.*` | `brcm/LICENCE.cypress` |
| `brcm/brcmfmac43430-sdio.raspberrypi,3-model-b.txt` | the Pi 3 B's radio calibration (NVRAM) | the same | the same |
| `brcm/BCM43430A1.hcd` | the Bluetooth half's patch (without it, Bluetooth LE drops while WiFi is busy) | [RPi-Distro/bluez-firmware](https://github.com/RPi-Distro/bluez-firmware) `924fde7` | `brcm/LICENCE.cypress` (that repository's `LICENSE.cypress` is a saved web page of the same text) |
| `boot/bcm2710-rpi-3-b-plus.dtb` | **Model B+** (experimental): its device tree, which the firmware picks by itself on that board | raspberrypi/firmware `1.20260915` | GPL-2.0, as above |
| `brcm/brcmfmac43455-sdio.bin`, `.clm_blob` | **Model B+ and Pi 4**: the CYW43455's WiFi firmware 7.45.234 and its regulatory data. Not the newest: 7.45.286 dropped the firmware's own WPA supplicant (`idsup`), which the driver joins networks with | linux-firmware snapshot `20250317` (commit `1d4c88ee`), `cypress/cyfmac43455-sdio.*`; copied from the build host's Ubuntu package of that snapshot (Ubuntu's changes are to other firmware) | `brcm/LICENCE.cypress` |
| `brcm/brcmfmac43455-sdio.raspberrypi,3-model-b-plus.txt` | **Model B+**: its calibration | linux-firmware `20261124`, `brcm/` | `brcm/LICENCE.cypress` |
| `brcm/brcmfmac43455-sdio.raspberrypi,4-model-b.txt` | **Pi 4**: the same chip's calibration for the Pi 4 (only `boardflags3` differs from the B+'s) | linux-firmware `brcm/`; copied from the build host's linux-firmware package (Ubuntu, November 2025), whose B+ file is byte-identical to the one fetched at `20261124`: run `fetch.sh` to take it from the pinned tag | `brcm/LICENCE.cypress` |
| `brcm/BCM4345C0.hcd` | **Model B+**: its Bluetooth half's patch | RPi-Distro/bluez-firmware `924fde7` | `brcm/LICENCE.cypress` |
| `boot/start4.elf`, `boot/fixup4.dat` | **Pi 4**: its GPU firmware (the bootloader is in the board's EEPROM: no `bootcode.bin`); the firmware picks these by itself on a Pi 4 | raspberrypi/firmware `1.20260915` | `boot/LICENCE.broadcom` |
| `boot/bcm2711-rpi-4-b.dtb` | **Pi 4**: its device tree | the same | GPL-2.0, as above |

Where they go: the `boot/` files onto the card's boot partition (`cargo xtask rpi3-image`,
`rpi3-sd`); the `brcm/` files into the system image at `/lib/firmware/brcm/` (any Pi build).
`VIBEOS_WIFI_FIRMWARE=DIR` still points a build at other WiFi files.

**Updating**: change the pinned versions in `fetch.sh`, run it (it downloads everything, warns
when a size differs from the tested files and rewrites `SHA256SUMS`), then boot the Pi and check
the display, WiFi, Bluetooth and video before committing. `sha256sum -c SHA256SUMS` checks a
checkout.
