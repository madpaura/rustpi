//! vibeOS build tool: `cargo xtask <build|run|test> [options]`.

mod agentkey;
mod benchpeer;
mod bpim5;
mod capture;
mod consolecheck;
mod disk;
mod e2e;
mod e2e_agent;
mod e2e_apps;
mod e2e_desktop;
mod e2e_display;
mod e2e_display_fixed;
mod e2e_editor;
mod e2e_files;
mod e2e_media;
mod e2e_net;
mod e2e_netui;
mod e2e_remote;
mod e2e_settings;
mod e2e_ssh;
mod e2e_terminal;
mod e2e_user;
mod fakemodel;
mod fat;
mod fstest;
mod gpt;
mod image;
mod input;
mod jtag;
mod netserve;
mod progress;
mod qemu;
mod qmp;
mod relay;
mod rpi3;
mod rpi4;
mod rpi3card;
mod screenshot;
mod ssh;
mod tlsfront;
mod tlsserve;
mod uefi;
mod userland;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use qemu::{Accel, Board, Bus, Display, Gpu, QemuConfig};

const KERNEL_TARGET: &str = "aarch64-unknown-none-softfloat";

/// Build the test configuration: kernel with the `selftest` feature (self-tests, `gfxdemo`),
/// `/bin/tests` in the system image. Set by `test`, `e2e`, `fstest` and `--selftest`; the
/// outputs get their own names (`kernel-selftest.bin`, `system-selftest.img`) so the two
/// configurations never overwrite each other.
static SELFTEST: AtomicBool = AtomicBool::new(false);

pub fn selftest() -> bool {
    SELFTEST.load(Ordering::Relaxed)
}

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build                 build the kernel image (target/vibeos/<profile>/kernel.bin) and the
                        system image (system.img)
  image                 build the UEFI-bootable disk image target/vibeos/<profile>/vibeos.img
                        (GPT: FAT32 ESP with EFI/BOOT/BOOTAA64.EFI, the kernel, system.img and
                        cmdline.txt from --append and the desktop options; a blank vibeOS
                        data partition); `--check` re-reads it and runs the host's tools,
                        `--data-mib N` sizes the data partition (default 256)
  run                   build and boot in QEMU (window + serial on stdio)
  test                  build and run the in-kernel self-tests headless (with test disks)
  screenshot OUT.png    boot headless, optionally inject input, save the screen
                        (`cargo xtask screenshot --help` for the script syntax)
  e2e                   end-to-end display/input checks: the kernel `gfxdemo` boot mode, the
                        userspace path (`ugfx`: init -> /bin/gfxdemo), then the desktop
                        (compositor + apps), terminal, apps, files, editor, settings;
                        display (resolution / UI scale); the SSH server against the host's
                        ssh client;
                        `--only kernel|user|desktop|terminal|apps|files|editor|settings|display|ssh`
  fstest                persistent filesystem: persistence across reboot, foreign/no disk,
                        power cuts at random moments + host fsck (`--iterations N`,
                        `--bench` for throughput numbers); scratch images only
  relay                 the agent's relay to the model providers on 127.0.0.1:8787 (plain HTTP
                        from the guest, HTTPS upstream through the host's curl; keys from
                        ANTHROPIC_API_KEY / DEEPSEEK_API_KEY; `--port N`, `--upstream URL`)
  bench-peer            the host end of the guest's `bench net --peer HOST:PORT` (TCP download,
                        upload, round trips; port 5201 on every interface, no authentication;
                        `--port N`, `--bind ADDR`)
  rpi3-jtag CMD         a Raspberry Pi 3 over JTAG (FT232H + OpenOCD): probe, reset, boot (load and
                        start the kernel in RAM, print its log), log, gdb; `rpi3-jtag --help`
  rpi4-image            the Raspberry Pi 4 Model B card image (experimental): rustpi-rpi4b.img(.gz), the
                        Pi 3's layout with the Pi 4's firmware; `--dev`, `--jtag`, `-o FILE` as
                        rpi3-image; write it with `rpi3-flash /dev/sdX --image FILE`
  rpi4-jtag CMD         the same for a Raspberry Pi 4 (BCM2711; xtask/jtag/rpi4-ft232h.cfg, 1 MHz), and
                        `rpi4-jtag card BOOTDIR`: the JTAG stub's files onto a Raspberry Pi OS card's
                        boot partition, next to its own (vibeos-card.sh switches between them)
  rpi3-image            build a complete Raspberry Pi 3 Model B SD card image (release profile;
                        `--dev` for the dev one): target/vibeos/<profile>/rustpi-rpi3b.img and .img.gz
                        (boot partition with the firmware from firmware/rpi, data partition that
                        fills the card at first boot); `-o FILE` to write it elsewhere, `--firmware
                        DIR` for other boot firmware files, `--jtag` to keep the JTAG pins on
                        (`rpi3-jtag log`/`gdb` on a card boot), `--remote-input` for `xtask input`,
                        `capture` and `demo` (debug cards only: no authentication). The same image
                        boots from a USB stick (data=mmc0p2,sda2); `--program-usb-boot` sets a Pi 3
                        B's one-time USB/network boot bit at its first boot (PERMANENT);
                        `--bootcode-only` writes rustpi-bootcode-only.img instead: a card that only
                        hands the boot to a USB stick or the network (nothing permanent)
  rpi3-flash DEVICE     build that image and write it to an SD card or a USB stick (Linux: /dev/sdX
                        or /dev/mmcblkN, removable and unmounted; asks before erasing; `--image FILE`
                        writes an existing image, `--yes` skips the question)
  rpi3-netboot          network boot: the boot files in target/vibeos/<profile>/tftp (`-d DIR`) and
                        the `sudo dnsmasq ...` command (proxy DHCP + TFTP on the default route's
                        interface, `--interface IF`) that serves them; docs/rpi3-boot.md
  rpi3-sd OUTDIR        build and write a Raspberry Pi 3 FAT boot partition directory: kernel8.img,
                        system.img, config.txt, cmdline.txt; `--firmware FWDIR` also copies bootcode.bin,
                        start.elf, fixup.dat, bcm2710-rpi-3-b.dtb, overlays/disable-bt.dtbo (and
                        bcm2710-rpi-3-b-plus.dtb for a B+, when there) from FWDIR
                        (nothing is downloaded); `--release` for the release profile; `--jtag` writes
                        the JTAG boot card instead (jtagstub.img parks core 0 for `rpi3-jtag boot`)
  bpi-m5-sd OUTDIR      build the Banana Pi BPI-M5 boot files for a card that already boots mainline
                        U-Boot (Armbian, ...): extlinux/extlinux.conf, rustpi/Image, rustpi/system.img,
                        README.txt, to copy to the boot filesystem's root or /boot/ (docs/bpi-m5.md);
                        `--release` for the release profile; --append and the desktop options add to
                        the command line (work in progress: serial shell and a picture only);
                        `--test-films` (bench images) adds the Video app's test films, made with
                        the host's ffmpeg, at /lib/video-test/ (720p30 and 1080p30, 8 s, H.264
                        High with B pictures, AAC)
  bpi-m5-image --bootloader FILE
                        build a whole BPI-M5 microSD card image: target/vibeos/<profile>/
                        rustpi-bpi-m5.img and .img.gz (`-o FILE` elsewhere): the board's boot chain
                        taken from FILE (an Armbian BPI-M5 .img or .img.xz, a dump of a card's
                        start, or u-boot.bin.sd.bin; never in the repository), one FAT32 boot
                        partition with the files of bpi-m5-sd; options as bpi-m5-sd
  disk <cmd> [args]     inspect/modify the persistent disk image from the host (`vibefs`
                        tool: ls, cat, put, get, fsck, mkfs, ...; `cargo xtask disk help`)

options:
  --release             release profile
  --board virt|rpi3     machine (default virt): `rpi3` is QEMU `-M raspi3b` (BCM2837, 4 Cortex-A53,
                        1 GiB, TCG only, no virtio; display from the firmware mailbox, USB hub +
                        keyboard + tablet as input;
                        a generated device tree target/vibeos/<profile>/rpi3.dtb); for build, run,
                        test and screenshot; refuses --uefi,
                        --bus pci, --ssh, --gpu (other than none), --disk, --hostfwd, --relay,
                        --agent-key, and --smp/--mem other than 4 CPUs / 1024 MiB
  --selftest            build/run/screenshot: the test configuration (kernel self-tests and
                        `gfxdemo`, /bin/tests in the image); always on for test, e2e, fstest
  --tcg                 force TCG emulation (default: HVF/KVM when available)
  --headless            run: no window, serial console only
  --smp N               number of CPUs (default 1)
  --mem MB              RAM size in MiB (default 512)
  --gic 2|3             GIC version (default 3; HVF supports only 3)
  --append ARGS         extra kernel command line
  --kbd us|fr           desktop keyboard layout (kernel cmdline `kbd=`)
  --theme light|dark    desktop theme (`theme=`)
  --swcursor            desktop draws the pointer itself (visible in screenshots)
  --usb                 virt: keyboard, tablet (and --mouse) are USB devices behind a USB hub on
                        QEMU's xHCI (`qemu-xhci` on PCI) instead of virtio-input; for run, test,
                        screenshot (QEMU monitor ids: xhci, hub0, kbd0, tablet0, mouse0)
  --usb-disk FILE       virt: a USB stick (usb-storage, created 64 MiB if missing) on the xHCI's
                        root port 2 (SuperSpeed); `run` mounts it as /data (`data=sda`) instead of
                        the default virtio disk. Implies the xHCI; add --usb for USB input too
  --mouse               a relative mouse next to the tablet (as on the Pi: the kernel moves the
                        hardware cursor from its moves); screenshot scripts move it with `rmove`
  --outputs N           virtio-gpu with N screens (1..4; `gpuoutputs=N`): a multi-screen desktop
  --res WxH             screen resolution: the virtio-gpu boots in this mode (default
                        1280x800) and it wins over a resolution saved in the desktop
                        preferences (`res=`)
  --scale PCT           desktop UI scale: 100, 125, 150, 175 or 200 (`scale=`; it must
                        leave at least 800x480 logical pixels, else it is lowered)
  --uefi                run/test/e2e/screenshot: boot EDK2 from the disk image (like `image`)
                        instead of -kernel/-initrd (combine with --gpu ramfb for the GOP
                        framebuffer path)
  --gpu virtio|ramfb|none
                        display device (default virtio): `ramfb` is a plain framebuffer
                        (no hardware cursor; the desktop draws the pointer), `none` boots
                        to the serial shell without a display
  --bus mmio|pci|mixed  where the virtio devices sit (default mmio): `pci` uses the
                        virtio-*-pci devices on the PCIe host bridge (the rng behind a
                        root port), `mixed` puts some on each bus; combines with --uefi
                        and --gpu
  --tz MINUTES          desktop time zone, minutes east of UTC (`tz=`; without it `run`
                        passes the host's offset as `hosttz=`, a default the zone saved
                        in /data/etc/desktop.conf overrides)
  --disk FILE           attach FILE as a virtio-blk disk (created, 64 MiB, if missing);
                        `run` attaches target/vibeos/disk.img (256 MiB, mounted at /data)
                        by default
  --no-disk             run: boot without the default disk
  --no-net              no network card (default: virtio-net on QEMU user networking, so
                        the guest has 10.0.2.15 by DHCP, the host is 10.0.2.2)
  --no-rng              no virtio-rng entropy device: the kernel CSPRNG must fail closed
  --ca-bundle FILE      build: the PEM CA bundle the image's trust store (/etc/ssl/roots.bin)
                        is made from (default: the host's, e.g. /etc/ssl/cert.pem)
                        (`test` adds `norng` to the command line so the suite expects it)
  --hostfwd RULE        run: forward a host port to the guest (QEMU syntax, repeatable),
                        e.g. --hostfwd tcp::8080-:80
  --relay               run: also start the agent's relay (`cargo xtask relay`) on 127.0.0.1:8787
  --ssh [PORT]          run: start the SSH server (`sshd=22`) and forward 127.0.0.1:PORT
                        (default 2222) to it: `ssh -p 2222 vibe@127.0.0.1`
  --ssh-key FILE.pub    run: authorize the ssh-ed25519 key(s) of FILE.pub in the data disk
                        (/data/etc/ssh/authorized_keys; a blank disk is formatted first)
  --agent-key PROVIDER  run: store the agent's API key (anthropic|deepseek) in the data disk's
                        protected secret store (/data/.secrets), read from the host's
                        ANTHROPIC_API_KEY / DEEPSEEK_API_KEY now; the agent started from the
                        launcher then calls the provider directly over HTTPS (no relay).
                        The disk image FILE then holds the key in clear (run only)
  --agent-origin URL    run, with --agent-key: send that key only to this https://host[:port]
                        instead of the provider's own API
  --timeout SECS        kill QEMU after SECS (test default 120, 240 with software emulation)
  --qemu-log FILE       TCG: log interrupts and guest errors to FILE
  -- ARGS...            extra raw QEMU arguments
";

#[derive(Clone)]
struct Opts {
    release: bool,
    tcg: bool,
    headless: bool,
    smp: u32,
    mem_mb: u32,
    gic: u32,
    append: String,
    timeout: Option<u64>,
    qemu_log: Option<String>,
    extra: Vec<String>,
    disk: Option<String>,
    no_disk: bool,
    /// Desktop boot options (`kbd=fr`, `theme=dark`, ...), appended to the command line.
    desktop: Vec<String>,
    tz_given: bool,
    /// virtio-gpu boot mode (`--res`).
    screen: (u32, u32),
    /// virtio-gpu heads (`--outputs N`, 1..=4).
    outputs: u32,
    /// A relative mouse next to the tablet (`--mouse`).
    mouse: bool,
    gpu: Gpu,
    uefi: bool,
    /// No virtio-net NIC.
    no_net: bool,
    /// No virtio-rng.
    no_rng: bool,
    /// `--bus`: where the virtio devices sit.
    bus: Bus,
    /// `run`: QEMU `hostfwd` rules (`tcp::8080-:80`).
    hostfwd: Vec<String>,
    /// `run`: start the agent's relay alongside QEMU.
    relay: bool,
    /// `run --ssh`: host port forwarded to the guest's sshd.
    ssh: Option<u16>,
    /// `run --ssh-key`: a public key file to authorize.
    ssh_key: Option<String>,
    /// `run --agent-key`: the provider whose key to store from the host's environment.
    agent_key: Option<String>,
    /// `run --agent-origin`: where that key may be sent (default: the provider's API).
    agent_origin: Option<String>,
    board: Board,
    smp_given: bool,
    mem_given: bool,
    gpu_given: bool,
    /// `rpi3-sd --firmware`.
    firmware: Option<String>,
    /// `--usb`: input devices on QEMU's xHCI.
    usb: bool,
    /// `--usb-disk`: a USB stick on QEMU's xHCI.
    usb_disk: Option<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        release: false,
        tcg: false,
        headless: false,
        smp: 1,
        mem_mb: 512,
        gic: 3,
        append: String::new(),
        timeout: None,
        qemu_log: None,
        extra: Vec::new(),
        disk: None,
        no_disk: false,
        desktop: Vec::new(),
        tz_given: false,
        screen: qemu::SCREEN,
        outputs: 1,
        mouse: false,
        gpu: Gpu::Virtio,
        uefi: false,
        no_net: false,
        no_rng: false,
        bus: Bus::Mmio,
        hostfwd: Vec::new(),
        relay: false,
        ssh: None,
        ssh_key: None,
        agent_key: None,
        agent_origin: None,
        board: Board::Virt,
        smp_given: false,
        mem_given: false,
        gpu_given: false,
        firmware: None,
        usb: false,
        usb_disk: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match a.as_str() {
            "--release" => o.release = true,
            "--selftest" => SELFTEST.store(true, Ordering::Relaxed),
            "--screencast" => userland::SCREENCAST.store(true, Ordering::Relaxed),
            "--test-films" => userland::TEST_FILMS.store(true, Ordering::Relaxed),
            "--remote-input" => {
                userland::SCREENCAST.store(true, Ordering::Relaxed);
                userland::REMOTE_INPUT.store(true, Ordering::Relaxed);
            }
            "--tcg" => o.tcg = true,
            "--headless" => o.headless = true,
            "--smp" => {
                o.smp = val("--smp")?.parse().map_err(|_| "bad --smp")?;
                o.smp_given = true;
            }
            "--mem" => {
                o.mem_mb = val("--mem")?.parse().map_err(|_| "bad --mem")?;
                o.mem_given = true;
            }
            "--board" => {
                let v = val("--board")?;
                o.board =
                    Board::parse(&v).ok_or_else(|| format!("bad --board {v} (virt, rpi3 or rpi4)"))?;
            }
            "--firmware" => o.firmware = Some(val("--firmware")?),
            "--gic" => o.gic = val("--gic")?.parse().map_err(|_| "bad --gic")?,
            "--append" => o.append = val("--append")?,
            "--timeout" => {
                o.timeout = Some(val("--timeout")?.parse().map_err(|_| "bad --timeout")?)
            }
            "--qemu-log" => o.qemu_log = Some(val("--qemu-log")?),
            "--disk" => o.disk = Some(val("--disk")?),
            "--gpu" => {
                let v = val("--gpu")?;
                o.gpu = Gpu::parse(&v)
                    .ok_or_else(|| format!("bad --gpu {v} (virtio, ramfb or none)"))?;
                o.gpu_given = o.gpu != Gpu::None;
            }
            "--no-disk" => o.no_disk = true,
            "--uefi" => o.uefi = true,
            "--no-net" => o.no_net = true,
            "--no-rng" => o.no_rng = true,
            "--ca-bundle" => {
                let v = val("--ca-bundle")?;
                if !Path::new(&v).is_file() {
                    return Err(format!("--ca-bundle {v}: no such file"));
                }
                let _ = tlsserve::CA_BUNDLE.set(v);
            }
            "--bus" => {
                let v = val("--bus")?;
                o.bus =
                    Bus::parse(&v).ok_or_else(|| format!("bad --bus {v} (mmio, pci or mixed)"))?;
            }
            "--hostfwd" => o.hostfwd.push(val("--hostfwd")?),
            "--relay" => o.relay = true,
            "--ssh" => {
                // An optional port.
                let port = it.clone().next().and_then(|v| v.parse::<u16>().ok());
                if port.is_some() {
                    it.next();
                }
                o.ssh = Some(port.filter(|&p| p != 0).unwrap_or(ssh::DEFAULT_PORT));
            }
            "--ssh-key" => o.ssh_key = Some(val("--ssh-key")?),
            "--agent-key" => o.agent_key = Some(val("--agent-key")?),
            "--agent-origin" => o.agent_origin = Some(val("--agent-origin")?),
            "--kbd" => o.desktop.push(format!("kbd={}", val("--kbd")?)),
            "--theme" => o.desktop.push(format!("theme={}", val("--theme")?)),
            "--swcursor" => o.desktop.push("swcursor".into()),
            "--mouse" => o.mouse = true,
            "--usb" => {
                o.usb = true;
                // One key event per 8 ms poll, at most 16 queued: 4 events per character.
                screenshot::KEY_PACE_MS.store(40, Ordering::Relaxed);
            }
            "--usb-disk" => o.usb_disk = Some(val("--usb-disk")?),
            "--outputs" => {
                let v = val("--outputs")?;
                o.outputs = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=4).contains(n))
                    .ok_or_else(|| format!("bad --outputs {v} (1 to 4)"))?;
                if o.outputs > 1 {
                    o.desktop.push(format!("gpuoutputs={}", o.outputs));
                }
            }
            "--res" => {
                let v = val("--res")?;
                o.screen = parse_res(&v).ok_or_else(|| format!("bad --res {v} (WIDTHxHEIGHT)"))?;
                o.desktop.push(format!("res={}x{}", o.screen.0, o.screen.1));
            }
            "--scale" => {
                let v = val("--scale")?;
                if !["100", "125", "150", "175", "200"].contains(&v.as_str()) {
                    return Err(format!("bad --scale {v} (100, 125, 150, 175 or 200)"));
                }
                o.desktop.push(format!("scale={v}"));
            }
            "--tz" => {
                let v: i32 = val("--tz")?.parse().map_err(|_| "bad --tz")?;
                o.desktop.push(format!("tz={v}"));
                o.tz_given = true;
            }
            "--" => {
                o.extra.extend(it.by_ref().cloned());
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(o)
}

/// `"1920x1200"` within what virtio-gpu and the desktop accept (320x240 ..= 4096x4096).
fn parse_res(v: &str) -> Option<(u32, u32)> {
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((320..=4096).contains(&w) && (240..=4096).contains(&h)).then_some((w, h))
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn profile(o: &Opts) -> &'static str {
    if o.release { "release" } else { "debug" }
}

/// The commit the build comes from, as the system shows it with its version
/// (`vibe_rt::version`): `git rev-parse --short=7 HEAD`, `-dirty` when tracked files have
/// uncommitted changes. None outside a git checkout or without git.
fn git_version(root: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let sha = git(&["rev-parse", "--short=7", "HEAD"]).filter(|s| !s.is_empty())?;
    let dirty =
        git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{sha}-dirty") } else { sha })
}

/// Passes [`git_version`] to a cargo build as `VIBEOS_GIT` (rustc tracks it: a new commit
/// rebuilds the crates that read it, the kernel and the programs showing the version).
pub(crate) fn set_git_version(cmd: &mut Command, root: &Path) {
    match git_version(root) {
        Some(v) => cmd.env("VIBEOS_GIT", v),
        None => cmd.env_remove("VIBEOS_GIT"),
    };
}

/// Builds the kernel and returns the path of the bootable image.
fn build(o: &Opts) -> Result<PathBuf, String> {
    let root = root();
    if matches!(o.board, Board::Rpi3 | Board::Rpi4) {
        userland::WIFI_FIRMWARE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&root)
        .args(["build", "-p", "vibe-kernel", "--target", KERNEL_TARGET]);
    set_git_version(&mut cmd, &root);
    if o.release {
        cmd.arg("--release");
    }
    if selftest() {
        cmd.args(["--features", "selftest"]);
    }
    let st = cmd.status().map_err(|e| format!("cargo: {e}"))?;
    if !st.success() {
        return Err("kernel build failed".into());
    }
    let elf_path = root
        .join("target")
        .join(KERNEL_TARGET)
        .join(profile(o))
        .join("vibe-kernel");
    let elf = std::fs::read(&elf_path).map_err(|e| format!("{}: {e}", elf_path.display()))?;
    let flat = image::elf_to_flat(&elf)?;
    let out_dir = root.join("target").join("vibeos").join(profile(o));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let out = out_dir.join(if selftest() {
        "kernel-selftest.bin"
    } else {
        "kernel.bin"
    });
    std::fs::write(&out, &flat).map_err(|e| e.to_string())?;
    userland::build(&root, o.release)?;
    eprintln!(
        "xtask: kernel image {} ({} KiB)",
        out.display(),
        flat.len().div_ceil(1024)
    );
    Ok(out)
}

/// Builds the UEFI loader (always optimised: it is small and runs once per boot).
fn build_loader() -> Result<Vec<u8>, String> {
    let root = root();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let st = Command::new(cargo)
        .current_dir(&root)
        .args([
            "build",
            "-p",
            "vibe-efi",
            "--bin",
            "vibe-efi",
            "--target",
            "aarch64-unknown-uefi",
            "--release",
        ])
        .status()
        .map_err(|e| format!("cargo: {e}"))?;
    if !st.success() {
        return Err("UEFI loader build failed".into());
    }
    let p = root.join("target/aarch64-unknown-uefi/release/vibe-efi.efi");
    std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Writes the bootable disk image for `kernel` + the system image with `cmdline`.
fn write_uefi_image(
    o: &Opts,
    kernel: &Path,
    cmdline: &str,
    out: &Path,
    data_mib: u64,
) -> Result<(), String> {
    let loader = build_loader()?;
    let kernel = std::fs::read(kernel).map_err(|e| format!("{}: {e}", kernel.display()))?;
    let sys_path = userland::image_path(&root(), o.release);
    let system = std::fs::read(&sys_path).map_err(|e| format!("{}: {e}", sys_path.display()))?;
    let c = uefi::Contents {
        loader: &loader,
        kernel: &kernel,
        system: &system,
        cmdline,
    };
    let used = uefi::write_image(out, &c, data_mib)?;
    eprintln!(
        "xtask: UEFI disk image {} (loader {} KiB, ESP {} KiB used of {} MiB, data partition {} MiB)",
        out.display(),
        loader.len().div_ceil(1024),
        used / 1024,
        uefi::ESP_MIB,
        data_mib
    );
    Ok(())
}

/// The command line options and desktop settings joined (what `-append` or cmdline.txt get).
fn cmdline(o: &Opts, append: &str) -> String {
    let mut cmdline = append.to_string();
    for a in std::iter::once(&o.append).chain(&o.desktop) {
        if a.is_empty() {
            continue;
        }
        if !cmdline.is_empty() {
            cmdline.push(' ');
        }
        cmdline.push_str(a);
    }
    cmdline
}

/// `cargo xtask image [--check] [--data-mib N]`.
fn image_cmd(args: &[String]) -> Result<ExitCode, String> {
    let mut check = false;
    let mut data_mib = uefi::DATA_MIB;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => check = true,
            "--data-mib" => {
                data_mib = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|&v| v >= 16)
                    .ok_or("--data-mib needs a size in MiB (>= 16)")?
            }
            _ => rest.push(a.clone()),
        }
    }
    let o = parse(&rest)?;
    let kernel = build(&o)?;
    let out = kernel.with_file_name(if selftest() {
        "vibeos-selftest.img"
    } else {
        "vibeos.img"
    });
    let cmd = cmdline(&o, "");
    write_uefi_image(&o, &kernel, &cmd, &out, data_mib)?;
    if check {
        let c = uefi::Contents {
            loader: &build_loader()?,
            kernel: &std::fs::read(&kernel).map_err(|e| e.to_string())?,
            system: &std::fs::read(userland::image_path(&root(), o.release))
                .map_err(|e| e.to_string())?,
            cmdline: &cmd,
        };
        uefi::verify_image(&out, &c)?;
        eprintln!("xtask: image re-read: GPT (both copies) and every ESP file match");
        for n in uefi::host_check(&out)? {
            eprintln!("xtask: {n}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn qemu_config(o: &Opts, kernel: PathBuf, display: Display, append: &str) -> QemuConfig {
    let accel = if o.tcg || matches!(o.board, Board::Rpi3 | Board::Rpi4) {
        Accel::Tcg
    } else {
        Accel::detect()
    };
    let mut extra = Vec::new();
    if let Some(log) = &o.qemu_log {
        extra.extend([
            "-d".into(),
            "int,guest_errors,unimp".into(),
            "-D".into(),
            log.clone(),
        ]);
    }
    extra.extend(o.extra.iter().cloned());
    let kernel_dir = kernel.parent().unwrap_or(Path::new(".")).to_path_buf();
    let cmdline = if matches!(o.board, Board::Rpi3 | Board::Rpi4) {
        let a = format!("{append} net=off");
        cmdline(o, a.trim())
    } else {
        cmdline(o, append)
    };
    let uefi = o.uefi.then(|| {
        let dir = kernel.parent().unwrap_or(Path::new("."));
        let (disk, vars) = if selftest() {
            ("uefi-boot-selftest.img", "uefi-vars-selftest.fd")
        } else {
            ("uefi-boot.img", "uefi-vars.fd")
        };
        let (disk, vars) = (dir.join(disk), dir.join(vars));
        let r = uefi::firmware().and_then(|(code, tmpl)| {
            // A fresh variable store each boot: no boot entries left over from earlier runs.
            std::fs::copy(&tmpl, &vars).map_err(|e| format!("{}: {e}", vars.display()))?;
            write_uefi_image(o, &kernel, &cmdline, &disk, 64)?;
            Ok(qemu::UefiBoot { code, vars, disk })
        });
        r.unwrap_or_else(|e| {
            eprintln!("xtask: --uefi: {e}");
            std::process::exit(1)
        })
    });
    QemuConfig {
        kernel,
        initrd: Some(userland::image_path(&root(), o.release)).filter(|p| p.exists()),
        append: cmdline,
        accel,
        smp: if o.board == Board::Rpi3 {
            rpi3::CPUS
        } else if o.board == Board::Rpi4 {
            rpi4::CPUS
        } else {
            o.smp
        },
        mem_mb: if o.board == Board::Rpi3 {
            rpi3::MEM_MB
        } else if o.board == Board::Rpi4 {
            rpi4::MEM_MB
        } else {
            o.mem_mb
        },
        display,
        gic: o.gic,
        extra,
        drives: o
            .disk
            .iter()
            .filter_map(|d| {
                disk::user_drive(d)
                    .map_err(|e| eprintln!("xtask: {e}"))
                    .ok()
            })
            .collect(),
        screen: o.screen,
        outputs: o.outputs,
        mouse: o.mouse,
        gpu: o.gpu,
        uefi,
        net: (!o.no_net).then(|| o.hostfwd.clone()),
        bus: o.bus,
        rng: !o.no_rng,
        board: o.board,
        dtb: match o.board {
            Board::Rpi3 => Some(rpi3::write_dtb(&kernel_dir)),
            Board::Rpi4 => Some(rpi4::write_dtb(&kernel_dir)),
            Board::Virt => None,
        }
        .map(|r| {
            r.unwrap_or_else(|e| {
                eprintln!("xtask: {e}");
                std::process::exit(1)
            })
        }),
        usb: o.usb && o.board == Board::Virt,
        usb_disk: o
            .usb_disk
            .as_ref()
            .filter(|_| o.board == Board::Virt)
            .map(|d| {
                disk::user_drive(d).map(|d| d.path).unwrap_or_else(|e| {
                    eprintln!("xtask: {e}");
                    std::process::exit(1)
                })
            }),
        sd_card: matches!(o.board, Board::Rpi3 | Board::Rpi4).then(|| {
            let p = root().join("target").join("vibeos").join("rpi3-card.img");
            rpi3::card_image(&p).unwrap_or_else(|e| {
                eprintln!("xtask: {e}");
                std::process::exit(1)
            });
            p
        }),
    }
}

/// The host's current offset from UTC in minutes (`date +%z`), if it can be read.
pub(crate) fn host_utc_offset() -> Option<i32> {
    let out = Command::new("date").arg("+%z").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (sign, digits) = match s.as_bytes().first()? {
        b'-' => (-1, &s[1..]),
        b'+' => (1, &s[1..]),
        _ => (1, &s[..]),
    };
    if digits.len() != 4 {
        return None;
    }
    let h: i32 = digits[..2].parse().ok()?;
    let m: i32 = digits[2..].parse().ok()?;
    Some(sign * (h * 60 + m))
}

/// What `-M raspi3b` cannot do, refused up front with the reason.
fn check_rpi3(o: &Opts) -> Result<(), String> {
    if o.smp_given && o.smp != rpi3::CPUS {
        return Err(format!(
            "--board rpi3: raspi3b has exactly {} CPUs, --smp {} is not possible",
            rpi3::CPUS,
            o.smp
        ));
    }
    if o.mem_given && o.mem_mb != rpi3::MEM_MB {
        return Err(format!(
            "--board rpi3: raspi3b requires exactly {} MiB, --mem {} is not possible",
            rpi3::MEM_MB,
            o.mem_mb
        ));
    }
    let refused = [
        (o.uefi, "--uefi (no UEFI firmware for the Pi in QEMU)"),
        (o.bus != Bus::Mmio, "--bus (there is no virtio on the Pi)"),
        (o.ssh.is_some(), "--ssh (no network card)"),
        (o.ssh_key.is_some(), "--ssh-key (no data disk)"),
        (o.gpu_given, "--gpu other than none (no display device yet)"),
        (o.disk.is_some(), "--disk (no virtio-blk)"),
        (!o.hostfwd.is_empty(), "--hostfwd (no network card)"),
        (o.relay, "--relay (no network card)"),
        (o.agent_key.is_some(), "--agent-key (no data disk)"),
        (o.usb, "--usb (its input is USB already)"),
        (o.usb_disk.is_some(), "--usb-disk (add it with -- -device usb-storage,...)"),
    ];
    for (bad, what) in refused {
        if bad {
            return Err(format!("--board rpi3 does not support {what}"));
        }
    }
    Ok(())
}

/// `cargo xtask rpi3-image [--dev] [--jtag] [-o FILE] [build options]`: builds the card image;
/// returns its path.
fn rpi3_image_cmd(args: &[String]) -> Result<PathBuf, String> {
    let mut dev = false;
    let mut jtag = false;
    let mut program_usb_boot = false;
    let mut bootcode_only = false;
    let mut out = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dev" => dev = true,
            "--jtag" => jtag = true,
            "--program-usb-boot" => program_usb_boot = true,
            "--bootcode-only" => bootcode_only = true,
            "-o" | "--output" => {
                out = Some(PathBuf::from(it.next().ok_or("-o needs a file name")?));
            }
            _ => rest.push(a.clone()),
        }
    }
    let mut o = parse(&rest)?;
    o.board = Board::Rpi3;
    o.release = !dev;
    if bootcode_only {
        // Nothing to build: the card only hands the boot to a USB stick or the network.
        let boot_fw = o
            .firmware
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| rpi3card::firmware_dir(&root()).join("boot"));
        let img = rpi3card::bootcode_image(&boot_fw)?;
        let out = out.unwrap_or_else(|| root().join("target").join("vibeos").join("rustpi-bootcode-only.img"));
        let gz = rpi3card::write(&out, &img)?;
        eprintln!(
            "xtask: bootcode-only card {} ({} MiB; {}): in a Pi 3 Model B it boots a USB stick \
             holding the RustPi image, else the network (`cargo xtask rpi3-netboot`)",
            out.display(),
            img.len() >> 20,
            gz.display()
        );
        return Ok(out);
    }
    if program_usb_boot {
        eprintln!(
            "xtask: --program-usb-boot: the first boot from this card PERMANENTLY sets the Pi 3 \
             Model B's USB/network boot bit (one-time-programmable memory, it cannot be undone; \
             the SD card still comes first). Remove `program_usb_boot_mode=1` from config.txt \
             afterwards. A B+ needs none of this."
        );
    }
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let cmd = cmdline(&o, rpi3card::CMDLINE);
    let boot_fw = o
        .firmware
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| rpi3card::firmware_dir(&root()).join("boot"));
    let img = rpi3card::image(&read(&kernel)?, &read(&system)?, &cmd, &boot_fw, jtag, program_usb_boot)?;
    let out = out.unwrap_or_else(|| {
        root()
            .join("target")
            .join("vibeos")
            .join(if o.release { "release" } else { "debug" })
            .join("rustpi-rpi3b.img")
    });
    let gz = rpi3card::write(&out, &img)?;
    match rpi3card::host_check(&out, &img)? {
        Some(note) => eprintln!("xtask: boot partition checked: {note}"),
        None => eprintln!("xtask: no fsck.fat on this host: boot partition not checked"),
    }
    let gz_len = std::fs::metadata(&gz).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "xtask: SD card image {} ({} MiB), compressed {} ({} MiB)",
        out.display(),
        img.len() >> 20,
        gz.display(),
        gz_len.div_ceil(1 << 20)
    );
    eprintln!("xtask: command line \"{cmd}\"{}", if jtag { ", JTAG pins on" } else { "" });
    eprintln!(
        "xtask: next: `cargo xtask rpi3-flash /dev/sdX` (Linux), or write the .img.gz with Raspberry Pi Imager / balenaEtcher"
    );
    Ok(out)
}

/// `cargo xtask rpi3-netboot [-d DIR] [--interface IF] [--dev] [build options]`: the files a Pi 3
/// fetches over TFTP to boot from the network, and the `dnsmasq` command that serves them (proxy
/// DHCP: the router keeps handing out addresses; dnsmasq only tells the Pi where to boot from).
fn rpi3_netboot_cmd(args: &[String]) -> Result<ExitCode, String> {
    netboot_cmd(args, Board::Rpi3)
}

/// `cargo xtask rpi4-image [--dev] [--jtag] [-o FILE] [build options]`: the Raspberry Pi 4 card
/// image (experimental), `target/vibeos/<profile>/rustpi-rpi4b.img` and `.img.gz`; written to a
/// card with `rpi3-flash DEVICE --image FILE` or an imager.
fn rpi4_image_cmd(args: &[String]) -> Result<PathBuf, String> {
    let mut dev = false;
    let mut jtag = false;
    let mut out = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dev" => dev = true,
            "--jtag" => jtag = true,
            "-o" | "--output" => {
                out = Some(PathBuf::from(it.next().ok_or("-o needs a file name")?));
            }
            _ => rest.push(a.clone()),
        }
    }
    let mut o = parse(&rest)?;
    o.board = Board::Rpi4;
    o.release = !dev;
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let cmd = cmdline(&o, &rpi4::card_cmdline());
    let boot_fw = o
        .firmware
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| rpi3card::firmware_dir(&root()).join("boot"));
    let img = rpi4::card_image(&read(&kernel)?, &read(&system)?, &cmd, &boot_fw, jtag)?;
    let out = out.unwrap_or_else(|| {
        root()
            .join("target")
            .join("vibeos")
            .join(if o.release { "release" } else { "debug" })
            .join("rustpi-rpi4b.img")
    });
    let gz = rpi3card::write(&out, &img)?;
    match rpi3card::host_check(&out, &img)? {
        Some(note) => eprintln!("xtask: boot partition checked: {note}"),
        None => eprintln!("xtask: no fsck.fat on this host: boot partition not checked"),
    }
    eprintln!(
        "xtask: Raspberry Pi 4 SD card image {} ({} MiB), compressed {}",
        out.display(),
        img.len() >> 20,
        gz.display()
    );
    eprintln!("xtask: command line \"{cmd}\"{}", if jtag { ", JTAG pins on" } else { "" });
    eprintln!(
        "xtask: next: `cargo xtask rpi3-flash /dev/sdX --image {}` (Linux), or write the .img.gz with Raspberry Pi Imager / balenaEtcher",
        out.display()
    );
    Ok(out)
}

/// `cargo xtask rpi4-netboot [-d DIR] [--serial HEX8] [--interface IF] [--dev] [build options]`:
/// the same for a Raspberry Pi 4, whose bootloader (EEPROM) boots from the network when its
/// `BOOT_ORDER` includes it (docs/rpi4-port.md).
fn rpi4_netboot_cmd(args: &[String]) -> Result<ExitCode, String> {
    netboot_cmd(args, Board::Rpi4)
}

fn netboot_cmd(args: &[String], board: Board) -> Result<ExitCode, String> {
    let mut dev = false;
    let mut dir = None;
    let mut iface = None;
    let mut serial = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dev" => dev = true,
            "-d" | "--dir" => dir = Some(PathBuf::from(it.next().ok_or("-d needs a directory")?)),
            "--interface" => iface = Some(it.next().ok_or("--interface needs a name")?.clone()),
            "--serial" if board == Board::Rpi4 => {
                serial = Some(it.next().ok_or("--serial needs the board's serial number")?.clone())
            }
            _ => rest.push(a.clone()),
        }
    }
    let mut o = parse(&rest)?;
    o.board = board;
    o.release = !dev;
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    // No SD card when booting from the network: `/data` is a USB stick's data partition (the
    // card image on a stick), else a whole stick formatted as vibe-fs.
    let base = rpi3card::CMDLINE.replace("data=mmc0p2,sda2", "data=sda2,sda");
    let cmd = cmdline(&o, &base);
    let dir = dir.unwrap_or_else(|| {
        let name = if board == Board::Rpi4 { "tftp-rpi4" } else { "tftp" };
        root().join("target").join("vibeos").join(if o.release { "release" } else { "debug" }).join(name)
    });
    if board == Board::Rpi4 {
        rpi4::netboot_dir(&dir, &read(&kernel)?, &read(&system)?, &cmd, serial.as_deref())?;
    } else {
        let boot_fw = o
            .firmware
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| rpi3card::firmware_dir(&root()).join("boot"));
        rpi3card::netboot_dir(&dir, &read(&kernel)?, &read(&system)?, &cmd, &boot_fw)?;
    }
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    eprintln!("xtask: network boot files in {} (command line \"{cmd}\")", dir.display());
    // The interface of the default route and its network, for the proxy DHCP range.
    let route = Command::new("ip").args(["-4", "route", "show", "default"]).output().ok();
    let route = route.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let iface = iface.or_else(|| {
        let w: Vec<&str> = route.split_whitespace().collect();
        w.iter().position(|x| *x == "dev").and_then(|i| w.get(i + 1)).map(|s| s.to_string())
    });
    let Some(iface) = iface else {
        return Err("no default route: give --interface NAME (the PC's interface on the Pi's network)".into());
    };
    let addr = Command::new("ip").args(["-4", "-o", "addr", "show", "dev", &iface]).output().ok();
    let addr = addr.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let net = addr
        .split_whitespace()
        .skip_while(|w| *w != "inet")
        .nth(1)
        .and_then(|cidr| {
            let (a, p) = cidr.split_once('/')?;
            let ip: std::net::Ipv4Addr = a.parse().ok()?;
            let p: u32 = p.parse().ok().filter(|p| *p <= 32)?;
            let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
            Some(std::net::Ipv4Addr::from(u32::from(ip) & mask))
        })
        .ok_or_else(|| format!("{iface} has no IPv4 address"))?;
    if board == Board::Rpi4 {
        // The Pi 4's EEPROM can name the TFTP server (TFTP_IP): the router's DHCP gives the
        // address, nothing has to answer its broadcasts (which some routers keep off WiFi).
        let ip = addr
            .split_whitespace()
            .skip_while(|w| *w != "inet")
            .nth(1)
            .and_then(|c| c.split_once('/'))
            .map(|(a, _)| a.to_string())
            .unwrap_or_default();
        eprintln!(
            "xtask: with TFTP_IP={ip} in the Pi 4's EEPROM, serve them over TFTP alone (root for port 69; \
             Ctrl-C stops it):"
        );
        let user = std::env::var("USER").unwrap_or_else(|_| String::from("nobody"));
        println!(
            "sudo dnsmasq --no-daemon --port=0 --interface={iface} --bind-dynamic --user={user} \\\n  \
             --enable-tftp --tftp-single-port --tftp-root={}",
            dir.display()
        );
        eprintln!("xtask: without TFTP_IP, proxy DHCP answers the Pi's broadcasts instead:");
    }
    eprintln!("xtask: serve them (root needed for DHCP and TFTP ports; Ctrl-C stops it):");
    // dnsmasq then runs as this user: the files are under the home directory, which its own
    // unprivileged user may not be able to read.
    let user = std::env::var("USER").unwrap_or_else(|_| String::from("nobody"));
    println!(
        "sudo dnsmasq --no-daemon --port=0 --interface={iface} --bind-dynamic --user={user} \\\n  \
         --dhcp-range={net},proxy --log-dhcp --pxe-service=0,\"Raspberry Pi Boot\" \\\n  \
         --enable-tftp --tftp-single-port --tftp-root={}",
        dir.display()
    );
    if board == Board::Rpi4 {
        eprintln!(
            "xtask: the Pi 4 boots from it when its EEPROM BOOT_ORDER tries the network \
             (docs/rpi4-port.md); its Ethernet must be on {iface}'s network."
        );
    } else {
        eprintln!(
            "xtask: the Pi boots from it with no SD card once its USB/network boot bit is set \
             (`rpi3-image --program-usb-boot`, permanent) or with a bootcode-only card \
             (`rpi3-image --bootcode-only`); a B+ needs neither. Its Ethernet must be on {iface}'s network."
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `cargo xtask rpi3-flash DEVICE [--image FILE] [--yes] [rpi3-image options]`.
fn rpi3_flash_cmd(args: &[String]) -> Result<ExitCode, String> {
    let dev = args
        .first()
        .filter(|a| !a.starts_with('-'))
        .ok_or("rpi3-flash needs the SD card's device: cargo xtask rpi3-flash /dev/sdX (`lsblk` lists disks)")?;
    let mut yes = false;
    let mut image = None;
    let mut rest = Vec::new();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--yes" => yes = true,
            "--image" => image = Some(PathBuf::from(it.next().ok_or("--image needs a file")?)),
            _ => rest.push(a.clone()),
        }
    }
    let img = match image {
        Some(p) => p,
        None => rpi3_image_cmd(&rest)?,
    };
    rpi3card::flash(dev, &img, yes)?;
    Ok(ExitCode::SUCCESS)
}

/// `cargo xtask rpi3-sd OUTDIR [--firmware FWDIR] [--release]`.
fn rpi3_sd(args: &[String]) -> Result<ExitCode, String> {
    let out = args.first().filter(|a| !a.starts_with("--")).ok_or(
        "rpi3-sd needs an output directory: cargo xtask rpi3-sd OUTDIR [--firmware FWDIR]",
    )?;
    let jtag = args.iter().any(|a| a == "--jtag");
    let alongside = args.iter().any(|a| a == "--alongside");
    let rest: Vec<String> = args[1..]
        .iter()
        .filter(|a| *a != "--jtag" && *a != "--alongside")
        .cloned()
        .collect();
    let mut o = parse(&rest)?;
    // A card is for the Pi whatever the options say (WiFi firmware in the image, ...).
    o.board = Board::Rpi3;
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    // The board has wired Ethernet now (LAN9514); the Pi's desktop defaults to the dark theme
    // (a default only: the user's choice in Settings, saved on /data, wins).
    let mut cmd = cmdline(&o, rpi3::DEFAULT_CMDLINE);
    let out = Path::new(out);
    if alongside {
        // This PC's timezone as the desktop's default, as `rpi3-jtag boot` does.
        if let Some(m) = host_utc_offset() {
            cmd = format!("hosttz={m} {cmd}");
        }
        rpi3::write_alongside(out, &kernel, &system, &cmd)?;
        eprintln!(
            "xtask: shared-card files written to {} (command line \"{cmd}\")",
            out.display()
        );
        eprintln!(
            "xtask: next: with the card's boot partition mounted at BOOT, run\n  {0}/vibeos-card.sh BOOT install && {0}/vibeos-card.sh BOOT vibeos",
            out.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // The committed firmware unless another directory is given.
    let fw = o
        .firmware
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| rpi3card::firmware_dir(&root()).join("boot"));
    let fw = fw.join("start.elf").exists().then_some(fw);
    rpi3::write_sd(out, &kernel, &system, &cmd, fw.as_deref(), jtag)?;
    eprintln!("xtask: boot partition files written to {}", out.display());
    if jtag {
        eprintln!("xtask: JTAG card: the firmware parks core 0 in jtagstub.img; after each boot,");
        eprintln!(
            "xtask: `cargo xtask rpi3-jtag boot` loads and starts the current kernel over JTAG."
        );
    }
    eprintln!("xtask: next: copy everything in that directory to the root of a FAT32 partition on");
    eprintln!("xtask: the SD card, put it in the Pi 3, connect a 3.3 V USB-serial adapter to");
    eprintln!("xtask: GPIO14 (TXD) / GPIO15 (RXD) / GND and open it at 115200 8N1.");
    if fw.is_none() {
        eprintln!(
            "xtask: no --firmware given: add bootcode.bin, start.elf, fixup.dat, bcm2710-rpi-3-b.dtb and\nxtask: overlays/disable-bt.dtbo from the Raspberry Pi firmware repository yourself."
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `cargo xtask bpi-m5-sd OUTDIR [--release] [--append ARGS] [desktop options]`.
fn bpi_m5_sd(args: &[String]) -> Result<ExitCode, String> {
    let out = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .ok_or("bpi-m5-sd needs an output directory: cargo xtask bpi-m5-sd OUTDIR [--release]")?;
    let o = parse(&args[1..])?;
    if o.board != Board::Virt || o.firmware.is_some() {
        return Err(
            "bpi-m5-sd builds for the Banana Pi BPI-M5: --board and --firmware do not apply".into(),
        );
    }
    let mut cmd = cmdline(&o, bpim5::DEFAULT_CMDLINE);
    // This PC's timezone as the desktop's default (the board has no clock of its own to say).
    if !o.tz_given
        && let Some(m) = host_utc_offset()
    {
        cmd = format!("hosttz={m} {cmd}");
    }
    bpim5::check_cmdline(&cmd)?;
    userland::AMLOGIC_FIRMWARE.store(true, std::sync::atomic::Ordering::Relaxed);
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    let out = Path::new(out);
    let info = bpim5::write_sd(out, &kernel, &system, &cmd)?;
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "xtask: BPI-M5 boot files written to {}: {}/{} ({} KiB, image_size {:#x}, booti runs it at {:#x}), {}/{} ({} KiB), {}",
        out.display(),
        bpim5::DIR,
        bpim5::KERNEL,
        size(&kernel).div_ceil(1024),
        info.image_size,
        info.entry,
        bpim5::DIR,
        bpim5::SYSTEM,
        size(&system).div_ceil(1024),
        bpim5::CONF
    );
    eprintln!("xtask: command line \"{cmd}\"");
    eprintln!(
        "xtask: next: copy extlinux/ and {}/ to the root or /boot/ of the boot filesystem of a card",
        bpim5::DIR
    );
    eprintln!(
        "xtask: that boots mainline U-Boot on the BPI-M5 (README.txt there, docs/bpi-m5.md); serial"
    );
    eprintln!(
        "xtask: console on header CON2 at 115200 8N1, HDMI plugged in before power-on for a picture."
    );
    Ok(ExitCode::SUCCESS)
}

/// `cargo xtask bpi-m5-image --bootloader FILE [-o FILE] [--release] [--append ARGS] [desktop
/// options]`: a whole card image around the bootloader in FILE (`bpim5::read_bootloader`).
fn bpi_m5_image(args: &[String]) -> Result<ExitCode, String> {
    let mut bootloader = None;
    let mut out = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bootloader" => {
                bootloader = Some(PathBuf::from(it.next().ok_or(
                    "--bootloader needs a file: an Armbian image for the BPI-M5 (.img or .img.xz), \
                     a dump of a card's first 4 MiB, or u-boot.bin.sd.bin",
                )?));
            }
            "-o" | "--output" => {
                out = Some(PathBuf::from(it.next().ok_or("-o needs a file name")?));
            }
            _ => rest.push(a.clone()),
        }
    }
    let bootloader = bootloader.ok_or(
        "bpi-m5-image needs --bootloader FILE: the board's boot chain (Amlogic's BL2/BL31 and \
         U-Boot) is not part of RustPi. Give the Armbian image for the BPI-M5 you downloaded \
         (.img or .img.xz), a dump of a BPI-M5 card's first 4 MiB, or u-boot.bin.sd.bin \
         (docs/bpi-m5.md)",
    )?;
    let o = parse(&rest)?;
    if o.board != Board::Virt || o.firmware.is_some() {
        return Err(
            "bpi-m5-image builds for the Banana Pi BPI-M5: --board and --firmware do not apply"
                .into(),
        );
    }
    let mut cmd = cmdline(&o, bpim5::DEFAULT_CMDLINE);
    if !o.tz_given
        && let Some(m) = host_utc_offset()
    {
        cmd = format!("hosttz={m} {cmd}");
    }
    bpim5::check_cmdline(&cmd)?;
    // The bootloader first: nothing is built for a file that cannot be used.
    let (bl, xz) = bpim5::read_bootloader(&bootloader)?;
    eprintln!(
        "xtask: bootloader from {}{}: {}",
        bootloader.display(),
        if xz {
            " (xz, read up to what is needed)"
        } else {
            ""
        },
        bl.describe()
    );
    userland::AMLOGIC_FIRMWARE.store(true, std::sync::atomic::Ordering::Relaxed);
    let kernel = build(&o)?;
    let system = userland::image_path(&root(), o.release);
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let (kernel_bytes, system_bytes) = (read(&kernel)?, read(&system)?);
    let (img, layout) = bpim5::card_image(&bl, &kernel_bytes, &system_bytes, &cmd)?;
    let out = out.unwrap_or_else(|| {
        root()
            .join("target")
            .join("vibeos")
            .join(if o.release { "release" } else { "debug" })
            .join(bpim5::IMAGE_NAME)
    });
    let gz = rpi3card::write(&out, &img)?;
    let start = layout.partition_start as usize;
    match bpim5::host_check(&out, &img[start * bpim5::SECTOR..])? {
        Some(note) => eprintln!("xtask: boot partition checked: {note}"),
        None => eprintln!("xtask: no fsck.fat on this host: boot partition not checked"),
    }
    let gz_len = std::fs::metadata(&gz).map(|m| m.len()).unwrap_or(0);
    eprintln!("xtask: layout:");
    eprintln!(
        "xtask:   sector 0      bytes 0..{} boot code (from the file), {}..444 disk signature \"{}\", \
         446.. two MBR entries, 0x55AA",
        bpim5::BOOT_CODE,
        bpim5::BOOT_CODE,
        String::from_utf8_lossy(&bpim5::DISK_SIGNATURE)
    );
    eprintln!(
        "xtask:   sectors 1..{}  the boot chain from the file ({} bytes), zeros after it",
        bl.end_sector(),
        bl.end - bpim5::SECTOR
    );
    eprintln!(
        "xtask:   partition 1   sectors {}..{} ({} MiB at {} MiB), FAT32 (0x{:02x}), bootable, label {}: \
         extlinux/extlinux.conf, {}/{} ({} KiB), {}/{} ({} KiB), README.txt ({} KiB of it in use)",
        start,
        start + layout.partition_sectors as usize,
        layout.partition_sectors >> 11,
        start >> 11,
        bpim5::PART_TYPE,
        bpim5::LABEL,
        bpim5::DIR,
        bpim5::KERNEL,
        kernel_bytes.len().div_ceil(1024),
        bpim5::DIR,
        bpim5::SYSTEM,
        system_bytes.len().div_ceil(1024),
        layout.used.div_ceil(1024)
    );
    eprintln!(
        "xtask:   partition 2   sectors {}..{} ({} MiB), vibeOS data (0x{:02x}), blank: grown to the end of the card and formatted as /data at first boot",
        layout.data_start,
        layout.data_start + layout.data_sectors,
        layout.data_sectors >> 11,
        bpim5::DATA_TYPE
    );
    eprintln!(
        "xtask: card image {} ({} MiB), compressed {} ({} MiB)",
        out.display(),
        img.len() >> 20,
        gz.display(),
        gz_len.div_ceil(1 << 20)
    );
    eprintln!("xtask: command line \"{cmd}\"");
    eprintln!(
        "xtask: it holds the bootloader taken from {}: for your own use, not part of RustPi.",
        bootloader.display()
    );
    eprintln!(
        "xtask: next: write the .img or .img.gz to a microSD card (balenaEtcher, Rufus, Raspberry Pi"
    );
    eprintln!(
        "xtask: Imager, or dd), plug HDMI in, power on; serial console on CON2 at 115200 8N1. Later"
    );
    eprintln!(
        "xtask: updates: copy {0}/{1} and {0}/{2} onto the card's {3} partition (docs/bpi-m5.md).",
        bpim5::DIR,
        bpim5::KERNEL,
        bpim5::SYSTEM,
        bpim5::LABEL
    );
    Ok(ExitCode::SUCCESS)
}

fn run(o: &Opts) -> Result<ExitCode, String> {
    let mut o = o.clone();
    if o.board == Board::Rpi3 {
        check_rpi3(&o)?;
        o.no_disk = true;
    }
    if o.board == Board::Rpi4 {
        o.no_disk = true;
    }
    if !o.tz_given
        && let Some(tz) = host_utc_offset()
    {
        // A default only: the zone saved in the desktop preferences wins over it.
        o.desktop.push(format!("hosttz={tz}"));
    }
    if o.usb_disk.is_some() && o.board == Board::Virt {
        // The stick is the data volume.
        o.no_disk = o.disk.is_none();
        if !o.append.split_whitespace().any(|a| a.starts_with("data=")) {
            o.desktop.push("data=sda".into());
        }
    }
    if o.disk.is_none() && !o.no_disk {
        o.disk = Some(disk::default_drive()?.path.display().to_string());
    }
    if let Some(port) = o.ssh {
        let (arg, fwd) = ssh::boot_options(port);
        o.desktop.push(arg);
        o.hostfwd.push(fwd);
        eprintln!("xtask: SSH server on 127.0.0.1:{port}: ssh -p {port} vibe@127.0.0.1");
    }
    if let Some(key) = &o.ssh_key {
        let disk = o.disk.as_ref().ok_or("--ssh-key needs a data disk")?;
        disk::user_drive(disk)?;
        ssh::authorize_key(Path::new(disk), Path::new(key))?;
    } else if o.ssh.is_some() {
        eprintln!("xtask: (authorize a key once with --ssh-key FILE.pub)");
    }
    if let Some(p) = &o.agent_key {
        let p = vibe_agent::ProviderId::parse(p)
            .filter(|_| p == "anthropic" || p == "deepseek")
            .ok_or("--agent-key takes anthropic or deepseek")?;
        let disk = o.disk.as_ref().ok_or("--agent-key needs a data disk")?;
        disk::user_drive(disk)?;
        let var = agentkey::env_var(p);
        // The host's variable, read here and now; QEMU's environment never has it.
        let line = agentkey::store_from_env(
            Path::new(disk),
            64 << 20,
            p,
            o.agent_origin.as_deref(),
            var,
            &|v| std::env::var_os(v),
        )?;
        eprintln!("{line}");
    } else if o.agent_origin.is_some() {
        return Err("--agent-origin goes with --agent-key".into());
    }
    let o = &o;
    let kernel = build(o)?;
    if o.relay {
        start_relay();
    }
    let display = if o.headless {
        Display::Headless
    } else {
        Display::Window
    };
    let cfg = qemu_config(o, kernel, display, "");
    eprintln!(
        "xtask: {:?} accel, {} CPU(s), {} MiB, GICv{}",
        cfg.accel, cfg.smp, cfg.mem_mb, cfg.gic
    );
    let mut child = cfg
        .command()
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let deadline = o.timeout.map(|s| Instant::now() + Duration::from_secs(s));
    loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(if st.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("\nxtask: timeout, QEMU killed");
            return Ok(ExitCode::SUCCESS);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `run --relay`: the relay in this process, for as long as QEMU runs.
fn start_relay() {
    if let Err(e) = relay::check_curl() {
        eprintln!("xtask: {e}; continuing without the relay");
        return;
    }
    let cfg = relay::Config {
        anthropic: Some(relay::Route::anthropic(None)),
        deepseek: Some(relay::Route::deepseek(None)),
        body_max: 32 << 20,
        log: true,
    };
    relay::announce(&cfg);
    match relay::start(relay::DEFAULT_PORT, cfg) {
        Ok(p) => {
            eprintln!("xtask: relay on 127.0.0.1:{p} (the guest's agent uses http://10.0.2.2:{p})")
        }
        Err(e) => eprintln!("xtask: {e} (another relay running?); continuing"),
    }
}

fn test(o: &Opts) -> Result<ExitCode, String> {
    let rpi3 = o.board == Board::Rpi3;
    if rpi3 {
        check_rpi3(o)?;
    }
    let kernel = build(o)?;
    // The Pi has no NIC: no host servers, no TLS fronts.
    let no_net = o.no_net || rpi3;
    // Hermetic peers for the network tests (host loopback only), unless there is no NIC.
    let servers = if no_net {
        None
    } else {
        Some(netserve::Servers::start()?)
    };
    // The fake model server for the agent's tests (host loopback only).
    let model = if no_net {
        None
    } else {
        Some(fakemodel::FakeModel::start()?)
    };
    // TLS peers (openssl s_server on the host loopback), when OpenSSL 3+ is there.
    let mut tls_servers = match &servers {
        Some(s) => tlsserve::TlsServers::start(&root(), s.http)?,
        None => None,
    };
    // The agent's direct path: the fake model behind real TLS (when OpenSSL 3+ is there).
    let front = match &model {
        Some(m) => tlsfront::TlsFront::start(&root(), m.port)?,
        None => None,
    };
    // A second front whose CA is not in the image's trust store (the test puts that CA in
    // /data/etc/ssl/certs: a key must still not be sent there).
    let front2 = match (&model, &front) {
        (Some(m), Some(_)) => tlsfront::TlsFront::start_with(&root(), m.port, "untrusted")?,
        _ => None,
    };
    // `--append utest=FILTER` runs only those tests (init takes the first `utest`).
    // (The Pi has no virtio-blk disks: no `data=vdc`.)
    let data = if rpi3 { "" } else { " data=vdc" };
    let mut append = String::from(if o.append.contains("utest=") {
        "test"
    } else {
        "test utest"
    });
    append.push_str(data);
    if o.no_rng {
        append.push_str(" norng");
    }
    if let Some(s) = &servers {
        append.push(' ');
        append.push_str(&s.cmdline());
    }
    if let Some(t) = &tls_servers {
        append.push(' ');
        append.push_str(&t.cmdline());
    }
    if let Some(m) = &model {
        append.push(' ');
        append.push_str(&m.cmdline());
    }
    if let Some(f) = &front {
        append.push(' ');
        append.push_str(&f.cmdline("agenttls"));
    }
    if let Some(f) = &front2 {
        append.push(' ');
        append.push_str(&f.cmdline("agenttls2"));
    }
    let mut cfg = qemu_config(o, kernel, Display::Headless, &append);
    let drives = if rpi3 {
        Vec::new()
    } else {
        disk::test_drives()?
    };
    // Fake keys for this run in the test disk's secret store, bound to the front (or to a
    // port where nothing listens): the agent's direct-path tests use them, the scans below
    // look for them.
    let (key_a, key_d) = tlsfront::fake_keys()?;
    let test_fs: Option<PathBuf> = drives.get(2).map(|d| d.path.clone());
    let origin = front
        .as_ref()
        .map_or_else(|| String::from("https://tls.test:1"), |f| f.origin());
    let origin = vibe_agent::keystore::Origin::parse(&origin).map_err(|e| e.to_string())?;
    for (p, k) in [
        (vibe_agent::ProviderId::Anthropic, &key_a),
        (vibe_agent::ProviderId::DeepSeek, &key_d),
    ] {
        if let Some(test_fs) = &test_fs {
            agentkey::store_record(test_fs, 0, p, &origin, k.as_bytes())?;
        }
    }
    // The second front's CA, for the guest to install as a user certificate.
    if front2.is_some()
        && let Some(test_fs) = &test_fs
        && let Some(certs) = tlsserve::test_certs(&root())
    {
        let pem = std::fs::read(certs.join("untrusted.chain.pem")).map_err(|e| e.to_string())?;
        let mut fs = vibe_fs::host::open_image(test_fs, false)?;
        ssh::write_file(&mut fs, "/agenttest-ca2.pem", &pem)?;
        fs.sync().map_err(|e| e.to_string())?;
    }
    cfg.drives.splice(0..0, drives);
    // The limit only bounds a hung guest: generous, since the suite alone takes about 60 s under
    // software emulation (and several times its usual time with tens of GiB of RAM to set up).
    let default_secs = if cfg.accel == Accel::Tcg { 240 } else { 120 };
    let timeout = Duration::from_secs(o.timeout.unwrap_or(default_secs));
    eprintln!(
        "xtask: testing with {:?}, {} CPU(s), GICv{}, timeout {}s",
        cfg.accel,
        cfg.smp,
        cfg.gic,
        timeout.as_secs()
    );
    let mut child = cfg
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            match line {
                Ok(l) => {
                    if tx
                        .send(
                            String::from_utf8_lossy(&l)
                                .trim_end_matches('\r')
                                .to_string(),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let start = Instant::now();
    let deadline = start + timeout;
    let mut verdict: Option<bool> = None;
    let mut out = std::io::stdout();
    let mut lines: Vec<String> = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                lines.push(line.clone());
                if line.contains("VIBEOS-TEST: PASS") && verdict.is_none() {
                    verdict = Some(true);
                } else if line.contains("VIBEOS-TEST: FAIL") || line.contains("VIBEOS-PANIC") {
                    verdict = Some(false);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break, // QEMU exited
        }
    }
    // Give QEMU a moment to power off by itself, then make sure it is gone.
    let grace = Instant::now() + Duration::from_secs(5);
    while child.try_wait().map_err(|e| e.to_string())?.is_none() && Instant::now() < grace {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    let secs = start.elapsed().as_secs_f64();
    // A TLS peer that died refuses every later connection: say so next to the failure.
    if let Some(t) = &mut tls_servers {
        for e in t.exited() {
            eprintln!("xtask: {e}");
        }
    }
    // The fake keys: nowhere in the log or on the disk (the store excepted), sent only to the
    // TLS front in their provider's header, never to the plain fake model.
    let mut key_problems = tlsfront::scan_for_keys(
        &lines,
        test_fs.as_deref(),
        &[key_a.as_str(), key_d.as_str(), fakemodel::LEAK_MARKER],
    );
    let marked = model.as_ref().map_or(0, |m| m.marked())
        + front.as_ref().map_or(0, |f| f.marked())
        + front2.as_ref().map_or(0, |f| f.marked());
    if marked > 0 {
        key_problems.push(format!(
            "{marked} request(s) to a model carried input typed after a key prompt"
        ));
    }
    if let Some(f) = &front2
        && !f.auth_seen().is_empty()
    {
        key_problems.push(format!(
            "the front certified only by a user CA received {} credential(s)",
            f.auth_seen().len()
        ));
    }
    if let Some(m) = &model
        && !m.auth_seen().is_empty()
    {
        key_problems.push(format!(
            "the plain fake model received {} credential header(s)",
            m.auth_seen().len()
        ));
    }
    if let Some(f) = &front {
        if let Err(e) = tlsfront::check_auth(&f.auth_seen(), &key_a, &key_d) {
            key_problems.push(e);
        }
        let filtered = o.append.contains("utest=");
        if verdict == Some(true) && !o.no_rng && !filtered && f.auth_seen().is_empty() {
            key_problems.push("the direct path never reached the TLS front".into());
        }
        eprintln!(
            "xtask: TLS front: {} request(s), {} with a key",
            f.requests(),
            f.auth_seen().len()
        );
    }
    if !key_problems.is_empty() {
        for p in &key_problems {
            eprintln!("xtask: KEY CHECK FAILED: {p}");
        }
        verdict = Some(false);
    }
    let console_problems = consolecheck::problems(&lines, !o.append.contains("utest="));
    if !console_problems.is_empty() {
        for p in &console_problems {
            eprintln!("xtask: CONSOLE CHECK FAILED: {p}");
        }
        verdict = Some(false);
    }
    match verdict {
        Some(true) => {
            eprintln!("xtask: tests PASSED in {secs:.2}s");
            Ok(ExitCode::SUCCESS)
        }
        Some(false) => {
            eprintln!("xtask: tests FAILED after {secs:.2}s");
            Ok(ExitCode::FAILURE)
        }
        None if Instant::now() >= deadline => {
            eprintln!(
                "xtask: TIMEOUT after {}s without a verdict",
                timeout.as_secs()
            );
            Ok(ExitCode::FAILURE)
        }
        None => {
            eprintln!("xtask: QEMU exited without a verdict after {secs:.2}s");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// A real key goes only into the disk `run` boots with the production image: never with the
/// test configuration (`test`, `e2e`, `fstest`, `--selftest`), whose image trusts the
/// throw-away test CA (its private key is under target/tls-test/) and gives `/bin/tests` the
/// store's right.
fn agent_key_allowed(args: &[String]) -> Result<(), String> {
    let wants = args
        .iter()
        .any(|a| a == "--agent-key" || a == "--agent-origin");
    if !wants {
        return Ok(());
    }
    if args.first().map(String::as_str) != Some("run") {
        return Err(
            "--agent-key/--agent-origin are for `run` only (test boots use fake keys)".into(),
        );
    }
    if args.iter().any(|a| a == "--selftest") {
        return Err(
            "--agent-key is refused with --selftest: the test image trusts the throw-away test CA \
             and lets /bin/tests read the secret store"
                .into(),
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprint!("{USAGE}");
        return ExitCode::FAILURE;
    };
    if matches!(cmd.as_str(), "test" | "e2e" | "fstest") {
        SELFTEST.store(true, Ordering::Relaxed);
    }
    if let Err(e) = agent_key_allowed(&args) {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    if matches!(cmd.as_str(), "e2e" | "fstest" | "image")
        && args.windows(2).any(|w| w[0] == "--board" && w[1] == "rpi3")
    {
        eprintln!(
            "xtask: {cmd} does not support --board rpi3 yet (build, run, test and screenshot do)"
        );
        return ExitCode::FAILURE;
    }
    // Commands with their own positional arguments (they use `parse` for the common options).
    let own = match cmd.as_str() {
        "screenshot" => Some(screenshot::main(&args[1..])),
        "e2e" => Some(e2e::main(&args[1..])),
        "fstest" => Some(fstest::main(&args[1..])),
        "disk" => Some(disk::main(&args[1..])),
        "image" => Some(image_cmd(&args[1..])),
        "relay" => Some(relay::main(&args[1..])),
        "bench-peer" => Some(benchpeer::main(&args[1..])),
        "rpi3-sd" => Some(rpi3_sd(&args[1..])),
        "bpi-m5-sd" => Some(bpi_m5_sd(&args[1..])),
        "bpi-m5-image" => Some(bpi_m5_image(&args[1..])),
        "rpi3-image" => Some(rpi3_image_cmd(&args[1..]).map(|_| ExitCode::SUCCESS)),
        "rpi3-netboot" => Some(rpi3_netboot_cmd(&args[1..])),
        "rpi4-netboot" => Some(rpi4_netboot_cmd(&args[1..])),
        "rpi4-image" => Some(rpi4_image_cmd(&args[1..]).map(|_| ExitCode::SUCCESS)),
        "rpi3-flash" => Some(rpi3_flash_cmd(&args[1..])),
        "rpi3-jtag" => Some(jtag::main(&args[1..])),
        "rpi4-jtag" => Some(jtag::main_rpi4(&args[1..])),
        "capture" => Some(capture::main(&args[1..])),
        "input" => Some(input::main(&args[1..])),
        _ => None,
    };
    if let Some(r) = own {
        return r.unwrap_or_else(|e| {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        });
    }
    let opts = match parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let r = match cmd.as_str() {
        "build" => build(&opts).map(|_| ExitCode::SUCCESS),
        "run" => run(&opts),
        "test" => test(&opts),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command '{other}'\n\n{USAGE}")),
    };
    match r {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::agent_key_allowed;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn agent_key_only_for_a_production_run() {
        assert!(agent_key_allowed(&args("run --agent-key anthropic")).is_ok());
        assert!(
            agent_key_allowed(&args(
                "run --release --agent-key deepseek --agent-origin https://h"
            ))
            .is_ok()
        );
        assert!(agent_key_allowed(&args("run --selftest")).is_ok());
        assert!(agent_key_allowed(&args("test")).is_ok());
        for bad in [
            "run --selftest --agent-key anthropic",
            "run --agent-key anthropic --selftest",
            "run --agent-origin https://h --selftest",
            "test --agent-key anthropic",
            "e2e --agent-key anthropic",
            "fstest --agent-key anthropic",
            "build --agent-key anthropic",
            "screenshot x.png --agent-key anthropic",
        ] {
            assert!(agent_key_allowed(&args(bad)).is_err(), "{bad}");
        }
    }
}
