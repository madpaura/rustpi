# Raspberry Pi 3 firmware

Closed-source files from Broadcom, Cypress and Raspberry Pi that a Raspberry Pi 3 Model B needs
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

Where they go: the `boot/` files onto the card's boot partition (`cargo xtask rpi3-image`,
`rpi3-sd`); the `brcm/` files into the system image at `/lib/firmware/brcm/` (any Pi build).
`VIBEOS_WIFI_FIRMWARE=DIR` still points a build at other WiFi files.

**Updating**: change the pinned versions in `fetch.sh`, run it (it downloads everything, warns
when a size differs from the tested files and rewrites `SHA256SUMS`), then boot the Pi and check
the display, WiFi, Bluetooth and video before committing. `sha256sum -c SHA256SUMS` checks a
checkout.
