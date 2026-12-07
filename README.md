# RustPi

**vibeOS on the Raspberry Pi 3** — an OS for Raspberry Pi, written in Rust.

![The RustPi desktop on a Raspberry Pi 3 Model B](docs/media/rustpi-desktop.png)

RustPi is a port of [vibeOS](https://github.com/DimitriFourny/vibeOS) (upstream, MIT) to real
hardware: a Raspberry Pi 3 Model B (BCM2837, four Cortex-A53 cores, 1 GiB). It boots from its
own SD card (or next to Raspberry Pi OS on a shared one) to a full desktop: like vibeOS, it uses
no third-party code (the Pi's own closed firmware files aside). The port was written by **Claude Opus 5.5** in Claude Code, directed
and tested on the bench Pi by Vishwa.

<p align="center">
  <img src="docs/media/rustpi-boot.gif" alt="The RustPi boot animation: the cog, the raspberry, the wordmark" width="480">
</p>

## On the Pi

Measured on the bench Pi 3B booted from its card (kernel entry = 0):

| | |
|---|---|
| All four CPUs online | 0.09 s |
| Kernel ready, first program running | 0.98 s |
| USB stick mounted as `/data` | 1.8 s |
| WiFi joined (saved network), address by DHCP | 5.3 s, 6.5 s |
| Desktop on screen (the boot animation ends as soon as the desktop is ready) | 2.6 s (5.8 s with a 4K photo as wallpaper) |

What runs on the board, every driver written for this port:

| | |
|---|---|
| CPU | 4 × Cortex-A53 at 1.2 GHz (firmware mailbox clock), spin-table SMP, BCM2836 interrupt controllers, watchdog reset/power-off |
| Display | firmware framebuffer, 1920×1080 over HDMI, EDID read (monitor name, preferred mode), shadow-buffered presents |
| USB | DWC2 host controller (split transactions through the LAN9514 hub): keyboard and mouse (HID), USB sticks (mass storage) |
| Wired network | the on-board LAN9514 Ethernet |
| WiFi | the on-board BCM43430 over SDIO: scan, WPA2 join (the chip's own supplicant), saved network rejoined at boot (password kept in the kernel's part of the secret store), interrupt driven; Settings → Network picks Automatic / Wired / WiFi |
| Storage | SD card (SDHOST): the persistent `/data` volume on the card's second partition, sized to the card at first boot (or on a USB stick) |
| Clock | NTP (no RTC on the Pi), timezone from Settings |
| Identity | the RustPi wallpaper, boot animation and About window (`vibe-brand`), the board's own hardware report (`hwinfo`, About: revision, serial, SoC temperature, throttling, clocks, memory split, devices) |
| Tools | `dmesg`, `htop`, `hwinfo`, `wifi`, plus everything vibeOS has (shell, TLS 1.3 `curl`/`wget`, editor, files, system monitor, SSH server, ...) |

![A tour: System Monitor, htop, a download, Files and the theme switch](docs/media/rustpi-desktop-tour.gif)

## Quick start

You need a **Raspberry Pi 3 Model B** (the B+ and other boards are not supported yet), a microSD
card of 1 GB or more (everything on it is erased), an HDMI screen, and a USB keyboard and mouse
(Bluetooth ones can be paired later).

**Without building anything:** download `rustpi-<version>-rpi3b.img.gz` from the
[latest release](https://github.com/madpaura/rustpi/releases/latest) and write it to the card with
[Raspberry Pi Imager](https://www.raspberrypi.com/software/) ("Choose OS" → "Use custom") or
[balenaEtcher](https://etcher.balena.io/). Skip the Imager's OS customisation: RustPi does not use it.

**From source** (Linux; on macOS build the image, then write it with the Imager):

```sh
# 1. Rust: https://rustup.rs (the pinned toolchain and targets install themselves), plus a C
#    linker for the build tool (Debian/Ubuntu: sudo apt install build-essential).
git clone https://github.com/madpaura/rustpi.git && cd rustpi

# 2. Build the card image: target/vibeos/release/rustpi-rpi3b.img (and .img.gz).
cargo xtask rpi3-image

# 3. Write it to the card. `lsblk` shows which device is the card; this checks that it is a
#    removable, unmounted disk and asks before erasing it.
cargo xtask rpi3-flash /dev/sdX
```

**First boot:** put the card in the Pi and power it on. After the rainbow screen and the boot
animation (about 7 s) you get the desktop; the first boot also makes the card's data partition
fill the card and formats it as `/data` (a few seconds more). There is no login.

- **WiFi:** Settings → Network → WiFi; the network is joined again at every boot. Ethernet works
  as soon as a cable is in.
- **Bluetooth keyboard or mouse:** Settings → Bluetooth (with the USB keyboard and mouse), Scan,
  Pair. Paired devices reconnect by themselves.
- **Videos and sound:** the Video app plays H.264 `.mp4` files up to 1080p with AAC sound, on the
  Pi's hardware decoder. Copy them to `/data`, for example over SSH:
  `ssh vibe@PI-ADDRESS 'cat > /data/movie.mp4' < movie.mp4`. Settings → Sound picks the headphone
  jack or HDMI.
- **SSH:** Settings → Remote Login (public-key login: paste your `ssh-ed25519` key there).
- **Time zone, theme, resolution, keyboard layout:** Settings.

**Updating:** pull and flash again (this erases `/data`). To keep `/data`, run
`cargo xtask rpi3-sd DIR --release` and copy `kernel8.img` and `system.img` from `DIR` over the
ones on the card's boot partition.

**If something is wrong:**

| | |
|---|---|
| Rainbow screen, nothing else | The card's boot partition lacks a file: write the image again. |
| Black screen, green LED blinking a pattern | The Pi cannot read the card: try another card or reader. |
| Settings → Storage says "No disk attached" | `cmdline.txt` on the boot partition must say `data=mmc0p2`. |
| WiFi lists no networks | The WiFi firmware is missing from the build: see [firmware/rpi3](firmware/rpi3/README.md). |
| Anything else | Connect a 3.3 V USB-serial adapter to GPIO14/15 and GND (115200 8N1): the kernel log and a shell. |

More: [sharing a card with Raspberry Pi OS, `/data` on a USB stick, the boot options](docs/rpi3-card.md);
[development (QEMU, JTAG, tests)](docs/development.md); the port's notes, decisions and measurements:
[docs/rpi3-port.md](docs/rpi3-port.md).

Releases: `rustpi-0.1.0` (the Pi over JTAG), `rustpi-0.2.0` (standalone boot from the card), ..., `rustpi-0.6.0`
(one card image to flash, with the firmware in the repository; images for other Raspberry Pi models will come
as separate files).

---

*Below: the upstream vibeOS README.*

# vibeOS

An operating system for arm64, written from scratch in Rust — by language models.

![The vibeOS desktop: terminal, system monitor and calculator](docs/screenshots/desktop.png)

vibeOS is an experiment: can today's LLMs build a complete operating system, with a graphical
desktop, and keep it small and fast? The code here was written by **Claude Opus 5.5** agents,
organised and checked by **Claude Fable 5.2** acting as coordinator (briefs, code review,
verification in QEMU, merges and a few small integration fixes). No code was written by hand:
the human part was direction — what to build next, and the decisions the models asked for.
It took four days (30 November – 3 December 2026).

It boots in QEMU (`virt` machine) and uses no third-party code at all: the kernel, the
libraries, the programs and the build tool depend only on Rust's `core`, `alloc` and, on the
host, `std`.

## How light it is

Measured on the release build, QEMU with HVF on Apple Silicon, 1 CPU, 512 MiB of RAM:

| | |
|---|---|
| Kernel image | 739 KiB |
| Whole system image (42 programs, fonts, CA roots) | 10.8 MiB |
| Kernel entry to the first desktop frame on screen | 10 ms |
| RAM in use, idle desktop | 11 MiB |
| RAM in use with terminal, system monitor and calculator open | 30 MiB |
| Third-party crates | 0 |
| Lines of Rust | about 259,000 (kernel 34k, libraries 141k, programs 68k, build tool 14k) |

Nothing polls and nothing spins: idle CPUs sleep in `wfi`, the scheduler is tickless, and
I/O is driven by interrupts and events. The compositor redraws only damaged rectangles.

## What is inside

**Kernel** — a small monolithic kernel with a handle-based object model (processes, threads,
memory objects, channels, files, sockets; rights on every handle).
- Preemptive SMP scheduler with per-CPU run queues, fair-share virtual runtime and work
  stealing.
- Virtual memory with W^X everywhere, a buddy allocator and a slab heap with per-CPU caches.
- Hardware found through the device tree: PL011, GICv2/v3, ARM generic timer, PSCI, PL031,
  virtio (gpu, input, blk, net, rng) over MMIO or PCI with MSI-X.
- Two boot paths: QEMU `-kernel`, or UEFI with its own loader on a GPT disk image.

**Storage and network**
- A persistent copy-on-write filesystem, tested with power cuts at random moments.
- An IPv4 stack: Ethernet, ARP, ICMP, UDP, TCP, DHCP, loopback; DNS resolver in userspace.
- Cryptography from scratch, constant time where it matters: SHA-2, HMAC, HKDF, ChaCha20-Poly1305,
  AES-GCM, X25519, Ed25519, ECDSA and RSA verification. Tested against published vectors
  (Wycheproof, NIST CAVP, RFCs).
- A TLS 1.3 client with X.509 path validation, and an SSH-2 server (`ssh` into the guest with
  a stock OpenSSH client).

**Desktop**
- A userspace compositor with shared-memory surfaces and damage tracking; windows that move,
  resize, tile, maximise and minimise; light and dark themes; UI scaling from 100 % to 200 %.
- A 2D graphics library with a TrueType rasteriser, and a widget toolkit on top of it.
- Apps: Terminal, Files, Editor, Calculator, System Monitor, Settings, About, a widget gallery.

**Command line**
- A bash-like shell: `if`/`while`/`for`/`case`, functions, `$(...)`, `$((...))`, `[[ ]]`,
  here-documents, pipelines, redirections with a separate error stream, `set -euo pipefail`.
- Tools: `grep`, `sed`, `sort`, `uniq`, `cut`, `tr`, `head`, `tail`, `wc`, `find`, `diff`,
  `patch`, `tar`, `gzip`, `unzip`, `curl`, `wget`, `nc`, `ping`, `host`, `ifconfig` and more.
  Regular expressions run in linear time.
- `web` reads a web page as plain text (no browser).

**An agent inside the OS** — `/bin/agent` is a coding and operations agent that runs in the
guest: it talks to a model over HTTPS (Anthropic or DeepSeek API), reads and edits files,
runs shell commands and fetches web pages, asking before each action. The API key lives in a
protected secret store that no path-taking system call can reach.

## Screenshots

| | |
|---|---|
| ![Launcher](docs/screenshots/launcher.png) | ![Files and the editor, tiled](docs/screenshots/files-editor.png) |
| The launcher | Files and the editor, tiled side by side |
| ![Settings and About](docs/screenshots/settings.png) | ![Desktop](docs/screenshots/desktop.png) |
| Settings and About | Terminal, System Monitor, Calculator |

## Build and run

You need the Rust toolchain (the version is pinned in `rust-toolchain.toml`; `rustup` installs
it on first use) and `qemu-system-aarch64`. Development and testing happened on macOS on Apple
Silicon, where QEMU uses HVF; elsewhere add `--tcg` for software emulation.

```sh
cargo xtask run                   # boot to the desktop in a QEMU window
cargo xtask run --theme dark      # ... with the dark theme
cargo xtask run --headless        # serial console only: a shell in your terminal
cargo xtask run --ssh --ssh-key KEY.pub    # an ed25519 public key; then: ssh -p 2222 vibe@127.0.0.1
cargo xtask screenshot out.png    # boot headless and save the screen
```

Options worth knowing: `--release`, `--smp N`, `--mem MB`, `--res 1920x1200`, `--scale 150`,
`--kbd fr`, `--uefi`, `--bus pci`. `cargo xtask` without arguments lists everything.

## Tests

```sh
cargo xtask test      # boot headless: kernel self-tests, then the userspace suite
cargo xtask e2e       # boot headless: check screen pixels and injected input end to end
cargo xtask fstest    # persistence across reboots and power cuts
cargo test -p vibe-gfx    # host unit tests of a pure library (same for the others)
```

There are about 1,000 host unit tests, 150 kernel self-tests, a userspace suite that runs in
the guest and end-to-end tests that drive the desktop with injected mouse and keyboard input
and compare pixels. All of it is hermetic: the network tests talk to small servers that the
build tool starts on the host's loopback address, and nothing reaches the Internet.

## How it was made

The coordinator model never wrote features itself. For each piece of work it wrote a brief,
started one or more Opus agents in their own git worktree, read their diff, and ran the full
matrix in QEMU before merging: HVF and software emulation, debug and release builds, 1 to 8
CPUs, both boot paths, both virtio buses. Security-sensitive and core changes (scheduler,
memory, cryptography, TLS, SSH, the secret store) went to a second, independent agent whose
job was to break them with tests, and its findings went back to the author.

[`CLAUDE.md`](CLAUDE.md) is the contract every agent worked from: the hard rules (no
third-party crates, stable Rust, no busy-waiting, `unsafe` confined and justified), the
architecture, and what each part guarantees and does not guarantee. It is the best place to
start reading.

## Limits

This is a demonstration, not a product.

- It runs on QEMU's `virt` machine only. No real hardware has been tried.
- IPv4 only; TLS 1.3 client only; no sound; no web browser; one user and no file permissions.
- The cryptography follows the constructions of audited libraries and is heavily tested, but
  it has not been audited itself. Do not trust it with real secrets.
- The shell is bash-like, not bash: no arrays, and variables are never split into words.

## Licence

The code is under the [MIT licence](LICENSE). The fonts baked into the image, Lato and Source
Code Pro, are under the SIL Open Font License 1.1 (see `assets/fonts`). The Raspberry Pi 3's
firmware files in `firmware/rpi3` (boot, WiFi, Bluetooth) are Broadcom's, Cypress's and Raspberry
Pi's, under their own licences (see [firmware/rpi3/README.md](firmware/rpi3/README.md)).
