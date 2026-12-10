#!/bin/sh
# Downloads the Amlogic video decoder firmware RustPi needs on the S905X3 boards, at a pinned
# version, into this directory, and writes SHA256SUMS. Run once by a maintainer when the pinned
# version changes; the files are committed (see README.md). Needs curl and sha256sum.
set -eu

cd "$(dirname "$0")"

# Upstream linux-firmware, the tag firmware/rpi3 pins too. From the project's GitLab repository:
# kernel.org's web interface answers a script with a "not a bot" page instead of the file.
LINUX_FIRMWARE=20261124

lfw="https://gitlab.com/kernel-firmware/linux-firmware/-/raw/$LINUX_FIRMWARE"

get() { # URL DEST
    mkdir -p "$(dirname "$2")"
    echo "fetch: $2"
    curl -sSfL --retry 3 -o "$2.part" "$1"
    # A web page where a binary was expected is a refusal, not the file.
    if head -c 64 "$2.part" | grep -qi '<html\|<!doctype'; then
        rm -f "$2.part"
        echo "fetch: error: $1 answered with a web page, not the file" >&2
        exit 1
    fi
    mv "$2.part" "$2"
}

# A licence file, which repositories move around: the first of the URLs that exists.
get_licence() { # DEST URL...
    dest=$1
    shift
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

get "$lfw/meson/vdec/g12a_h264.bin" meson/vdec/g12a_h264.bin
get_licence LICENSE.amlogic_vdec \
    "$lfw/LICENSES/LICENSE.amlogic_vdec" \
    "$lfw/LICENSE.amlogic_vdec" \
    "$lfw/licenses/LICENSE.amlogic_vdec"

# The size of the file RustPi was tested with (a different size is a different version).
check() { # FILE BYTES
    n=$(wc -c < "$1" | tr -d ' ')
    if [ "$n" != "$2" ]; then
        echo "fetch: warning: $1 is $n bytes, the tested one was $2" >&2
    fi
}
check meson/vdec/g12a_h264.bin 36864

{ echo LICENSE.amlogic_vdec; find meson -type f ! -name '*.part'; } | LC_ALL=C sort | xargs sha256sum > SHA256SUMS
echo "fetch: done; SHA256SUMS written ($(wc -l < SHA256SUMS | tr -d ' ') files)"
