# Developing RustPi

How the port is built and tested day to day. For users, the [README](../README.md#quick-start) is
enough; the rules every change follows are in [CLAUDE.md](../CLAUDE.md).

## Without a Pi: QEMU

```sh
cargo xtask run                    # vibeOS on QEMU's virt machine: the whole desktop
cargo xtask run --board rpi3       # QEMU's raspi3b: the Pi's kernel and drivers (firmware display,
                                   # USB keyboard and tablet; no WiFi, video or sound), SD card for /data
cargo xtask test                   # kernel self-tests, then the userspace suite
cargo xtask e2e                    # the desktop driven by injected input, checked by pixels
cargo test -p vibe-aac             # host tests of a pure library (same for the others)
```

On a host without hardware virtualisation (QEMU emulating arm64 on x86), some kernel timing
self-tests overrun their bounds; `cargo xtask test --append "irqoff=60000 test=nomatch"` runs the
userspace suite only.

## On the Pi: JTAG

Rebuilding and reflashing a card for every change is slow. With a JTAG adapter the card stays in
the Pi and each build is loaded into RAM:

- an FT232H board wired to the Pi's GPIO JTAG pins (config: `xtask/jtag/rpi3-ft232h.cfg`), and
  OpenOCD on the PC;
- a JTAG card: `cargo xtask rpi3-sd DIR --jtag`, copied to a card's FAT boot partition (with the
  firmware from `firmware/rpi3/boot`). Its firmware parks core 0 in a small stub.

```sh
cargo xtask rpi3-jtag boot --system --cmdline "bt=on"   # build, load kernel + system image, start, follow the log
cargo xtask rpi3-jtag log                               # the kernel log of a running (or crashed) board
cargo xtask rpi3-jtag gdb -batch -ex bt                 # a backtrace
```

`rpi3-jtag --help` lists the rest. Dev builds are the default; pass `--release` to `boot` and
`log` together (`log` reads the log buffer through the kernel's symbols, so it must match).

Debug-only helpers for a board on the network (never in a release image: no authentication):
`boot --remote-input` lets `cargo xtask input --pi ADDR "move X Y; click; type text"` drive the
desktop and `cargo xtask capture --pi ADDR --png FILE` take screenshots (`--video` too).

## Firmware

The Pi's closed firmware files are committed under `firmware/rpi3`, pinned; its README lists their
sources and licences, and `firmware/rpi3/fetch.sh` downloads new versions. Test a firmware update
on the board (display, WiFi, Bluetooth, video with sound) before committing it.

## Releases

One image per Pi model, so other boards can get their own later. The version is the workspace
version in `Cargo.toml` (the release number; the system shows it with the git commit it was built
from and the vibeOS release it is based on: `uname -a`, About). To release:

```sh
# Cargo.toml: version = "X.Y.Z", committed and pushed
git tag rustpi-X.Y.Z && git push origin rustpi-X.Y.Z
```

The tag starts `.github/workflows/release.yml`: it checks that the tag matches `Cargo.toml`,
builds the image on GitHub (`cargo xtask rpi3-image`, from the repository alone) and publishes
the release `rustpi-X.Y.Z` with `rustpi-X.Y.Z-rpi3b.img.gz` and its `.sha256`. Run by hand
(Actions -> Release -> Run workflow), it only builds and keeps the image as the run's artifact.
By hand instead:

```sh
cargo xtask rpi3-image                     # target/vibeos/release/rustpi-rpi3b.img(.gz)
cp target/vibeos/release/rustpi-rpi3b.img.gz rustpi-X.Y.Z-rpi3b.img.gz
sha256sum rustpi-X.Y.Z-rpi3b.img.gz > rustpi-X.Y.Z-rpi3b.img.gz.sha256
gh release create rustpi-X.Y.Z rustpi-X.Y.Z-rpi3b.img.gz rustpi-X.Y.Z-rpi3b.img.gz.sha256
```

Before tagging: flash the image to a spare card and boot it with nothing else attached (no JTAG,
no USB stick): first boot, `/data` growing, WiFi, Bluetooth, a reboot, a video with sound.
