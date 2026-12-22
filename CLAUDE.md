# vibeOS

A from-scratch operating system for **arm64**, written in **Rust**, booted with **QEMU** (`virt` machine).
It has a graphical UI. It must stay **light and fast**: today it is a fun project, tomorrow it may be the
base of other projects, so the foundations have to be clean.

This file is the contract every contributor (human or agent) works from. If code and this file disagree,
fix one of them in the same change.

## Hard rules

1. **Zero third-party crates.** Kernel, libraries, userland and `xtask` depend only on `core`, `alloc`
   (and `std` for host-side tools/tests). No crates.io dependencies, no vendored code. The
   exceptions are data, not code: closed firmware files the hardware cannot work without,
   committed unmodified, pinned, with their licences, each set explained in its `README.md`:
   the Raspberry Pi 3's and Pi 4's (GPU boot, WiFi, Bluetooth) under `firmware/rpi/`, and the
   Amlogic video decoder's H.264 microcode under `firmware/amlogic/`. Nothing links against them.
2. **Stable Rust only.** No nightly features, no `build-std`. Toolchain is pinned in `rust-toolchain.toml`.
3. **Light and fast.** Prefer simple data structures and few allocations. No busy-waiting: idle CPUs sleep
   in `wfi`. No polling loops for I/O: everything is interrupt/event driven. Boot to desktop target: < 1 s.
4. **`unsafe` is confined and justified.** Every `unsafe` block has a `// SAFETY:` comment. Wrap raw
   hardware/pointer access behind small safe APIs; the rest of the code stays safe.
5. **SMP-ready from day one.** All shared kernel state is behind locks or per-CPU. No `static mut`.
6. **Everything is verified in QEMU.** A change is not done until `cargo xtask test` passes.
7. **Stay inside the directories you were assigned.** Shared files (root `Cargo.toml`, this file,
   `libs/abi`) change only when your brief says so.

## Layout

```
kernel/        vibe-kernel   the kernel (target aarch64-unknown-none-softfloat, no FP in kernel)
boot/efi/      vibe-efi      UEFI loader BOOTAA64.EFI (target aarch64-unknown-uefi) + its pure, host-tested
                             half (device-tree patching, memory map -> reservations, placement)
libs/abi/      vibe-abi      kernel<->user ABI: syscall numbers, error codes, shared structs (no_std)
libs/gfx/      vibe-gfx      2D graphics: surfaces, blitting, shapes, TrueType text (no_std + alloc, host-testable)
libs/ui/       vibe-ui       widget toolkit on top of vibe-gfx (retained tree, typed messages, "Lagoon" theme)
libs/proto/    vibe-proto    client <-> compositor wire protocol (no deps)
libs/wm/       vibe-wm       compositor engine + desktop shell as a pure library (host-testable)
libs/term/     vibe-term     terminal emulator core: VT parser, screen model, renderer (host-testable)
libs/fs/       vibe-fs       persistent copy-on-write filesystem (pure library, linked into the kernel and xtask)
libs/fat/      vibe-fat      FAT12/16/32 (VFAT long names) and exFAT, read and write (pure library, no_std + alloc):
                             the filesystems of other computers' USB disks, mounted under /media by the kernel's
                             `fs/fat.rs` + `fs/media.rs`; tested against mkfs.vfat/mkfs.exfat images and fsck
libs/fdt/      vibe-fdt      device tree reader (the kernel's) + editable tree/writer (the loader's), host-tested
libs/usb/      vibe-usb      USB protocol (pure library): setup packets, standard/hub descriptors, port status, HID
                             report descriptors and report decoding to evdev events, HID usage -> Linux key codes,
                             the LAN7800 Ethernet chip's bulk framing (`lan78xx`) and the pure half of the xHCI
                             driver (`xhci/`: registers, TRBs, contexts, rings, host-tested against the
                             specification); the kernel's USB host stack in `kernel/src/drivers/usb/` uses it: the
                             host-controller interface `hcd.rs`, the Pi's DWC2 behind it (`dwc2_hcd.rs`), and
                             xHCI (`xhci/`)
libs/mmc/      vibe-mmc      SD/eMMC protocol (pure library, no alloc): commands, CID/CSD/SCR/EXT_CSD, the SD and
                             eMMC initialisation sequences, block I/O with stop and busy wait, recovery, the read
                             self-check, the MBR rule for vibeOS data partitions (type 0xDA) and their first-boot
                             grow, the Amlogic `meson-gx-mmc` register words; simulated cards in its tests. The
                             kernel's `drivers/mmc.rs` registers cards with it, behind the Pi's `sdhost.rs` and
                             the Banana Pi's `meson_mmc.rs`
libs/gmac/     vibe-gmac     Synopsys DesignWare GMAC 3.70a with Amlogic's glue and the RTL8211F PHY (pure library):
                             register values, normal descriptors, ring bookkeeping, clause-22 and PHY set-up and
                             link decoding, tested against a simulated DMA and PHY; the kernel's `drivers/dwmac/`
                             drives the Banana Pi's wired Ethernet with it
libs/vpu/      vibe-vpu      Amlogic G12A/SM1 video output unit (pure library): register map, canvas entries, OSD
                             and encoder decoding, the hand-over check (adopt U-Boot's picture or refuse, naming
                             the register and value), the OSD colour matrix, the page-flip state machine and
                             vertical-sync statistics, the video plane VD1 (`video`: NV12 canvases, the scaler,
                             the register lists in Linux's order, the registers saved and restored, the plane's
                             state machine, the `vpu=video` test pictures and stages); host-tested against the
                             BPI-M2 Pro's measured registers.
                             The kernel's `drivers/meson_vpu.rs` is the Banana Pi's display with it
libs/vdec/     vibe-vdec     Amlogic G12A/SM1 hardware video decoder, H.264 on VDEC_1 (pure library): register map,
                             the firmware file's shape, canvas words and buffer sizes, the session as a non-blocking
                             state machine over an `Io` trait (power-up, firmware DMA, parser packets, the firmware's
                             commands, picture bookkeeping and recycling, drain, stop) and the blocking API a kernel
                             object wraps (`driver`); H.264 streams generated from scratch with known pictures
                             (`synth`: I_PCM and skipped macroblocks) and the decode check the board runs (`check`);
                             feature `sim`: a simulated decoder with an independent reader of the generated syntax;
                             a flush that keeps the picture buffers (`stop_keeping`/`open_with`).
                             The kernel's `drivers/meson_vdec/` is the Banana Pi's decoder with it
libs/lcd/      vibe-lcd      small SPI displays on the Pi's header (pure library, no I/O): the `spilcd=` option, the
                             3.5" ILI9486 board's start-up sequence, address modes by rotation, 16-bit command
                             words, windows, RGB565 conversion; the XPT2046 touch controller's bursts, filtering,
                             pressure and calibration; damage merged into a few rectangles. The kernel's
                             `drivers/spi_lcd.rs` drives the panel and its touch screen with it
libs/bt/       vibe-bt       Bluetooth protocol (pure library): H4 framing, HCI commands/events, Broadcom .hcd
                             patches, L2CAP, ATT/GATT, SMP legacy pairing, HID over GATT; classic Bluetooth
                             (`classic`: inquiry, paging, Secure Simple Pairing, link policy and sniff; `chan`:
                             L2CAP dynamic channels; `sdp`; `avdtp`: the A2DP source's signalling and media
                             packets); the kernel's `kernel/src/drivers/bt/` drives the Pi 3's BCM43430A1 and
                             the Pi 4's CYW43455 with it, `bt=on`
libs/sbc/      vibe-sbc      SBC, the A2DP codec (pure library, f32, no alloc): encoder and decoder, mSBC; every
                             frame checked against ffmpeg (`cargo test -p vibe-sbc -- --ignored`)
libs/rdp/      vibe-rdp      RDP server protocol (pure library): X.224/MCS/GCC (TLS only, no NLA), licensing,
                             capabilities, fast-path input and bitmap updates, planar compression (bottom-up rows,
                             checked against FreeRDP), the clipboard (`clip`), sound (`sound`: rdpsnd), the device
                             channel's handshake (`rdpdr`), `rdpd.conf` and its PBKDF2 password hash (`conf`)
libs/net/      vibe-net      IPv4 network stack: Ethernet, ARP, IPv4, ICMP, UDP, TCP, DHCP, loopback (pure library,
                             linked into the kernel; time, frames and randomness fed in)
libs/http/     vibe-http     network wire formats for userspace: URLs, DNS messages, HTTP/1.1 client (pull and
                             push), server-sent events (pure library)
libs/json/     vibe-json     strict JSON (RFC 8259) parser and serializer (pure library)
libs/html/     vibe-html     reading web pages (pure library): a tolerant HTML tokenizer, text extraction (title,
                             headings, lists, tables, `text [n]` links, main content), encodings (UTF-8,
                             windows-1252, UTF-16), strict request URLs and links (IDN as punycode), the address
                             rules and the untrusted-data frame of the agent's `fetch`
libs/agent/    vibe-agent    the agent's core: provider wire formats (Anthropic Messages, DeepSeek Chat Completions),
                             the loop as a state machine, tools, sessions, agent.conf (pure library; also the
                             scripted fake model the tests use)
libs/crypto/   vibe-crypto   cryptography (pure, no_std, no alloc): SHA-2, HMAC, HKDF, ChaCha20, Poly1305,
                             ChaCha20-Poly1305, AES-128/256-GCM (bitsliced, constant time), X25519, Ed25519,
                             verify-only ECDSA P-256/P-384 and RSA PKCS#1 v1.5/PSS, constant-time helpers,
                             zeroization, and the ChaCha20 fast-key-erasure `Csprng` the kernel uses; vectors in
                             libs/crypto/tests/vectors
libs/tls/      vibe-tls      TLS 1.3 client (pure library): the RFC 8446 state machine, record layer, key schedule,
                             X.509 path validation and host names, the root store format
libs/ssh/      vibe-ssh      SSH-2 server protocol (pure library): version exchange, binary packets, curve25519
                             key exchange and re-keys (strict KEX), public-key authentication, session channels,
                             `authorized_keys` (and its editing, `authorized`), host key file, sshd.conf (and its
                             rewrite, `conf::edit`); feature `client`: a client half for tests
libs/flate/    vibe-flate    DEFLATE (RFC 1951) inflate/deflate, gzip (RFC 1952), zlib (RFC 1950), CRC-32, Adler-32:
                             streaming with fixed memory, levels 0..9 (pure library; for HTTP Content-Encoding, PNG)
libs/png/      vibe-png      PNG reading (pure library, on vibe-flate): every colour type and depth, tRNS, Adam7, CRCs,
                             rows streamed as premultiplied ARGB (a picture of any size decodes in two rows of
                             memory), bounded by a pixel limit checked before inflating; checked against PIL
libs/archive/  vibe-archive  tar (ustar, pax, GNU long names) read/write, zip read (zip64), safe member paths
                             (pure library; the I/O and extraction rules are /bin/tar's and /bin/unzip's)
libs/text/     vibe-text     text processing (pure library): linear-time regular expressions (Pike VM; POSIX ERE/BRE
                             plus `\d \w \s \b`), diff (Myers, bounded work), unified-patch parsing and applying (path
                             checks), sed's parser and executor, tr, sort keys and field lists, a line reader
libs/mp4/      vibe-mp4      MP4 (ISO BMFF) reading: the movie box, tracks, sample tables expanded to samples (offset,
                             size, decode/presentation time, key frame) with the edit list applied, H.264 `avcC`,
                             H.265 `hvcC` (`hvc1`/`hev1`) and Annex B conversion, AAC `esds`/AudioSpecificConfig (pure
                             library; checked against ffprobe)
libs/hevc/     vibe-hevc     H.265 bitstream reading (pure library, MIT, from the specification): NAL units, SPS (VUI,
                             HRD), PPS (tiles), scaling lists, short-term RPS (predicted sets too), slice segment
                             headers (long-term references, list modification, weights, entry points, the data's
                             escaped byte offset), POC, the decoded picture buffer (marking, lists, output order);
                             Main and Main 10, 4:2:0 only; `sand`: the block's SAND pictures as planar YUV
libs/hevc-rpi/ vibe-hevc-rpi the Pi 4 HEVC block's phase-1 command lists and the decoding loop (`session`: NAL units
                             in, picture jobs out: DPB slots, references, output order); pure library, **GPL-2.0-or-
                             later** (it follows Linux's hevc_dec driver: `libs/hevc-rpi/COPYING.md`), so every
                             program linking it is GPL; the kernel never links it
libs/mmal/     vibe-mmal     the Raspberry Pi firmware's MMAL message protocol (components, ports, formats, buffers,
                             events) over its `mmal` VCHIQ service (pure library)
libs/aac/      vibe-aac      AAC-LC decoder (ISO/IEC 14496-3; pure library, f32): raw frames from MP4 to 16-bit PCM,
                             mono or stereo (more channels mixed down); M/S and intensity stereo, noise substitution,
                             TNS, pulses, both window shapes; Main/SSR/LTP refused, HE-AAC decodes its AAC-LC core.
                             Its tables are the standard's numbers; `cargo test -p vibe-aac -- --ignored` compares it
                             with the host's ffmpeg on encoded test signals
libs/rt/       vibe-rt       userspace runtime: entry point, syscalls, RAII handles, allocator, threads,
                             std-like sockets and the DNS resolver (`net`), TLS streams and the trust store
                             (`tls`), command-line plumbing (`cli`),
                             working directory and variables (`env`), terminal sessions and `capture`
                             (`session`), the line editor (`lineedit`), the version shown to people
                             (`version!`: the release number and the git commit xtask passes in
                             `VIBEOS_GIT`; `VIBEOS`: the upstream vibeOS release, credited in About), service control with init
                             (`initctl`: client, sshd's reporter, and the manager init runs), sound output
                             (`audio`: the Pi's firmware `AUDS` VCHIQ service, paced by its completions, or
                             `btaudio`: SBC to the kernel's A2DP output, or `remoteaudio`: PCM to rdpd), a
                             Bluetooth headset's microphone (`btmic`), the
                             VideoCore's codecs through MMAL (`vcodec`: H.264/JPEG encoders, `decode_jpeg`; needs
                             `MEDIA`)
libs/app/      vibe-app      GUI app glue: compositor connection, window buffers, event loop (`run`),
                             shared dialogs (file chooser, message box), desktop settings
user/*/                      userspace programs: init, sh, compositor, the apps (about, widgets, terminal,
                             files, editor, calc, monitor, settings), network tools (ping, curl, wget, nc,
                             ifconfig, host, cksum, web: a page as text, whose lib half is the agent's fetch),
                             gpio (the Pi's header pins: info, get, set, toggle, blink, wait, watch, test),
                             pwm, i2c, spi (the header's PWM channels and buses: set, scan, get, xfer, test),
                             mic (a Bluetooth headset's microphone: test, record to a WAV file),
                             uart, rtc (a serial port: the header's, or with `-p N` a USB serial adapter; an I2C
                             clock chip, set at boot), vcenc (the VideoCore's H.264 and JPEG encoders and JPEG
                             decoder through `vibe_rt::vcodec`, the Video app's decoder plumbing with other
                             setups; launcher "Hardware encoder", capability `media`, which `/bin/terminal` hands
                             to the one program it runs), hevcdec (H.265 on the Pi 4's HEVC block, a SHA-256 per
                             output frame to compare with ffmpeg's; launcher "H.265 check" runs `hevcdec test` on
                             `/data/hevc`, capability `media`; GPL: links vibe-hevc-rpi),
                             text tools (grep, head, tail, wc, find, env, true, false, sort, uniq, cut, tr, sed,
                             diff, patch), archives (gzip, gunzip, zcat, tar, unzip), agent (the coding/operations
                             agent), sshd (the SSH server), rdpd (the remote desktop server), tests, gfxdemo, benchmarks (`bench`: cpu, mem, sys,
                             disk, net with `--peer` to `cargo xtask bench-peer`, crypto, gfx = `simdbench`; one
                             `GROUP NAME VALUE UNIT` line per result, or `--progress` tab-separated records for a
                             program; the `benchmark` app, launcher "Benchmark", runs it and shows it live);
                             every crate here is built and installed
                             as /bin/<name> in the system image; `video` plays H.264 MP4 on the machine's hardware
                             decoder: the Pi's with its AAC sound (or a WAV file), the pictures timed by the
                             sound's clock; the Amlogic boards' (`vibe_rt::vdec`, no sound there) timed by the
                             monotonic clock (launcher "Video", capability `media`; its pure half is a library,
                             `cargo test -p video`); and H.265 MP4 (Main, Main 10) on the Pi 4's
                             HEVC block (`user/video/src/hevc.rs`: the session's DPB slots over a growing pool of
                             SAND buffers shown on video planes; the app links vibe-hevc-rpi, so `/bin/video` is
                             GPL-2.0-or-later as a whole); `cctv` (personal branch `cctv`, not for
                             upstream) is a camera wall for IP cameras: RTSP/H.264 live view of several cameras
                             in one window (a video slot each), ONVIF pan/tilt, presets, motion events,
                             discovery, sound (G.711), snapshots, encrypted backups; its protocol half is a
                             host-tested library (`cargo test -p cctv`), cameras in /data/etc/cctv.conf, passwords
                             in the secret store (launcher "CCTV", capabilities `media secrets`)
xtask/                       host build tool: build, image packing, run/test/e2e QEMU, screenshots with input,
                             the Raspberry Pi 3 card image (`rpi3-image`, `rpi3-flash`) and JTAG (`rpi3-jtag`)
firmware/rpi/                the Raspberry Pis' firmware files (see rule 1): boot/ onto the card, brcm/ into the system
                             image's /lib/firmware/brcm (Model B, and the B+'s: experimental, `docs/rpi3-b-plus.md`:
                             the WiFi driver reads the chip's cores from its enumeration ROM and boots the B's
                             Cortex-M3 43430 or the B+'s Cortex-R4 43455; `drivers/usb/lan78xx.rs` the B+'s Ethernet;
                             the Bluetooth patch by board; `hwinfo` `board.support`)
firmware/amlogic/            the Amlogic video decoder's H.264 microcode (see rule 1), for the S905X3 boards:
                             xtask puts it into their system images at /lib/firmware/meson/vdec/, where the
                             kernel's decoder driver loads it when a session opens
```

Pure libraries (`gfx`, `ui`, `proto`, `wm`, `term`, `fs`, `fat`, `usb`, `mmc`, `gmac`, `vpu`, `vdec`, `lcd`, `net`, `http`, `json`, `html`, `agent`, `crypto`, `ssh`,
`tls`, `flate`, `png`, `archive`, `text`, `mp4`, `hevc`, `hevc-rpi`, `bt`, `sbc`, `rdp`) never make syscalls: OS glue feeds them events and time.
That keeps them testable on the host with pixel-exact damage harnesses — keep it that way.

```
assets/                      fonts (OFL-licensed) and other data baked into the image (same paths,
                             e.g. assets/etc/apps.conf -> /etc/apps.conf, the launcher's app list;
                             `/data/etc/autostart` lists launcher commands the compositor starts once
                             the desktop is on screen, with their entries' grants (others are ignored);
                             its optional 4th field lists flags: `single` (one window at a time:
                             starting it again brings the open one forward; the compositor ties
                             each launched pid to its entry, `Engine::app_launched`/`client_pid`)
                             and capabilities: `process` opens processes
                             by pid — the System Monitor's "End process"; `network` reconfigures
                             the network — Settings -> Network (each a resource handle reduced to
                             that one right); `services` asks init to apply service settings now —
                             Settings -> Remote Login (a write-only duplicate of init's
                             service-control channel, `vibe_rt::initctl`); `media` opens the media hardware
                             (the Pi's VideoCore services: hardware video decode, audio, JPEG; the Pi 4's
                             H.265 block; the Amlogic boards' video decoder, `VDEC_OPEN`) — the Video,
                             Hardware encoder, H.265 check and Settings entries (a resource handle with
                             `MEDIA`); `secrets` uses the
                             protected secret store — the Agent entry (a separate resource
                             with exactly `BASIC | SECRETS`, which `/bin/terminal` moves into the
                             program it starts, `vibe_rt::secret::take_for_launch`) and, on the `cctv`
                             branch, CCTV (camera passwords))
```

Userspace is built for `aarch64-unknown-none` (hard float, NEON allowed). The kernel is built for
`aarch64-unknown-none-softfloat` so kernel entry/exit never touches FP state; FP/NEON registers are saved
only on context switch between user threads.

## Platform

- QEMU `virt`, 1+ CPUs, RAM from the device tree (never hard-code RAM size). HVF acceleration on Apple
  Silicon (`-accel hvf -cpu host`), TCG fallback (`-cpu cortex-a72`) — the kernel must work under both.
- Hardware discovery through the **device tree** passed by QEMU. No hard-coded MMIO addresses outside
  the earliest boot console.
- Devices: PL011 UART (serial console / log), GIC (v2 and/or v3, whatever HVF + TCG require), ARM generic
  timer, PSCI (power off, reset, secondary CPUs), virtio-mmio transport with virtio-gpu, virtio-input
  (keyboard + tablet), virtio-blk, virtio-rng, virtio-net, PL031 RTC. Later: virtio-sound.
- A probe uses a device only if its node is available (`Fdt::find_available`: `status` of the node and its
  ancestors), with the documented Pi exceptions; `no-map` reserved memory is never mapped; a bus without
  `dma-ranges` has bus address = physical address.
- The console UART is the one `/chosen/stdout-path` names, of a kind `kernel/src/console/uart.rs` drives:
  PL011, or the Amlogic UART (`console/meson.rs`, no emulator: see its docs for what it relies on). A tree
  with no such console means no UART (log history only), never a fallback address. Where the boot tables
  cannot reach the UART (RAM in its 1 GiB block: the Pi, the BPI-M5) it is mapped as one device page right
  after the early map is narrowed (`console::early_attach`), so output is live before `mm::init`.
- Banana Pi BPI-M5 (Amlogic S905X3; work in progress, no QEMU model): booted by mainline U-Boot's `booti`
  with U-Boot's own device tree; console, entropy (`drivers/meson_rng.rs`, clock gates `meson_clk.rs`),
  USB, the SD slot and eMMC and wired Ethernet so far. Facts with their sources and what the board showed:
  `docs/bpi-m5-port.md`, `docs/bpi-m5-usb.md`, `docs/bpi-m5-net-mmc.md`; user guide: `docs/bpi-m5.md`. The same image runs the BPI-M2 Pro (same SoC and USB wiring).
  A block's power domain is never isolated while it may have memory transactions in flight: the
  video decoder's stop waits for its DMA and closes its request port at the memory controller
  (DMC_REQ_CTRL, `drivers/meson_dmc.rs`) first; isolating with a transaction in flight hung the
  whole SoC (`docs/bpi-m5-display-video.md`, "The freeze").
- USB host controllers (`kernel/src/drivers/usb/mod.rs` picks one per machine: a host-mode DWC2 in the
  tree, else the DWC3, else a PCI xHCI): the Pi's DWC2; xHCI (`usb/xhci/`) on PCI (QEMU `qemu-xhci`,
  `cargo xtask run --usb [--usb-disk FILE]`: hub, keyboard, tablet, optional mouse and stick in place of
  the virtio input devices) and on the Banana Pi's DWC3, which the `dwc3` late-init stage brings up first
  (`drivers/dwc3.rs`: Amlogic power domain, clock, resets, glue and USB2 PHYs, the hub's GPIOs, the core in
  host mode; USB 2 speeds only, the USB3 PHY is left alone) and hands over as `dwc3::host()`. The boards'
  controller memory is not cache-coherent: rings and contexts live in uncached mappings, data goes through
  bounce buffers with cache maintenance (`xhci=noncoherent` forces that path on QEMU). The bus and class
  drivers reach a controller only through `usb/hcd.rs`. SuperSpeed devices work on the xHCI's USB 3 root
  ports (the Pi 4's blue ports, seen at 5 Gbit/s); SuperSpeed hubs (`bus.rs` `ss_hub_port`: their own
  descriptor, `SET_HUB_DEPTH`, port status layout, warm reset) are written but not yet seen on a board.
  Hub ports are debounced (100 ms of a stable connection before the reset, as Linux) and say why a
  device is removed. `usbbench` (boot argument): each USB disk's first 64 MiB read at three command
  sizes, per-stage times and USB 3 link error counts (read-only).
- SD cards and eMMC (`kernel/src/drivers/mmc.rs` on `vibe-mmc`): the Pi's SDHOST (`sdhost.rs`) and the
  Banana Pi's `meson-gx-mmc` (`meson_mmc.rs`: `amlogic,meson-axg-mmc` or U-Boot's
  `amlogic,meson-sm1-mmc`; the SD slot is `mmc0`, the eMMC `mmc1`; commands complete by interrupt, data
  goes through a bounce buffer with cache maintenance; after the controller's reset pulse the clock
  word is written before anything else, or the board hangs). A whole card is read-only; only MBR
  partitions of type 0xDA are writable (`mmcNpK`, the vibeOS data volume), on the Banana Pi only after
  a read self-check, and the controller refuses writes outside them; a blank last data partition is
  grown to the end of the card at first boot. Never touched: the signal voltage, an eMMC's boot areas.
  Boot argument `mmc=ro,hs,nocd,noreset,phase270,nosd,noemmc` (Banana Pi; `ro`: nothing is written).
  A `data=mmc…` device that is not there is final: no `/data`, no wait.
- The Banana Pi's wired Ethernet (`kernel/src/drivers/dwmac/` on `vibe-gmac`; `amlogic,meson-g12a-dwmac`):
  the `dwmac` stage (before `net`) registers `eth0` with the link down; an `eth` thread then does the
  bring-up (glue register, MDIO multiplexer, pins, the PHY's reset on GPIOZ_15, RTL8211F set-up, DMA
  reset, rings in uncached memory, cacheable buffers with cache maintenance) without relying on what
  U-Boot left, and reads the PHY once a second for link changes: the one deliberate timer in a driver
  (the PHY's interrupt goes through a GPIO interrupt controller nothing drives). Receive and transmit
  are interrupt driven like virtio-net's. The speed is always the one the PHY reports (it gives up
  gigabit by itself on a cable that cannot carry it, after more than 10 s). `dwmac=off|promisc`, bench options as a list `dwmac=fast,slow,noeee,flap` (10/100 only, 10 only, EEE off,
  autonegotiation restarted once 10 s after the first link-up); link reports (MAC/DMA/MMC/glue/PHY) at link-up, +5 s, +30 s.
- PCI (`kernel/src/drivers/pci/`): generic ECAM host bridges from the device tree, bus scan, BARs (the
  firmware's assignment kept when complete, else assigned by the kernel), INTx through `interrupt-map`
  (shared, level) and MSI-X through a GICv2m frame (HVF; TCG with `--gic 2`; not the GICv3 ITS). Every
  virtio device works on either transport (`virtio/transport.rs`: virtio-mmio or modern virtio-pci).
- Displays (`kernel/src/drivers/display.rs`): virtio-gpu, else on the Amlogic boards the VPU
  (`drivers/meson_vpu.rs` on `vibe-vpu`: U-Boot's picture adopted without touching the mode, only after
  the registers it left are checked; clients draw into a cacheable shadow, presents are copied to one of
  two scan-out buffers and shown by rewriting the plane's canvas entry in the vertical-sync interrupt,
  which is on only while a flip is in flight; no hardware cursor, fixed mode; on any mismatch it declines
  and the next kind shows the picture; one video plane, VD1 (`meson_vpu/video.rs`: an NV12 picture in
  physically contiguous memory, cropped and scaled into a rectangle under the desktop, BT.709 or BT.601
  limited range; changes made in the same interrupt, a new picture at the same geometry is two canvas
  entries; the registers it touches read once before and written back as found when it is removed;
  canvas entries 0x50/0x51, never 0x80..=0xFF, the decoder's; nothing read-modified-written in the
  interrupt, where OSD1's enable bit reads 0; while it shows, OSD1's premultiplied pixels go through
  the OSD blend core marked premultiplied and its alpha divide, then a straight postblend:
  `vibe_vpu::video::Blend`, the vendor kernel's path); `vpu=off|test|video|blend|w0|keepmatrix|late`
  (`video`, `blend`: bench self-tests before the desktop; experiment-only blend modes `straight`,
  `postpremult`/`premult`, `divide`, `core` (the default), `coredin`, `coreplain`); it alone
  sets `display::FLAG_VSYNC` with the measured rate, and the compositor then starts frames just before
  the sync instead of right after a completion: `vibe_wm::pacing`), else a firmware
  `simple-framebuffer` node, else QEMU `ramfb` (through `fw_cfg`), else headless;
  `display=virtio|meson|simplefb|ramfb|none` forces one (`meson` still falls back to `simplefb`). The
  plain framebuffers have no hardware cursor (`DisplayInfo` flags say so; the compositor draws it) and a
  firmware one has a fixed mode. Before all of them on a Raspberry Pi, `spilcd=35a[,...]` makes the 3.5"
  480x320 SPI panel on the header the display (`drivers/spi_lcd.rs` on `vibe-lcd`; experimental, not yet seen working:
  the one board tried stayed white under Linux's driver too; `diag` cycles wiring variants with test bars;
  user guide `docs/spi-lcd.md`): a framebuffer in RAM; a present converts the damage to RGB565 in a
  staging copy and the `spilcd` thread sends it over SPI0 (CE0, data/command GPIO 24, reset 25; 16 KiB
  transfers, `Spi::write` drops what comes in), completing the present when sent; the panel's reset and
  start-up run in that thread, not at boot. Its XPT2046 (CE1, 2 MHz) is an absolute pointer with the left
  button: the pen line's falling edge (GPIO 17, `bcm2835_gpio::set_kernel_event`) wakes `spilcd_touch`, which
  reads every 12 ms only while pressed (a line low with no reading for 50 tries is waited out until it goes
  high). The driver owns SPI0's pins and those three. **Several screens** (up to `display::MAX_DISPLAYS`, 4): the first is the
  display, the others `display::register_extra`; each is its own `Display` object, reached from any display
  handle by `DISPLAY_OUTPUT` (113: handle, index -> a handle with the same rights; `NOT_FOUND` past the last;
  `vibe_rt::display::Display::output`). virtio-gpu gives one per enabled scanout (`gpuoutputs=N` forces the
  first N; `cargo xtask run --outputs N`, screenshot scripts' `shothead N FILE`); the Pi 4's second HDMI port
  is a second HVS instance (`bcm2835_hvs::register_second`: the firmware's display 1, its own channel,
  PixelValve, list slots, EDID and timing, no video planes; `max_framebuffers=2` in the card's config.txt;
  `hdmi1=off`; experimental, not yet seen on a board, its scanout charged to the first screen's video budget).
  The compositor (`Screen` in `user/compositor`) extends the desktop over them (the engine's
  `Engine::set_outputs`: rectangles in desktop coordinates, the primary at the origin; panel, dock and
  launcher on the primary; windows maximize on the screen they are on; the pointer never leaves the screens;
  the shared edge does not snap; `render_outputs` draws each screen through `Canvas::new_at`) or mirrors
  the primary onto them (scaled to fit, nearest pixel), as the desktop settings say (`Settings::mirror`,
  `Settings::screen_side`: right/left/above/below; keys `mirror_screens`, `screen_side`; Settings -> Display
  shows them with more than one screen, `Settings::screens`). With several screens the kernel does not track
  the cursor: the compositor moves it and shows it on the screen under the pointer. The wallpaper is the
  primary's picture, its edge pixels stretched where another screen is larger; videos show on the primary's
  planes only. 4K: the EDID table has 2560x1440 and 3840x2160 at 30 and 60 Hz; the Pi 4's first port does 4K60
  (`hdmi_enable_4kp60=1`), its second 340 MHz (4K30).
- The Amlogic boards' H.264 decoder (`kernel/src/drivers/meson_vdec/` on `vibe-vdec`; `amlogic,sm1-vdec`, VDEC_1
  with Amlogic's firmware from `/lib/firmware/meson/vdec/g12a_h264.bin`): the late-init stage `meson-vdec` (after
  `proc`) reserves the media pool (`mm/media.rs`: 64 MiB of contiguous RAM below 4 GiB taken from applications at
  boot; `vdec=off` takes nothing, `vdec=mem:N` sizes it) and registers the mailbox and parser interrupts; the
  decoder stays powered down until a session opens (`meson_vdec::open` -> `Session`: `feed` whole NAL units with a
  timestamp and back-pressure, `next_picture` (NV12 in the pool, luma then chroma), `release`, `drain`, `close`
  powers it down, `restart` is a flush keeping the picture buffers; one session at a time; the `VideoDecoder`
  object wraps it). Its pool blocks are reference counted (`media::Block`): a block a VMO holds goes back
  to the pool only with the VMO. Canvas entries go through
  `drivers/meson_canvas.rs`, the one owner of the table (indices 0x80..=0xFF are the decoder's). Interrupt driven;
  the firmware DMA's busy bit and a full ring's level are the only values looked at again after a sleep. Bit-exact
  on the board from 320 pixels wide up (x264 Baseline and High, 1280x720); pictures 256 pixels wide or less do
  not decode, and slices with the deblocking filter off leave lines undefined (docs/bpi-m5-display-video.md,
  "The decoder on the board"). `vdec=test` runs the board check (generated streams with known pictures, x264
  clips with ffmpeg's hashes from `/lib/vdec-test/`), `vdec=trace` records protocol events. Nothing on QEMU or
  the Pi (no node: silent).
- Stall detection and the SoC watchdog (`kernel/src/stall.rs`, `drivers/meson_wdt.rs`), boot option
  `wdt=SECONDS[,limit=S][,report=MS][,test=S]`, off by default: every CPU's own timer records a
  heartbeat every 100 ms; while all online CPUs' are younger than `report` (500 ms) the Amlogic
  watchdog (`amlogic,meson-gxbb-wdt`, armed for SECONDS, 1..65) is serviced, so a CPU stuck with
  interrupts masked, in a handler or on a hung bus access resets the board by itself. The first CPU
  that sees another stop writes a stall report (straight to the UART when the watchdog is armed):
  per CPU the heartbeat's age, where a lock or `IrqGuard` last masked interrupts (`#[track_caller]`
  in every build, recorded only with the option), the interrupt in progress, the thread, the last
  MMIO accesses (physical). The same facts go to a black box in uncached RAM that survives the
  watchdog reset for U-Boot's `md.q` (address in the boot line). `limit` ends the servicing at
  that uptime, `test` stalls the last CPU on purpose. Without the watchdog (QEMU, the Pi): reports
  only. Format and costs: `docs/bpi-m5-port.md` ("Watchdog and stall reports").
- Two boot paths, one kernel entry (arm64 `Image` protocol: MMU off, `x0` = DTB, EL1 or EL2): QEMU
  `-kernel`/`-initrd` (default), or UEFI (`--uefi`): EDK2 runs `EFI/BOOT/BOOTAA64.EFI` from the GPT disk
  image, which loads `vibeos/kernel` + `vibeos/system.img` from the ESP and passes everything (bootargs from
  `vibeos/cmdline.txt`, initrd, GOP framebuffer, UEFI reservations) in the device tree. EDK2 must expose
  the DT (`-machine virt,acpi=off`); the kernel never parses ACPI. A GPT partition of type vibeOS data
  (`kernel/src/drivers/partition.rs`) is a data disk like any other, and so is an MBR partition of type
  0xDA on a USB disk (`partition::scan_mbr`, named `sda2`; a disk holding a vibe-fs volume itself is never
  read as a table; a blank last one grows to the disk's end, as the SD card's). `data=a,b` takes the first
  of a list present at boot, else the first to appear: the Pi card image says `data=mmc0p2,sda2`, so it
  boots from an SD card or a USB stick (`docs/rpi3-boot.md`: USB and network boot, `rpi3-netboot`,
  `rpi3-image --bootcode-only`, and the permanent `--program-usb-boot`).

## Kernel architecture

Small monolithic kernel with a handle-based object model (drivers live in the kernel; policy lives in
userspace).

- **Memory**: 4 KiB pages, 48-bit VA. Kernel in the upper half (TTBR1) with a direct map of physical RAM
  (less the device tree's `no-map` reserved memory, which is never mapped);
  each process owns a lower-half address space (TTBR0, ASID-tagged). W^X everywhere; kernel text read-only.
  Physical frames: a buddy allocator (`mm/buddy.rs`, `mm/frame.rs`); user pages come from it directly. Kernel
  pages (heap slabs, page tables, kernel stacks, VMO tree nodes) come from `mm/kpage.rs`: 2 MiB arenas taken at
  the lowest free address and returned when empty (one spare kept), else single fallback pages when no 2 MiB
  block is free or taking one would cross the user reserve. Kernel pages and heap objects up to 4 KiB thus
  fail only when no page is free, and stay packed in a few arenas (fallback pages and heap allocations above
  4 KiB, which come from the buddy as contiguous blocks, can still land anywhere). A 16-byte descriptor per page
  (0.4 % of RAM), carved at boot from the highest free RAM range. Kernel heap (`mm/heap.rs`): 20 size classes up
  to 2 KiB on one-page slabs behind per-CPU caches (IRQs masked, no shared lock), page-sized objects as kernel
  pages, larger ones from the buddy; empty slabs go back (8 spare per class); cheap double-free checks panic in all builds.
  `SysInfo::free_ram` is what applications can get; `info::MEMORY` (`MemInfo`) adds the free pages inside
  arenas, the free-block histogram and the heap's held vs in-use bytes.
- **Scheduling**: preemptive, per-CPU run queues ordered by fair-share virtual runtime, tickless (one-shot
  timer deadlines, no periodic balancer). Threads migrate unless pinned: placement at wake-up, idle stealing,
  push at slice expiry (invariants in `kernel/src/sched/mod.rs`; "current CPU" is stable only with IRQs
  masked or in a pinned thread). Kernel threads and user threads share one `Thread` type.
- **Objects and handles** (userspace sees `u32` handles with rights):
  `Process`, `Thread`, `Vmo` (memory object, mappable and shareable — this is how window surfaces and the
  framebuffer are shared), `Channel` (message pipe carrying bytes + handles), `File`, `Display`, `InputQueue`,
  `Socket`, `NetWatch`, `VcService` (a Raspberry Pi firmware service over VCHIQ, `kernel/src/drivers/vchiq.rs`:
  messages and bulk transfers to and from VMOs, syscalls 161..=164, needs a resource with `MEDIA`).
  `VC_BUFFER` (165) gives the firmware RAM of ours (its `SMEM` service, `kernel/src/drivers/vcsm.rs`): a VMO
  plus the firmware's handle, for MMAL zero-copy buffers; freed only once the firmware let go of it.
  `DISPLAY_VIDEO` (109) shows such buffers as scaled YUV pictures on the display's video planes (the Pi's
  HVS, up to 4, under the framebuffer, which then blends with per-pixel alpha); `display::FLAG_VIDEO_PLANE`.
  On the Amlogic boards it takes physically contiguous VMOs instead (NV12, one plane: the topmost);
  `DisplayInfo::video_caps` gives the formats (`display::video_format_bit`: `VIDEO_I420`, the Pi 4's
  `VIDEO_SAND8`/`VIDEO_SAND10`, `VIDEO_NV12`;
  `VIDEO_ARGB` where the display also takes ARGB pictures over the framebuffer, `VIDEO_ABOVE`: the Pi's
  HVS, which the compositor then animates windows on, `user/compositor/src/animplanes.rs`)
  and the memory (`VIDEO_MEM_VC`, `VIDEO_MEM_CONTIGUOUS`); the kernel's `display::PictureMemory` is the
  one or the other, and a display refuses the kind it does not read (`WRONG_TYPE`). The plane going on
  and off is logged (`display: video plane on|off`).
  `HevcDecoder` (`HEVC_OPEN`/`HEVC_DECODE`, 187..=188, `kernel/src/drivers/hevc_dec.rs`; needs `MEDIA`; shared:
  any number of handles, a picture at a time on the block; `hevc=off`): the Pi 4's H.265 block. A job is a phase-1 command list (register writes
  checked by `vibe_abi::hevc::check`: a whitelist, the bitstream named by an offset into a `VC_BUFFER`,
  bounded) and `VC_BUFFER` pictures (SAND columns + motion vectors, sizes checked against the picture);
  the kernel supplies every physical address and owns the intermediate buffers; blocks until phase 2 ends.
  `BtAudio` (`BT_AUDIO_OPEN`..`BT_AUDIO_CONTROL`, 189..=192, `kernel/src/drivers/bt/audio.rs`; needs `MEDIA`;
  one handle at a time): the connected A2DP headset or speaker. The program writes whole SBC frames of the
  stream's configuration (`BtAudioInfo::generation`) into a bounded queue; the Bluetooth host thread
  (`bt/a2dp.rs`) sends them at the stream's own clock, starts the stream on `PLAY` and suspends it on
  `PAUSE`. While sound is wanted the link's policy forbids sniff mode and a link already in sniff is asked
  to leave it (a headset puts an idle link in sniff; the controller then frees ACL buffers only at the
  sniff anchors and the sound stalls). Classic links have their own ACL credits (`hci.rs`). A device that
  advertises LE at a public address without "BR/EDR not supported" and without the HID service is paired
  on its classic side, as is one whose LE pairing finds no HID service (dual-mode earbuds: LE is their
  Fast Pair face, audio is classic).
  `BtMic` (`BT_MIC_OPEN`..`BT_MIC_READ`, 199..=201, `kernel/src/drivers/bt/{hfp,mic}.rs` on `vibe_bt::{rfcomm,
  hfp}`; needs `MEDIA`; one handle at a time): a headset's microphone over the hands-free profile, this side the
  audio gateway. On while the handle is open; the headset plays no music meanwhile (A2DP is suspended). The
  bytes are the codec's, over an eSCO link routed to HCI: mSBC (16 kHz, `vibe_sbc::msbc` finds the frames and
  puts silence where one was lost) or CVSD (8 kHz samples). `vibe_rt::btmic` gives 16-bit mono samples;
  `/bin/mic` (launcher "Microphone": record 5 s, play it back on the headset). Checked on the Pi 4 with one headset.
  `VideoDecoder` (`VDEC_OPEN`..`VDEC_CONTROL`, syscalls 193..=198, `kernel/src/object/vdec.rs`, model in
  `vibe_abi::vdec`, userspace `vibe_rt::vdec`): an H.264 session on the Amlogic boards' decoder, needs a
  resource with `MEDIA`, one at a time (`BUSY`; `UNSUPPORTED` without a decoder). A kernel thread per session
  drives `meson_vdec` (interrupts and the client's requests wake it; a timer only while the decoder needs
  one); the handle is a queue each way: `VDEC_FEED` copies an access unit with a timestamp (`WRITABLE` while
  the queue has room), `VDEC_NEXT` takes events (`READABLE`): a buffer set (`EVENT_FORMAT`, fixed per stream
  size), pictures (buffer index, ticket, timestamp, size, crop, error flag), the end after `CONTROL_DRAIN`,
  an error with a reason. `VDEC_BUFFER` gives each buffer once as a read-only contiguous VMO with its NV12
  layout (`VdecBuffer`); `VDEC_RELEASE` gives a picture back by ticket; `CONTROL_FLUSH` (a seek) restarts the
  firmware keeping the set (the buffer on screen may be written after it: hide it). A buffer's memory returns
  to the media pool only when the session, every VMO handle and mapping and the display have let go; closing
  the last handle (or the process dying) powers the decoder down. Kernel self-test against the simulated
  decoder (`object/vdec_tests.rs`).
  `GpioPin` (`GPIO_OPEN`, syscalls 166..=172, `kernel/src/object/gpio.rs` on `drivers/bcm2835_gpio.rs`): one
  of the Pi's header pins (BCM 2..=27), no right needed (open access, chosen deliberately), one owner per pin;
  pins a driver routed with `set_function` or the firmware set to an alternate function (a JTAG card's
  22..=27) are refused; edges counted by the controller's bank-0 interrupt (`READABLE`); a released pin
  keeps its mode and level. Userspace: `vibe_rt::gpio`, `/bin/gpio`; programmer's guide `docs/gpio.md`.
  `I2cBus`, `SpiBus`, `Pwm` (`I2C_OPEN`..`PWM_SET`, syscalls 173..=180, `object/bus.rs` on
  `drivers/bcm2835_{i2c,spi,pwm}.rs`): I2C bus 1 (GPIO 2/3), SPI0 (GPIO 7..=11), PWM 0/1 (GPIO 18/19);
  on the Pi 4 also I2C3..=6 (GPIO 4/5, 8/9, 12/13, 22/23, pull-ups on) and SPI3..=6 (MISO/MOSI/SCLK on 1-3,
  5-7, 13-15, 19-21; chip selects 0/24, 4/25, 12/26, 18/27 driven as GPIO outputs, as the Pi 4's tree
  does), found by the tree's `i2cN`/`spiN` aliases (experimental: not yet seen on a board; QEMU
  `raspi3b`'s generated tree has no I2C/SPI: `UNSUPPORTED` there); the controllers of a kind share an
  interrupt line (`irq::register_shared`, Bluetooth's PL011 included);
  no right needed, one handle each, opening takes the pins (`gpio::take_for_bus`: mark, then check
  GPIO owners; `GPIO_OPEN` takes, then checks). I2C/SPI transfers are interrupt-driven with a timeout,
  their dividers from the firmware's *measured* core clock (up to 400 MHz with `disable-bt`). PWM and
  the firmware's audio service (`AUDS`) exclude each other (`object::vc_service::audio_open`).
  Userspace: `vibe_rt::{i2c,spi,pwm}`, `/bin/i2c`, `/bin/spi`, `/bin/pwm`. `UartPort` (`UART_OPEN`..`UART_PENDING`,
  181..=185, `drivers/bcm2835_uart1.rs`): the mini UART on GPIO 14/15 (free while Bluetooth has the PL011);
  with `uart::OPEN_HEADER` the SoC's UART n, on the Pi 4 also UART2..=5 (`drivers/bcm2711_pl011.rs`, TXD/RXD
  on GPIO 0/1, 4/5, 8/9, 12/13, 48 MHz UART clock; experimental, not yet seen on a board),
  interrupt-driven 4 KiB queues, `READABLE`/`WRITABLE`; an open port holds the ARM clock at its maximum
  (`bcm2835_clk::hold_max`: the core clock, which divides the baud rate, follows ARM turbo). The ARM clock is
  on demand by default (`bcm2835_clk` governor: 600 MHz after a quiet second, back up when an idle CPU finds
  work or a program enters the kernel, `work_started` at EL0 entry: a program started on a busy CPU, as
  sshd starts one, otherwise ran at 600 MHz; no wake-ups while idle; `armclk=max|keep`). `cpudiag` (boot
  argument, Cortex-A72): the core's control registers, in-kernel ALU/L1/L2/RAM timings by the cycle
  counter, and the busiest interrupt lines every 10 s (`irq::COUNTS`). `SYS_INFO` `info::POWER` (`PowerInfo`): the firmware's
  throttled/under-voltage bits, which the panel shows as a lightning bolt. `/bin/rtc` (an I2C DS3231/DS1307:
  init runs `rtc --boot` before ntp, which then writes each sync back, `--rtc`). `vibe_rt::uart`, `/bin/uart`.
  `UART_OPEN` ports 1 and up are USB serial adapters (`drivers/usb/serial.rs` behind the `drivers::serial::
  SerialPort` trait the mini UART implements too; FTDI, CP210x, CH340/CH341, CDC-ACM; the chips' numbers in
  `vibe_usb::serial`, host-tested), numbered as plugged in, `PEER_CLOSED` once unplugged; QEMU `raspi3b` gets a
  looped-back FTDI (`xtask/src/qemu.rs`: an echo server on 127.0.0.1) and `gpio::usb_serial` tests it (QEMU's
  model loses the packet ending an IN's NAK wait: the test allows one leading packet, cause not isolated).
  DMA (`drivers/bcm2835_dma.rs`): channels from `brcm,dma-channel-mask` (`claim`), one control block per
  `run`, its interrupt ends the wait; errors judged by `CS.ERROR` (QEMU's `DEBUG` keeps what is written). The
  SD card (`drivers/sdhost.rs`) reads by DMA through a 64 KiB bounce buffer (a multi-block read's last three
  words by the CPU, as Linux), writes by the CPU unless `sddmawrite` (DMA writes are checked on QEMU
  `raspi3b` only); `sdpio` forces the CPU, `sdbench` compares the two on 32 MiB of reads. Its clock is divided
  from the core clock's *maximum* (`bcm2835_clk::core_clock_max_hz`) and the core clock is held there while
  blocks move (`hold_max`): exactly 25 MHz, never above (the old nominal divider reached 40 MHz under load).
  High speed (CMD6, 50 MHz) is not done: the switch's status read failed with a CRC error on the test card.
  LEDs (`drivers/leds.rs`, from the DT's `gpio-leds`): the Pi 3 B's ACT is the firmware's virtual GPIO (a
  shared page, `SET_GPIO_VIRTBUF`), PWR an expander line; the B+'s ACT is GPIO 29. Modes off/on/disk/
  heartbeat/keep (`vibe_abi::led`; ACT disk, PWR keep by default; `actled=`/`pwrled=`; syscall `LED`, 186,
  no right needed; `/bin/led`); disk activity comes from `leds::activity()` in the SD and USB storage
  drivers; the `leds` thread sleeps unless something is due. Power button: init's `powerbutton=PIN[,high]`
  (`user/init/src/button.rs`: an input with pull-up, both edges, held 100 ms, then the clean power-off; the
  pin is init's from then on).
  One blocking primitive: wait on a set of handles for signals. Authority is a `Resource` handle: the root
  one (init) powers off (`MANAGE`), opens any process by pid (`OPEN_PROCESS`, `PROCESS_OPEN`),
  reconfigures the network (`NET_ADMIN`, `NET_CONFIGURE`) and uses the secret store (`SECRETS`, never implied
  by `MANAGE`); duplicates carry a subset of those rights. init gives the session the root, the serial
  console shell the root minus `SECRETS`, `/bin/tests` everything but `MANAGE`.
- **Syscalls**: `svc #0`, number in `x8`, arguments in `x0..x5`, result in `x0` (negative = `-errno`).
  Numbers and structs live in `libs/abi` and nowhere else.
- **Filesystem**: read-only system image at `/` (loaded by QEMU `-initrd`, files mapped zero-copy) and the
  persistent `vibe-fs` volume on virtio-blk at `/data` (`kernel/src/fs/disk.rs`; copy-on-write, committed in
  the background, on sync and at power off). A small VFS with a mount table in the kernel. Userspace uses
  the std-like API in `libs/rt/src/fs.rs`. **Removable media** (`kernel/src/fs/media.rs`): a USB disk that
  is not the data volume has its FAT/exFAT volumes (the whole disk, or MBR/GPT partitions of FAT types)
  mounted at `/media/<label>` (else `/media/sda1`) when plugged in, and unmounted when pulled out (open
  files then fail; unwritten changes are lost). Nothing else on such a disk is touched or formatted.
  `FS_EJECT` (87, `vibe_rt::fs::eject`, the shell's `eject`) writes out and unmounts every volume of
  the disk; `BUSY` while a file on it is open, `UNSUPPORTED` when the disk also holds `/data` (a Pi card
  image on a stick). `FS_FORMAT` (89, `vibe_rt::fs::format`, the shell's `format DIR fat|exfat [NAME]`,
  Files' folder menu "Format…") erases one such volume and makes a new FAT (FAT32, FAT16/12 when small)
  or exFAT one (`vibe_fat::format`, Microsoft's cluster sizes; fsck-clean), mounted again under its
  new name; same refusals. `FS_MEDIA_WATCH` (88, `vibe_rt::fs::MediaWatch`, object
  `obj::MEDIA_WATCH`) is signalled on every mount and unmount there: the Files app lists each volume
  under Locations (USB icon) and shows Eject in its status bar and folder menu on one, without
  polling. `cargo xtask e2e --only media` covers it (a FAT32 stick built by `xtask/src/fat.rs`,
  QMP hot-unplug and re-plug, `format` to exFAT checked on the host). FAT volumes (`fs/fat.rs` on `vibe-fat`) commit the FAT
  1 s after the first change (the write-back thread's `Committer`); names compare without case, an
  unlinked file is gone for its open handles too.
- **Secret store** (`kernel/src/fs/secrets.rs`, `vibe_rt::secret`): records in `/data/.secrets`
  (`vibe_abi::fs::SECRETS_DIR` at the root of the data volume). No path-taking call reaches it: every path from
  userspace becomes a `fs::UserPath` (normalised lexically: `.`, `..`, repeated slashes; then the mount that serves
  it), which refuses the store and anything below it with `ACCESS`, whether or not it exists (open, create, mkdir,
  unlink, rmdir, rename from or to, stat, statfs, spawn); listings of the volume's root leave it out. Record names
  and contents are protected; that a store exists, and that it changed, is visible (`stat("/data").size` counts its
  entry, the root's mtime and `statfs` move). Only
  `SECRET_READ`/`SECRET_WRITE`/`SECRET_REMOVE` (83..=85) reach it, with a resource carrying `rights::SECRETS`;
  names `[a-z0-9_-]{1,32}`, records up to 4 KiB of opaque bytes, written to a temporary file, renamed and
  committed before the call returns (a temporary file a crash left behind is removed with the record).
  `SecretKeeper::from_startup` keeps the handle reduced to exactly
  `SECRETS` (it can be neither moved nor duplicated). Not protected: the disk image on the host (no encryption
  at rest), old blocks of a replaced or removed record (copy-on-write, no secure delete), and a kernel without
  this guard booted on the same disk.
- **Network** (`kernel/src/net/`, `drivers/virtio/net.rs`): one virtio-net interface plus loopback, IPv4 only (TLS is
  userspace: see TLS below). Fragmented IPv4 datagrams are put back together for UDP only (`vibe_net::reasm`: at most 8 KiB each, 4 at a
  time, 2 s; overlapping pieces drop the datagram; an ONVIF camera's discovery answer needs it); other fragments are
  dropped. The `vibe-net` stack runs behind one mutex; a `net` kernel thread does the device- and
  time-driven work (woken by the NIC interrupt and the stack's one-shot deadline: an idle network takes no wakeups).
  Sockets are `Socket` objects (`READABLE`/`WRITABLE`/`PEER_CLOSED`), syscalls 140..=159 (`vibe_abi::net` documents
  the model). DHCP in the background by default; kernel command line `ip=ADDR/PREFIX,GATEWAY[,DNS]` or `net=off`; `tcptx=KiB` sets every TCP
  connection's send buffer (16..=4096, default 64).
  DHCP (`vibe_net::dhcp`): retransmissions a second apart for the first 10 s after link-up (a fresh link passed no frame
  for 4.5 to 7 s on the Banana Pi bench), then RFC 2131's back-off (4 s doubling to 64 s, each ±1 s); nothing is sent without a
  link; at link-up the exchange starts over at once (new transaction id, back-off reset) and a lease still running is
  kept and confirmed by INIT-REBOOT (ACK keeps it, NAK drops it, silence keeps it); replies are taken broadcast, unicast
  to the offered address or subnet-broadcast. `debug` logs the client's trace (`dhcp:` lines: each message sent and
  received with xid, flags and addressing, drops with their reason, state changes with the next deadline). Name
  resolution is userspace (`vibe_rt::net::Resolver`, `/etc/hosts`). Userspace uses `libs/rt/src/net.rs`. The WiFi
  radio has a switch (`wifi::OP_POWER`, `NET_ADMIN`; returns at once, a kernel thread brings the firmware
  down/up, remembers the choice in the kernel record `sys-wifi-off` and rejoins the saved network): while off,
  scans and joins fail with `BAD_STATE`, nothing is joined at boot, and a WiFi preference falls back to the
  cable (`drivers::net::allowed`). `NetInfo::flags` also carries every device's presence and link and the
  switch (`FLAG_WIRED_*`, `FLAG_WIFI_*`), and the watch fires on them. Whoever shows
  the interface waits on a net watch (`NET_WATCH`, signalled on link and configuration changes, never for traffic)
  instead of polling. The saved configuration is `/data/etc/net.conf` (format and checks in `vibe_http::netconf`;
  written by Settings, applied by init): defaults (DHCP) < the file < the command line. Memory: no network
  allocation needs a block above one page except a datagram's own bytes (fallible: refused or dropped, counted).
  TCP buffers (`vibe_net::ring`) have a fixed capacity charged to the buffer budget at setup but hold 4 KiB pages
  only while data sits in them (an idle connection: none); a page that cannot be had refuses a send
  (`NO_MEMORY`) or drops a segment (resent). Syscalls move stream data a page at a time; the socket table,
  readiness batches and `NET_SOCKETS` work in page-sized pieces; loopback segments shrink to a page when no
  larger block is free.
- **Randomness** (`kernel/src/random.rs`): one kernel CSPRNG (`vibe_crypto::rand::Csprng`, ChaCha20 with
  fast key erasure) seeded from the machine's entropy source (`drivers/entropy.rs`: virtio-rng, the Pi's
  `bcm2835_rng`, or the BPI-M5's `meson_rng`: one 32-bit register with no status bit, so every 32 bytes are
  the SHA-256 of 64 health-checked readings and a generator that looks dead is never registered; its clock
  gate through `meson_clk`) on first use and reseeded at most once a minute; each request expands a one-use key outside the lock. `RANDOM` (160) fills a user buffer
  (`vibe_rt::random::fill`). It **fails closed**: no entropy source, `UNSUPPORTED`, never weak bytes. Kernel
  code takes randomness from `random::fill`, not from the entropy driver. The network stack gets two separate
  draws: its ISN/port SipHash key and the seed of the generator for values sent in the clear (`vibe_net::rng`).
- **Data-independent timing**: on CPUs with FEAT_DIT (Apple Silicon under HVF; not TCG's cortex-a72) every CPU
  sets PSTATE.DIT at bring-up and every user thread starts with it in its SPSR (`arch::cpu::enable_dit`,
  `TrapFrame::new_user`); the `nodit` boot argument turns it off for measurements.
- **TLS** (`libs/tls`, glue `vibe_rt::tls`): a TLS 1.3 client only (RFC 8446). Suites `TLS_CHACHA20_POLY1305_SHA256`
  (preferred), `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384`; x25519 only (a HelloRetryRequest for another group
  is a clear error: no constant-time P-256 yet); server certificates ECDSA P-256/P-384, RSA 2048..8192 (PSS in
  CertificateVerify, PKCS#1 v1.5 in certificates), Ed25519; SHA-1/MD5 refused. X.509 validation: strict DER
  (tolerated: an explicit `critical FALSE`/`cA FALSE`, RSA signature algorithms with absent parameters; subjectAltName
  entries must have their exact GeneralName form), path building with backtracking and budgets,
  basicConstraints/pathLen, keyUsage, EKU (serverAuth on the leaf; serverAuth or anyExtendedKeyUsage on intermediates;
  a system root's EKU not enforced), name constraints (DNS/IP checked; rfc822/URI/otherName... satisfied unless a SAN
  of that form is below, else fail closed; directoryName fails closed), host names from subjectAltName only (RFC 6125
  wildcards, no `_`, no CN fallback, no Public Suffix List), names compared as DER bytes. An EOF without close_notify
  is an error, never a clean end. Absent: TLS 1.2 and older, resumption/PSK, 0-RTT, client certificates (a
  CertificateRequest gets an empty Certificate), revocation (no CRL/OCSP) and distrust-after dates, an "insecure"
  switch. Trust store: `/etc/ssl/roots.bin`, built by xtask at image-build time from the build host's CA bundle
  (`--ca-bundle FILE`; no bundle = no roots, HTTPS fails closed; never committed or downloaded), indexed by subject,
  mapped zero-copy; the image inherits whatever the build host's bundle trusts (locally added corporate or development
  roots too: the list is in `target/vibeos/<profile>/roots*.txt`). Plus the user's `/data/etc/ssl/certs/*.pem`, each
  certificate classified on its own (a file holding a device's leaf and its private CA trusts that CA for every name):
  one with basicConstraints cA=TRUE, keyCertSign if keyUsage is present and serverAuth or anyExtendedKeyUsage if
  extKeyUsage is present is a CA for every name; any other is pinned (accepted only as the exact server certificate,
  the leaf checks still applied). Each is logged to the console (escaped, capped, with a summary of the counts).
  Anything that can write `/data/etc/ssl/certs` controls HTTPS trust. No entropy or no wall clock: fails closed.
  `curl`/`wget` speak `https://` (curl exit 60 certificate refused, 35 handshake/no TLS 1.3/no entropy, 56 truncated;
  wget 5 verification, 4 network; `wget -T` also bounds reads, 900 s by default; curl `--max-time`,
  `--connect-timeout`). Redirects follow curl/wget: https -> http is followed (credential headers — `Authorization`,
  `Proxy-Authorization`, `Cookie`, `X-Api-Key` — dropped whenever the scheme, host or port changes), 307/308 resend
  the body. Programs that only use `net::HttpConnector` do not link TLS (`tls::HttpsConnector` does both schemes).

## Graphics and UI

- Pixel format everywhere: `u32` `0xAARRGGBB`, **premultiplied alpha** (matches virtio-gpu `B8G8R8A8`).
- The kernel exposes the display as a `Display` object (mode info, framebuffer `Vmo`, `present(rects)`).
- The **compositor is a userspace process**. Clients render into shared `Vmo` surfaces and talk to the
  compositor over a `Channel`. Damage-tracked: only changed rectangles are composited and flushed.
- **Video** (`vibe_proto` `VideoQuery`/`VideoBuffer`/`VideoShow`/`VideoStop`, `vibe_app::Context::video_*`):
  a client registers pictures (`VC_BUFFER`s on the Pi: I420, or the HEVC block's SAND; contiguous VMOs in
  NV12 on the Amlogic boards: `VideoBuffer`'s format byte, `VideoSupport`'s `formats`,
  `Context::video_formats`, `VideoLayout::format`) and shows one per frame in an area of its window, in one of up to
  `MAX_VIDEO_SLOTS` (9) video slots per window (`Context::video_show_in`; a player uses slot 0, a camera wall
  one per camera; buffer numbers, up to 96, are shared by the slots); the compositor
  puts the topmost videos of windows that are whole and still on the display's video planes, and in that
  area shows the client's own pixels with their alpha (`Window::video_alpha`: transparent shows the
  picture, translucent is the client's controls over it, blended by the display; elsewhere a window's
  pixels are made opaque). Planes move only with a presented frame (`frame()` returning true), so a
  dragged window and its picture stay together. A mode change (fullscreen, maximize, back) places the
  picture itself until the client draws at the new size (`Window::video_refit`: the area it had at that
  size before, else letterboxed in the content; several videos scale with the window), the area fully
  transparent meanwhile; so does a resize drag while the client is behind the frame
  (`Window::video_resized`: its area scaled to the new size, the picture's shape kept), the part it has
  not drawn yet black. A new picture goes onto its plane at once, without waiting for a frame (only places
  wait for one): a client gives a picture's buffer back to its decoder a while after a newer one replaced
  it (the Video app: 120 ms, at most 4 held, a pool of 11; one held with the Amlogic decoder, whose buffer
  set leaves the window four buffers), since the display may still be showing it.
  H.265 pictures are the HEVC block's SAND columns (`VideoBuffer::format` `VIDEO_SAND8`/`VIDEO_SAND10`,
  `display::VIDEO_SAND8`/`VIDEO_SAND10`): the HVS5 scans them out as they are (format `H264`/`YCBCR_10BIT`
  with 128-byte tiling, the column height as pitch); the compositor's fallback reads them too (and NV12).
  The Video app decodes into them (zero copy, no CPU per picture) and falls back to
  converting pictures itself without a video plane (on the Amlogic boards from NV12: a 720p picture costs
  about 14 ms of drawing, half a CPU). On the Amlogic boards it registers the decoder's buffer set once
  (`vibe_rt::vdec`), holds at most four buffers (two queued, the one on screen and the one before), hides
  the picture during a seek (a flush may write the buffer on screen) and starts its clock at the first
  picture after a start or a seek (no sound there); it refuses with a sentence what the board cannot play
  (more than 1920x1088, 256 pixels wide or less, profiles other than Baseline/Main/High, no room in the
  media pool: `video::check`). The firmware's GPU memory (64 MiB by default, 128 on
  the RustPi card: 1080p takes ~30 MiB, 720p ~16) limits the decoders: the app asks it (`GCMD`
  `get_mem reloc`) and refuses a video that would not fit, since a starved decoder blocks the
  firmware's media service until a reboot.
- **Sound** settings (`Settings::sound_output`: automatic/headphone jack/HDMI/Bluetooth/remote desktop,
  `vibe_proto::SOUND_*`, `Settings::volume` in
  percent; `Setting::SoundOutput`/`Setting::Volume`, keys `sound_output`/`volume` in desktop.conf) are
  desktop settings like the theme: Settings -> Sound sets them, the Video app follows them live (and
  changes them: O cycles the output, up/down the volume). `vibe_rt::audio::volume_centi_db` is the curve
  (60 log10(p/100) dB). Bluetooth and remote desktop fall back to the firmware's output when there
  is no headset or no client with sound. Remote desktop: `vibe_app` asks the compositor for a connector
  (`Request::RemoteAudio`, answered by `Event::RemoteAudio` with a channel end; the compositor hands the
  other end to rdpd, `mirror::ToServer::AudioClient`); `vibe_rt::remoteaudio::RemoteOut` opens a stream
  on it and paces itself (150 ms ahead at most); rdpd plays the newest stream.
- **Benchmark app** (`user/benchmark`: the record reader, run model, saved results and table
  are a host-tested library, `cargo test -p benchmark`): runs `/bin/bench --progress` in a session
  (Stop is its Ctrl-C: it stops between steps, within about a second, and removes its disk files),
  a tile and a bar per group from bench's plan (`P` record: the results each group gives, checked
  by `bench::tool`), results as they arrive, compared with `/data/bench/results.tsv` (the last
  value of each measurement; a change under 3 % is noise and not coloured).
- **Panel meters**: clicking the CPU/memory gauges starts the System Monitor as the launcher does (the
  apps-list entry for `/bin/monitor`: `single`, so an open one comes forward).
- **Accent colour** (`Settings::accent`, an index into `vibe_proto::ACCENTS`: teal (default), blue, purple,
  pink, red, orange, yellow, green, graphite; key `accent` in desktop.conf; Settings -> Appearance, a row of
  swatches): the colours are `vibe_ui::ACCENTS` (a light and a dark variant each), applied by
  `Theme::with_accent` (hover, pressed, soft and on-accent derived; teal is the presets' own palette). It
  rides on `Welcome` and `ThemeChanged`, so the shell and every app recolour at once
  (`vibe_app::theme(fonts, dark, accent)`); `libs/ui/tests/accent.rs` checks the contrasts.
- **Window style** (`Settings::window_style`, key `window_style` in desktop.conf, Settings -> Appearance):
  Lagoon (default) or Bay. Bay (`Look::is_bay`; title bar height and borders are Lagoon's, the work area
  is not: switching re-fits maximized/tiled windows) has round controls on the left and centred titles, a
  top bar and a dock on frosted glass (`libs/wm/src/frost.rs`: the wallpaper blurred once per wallpaper,
  never per frame; a window under the dock is covered, not seen through), vector app icons
  (`appicon.rs`, cached per size). The dock (`dock.rs`) shows apps, not windows: the pinned ones
  (`Settings::dock_pins`, key `dock`, launcher names) then running ones, a window under the entry its
  client was launched as, else the entry named like the client (optionally followed by a detail); click
  starts / brings forward / cycles / minimizes, middle click starts another, right click opens its menu.
  Popups (`popup.rs`, one at a time): the top bar's app and Window menus, the Control Centre (switches,
  volume, output, network from the compositor's net watch: `Engine::set_network`), the speaker's Sound
  menu, and one icon and menu per network device, each shown only when it exists (`NetStatus::wifi`/`wired`,
  from `NetInfo`'s `FLAG_WIRED_*`/`FLAG_WIFI_*` and `wifi::status`): solid when connected, faded and struck
  through when not (WiFi off: fainter). The WiFi menu has the radio's switch (`HostAction::WifiPower`; the
  compositor calls `wifi::set_power` with its root resource reduced to `NET_ADMIN`), the network, signal
  and address; the wired one the cable's state; both open Settings at its Network page
  (`HostAction::LaunchWith`: the entry's command and grants, the engine's own fixed arguments).
- **Video app**: the picture fills the window; the controls (`user/video/src/overlay.rs`: progress bar,
  play/pause, mute, time, open, fullscreen, the title) are drawn over it, translucent, and fade after
  2.5 s of playing (never while paused or pointed at; the pointer hides with them in fullscreen,
  `Ui::set_canvas_cursor`). A click plays/pauses (after the double-click interval), a double click or F
  toggles fullscreen (`Context::set_fullscreen`), Escape leaves it; the bar seeks where it is let go.
  Keys: Space/K, Left/Right 5 s, J/L 10 s, Home/End, 0..9 tenths, Up/Down volume, M mute, O output,
  Ctrl+O open, `?` the list; a sign in the middle confirms play, pause, seeks and the volume. While the
  open dialog is up the picture pauses and is hidden (`Context::video_hide`: a `VideoShow` with an empty
  area keeps the buffers), since a video plane would cover a dialog drawn in the window. Measurement
  without hands: the compositor's `perfapp=video:FILE` starts the Video entry on FILE once the desktop is
  up, and the boot token `videomeasure[=SECOND_FILE]` makes the app decode the film once as fast as it
  goes, play it with a pause and a seek, log pictures decoded/shown/dropped/late, the rate, the seek time
  and CPU use (`video: measure:` lines), play SECOND_FILE the same way and quit
  (`user/video/src/measure.rs`).
- **Wallpaper** (`Settings::wallpaper`/`wallpaper_minutes`, keys `wallpaper`/`wallpaper_minutes` in
  desktop.conf; below the file the `wallpaper=` boot option, below that the board's own: `rustpi` on a
  Raspberry Pi, `banana` on a Banana Pi, by `vibe_brand::Identity` from the hardware report's `board.model`,
  which also picks the logo, the boot animation and the texts; without a known model `wallpaper=` names the
  identity): a built-in one
  (`vibe_proto::BUILTIN_WALLPAPERS`: Lagoon, RustPi, Ember, RustPi Banana (`banana`); drawn by
  `vibe_brand::wallpapers`) or a picture
  in `/data/wallpapers` (`vibe_proto::wallpaper_picture`: one file name, `.png`, `.jpg` or `.jpeg`; nothing
  else, so a client cannot point the compositor at other files; JPEGs are decoded by the VideoCore,
  `vibe_rt::vcodec::decode_jpeg` then `vibe_brand::wallpapers::picture_i420`, so only on a Raspberry Pi: the
  compositor and Settings, given `media`, hold resources reduced to `MEDIA`). Pictures are decoded by a compositor thread
  (`user/compositor/src/wallload.rs`, waited on in the loop; seconds for a 4K photo on the Pi) straight into
  `vibe_gfx::resample` (cover: scaled by the larger ratio, centred crop; triangle filter, premultiplied),
  then the engine (`libs/wm/src/wallpaper.rs`) fades to it (400 ms; at once with reduce motion). Until the
  first picture arrives a plain colour shows; one that cannot be read gives way to the built-in default,
  reported but not saved. The slideshow (`wallpaper_minutes` > 0) moves through the pictures by name
  (without any, the built-in ones) and saves nothing. Settings -> Appearance: thumbnails (made on a worker
  thread, cached in `/data/wallpapers/.thumbs`), "Add picture…" (copies a PNG or JPEG in), "Remove", the interval.
- **Calendar**: clicking the panel clock opens a month calendar (`libs/wm/src/calendar.rs`; weeks from
  Monday, today from the wall clock, "the date is not set" without one); the arrows, the wheel, Left/Right
  (month), Up/Down (year) page it, the month's title or Home go back to today; it follows midnight.
- **Pointer**: with a hardware cursor the kernel moves it from pointer input itself (`DISPLAY_TRACK_CURSOR`),
  while the engine follows the same events. After relative motion (a mouse) the compositor takes the
  kernel's position, so clicks land where the cursor is shown: relative moves never bring two positions
  that came apart back together (a mode switch with the mouse moving did, on the Pi).
- `vibe-gfx` is pure computation (no syscalls, no globals) so it is unit-tested and benchmarked on the host.
- **UI scale** (100/125/150/175/200 %, a desktop setting like the resolution): sizes given to the toolkit
  (builder widths, paddings, icon sizes, `WindowOptions`) are *logical* units; `vibe_ui::Scale::px` turns
  them into physical pixels (the rounding and hairline rule lives there), so layout, damage and drawing stay in
  integer pixels and text/icons are rasterized at the scaled size. The wire protocol and the compositor are
  physical; custom canvases scale their own lengths with `CanvasDraw::px`. At 100 % output is unchanged.

## Command line

- **Streams**: a command-line program gets startup handles 0 = input and 1 = output (byte streams: a
  channel, the console or a file) and, in a terminal, a `vibe_rt::tty` control channel (window size,
  Ctrl-C). The **error stream** is optional and declared, never guessed: `Command::stderr(h)` appends `h`
  last and records its index in the startup blob after the environment (`"\x1d"`, `stderr=N`; never
  inherited), where `process::take_stderr` finds it (the control channel and init's lookups skip it).
  Without one, messages go with the output, in order (one buffer: what every program started the old way
  sees, `session::capture`, the terminals and sshd with a pty included); `cli::Out::err()` writes one
  message either way (with a stream: whole, when the writer drops; a closed one drops it). Every tool sends
  usage errors, "cannot open" and warnings there; what was asked for (`--help`, diff's report) stays on
  the output. A shell gives a program one only when its errors go elsewhere than its output. Ctrl-C
  rule: a parent delivers INTERRUPT to a child that declared CATCH_INTERRUPT and terminates any other
  child. Type-ahead (a tty's
  INTR; the GUI terminal, the serial console and sshd alike): a typed Ctrl-C is never held back; the
  terminal side drops the input it still holds (`Session::discard_pending_input`), bytes the program's
  queue already took stay ahead of it. The shell drops those: at the prompt the Ctrl-C discards the line
  and the queued input; a Ctrl-C that ends the foreground job discards the input queued behind it (one
  a program caught leaves the queue to it). Nothing typed before a Ctrl-C runs after it (input and
  notices are two queues: a paste holding a Ctrl-C may lose what follows it too).
- **Sessions** (`vibe_rt::session`): the terminal side of that convention, shared by the GUI terminal, the
  serial console and any remote shell: `Session::spawn(cmd, Some(winsize))`, `read_output(budget, f)`
  (back-pressure, bounded work per call), `send`/`flush`/`close_input`, `set_size`, `interrupt` (applies the
  rule), `try_status`, `kill`; never blocks, its handles go into any wait set. `Child` is the same rule for a
  program whose streams the caller wired. `capture(cmd, input, max_output, deadline)` runs a program to
  completion: output bounded (`truncated`), killed at the deadline (`timed_out`), exit code.
- **Environment** (`vibe_rt::env`): the working directory and variables travel in the startup argument blob
  after the arguments (behind the marker element `"\x1e"`; all of it within `process::ARGS_ROOM`, 4081
  bytes: `limits::ARGS_MAX` less the room an error stream's declaration needs, kept always; else
  `TOO_BIG`), are parsed on first use and inherited by children
  (`Command::current_dir`/`env`/`env_remove`/`env_clear`). Relative paths in `vibe_rt::fs` resolve against
  the working directory (default `/data`, else `/`); the kernel and `Command::new` take absolute paths only.
- **Shell** (`/bin/sh`; its pure half — parser into a tree, expansion, arithmetic, `test`/`[[`, `printf`,
  `read` splitting, patterns — is the host-tested library in `user/sh/src/`, the binary runs the tree):
  interactive, `sh -c '<commands>' [name [args]]` or `sh <script> [args]`; text is parsed once, then run;
  exit status of the last command. A command is a function, a builtin, a path, or a name in `/bin` (no search
  path; `run NAME` skips functions and builtins, `command NAME` functions). A file the kernel refuses as not a
  program runs as a script (`user/sh/src/script.rs`): `#!/abs/interpreter [one-arg]` → `interpreter [arg]
  <path> <args>` (`<path>` as named; an interpreter that is not a program is an error, 126); text without
  `#!` → `/bin/sh <path> <args>`; binary → 126. No permission bits: any text file named with a path runs this
  way (`./hello.sh`). Positional parameters are the shell's own (never inherited: `./b.sh "$@"`), a
  function's or a `. FILE args` its own: `$0` (the script as named; `sh -c`: the name after the commands,
  else `sh`), `$1`..`$9` (`$10` is `$1` then `0`), `${10}`.., `$#`, `$@`, `$*`, `shift [n]` (past `$#`:
  error, status 1).
  **Language**: `;`, `&`, newlines, `#` comments, `&&`, `||`, `!`, `a | b` (at most 16 stages), `{ ...; }`,
  `if/elif/else/fi`, `while`/`until ...; do ...; done`, `for NAME [in WORDS]; do`, `for ((i=0; i<n; i++))`,
  `case WORD in PAT|PAT) ...;; esac` (`*`, `?`, `[a-z]`/`[!x]` classes; `;&`/`;;&` refused), `((expr))`
  (status 0 if not zero), `time PIPELINE` (then `real 0mS.MMMs` on its own line, as bash; no user/sys),
  `[[ expr ]]` (`test`'s operators plus `&&` `||` `!` `( )`, `==`/`!=` with a pattern on the right,
  `-eq`... comparing arithmetic expressions (empty is 0, a name is a variable; `[`/`test` stay strict); words
  are expanded only when needed (`&&`/`||` skip the rest); no splitting, no `=~`), `name() { ...; }` /
  `function name { ...; }` (`local`, `local -r` accepted, `return [n]`), `break [n]`, `continue [n]` (they
  do not reach a loop outside the function), `. FILE`/`source FILE [args]`; `NAME+=value` appends (also in
  `local`/`export`). Redirections `> >> < <<WORD <<'WORD' <<-WORD <<<WORD` on any command, compound commands
  and functions included (as a whole); `<(...)`/`>(...)` are refused with what to use instead; `/dev/null`
  is provided by the shell in redirections only (empty input; output dropped — for a background program its
  writes fail).
  **Errors** have a stream of their own, as in bash: `2>FILE`, `2>>FILE`, `2>&1`, `>&2`/`1>&2`, `&>FILE`,
  `&>>FILE`, `a |& b` (`2>&1 |`), applied in order (`>f 2>&1` both to f; `2>&1 >f` errors where the output
  was); `1>`/`0<` are `>`/`<`, `1>&1`/`2>&2` nothing; any other stream number or `N>&M` is a syntax error
  naming it. Unless redirected apart, the error stream is the output (a shell started without one, as
  terminals start it, writes both in one buffer, in order); apart, the shell keeps the order of its own
  writes to the two (not across programs, nor over SSH); a pipeline stage's errors go to the shell's error
  destination, not into the pipe (in a terminal: straight to it, before the pipe's output); `$(...)`
  captures the output only (`$(cmd 2>&1)` both). A redirection that cannot be made reports where those
  before it sent errors (`2>/dev/null >/bad` says nothing, `>/bad 2>/dev/null` does). The shell's own
  messages (syntax errors, not found — where the command's errors go, so `2>/dev/null` hides it —, builtin
  errors, `${N:?}`, `set -x`, `time`, job notices, `read -p`'s prompt) are on it; the `> ` prompt is not.
  **Expansion**: first, when parsed, brace expansion (`a{b,c}d`, nested; `{1..10}`, `{05..1..2}`, `{a..e}`;
  not in quotes, `{x}`/`{}` literal; any `i64` ends; at most 65536 words per word and 8 MiB of words per
  script, counted before anything is made) and `~`/`~/x` (`$HOME`; at a word's start, in `${N:-~}` and its
  kind unquoted, and after `=`/`:` in an assignment or an argument that looks like one, `export P=~/b:~/c`,
  as bash outside POSIX mode). `$NAME`, `${NAME}`, `$?` (also right after a `$(...)` in the same
  command), `$$`, `$!`, `$RANDOM`, `$LINENO`; unless set or inherited, `$HOME` (`/data`, else `/`), `$PWD`
  (the working directory), `$SHELL` (`/bin/sh`), `$USER` (`vibe`), `$TMPDIR` (`/data/tmp`, made when first
  read) read as defaults (not exported: `export HOME` exports it; `HOME+=x` appends to the default; `unset`
  removes it until assigned, `unset HOME; cd` is `HOME not set`); `cd` sets `OLDPWD` (and `PWD` once set),
  `cd -` goes back. No `FUNCNAME`. `${N:-w}`, `${N:=w}`, `${N:+w}`, `${N:?msg}` and the same without the colon (unset only),
  `${#N}`, `${N#p}` `##` `%` `%%`, `${N/p/r}` `//` `/#` `/%` (one pass, linear: `O(value × pattern)`),
  `${N^^}` `${N,,}` `^` `,`, `${N:off[:len]}`; on `@`/`*` too (`${@:2}`, `${@:2:1}`, `${@:-w}`; unquoted, an
  empty argument vanishes as in `$@`); `$'...'`
  inside `"${N/p/r}"` is ANSI-C quoting (bash's extquote). `$(...)` and backquotes (nested; run inside the
  shell like a subshell — variables, `cd`, functions and options changed there stay there, `set -e`
  included: it applies inside; output at most 1 MiB, NULs and trailing newlines removed; `$(< FILE)` reads
  the file); `$((...))` (64-bit, wraps on overflow; division by zero is an error; `16#ff`, `2#1010`,
  `10#$n`, bases 2..64, `0x` alone is 0; a variable whose value is not a number is evaluated as an
  expression, at most 32 levels deep; long operator chains are flat, never deep; side effects run left to
  right as written, so `i += i++` is not bash's value); `'...'`, `"..."`, `\`, `$'\n\t\xHH'`;
  `*`/`?`/`[...]` filename patterns. **The splitting rule** (deliberately not POSIX): a variable or
  parameter is never split nor a pattern (`$x` is one word; unquoted and empty, it vanishes); an unquoted
  `$(...)` is split at spaces, tabs and newlines, `"$(...)"` is one word; `$@`/`"$@"` give one word per
  argument (`$@`: an empty one vanishes); substituted text is never a pattern (in `case`, `[[ == ]]` and
  `${x#p}` too). `IFS` is used by `read` only.
  **Builtins** (run in the shell): `echo [-n] [-e]` (`-e`: `printf %b`'s escapes, `\c` ends the output),
  `printf [-v NAME]` (also `%f %e %g` with C's rounding, `%q`, `%ld`-style length modifiers ignored; reading
  a float is exact up to 15 significant digits and powers of ten up to 22, else within an ulp or two —
  `core`'s exact parser would add 17 KiB; widths and precisions above 4096 count as 4096),
  `read [-r] [-p PROMPT] [NAME...]`
  (last name takes the rest; status 1 at the end of input), `test`/`[`, `true`, `false`, `:`, `set [-eux]
  [-o errexit|nounset|pipefail|xtrace] [-- args]`, `export`, `unset [-f|-v]` (a name that is no variable but
  a function removes the function), `local`, `shift`, `exit`, `return` (statuses modulo 256; not a number: 255 and a message), `break`,
  `continue`, `.`/`source` (`. /dev/null` is empty), `wait [pid]`, `command -v`, `type`, `which`, `sleep N[smh]`, `seq`, `basename`,
  `dirname`, `mktemp [-d]` (in `$TMPDIR`), `tee [-a]`, `date [-u] [+FORMAT]`, the file
  commands (`ls cat cd pwd mkdir rm rmdir mv cp touch write df stat sync eject format`), `jobs kill ps threads mem uptime
  uname history clear help poweroff reboot`. `declare`, `typeset`, `readonly`, `trap`, `eval`, `alias`,
  `shopt`, `let`, `exec`, `getopts`, `mapfile`, `pushd`/`popd`... are refused with what to use instead
  (status 2), as are arrays, `${!N}`, `=~`, subshells `( ... )` (use `{ ...; }` or `sh -c`), process
  substitution.
  **Options**: `set -e`: a failing simple command, `((...))`, `[[ ]]` or pipeline ends the shell with its
  status, except in an `if`/`while`/`until` condition, left of `&&`/`||` and after `!` — a function called
  there included, its whole body (a compound command fails through the command inside it; an assignment
  fails with its `$(...)`). `set -u`: an unset variable is an error (not in `${N:-w}` and its kind; in
  arithmetic too). `set -x`: `+ command` before each simple command. `set -o pipefail`: a pipeline's status
  is its last (rightmost) failing stage's, the in-shell stage included.
  **Running**: builtins, compound commands and functions run in the shell; in a pipeline at most one stage
  does (the compound command or function, else a last builtin — so `cmd | while read l; do ...; done` and
  `cmd | read x` keep their variables), the others are processes (builtins as `sh --builtin`); a second such
  stage, or `&` on one, is an error; `exit` in the in-shell stage ends that stage only (its status). Ctrl-C
  stops everything at once, loops of builtins included: the shell looks at its terminal control channel
  every 32 commands or loop turns (no system call per command) and in every wait (`read`, `sleep`, a full
  output, programs); after it, output to a pipe that is being abandoned is dropped, never waited
  for (the shell's own output gets 2 s), the status is 130 and `^C` goes to the terminal once its output is
  the shell's own again. Errors: syntax errors name what was expected; they are found when the text is
  parsed, so nothing of a script runs, even when the error (a brace limit too) is in a branch never taken;
  in a script, multi-line `-c` text or a `. FILE`, messages start `NAME: line N:`; expansion errors
  (`${N:?}`, `$((1/0))`, `set -u`, a value too large) end a script with status 1 (as bash 3.2 does for
  `$((...))`; inside `$(...)` only the substitution, its text kept); an arithmetic error in `((...))`,
  `for ((...))` or `[[ ]]`'s `-eq`... only fails that command (status 1, a message), so
  `if [[ $ans -eq 1 ]]` with bad input takes the `else` branch.
  Limits, each a clear error (never an allocation failure): 64 levels of syntactic nesting, 200 of function
  calls + substitutions + `.` files (and a stack guard), 1 MiB of script (126), of `-c` text, of
  substitution output, of here-document and of a line `read` takes (continuations included; the rest is the
  next line), 16 MiB of expanded words per command, 16 MiB of `printf` output, 4 MiB per variable and 64 MiB
  for all of them (an assignment past it fails with a message, status 1). `${N//PATTERN/}` costs value
  length × pattern length and a long literal pattern is not interruptible by Ctrl-C.
  Interactive: an unfinished construct continues on a `> ` prompt (Ctrl-C drops it) and the history keeps it
  as one line. Status: 127 not found, 126 cannot execute, 130 Ctrl-C, 128+n killed/crashed, 2 syntax or
  usage. On the serial console the shell runs a second shell in a session, so Ctrl-C (byte 0x03) follows the
  same rule as in the GUI terminal; `TERM=dumb` keeps the output plain text.
- **Tools**: `grep TEXT` (fixed strings by default; `-E` extended / `-G` basic regex, `-F`, `-e PAT` (repeatable),
  `-i -n -v -r -l -c -q -o -w -x`), `head`/`tail` (`-n N`), `wc` (`-l -w -c`), `find` (`-name PATTERN`, `-type
  f|d`), `env`, `true`, `false`, `sort` (`-r -n -f -b -u -s -t SEP` `-k N[.C][bfnr][,M[.C][bfnr]]`, stable, input
  up to 64 MiB), `uniq` (`-c -d -u -i`), `cut` (`-b/-c/-f LIST -d DELIM -s --complement`), `tr` (`-c -d -s`,
  ranges, `[:class:]`, `\n \t \NNN`; input stream only), `sed` (`-n -E/-r -i[SUFFIX] -e -f`; basic regex without
  `-E`; commands `s y p d q Q a i c = n {}` `#`, addresses N, `$`, `/re/[I]`, ranges, `0,/re/`, `addr,+N`, `!`; `s`
  flags `g p i/I N`; no hold space, branches, `N/P/D`, `r/w`), `diff` (unified, `-U N -q -r`, files up to 32 MiB,
  exit 0 same / 1 different / 2 trouble), `patch` (`-p N -R --dry-run -i FILE [FILE]`; unified diffs, several
  files, exact context then offset search, no fuzz; refuses absolute and `..` names after `-p`, no `-p`: the base
  name; each file written whole and atomically or not at all, no `.rej`; exit 1 a file failed, 2 trouble); files as
  arguments, or the input stream. Regex syntax (`vibe_text::regex`): leftmost-longest, linear time, no
  back-references, counted repeats up to 1000.
- **Archives**: `gzip [-d -c -k -f -t -n -v -q -1..-9] [FILE...]` (`FILE` <-> `FILE.gz`, input removed unless
  `-k`/`-c`, an existing output kept unless `-f`; no file: the streams), `gunzip` (= `gzip -d`), `zcat`
  (= `gzip -dc`); multi-member files decode as one, zero padding after the last member is skipped, other
  trailing bytes are a warning after all the data (status 2). `tar -c|-x|-t [-z] [-v] [-f FILE] [-C DIR]
  [--strip-components N] [NAME...]` (bundled `-czf F` or old-style `czf F`; gzip detected when reading;
  ustar + pax written, ustar/pax/GNU read; NAME: exact, directory or `*`/`?` pattern). `unzip [-l] [-o] [-q]
  [-d DIR] FILE.zip [MEMBER...]` (stored and deflated, zip64; existing files kept unless `-o`). Extraction
  rules (`user/tar/src/cli.rs`, `user/unzip/src/cli.rs`): every file is streamed (64 KiB buffers, whatever
  the expansion) to a temporary name beside its target and renamed into place when complete and checked (a
  corrupt or truncated archive, a full disk, Ctrl-C: no partial file); names that are absolute, contain `..`,
  are empty, not UTF-8 or longer than 4096 bytes are refused; links, devices, FIFOs and unknown types are
  skipped (never followed or emulated); each refusal is a message and status 1, the rest is extracted;
  permissions and owners are ignored, file times kept (directory times not: a directory cannot be opened
  for writing). Bounds: pax/GNU extended headers 256 KiB, gzip name/comment 64 KiB (1 KiB kept), zip
  central directory 16 MiB (read whole; entry count checked against it), zip entries inflated to at most
  their declared size + 1 byte; overlapping zip entries refuse the archive. No compression output to a
  terminal check (a pipe and a terminal are both channels).
- **Remote shell** (`/bin/sshd` on the pure `vibe-ssh`, whose docs hold the threat model): off by default;
  enabled by `/data/etc/sshd.conf` (`enabled = yes`, `port = 22`) or the boot argument `sshd=on|off|PORT`
  (defaults < file < command line; init starts it). One suite only: `curve25519-sha256`, `ssh-ed25519`,
  `chacha20-poly1305@openssh.com`, strict KEX required (OpenSSH >= 9.6). Public-key login only, `ssh-ed25519`
  keys from `/data/etc/ssh/authorized_keys` (re-read per connection; lines with options are refused); any
  user name. Host key `/data/etc/ssh/host_ed25519_key` (+ `.pub`), made on first start; no entropy
  source, no sshd. `ssh host` gets `/bin/sh` in a pty (Ctrl-C byte -> the Ctrl-C rule, window changes),
  `ssh host CMD` runs `sh -c CMD` on plain streams (`TERM=dumb`; its error stream is the client's stderr,
  SSH extended data; a pty has one stream) with its exit status; `env` passes `LANG`, `LC_*` and (without a
  pty) `TERM`. In a pty, Ctrl-C follows the type-ahead rule above
  (`vibe_ssh::typed`). Refused: forwarding of any kind, agent/X11, subsystems (no sftp/scp). The shell
  gets no root resource (no `poweroff`); ending a session kills `sh`, not what it started. Limits: 6
  connections, 3 authenticating (when full, a newcomer pushes out a random connection of the lowest class
  present: no identification yet, else key exchange not finished; refused if all have keys in place:
  `vibe_ssh::admit`; identification 5 s, key exchange 10 s, login
  30 s from the connection's start), 2 sessions each, 4 accepts per loop turn, `authorized_keys` read at
  the first key offered, lines about unauthenticated connections rate-limited; an idle client is probed every
  `alive_interval` s (sshd.conf, 60) and dropped after `alive_count` (3) unanswered probes. init restarts
  a crashed or killed sshd (backoff 1..16 s, 5 times; to stop it, set `enabled = no` first), not one that
  refused to start (exit 2 settings, 3 no entropy/host key/port).
  **Settings -> Remote Login** manages it with the mouse, effective at once: on/off, port, "how to connect"
  (`ssh -p PORT vibe@ADDR`, following the net watch), the host key's fingerprint (never the private key file),
  `authorized_keys` (list with fingerprints, refused lines shown, add by paste or `.pub` file, remove with a
  confirmation; private keys, also a bare OpenSSH key body, refused and never stored or logged; erased: the key
  field's buffer and undo history and the file read buffer; not reached: the compositor's clipboard, text shaped
  for display).
  `authorized_keys` is bytes for both sshd and the page: each line judged alone; a line that is not valid UTF-8
  anywhere, comment included, is refused by sshd (logged; OpenSSH would accept a Latin-1 comment) and listed as
  refused (removable) by the page. Edits re-read the file first; a removal names the line by number and exact
  bytes (changed meanwhile: nothing removed). The fingerprint shown as the server's comes from the running
  server (sshd reports its public key to init before Ready; carried in `SshdState`), never from a file; when the
  server is not running the `.pub` file is shown, labelled "from the server's last start" (sshd rewrites a missing
  or stale `.pub` at every start). The files stay the truth: the page rewrites
  `sshd.conf` with `vibe_ssh::conf::edit` (only `enabled`/`port` change, every other byte kept) and
  `authorized_keys` with `vibe_ssh::authorized` (sshd's own line rule), atomically, then asks init to reload.
  **Service control** (`vibe_rt::initctl`, init's side `initctl::manager`): init runs sshd inside its one wait
  set and owns a capability channel; holding a write-only duplicate (rights exactly `TRANSFER|WRITE|WAIT`) is
  the authority. The session gets one it may duplicate (the compositor hands it to `services` apps only), test
  boots give one to `/bin/tests`; sshd, its children, the console shell and other apps never get one. A client
  connects (`CONNECT_MAGIC` + its channel end), receives a state snapshot (`SshdState`: phase, port, open
  sessions, refusal reason as a code, the `sshd=` override) at once and after every change (coalesced per
  client: what waits is bounded by the channel's queue, the newest last), and sends `RELOAD_SSHD` (stop, start
  again, backoff reset; reloads during a start or stop are folded into one; a start that has not reported within
  15 s counts as started, so it can be stopped). sshd reports to init on a write-only status channel (`--report`: listening,
  refusal code, logged-in count; numbers only, range-checked, cut off when it floods). init's work per wake-up is
  bounded (connects, messages per client, reports); a client is dropped for its own behaviour (malformed
  messages, a queue still full after 30 s, its end closed) or when init cannot write to it (`LIMIT`, other write
  errors) or wait on it. Finding the handle: a CHANNEL startup handle with exactly those
  rights; indices 0/1 are skipped when they are READ-capable channels (streams). No snapshot within 2 s, or
  PEER_CLOSED: not managed here. Not protected by the capability: any program can write `sshd.conf` and
  `authorized_keys` (no permission bits), which applies at the next boot (keys: next connection); the
  capability only gates applying settings now. Removing a key does not end sessions already open with it.
  From the host: `cargo xtask run --ssh --ssh-key FILE.pub`, then `ssh -p 2222 vibe@127.0.0.1` (OpenSSH 10
  prints a post-quantum warning: `-o WarnWeakCrypto=no`).
- **Remote desktop** (`/bin/rdpd` on the pure `vibe-rdp`; user guide `docs/remote-desktop.md`): off by default;
  `/data/etc/rdpd.conf` (`enabled = yes`, `password = pbkdf2-sha256$...`: never the password itself; no
  password, no login), written by Settings -> Remote Login, which then sends `Request::ReloadRemoteDesktop`
  (any client may: it only applies the file). The compositor starts rdpd with the private desktop-mirror
  channel (`vibe_proto::mirror`: a read-only screen copy and its damage, evdev input back, cursor shape,
  clipboard text both ways, sound connectors) and stops it by closing the channel. Port 3389, one client
  at a time, TLS 1.3 only (Windows 11 and FreeRDP; not Windows 10's TLS 1.2), no NLA, no standard RDP
  security; self-signed P-256 certificate in `/data/etc/rdp/`, its SHA-256 shown in Settings and logged.
  The client gets a mirror of the screen (no resize); a client sending no password (Windows) gets rdpd's own
  login screen. The mirror's handshake: the compositor writes the screen copy only while rdpd is
  not reading it (rdpd says `ToDesktop::Done` when idle; damage meanwhile waits in the compositor);
  a window being dragged arrives as `ToServer::Copy` (the band that moved, `mirror::moved_band`;
  the side columns of its translucent border left out) sent as a ScrBlt order in one fast-path PDU
  with the bitmaps it uncovered, its shadow left out of the copy until the drop
  (`Engine::paint_without_shadow`), and the compositor compares the rest with the copy's old
  pixels per 64×64 cell so only changed tiles go. Not sent: videos on the display's video planes (the client sees that area empty: sending
  them needs H.264 over RDPGFX, which Ubuntu's FreeRDP lacks). Sound needs the client's audio on
  (Remmina: Audio output mode Local).

## Build, run, test

```sh
cargo xtask build            # build kernel (+ userland + image when they exist)
cargo xtask run              # boot to the desktop in a QEMU window (--kbd fr, --theme dark, --tz MIN,
                             # --res 1920x1200, --scale 150, --mouse: a relative mouse as well,
                             # moved by screenshot scripts' `rmove DX DY`, --outputs 2: two screens,
                             # --no-net, --hostfwd tcp::8080-:80)
cargo xtask run --headless   # serial console only
cargo xtask test             # boot headless, run kernel self-tests then the userspace suite; exit code = pass/fail
cargo xtask fstest           # persistence across reboot + power-cut tests on scratch disk images
cargo xtask disk ls /        # inspect the persistent disk image (target/vibeos/disk.img) from the host
cargo xtask image --check    # UEFI-bootable GPT disk image target/vibeos/<profile>/vibeos.img, re-read + host tools
cargo xtask e2e              # boot headless, check screen pixels and injected input end to end
cargo xtask relay            # the agent's relay on 127.0.0.1:8787 (guest: http://10.0.2.2:8787); keys from the
                             # host's ANTHROPIC_API_KEY / DEEPSEEK_API_KEY; `run --relay` starts it with QEMU
cargo xtask run --agent-key anthropic   # store the key from the host's ANTHROPIC_API_KEY in the data disk's secret
                             # store (the image then holds it in clear); the launcher's Agent calls the API directly
cargo xtask bench-peer       # the host end of the guest's `bench net --peer HOST:5201` (TCP download, upload,
                             # round trips; every interface, no authentication: stop it afterwards)
cargo xtask screenshot F.png # boot headless, optionally inject input (--script "move 10 20; click; type hi"), dump a PNG
cargo xtask run --board rpi4 # QEMU raspi4b with the Pi 4's real device tree (port in progress: docs/rpi4-port.md)
cargo xtask rpi4-image       # Raspberry Pi 4 card image rustpi-rpi4b.img(.gz) (experimental): the Pi 3's layout
                             # with the Pi 4's firmware; write it with `rpi3-flash /dev/sdX --image FILE`
cargo xtask rpi4-jtag boot --system   # a Raspberry Pi 4 over JTAG (stub on a Raspberry Pi OS card: rpi4-jtag card DIR)
cargo xtask capture --pi HOST --png F.png   # screenshot/video of a board built with --screencast (debug only)
cargo xtask rpi3-image       # Raspberry Pi 3 B card image target/vibeos/release/rustpi-rpi3b.img(.gz): FAT boot
                             # partition (firmware/rpi/boot, config.txt, cmdline.txt, kernel8.img, system.img) +
                             # a blank vibeOS data partition (MBR type 0xda) that the SD driver extends to the end of
                             # the card at first boot (only while blank and last) before it is formatted as /data
cargo xtask rpi3-flash /dev/sdX   # build it and write it to a removable, unmounted disk (Linux; asks first)
cargo xtask bpi-m5-sd DIR    # Banana Pi BPI-M5 (WIP): extlinux/extlinux.conf + rustpi/{Image,system.img} for a card
                             # that already boots mainline U-Boot (docs/bpi-m5.md); U-Boot's own device tree;
                             # `--test-films`: bench images get 720p30/1080p30 H.264 films made by the host's ffmpeg
                             # at /lib/video-test/ (cached in target/video-test/, never committed)
cargo xtask bpi-m5-image --bootloader FILE   # BPI-M5 card image rustpi-bpi-m5.img(.gz): the user's boot chain
                             # (Armbian .img/.img.xz, card dump or u-boot.bin.sd.bin; never in the repo) + FAT32 boot
                             # partition + a blank vibeOS data partition (type 0xda, grown and formatted at first boot)
cargo xtask input --pi HOST "move 35 1047; click; type settings; key enter"   # mouse/keyboard for a board built
                             # with --remote-input (compositor debug server, port 7070, no authentication)
cargo xtask run --ssh [PORT] --ssh-key FILE.pub   # + sshd, 127.0.0.1:PORT (2222) forwarded; authorizes FILE.pub
                             # in the data disk (target/vibeos/disk.img unless --disk)
cargo xtask e2e --only ssh   # the host's OpenSSH client against the guest's sshd (two boots; skipped without ssh)
cargo test -p vibe-gfx       # host unit tests for pure libraries (same for vibe-ui, vibe-wm, vibe-term, vibe-proto,
                             # vibe-fs, vibe-net, vibe-http, vibe-json, vibe-html, vibe-agent, vibe-crypto, vibe-ssh,
                             # vibe-tls, vibe-flate, vibe-png, vibe-archive, vibe-text, vibe-vdec, vibe-lcd; `-p sh` the shell's parser and patterns,
                             # `-p vibe-rt` the runtime's pure parts: paths, environment encoding, line editor;
                             # `-p gzip`, `-p tar`, `-p unzip` the tools' options and names)
cargo test -p vibe-flate --release -- --ignored      # + 2M mutations, host gzip and python3 zlib both ways, ratio and speed
cargo test -p vibe-png --release -- --ignored        # + PIL's files in every mode and /usr/share/backgrounds/*.png
                             # against PIL pixel for pixel (python3 with PIL)
cargo test -p vibe-archive --release -- --ignored    # + 1M mutations, host bsdtar/GNU tar both ways, zip, python3 zip64
cargo test -p vibe-hevc --release -- --ignored       # + x265 streams (B frames, WPP, slices, weights, scaling lists,
                             # Main 10, open GOP) read element by element as ffmpeg's trace_headers reads them
cargo test -p vibe-hevc-rpi --release -- --ignored   # + x265 streams through a whole session: every command list
                             # passes the kernel's check, references are earlier pictures, each picture output once
cargo test -p vibe-vdec --release -- --ignored       # + the generated streams and the committed x264 clips through the
                             # host's ffmpeg, picture for picture (make_clips with VDEC_CLIPS_OUT=DIR writes the clips)
cargo test -p vibe-crypto --release -- --ignored     # + RFC 7748's 10^6 iterations, python3/ssh-keygen/sshd interop
cargo test -p vibe-ssh --release -- --ignored        # + the host's OpenSSH client against the library (MiBs, re-keys)
cargo test -p vibe-tls --release -- --ignored --test-threads 1   # + openssl s_server on 127.0.0.1 (each suite and
                             # key type, HRR, KeyUpdate both ways, large transfers, TLS 1.2-only, bad chains) and the
                             # X.509 corpus regenerated live (OpenSSL 3+, python3; throw-away keys under target/)
```

`cargo xtask <cmd> --tcg` forces software emulation; `--release` selects the release profile; `--uefi` boots
through EDK2 from the disk image; `--no-rng` boots without virtio-rng (the CSPRNG must fail closed);
`--gpu virtio|ramfb|none` picks the display device; `--ca-bundle FILE` picks the CA bundle the image's trust
store is built from; `--bus pci` puts the
virtio devices on PCI (`--bus mixed`: some on each bus).
`run`/`build`/`screenshot` ship the production kernel and an image without `/bin/tests`; `test`/`e2e`/`fstest`
(or `--selftest`) use the test configuration: kernel `selftest` feature (self-tests, `gfxdemo`) and `/bin/tests`.
Every QEMU boot gets a virtio-net NIC on QEMU user networking (guest 10.0.2.15, host = 10.0.2.2) unless `--no-net`.
Network tests are hermetic: `test` and `e2e` start small servers on the host's 127.0.0.1 (`xtask/src/netserve.rs`:
HTTP routes, TCP/UDP echo, DNS) and pass their ports as `nettest=` (and a bench peer as `benchpeer=`, for
`bench::tool`); tests needing them say `skipped` without them.
With OpenSSL 3+ on the host, `openssl s_server` peers (`xtask/src/tlsserve.rs`, ports as `tlstest=`) serve HTTPS with
a throw-away CA under `target/tls-test/` that the test image trusts (its `/etc/hosts` maps `tls.test`, `x.wild.test`,
`other.test` to 10.0.2.2). Nothing reaches the Internet or the host's DNS. `/bin/web` and the agent's `fetch` are tested
against netserve's `/web/...` pages (an article, tag soup, a forged end-of-page marker, redirects to loopback and to
another host, a page beyond the body limit, windows-1252, gzip good, truncated, corrupt, fake and expanding, control
characters); the default must refuse 10.0.2.2 itself. The agent's
tests use a scripted fake model server in both wire formats (`xtask/src/fakemodel.rs`, `agenttest=PORT`) and, for the
direct path, the same server behind real TLS 1.3 (`xtask/src/tlsfront.rs`, `agenttls=PORT`: one `openssl s_server
-quiet` per connection as a byte pipe, the guest's `tls.test`); `test` stores fresh fake keys bound to it in the test disk and afterwards checks that
they reached only the front, in their provider's header, and appear in no serial line and no file of the disk but
their records; a second front (`agenttls2=`) is certified by a CA the image does not trust (the test installs it as a
user certificate: no key may reach it), and no request to any fake server may carry the `LEAKMARK` input the tests type
after a key prompt. No test uses a real API key.

The agent (`/bin/agent`, launcher entry "Agent") reaches the model in one of two ways (`vibe_agent::config::choose_route`):
**directly** over HTTPS with an API key kept in the protected secret store (`/data/.secrets/anthropic|deepseek`,
format `vibe_agent::keystore`: version, provider, origin, key), or through the **relay** on the host, which holds the
keys and forwards over HTTPS with the host's curl. An `endpoint` (agent.conf or `--endpoint`; always `http://`) means
the relay, even with a stored key (the agent then says the key is not used). Otherwise, when the agent holds the
store's capability (only the launcher's Agent entry gives it: compositor -> `/bin/terminal` -> `/bin/agent`, which
keeps it reduced to exactly `SECRETS`, so no child can receive it) and a key is stored for the provider (configured,
implied by the model, else the only stored one, Anthropic if both), it calls the origin stored with the key and
nothing else: `https://api.anthropic.com` (`x-api-key`, `anthropic-version`) or `https://api.deepseek.com`
(`/chat/completions`, `Authorization: Bearer`) unless a custom `https://host[:port]` was stored deliberately.
Certificates are checked against the image's roots only (`/etc/ssl/roots.bin`; never `/data/etc/ssl/certs`, which
any program can write); a 3xx is refused, never followed; no entropy or no clock fails closed. The key is read from
the store per request, copied once into an erasing buffer, and never printed, logged, put in an argument, an
environment or the session file (`status` shows the origin and the first 8 hex digits of its SHA-256; error bodies
are redacted). It gets there by `/key set anthropic|deepseek [https://host[:port]]` in a session (hidden input;
`/key status`, `/key remove`; `agent key ...` on the command line, with the capability only) or from the host:
`cargo xtask run --agent-key anthropic|deepseek [--agent-origin URL]` reads `ANTHROPIC_API_KEY`/`DEEPSEEK_API_KEY`
then and writes the record into the data disk image (which then holds the key **in clear** on the host: xtask sets
the file's mode to 0600; copies and backups carry the key; `xtask disk cat/get/mv` refuse the store; refused with the
test configuration). At the hidden prompt, everything after the line that ends it (a second pasted line, what follows a
Ctrl-C, the rest of a paste split across messages) is erased and dropped until the input has been quiet for 250 ms; a
bracketed paste is taken whole. Without the capability (a terminal, SSH, the serial console) the agent uses the relay.
Not protected: the host's disk image, the running agent's memory, the terminal and compositor the key is typed
through, a **pasted key, which stays in the compositor's clipboard where other GUI apps can read it** (type it, or use
`--agent-key`), fragments of the key a server might echo (`redact` replaces the exact whole key only), a program
writing `agent.conf` (it can switch the agent to a relay: the key is then not used, but the conversation goes
there). The provider comes from `/data/etc/agent.conf` (`provider`, `endpoint`, `model`,
`max_tokens`, `effort`; `fallbacks = on` enables Anthropic's beta server-side refusal fallback, off by default) or,
when unset, from the stored keys or the relay's `GET /status`. Sessions: `/data/agent/sessions/*.jsonl`.

The agent's **`fetch`** tool (`url`, `offset`, `max`, `raw`) reads a web page as text through the same code as
`/bin/web` (`user/web/src/lib.rs`: one GET, `Accept-Encoding: gzip` decoded as it streams, a generic User-Agent, no
cookies, credentials or referrer; 30 s in all, DNS included, 10 s to connect, 5 redirects, 4 MiB of body received and 4
MiB decoded; a damaged gzip body is an error, never a short page; Ctrl-C stops it between steps; http and https with the
system trust store; never the secret store or the direct-HTTPS code). It is `Permission::Network`: every call asks with
the full URL; "always" approves that **origin** (scheme, host, port) for the session; `--yes` does not cover it (with
`-p`, only `--fetch-origin URL` origins are fetched). Every approval question (write, edit, run, fetch, the key store's
confirmations) is answered by a whole line typed after it is shown: `y`/`yes`, `a`/`always`, `n`/`no`, then Enter;
anything else, and any bracketed paste whatever it holds, is refused and the question asked again. Before it is shown,
input typed ahead is dropped and input must be quiet for 250 ms (a paste or a line still arriving is dropped with it).
Addresses are checked where they are connected to, every redirect hop included: loopback, private, CGNAT, link-local,
benchmarking, documentation, multicast, broadcast, reserved and the machine's own addresses are refused unless
agent.conf `fetch_private = ADDR[:PORT], ...` (or `--fetch-private`) lists them, and the relay's configured address and
port never ("this address is not allowed"); numeric host forms other than dotted quads (`2130706433`, `0x7f.1`, `127.1`)
are refused. A redirect to another origin is not followed (so "always" cannot be widened by an open redirect): the
result shows its target inside the frame, as data. The result is framed as untrusted data between `--- BEGIN/END WEB
PAGE <random nonce> ---` lines: outside them only fixed text, numbers and the URL as approved; everything the response
decided (final URL, type, charset, title, text, links, notes, redirect target) is inside. The random nonce is the
boundary (a page does not know it); a neutraliser is a second line that catches the common lookalike markers (whitespace
and dash runs, fullwidth forms, case, the nonce itself) and is not complete (other punctuation between the words, other
scripts' letters, combining accents pass it). Not protected: what the user approves (a URL can carry data out; the
prompt tells the model never to put file contents or secrets in one), a page's content steering the model's answers
(text hidden by CSS classes reaches the model too), a `fetch_private` entry (it allows whatever name resolves to that
address), the relay under another address or name than the configured endpoint, a weak nonce without an entropy source
(then only `http://` is fetched and neutralising is the only defence), and `run`, which with `--yes` can reach the
network with curl or web.

## Conventions

- Rust 2024, `rustfmt` defaults, `cargo clippy` clean. Modules small and named after what they own.
- Errors are values (`Result<T, Error>`); kernel panics only on broken invariants, never on bad user input.
- Log through the kernel `log` macros (`info!`, `warn!`, `debug!`) — never raw UART writes outside the
  console driver.
- Comments explain *why* (hardware quirks, invariants), not what the next line does.
- Keep binaries small: no formatting machinery in hot paths, no generic bloat, check sizes when in doubt.

## Working here as an agent

- Read this file and the code you depend on before writing. Do not re-architect outside your brief;
  if the brief conflicts with reality, say so in your report instead of improvising a redesign.
- Test in QEMU yourself (always with a timeout so a hung guest cannot hang you) under **both HVF and TCG**,
  in the dev and the release profile (`cargo xtask test` and `cargo xtask test --release`): optimized code
  is laid out differently (spills, inlining, timing), and some tests see only that build's behaviour.
- Finish with a short report: what works (and how you verified it), what does not, public APIs others
  will build on, and anything surprising you learned about QEMU/the platform.
