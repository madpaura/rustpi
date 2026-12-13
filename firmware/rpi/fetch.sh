#!/bin/sh
# Downloads the Raspberry Pi 3 and 4 firmware files RustPi's card image needs, at pinned versions,
# into this directory (boot/ and brcm/), and writes SHA256SUMS. Run once by a maintainer when
# the pinned versions change; the files are committed (see README.md). Needs curl and sha256sum.
set -eu

cd "$(dirname "$0")"

# The GPU boot firmware and device tree: raspberrypi/firmware, the release the bench Pi runs.
RPI_FIRMWARE=1.20260915
# The WiFi chip's firmware, regulatory data and the Pi 3 B's calibration: upstream linux-firmware.
LINUX_FIRMWARE=20261124
# The CYW43455's WiFi firmware and its regulatory data from an older snapshot: 7.45.234 has the
# firmware's own WPA supplicant ("idsup" in its feature string), which the driver joins networks
# with; 7.45.286 (20261124) dropped it, and every WPA2 join is then refused.
LINUX_FIRMWARE_43455=1d4c88ee
# The Bluetooth half's patch: Raspberry Pi OS's bluez-firmware.
BLUEZ_FIRMWARE=924fde7d1f0613d796e4512ac44ac33e4b91c4e3

rpi="https://raw.githubusercontent.com/raspberrypi/firmware/$RPI_FIRMWARE/boot"
lfw="https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain"
bz="https://raw.githubusercontent.com/RPi-Distro/bluez-firmware/$BLUEZ_FIRMWARE/debian/firmware/broadcom"

get() { # URL DEST
    mkdir -p "$(dirname "$2")"
    echo "fetch: $2"
    curl -sSfL --retry 3 -o "$2.part" "$1"
    mv "$2.part" "$2"
}

# A licence file, which repositories move around: the first of the URLs that exists.
get_licence() { # DEST URL...
    dest=$1
    shift
    mkdir -p "$(dirname "$dest")"
    echo "fetch: $dest"
    for url in "$@"; do
        if curl -sSfL --retry 3 -o "$dest.part" "$url" 2>/dev/null; then
            mv "$dest.part" "$dest"
            return 0
        fi
    done
    rm -f "$dest.part"
    echo "fetch: error: no licence file at any of: $*" >&2
    exit 1
}

get "$rpi/bootcode.bin" boot/bootcode.bin
get "$rpi/start.elf" boot/start.elf
get "$rpi/fixup.dat" boot/fixup.dat
get "$rpi/bcm2710-rpi-3-b.dtb" boot/bcm2710-rpi-3-b.dtb
# The 3 B+ (experimental): the firmware picks this device tree by itself on that board.
get "$rpi/bcm2710-rpi-3-b-plus.dtb" boot/bcm2710-rpi-3-b-plus.dtb
# The Pi 4 (BCM2711): its GPU firmware and device tree (its bootloader is in the board's EEPROM,
# so no bootcode.bin). The firmware picks start4.elf/fixup4.dat by itself on a Pi 4.
get "$rpi/start4.elf" boot/start4.elf
get "$rpi/fixup4.dat" boot/fixup4.dat
get "$rpi/bcm2711-rpi-4-b.dtb" boot/bcm2711-rpi-4-b.dtb
get "$rpi/overlays/disable-bt.dtbo" boot/overlays/disable-bt.dtbo
get "$rpi/LICENCE.broadcom" boot/LICENCE.broadcom

get "$lfw/cypress/cyfmac43430-sdio.bin?h=$LINUX_FIRMWARE" brcm/brcmfmac43430-sdio.bin
get "$lfw/cypress/cyfmac43430-sdio.clm_blob?h=$LINUX_FIRMWARE" brcm/brcmfmac43430-sdio.clm_blob
get "$lfw/brcm/brcmfmac43430-sdio.raspberrypi,3-model-b.txt?h=$LINUX_FIRMWARE" \
    brcm/brcmfmac43430-sdio.raspberrypi,3-model-b.txt
# The 3 B+'s CYW43455 (experimental): firmware, regulatory data, its calibration.
get "$lfw/cypress/cyfmac43455-sdio.bin?id=$LINUX_FIRMWARE_43455" brcm/brcmfmac43455-sdio.bin
get "$lfw/cypress/cyfmac43455-sdio.clm_blob?id=$LINUX_FIRMWARE_43455" brcm/brcmfmac43455-sdio.clm_blob
get "$lfw/brcm/brcmfmac43455-sdio.raspberrypi,3-model-b-plus.txt?h=$LINUX_FIRMWARE" \
    brcm/brcmfmac43455-sdio.raspberrypi,3-model-b-plus.txt
# The Pi 4's calibration for the same chip (its boardflags3 differ: with the B+'s, the chip's
# HT clock never comes up on a Pi 4).
get "$lfw/brcm/brcmfmac43455-sdio.raspberrypi,4-model-b.txt?h=$LINUX_FIRMWARE" \
    brcm/brcmfmac43455-sdio.raspberrypi,4-model-b.txt
get_licence brcm/LICENCE.cypress \
    "$lfw/LICENCE.cypress?h=$LINUX_FIRMWARE" \
    "$lfw/LICENSES/LICENCE.cypress?h=$LINUX_FIRMWARE" \
    "$lfw/licenses/LICENCE.cypress?h=$LINUX_FIRMWARE" \
    "$lfw/LICENSE.cypress?h=$LINUX_FIRMWARE"

get "$bz/BCM43430A1.hcd" brcm/BCM43430A1.hcd
get "$bz/BCM4345C0.hcd" brcm/BCM4345C0.hcd
# Its licence is the Cypress one above: bluez-firmware's own LICENSE.cypress is a web page
# saved from linux-firmware's LICENCE.cypress (the same text inside HTML), so it is not copied.

# The sizes of the files RustPi was tested with (a different size is a different version).
check() { # FILE BYTES
    n=$(wc -c < "$1" | tr -d ' ')
    if [ "$n" != "$2" ]; then
        echo "fetch: warning: $1 is $n bytes, the tested one was $2" >&2
    fi
}
check boot/bootcode.bin 52624
check boot/start.elf 3023104
check boot/fixup.dat 7381
check boot/bcm2710-rpi-3-b.dtb 34731
check boot/bcm2710-rpi-3-b-plus.dtb 35252
check boot/start4.elf 2298912
check boot/fixup4.dat 5510
check boot/bcm2711-rpi-4-b.dtb 56407
check boot/overlays/disable-bt.dtbo 1073
check brcm/brcmfmac43430-sdio.bin 419798
check brcm/BCM43430A1.hcd 30049
check brcm/brcmfmac43455-sdio.bin 643651
check brcm/BCM4345C0.hcd 63806

find boot brcm -type f ! -name '*.part' | LC_ALL=C sort | xargs sha256sum > SHA256SUMS
echo "fetch: done; SHA256SUMS written ($(wc -l < SHA256SUMS | tr -d ' ') files)"
