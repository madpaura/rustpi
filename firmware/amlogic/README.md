# Amlogic video decoder firmware

A closed-source file from Amlogic that the hardware video decoder of the S905X3 (Banana Pi BPI-M5
and BPI-M2 Pro) needs and that RustPi cannot replace: the decoder is a small processor of its own
that does nothing until it is given this microcode. It is committed here, unmodified, so that a
build works from a fresh clone with no downloads. It is **not** part of RustPi's own code (which
uses no third-party code at all) and is not covered by its MIT licence: it comes with Amlogic's
licence, which allows redistribution.

| File | What | Source (pinned) | Licence |
|---|---|---|---|
| `meson/vdec/g12a_h264.bin` (36864 bytes) | the H.264 decoder's microcode for the G12A/SM1 chips: a 16 KiB image for the decoder core followed by a 20 KiB extension the driver copies into the decoder's workspace | [linux-firmware](https://gitlab.com/kernel-firmware/linux-firmware) `20261124`, the same path | `LICENSE.amlogic_vdec` (linux-firmware's `LICENSES/LICENSE.amlogic_vdec`; its `WHENCE` lists the file as "Redistributable") |

What the licence says, in short (read the file): Amlogic permits using and redistributing the
firmware files for use with devices containing Amlogic chipsets, but not as part of the Linux
kernel nor in any form that would put the files themselves under the GPL or LGPL; there is no
warranty. It grants no right to modify them, so the file here is byte for byte the published one
(`sha256sum -c SHA256SUMS` checks a checkout). RustPi loads it at run time from the system image
into the decoder; nothing links against it.

Where it goes: into the system image at `/lib/firmware/meson/vdec/g12a_h264.bin` for builds for these
boards (`cargo xtask bpi-m5-sd`, `bpi-m5-image`; not the QEMU or Raspberry Pi images). The kernel's
decoder driver (`kernel/src/drivers/meson_vdec`) reads it through the VFS when the first decoding
session opens, checks its size and SHA-256 (a different file is logged and tried), copies the first
16 KiB into the decoder's instruction memory by DMA and keeps the other 20 KiB in RAM for the session.

**Updating**: change the pinned version in `fetch.sh` and run it (it downloads the file and its
licence, warns when the size differs from the tested file and rewrites `SHA256SUMS`), then play a
video on the board before committing. The linux-firmware project's kernel.org web interface
answers scripts with a "not a bot" page, so `fetch.sh` takes the files from the project's GitLab
repository; the same file (same SHA-256) is in Armbian's firmware repository.
