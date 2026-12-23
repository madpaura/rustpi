//! Raspberry Pi 3 support: the generated device tree for `-M raspi3b`, the QEMU boot arguments
//! and the SD card boot partition (`cargo xtask rpi3-sd`).
//!
//! The device tree is laid out like the firmware's `bcm2710-rpi-3-b.dtb` (same node names,
//! compatibles, interrupt wiring), so the kernel takes the same code paths as on the board.

/// Kernel command line every Pi boot gets (before the user's): the dark theme as the
/// desktop's default (`deftheme=`, below the saved preferences), the RustPi wallpaper and boot
/// animation, and the data volume on the USB stick: the data partition of a stick holding the
/// card image, else a whole stick (`data=sda2,sda`: init waits for it, since it mounts after
/// init starts and holds the network, SSH and desktop settings).
pub const DEFAULT_CMDLINE: &str = "deftheme=dark wallpaper=rustpi bootanim data=sda2,sda bt=on";
use std::path::{Path, PathBuf};

use vibe_fdt::tree::{Tree, TreeNode, cells, reg};

/// RAM `-M raspi3b` insists on.
pub const MEM_MB: u32 = 1024;
/// CPUs `-M raspi3b` insists on.
pub const CPUS: u32 = 4;
/// Where the spin tables sit (0xd8, 0xe0, 0xe8, 0xf0 for CPUs 0..3).
pub const SPIN_BASE: u64 = 0xd8;

const PH_LOCAL_INTC: u32 = 1;
const PH_INTC: u32 = 2;

/// A string-list property value: strings, each NUL-terminated.
fn strs(list: &[&str]) -> Vec<u8> {
    list.iter()
        .flat_map(|s| s.bytes().chain(std::iter::once(0)))
        .collect()
}

/// A child of `/soc` with `compatible` and `reg` (1 address cell, 1 size cell).
fn dev<'a>(
    parent: &'a mut TreeNode,
    name: &str,
    compat: &[&str],
    regs: &[(u64, u64)],
) -> &'a mut TreeNode {
    let n = parent.child_or_insert(name);
    n.set_prop("compatible", &strs(compat));
    n.set_prop("reg", &reg(1, 1, regs));
    n
}

/// The Pi 3 Model B device tree.
pub fn tree() -> Tree {
    let mut t = Tree::new();
    // The spin tables and QEMU's SMP boot stub live in the first page.
    t.reservations.push((0, 0x1000));
    let root = &mut t.root;
    root.set_prop(
        "compatible",
        &strs(&["raspberrypi,3-model-b", "brcm,bcm2837"]),
    );
    root.set_str("model", "Raspberry Pi 3 Model B");
    root.set_u32("#address-cells", 1);
    root.set_u32("#size-cells", 1);
    root.set_u32("interrupt-parent", PH_INTC);

    root.child_or_insert("aliases")
        .set_str("serial0", "/soc/serial@7e201000");
    root.child_or_insert("chosen")
        .set_str("stdout-path", "serial0:115200n8");

    let mem = root.child_or_insert("memory@0");
    mem.set_str("device_type", "memory");
    mem.set_prop("reg", &reg(1, 1, &[(0, 0x3c00_0000)]));

    let cpus = root.child_or_insert("cpus");
    cpus.set_u32("#address-cells", 1);
    cpus.set_u32("#size-cells", 0);
    for i in 0..CPUS {
        let c = cpus.child_or_insert(&format!("cpu@{i}"));
        c.set_str("device_type", "cpu");
        c.set_str("compatible", "arm,cortex-a53");
        c.set_u32("reg", i);
        c.set_str("enable-method", "spin-table");
        c.set_u64("cpu-release-addr", SPIN_BASE + 8 * u64::from(i));
    }

    // "armv7-timer" is what the real bcm2837 device tree says.
    let timer = root.child_or_insert("timer");
    timer.set_str("compatible", "arm,armv7-timer");
    timer.set_u32("interrupt-parent", PH_LOCAL_INTC);
    timer.set_prop("interrupts", &cells(&[0, 4, 1, 4, 3, 4, 2, 4]));
    timer.set_prop("always-on", &[]);

    let soc = root.child_or_insert("soc");
    soc.set_str("compatible", "simple-bus");
    soc.set_u32("#address-cells", 1);
    soc.set_u32("#size-cells", 1);
    soc.set_prop(
        "ranges",
        &cells(&[
            0x7e00_0000,
            0x3f00_0000,
            0x0100_0000,
            0x4000_0000,
            0x4000_0000,
            0x1000,
        ]),
    );
    soc.set_prop("dma-ranges", &cells(&[0xc000_0000, 0, 0x3f00_0000]));

    let l = dev(
        soc,
        "local_intc@40000000",
        &["brcm,bcm2836-l1-intc"],
        &[(0x4000_0000, 0x100)],
    );
    l.set_prop("interrupt-controller", &[]);
    l.set_u32("#interrupt-cells", 2);
    l.set_u32("interrupt-parent", PH_LOCAL_INTC);
    l.set_u32("phandle", PH_LOCAL_INTC);

    let i = dev(
        soc,
        "interrupt-controller@7e00b200",
        &["brcm,bcm2836-armctrl-ic"],
        &[(0x7e00_b200, 0x200)],
    );
    i.set_prop("interrupt-controller", &[]);
    i.set_u32("#interrupt-cells", 2);
    i.set_u32("interrupt-parent", PH_LOCAL_INTC);
    i.set_prop("interrupts", &cells(&[8, 4]));
    i.set_u32("phandle", PH_INTC);

    let s = dev(
        soc,
        "serial@7e201000",
        &["arm,pl011", "arm,primecell"],
        &[(0x7e20_1000, 0x200)],
    );
    s.set_prop("interrupts", &cells(&[2, 25]));
    s.set_str("status", "okay");

    let r = dev(
        soc,
        "rng@7e104000",
        &["brcm,bcm2835-rng"],
        &[(0x7e10_4000, 0x10)],
    );
    r.set_prop("interrupts", &cells(&[2, 29]));

    let m = dev(
        soc,
        "mailbox@7e00b880",
        &["brcm,bcm2835-mbox"],
        &[(0x7e00_b880, 0x40)],
    );
    m.set_prop("interrupts", &cells(&[0, 1]));
    m.set_prop("#mbox-cells", &cells(&[0]));

    // The DWC2 USB controller (GPU interrupt 9). The firmware's own tree says
    // "brcm,bcm2708-usb" with a second reg for its FIQ; the kernel accepts both.
    let u = dev(
        soc,
        "usb@7e980000",
        &["brcm,bcm2835-usb"],
        &[(0x7e98_0000, 0x10000)],
    );
    u.set_prop("interrupts", &cells(&[1, 9]));
    u.set_prop("#address-cells", &cells(&[1]));
    u.set_prop("#size-cells", &cells(&[0]));

    let g = dev(
        soc,
        "gpio@7e200000",
        &["brcm,bcm2835-gpio"],
        &[(0x7e20_0000, 0xb4)],
    );
    g.set_prop("gpio-controller", &[]);
    g.set_prop("#gpio-cells", &cells(&[2]));

    // The Arasan SDHCI (GPU interrupt 62): on the board, the WiFi chip's controller. QEMU has
    // no SDIO device behind it, so the driver finds nothing there.
    let mmc = dev(
        soc,
        "mmc@7e300000",
        &["brcm,bcm2835-sdhci"],
        &[(0x7e30_0000, 0x100)],
    );
    mmc.set_prop("interrupts", &cells(&[2, 30]));

    // The card slot: SDHOST (GPU interrupt 56).
    let sd = dev(
        soc,
        "mmc@7e202000",
        &["brcm,bcm2835-sdhost"],
        &[(0x7e20_2000, 0x100)],
    );
    sd.set_prop("interrupts", &cells(&[2, 24]));

    let w = dev(
        soc,
        "watchdog@7e100000",
        &["brcm,bcm2835-pm", "brcm,bcm2835-pm-wdt"],
        &[(0x7e10_0000, 0x114), (0x7e00_a000, 0x24)],
    );
    w.set_prop("reg-names", &strs(&["pm", "asb"]));
    t
}

/// Writes `rpi3.dtb` into `dir` (the profile directory, `target/vibeos/<profile>`).
pub fn write_dtb(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let p = dir.join("rpi3.dtb");
    std::fs::write(&p, tree().to_blob()).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// GPU memory: 128 MiB (the default 64 holds one 1080p and one 720p hardware decoder; a decoder
/// the firmware has no memory for blocks its media service until a reboot). The ARM side keeps
/// the rest of the 1 GiB. `avoid_warnings`: as on the Pi 4 (`rpi4::CONFIG_TXT_CARD`).
pub const CONFIG_TXT: &str = "\
arm_64bit=1
kernel=kernel8.img
kernel_address=0x200000
initramfs system.img followkernel
enable_uart=1
dtoverlay=disable-bt
gpu_mem=128
disable_splash=1
avoid_warnings=1
";

/// `config.txt` for a card shared with Raspberry Pi OS (`rpi3-sd --alongside`): vibeOS's files
/// carry a `vibeos-` prefix (nothing of Raspberry Pi OS is replaced) and its command line is a
/// file of its own (`cmdline=`). JTAG stays enabled (`rpi3-jtag log` reads a running card boot).
pub const CONFIG_TXT_ALONGSIDE: &str = "\
arm_64bit=1
enable_jtag_gpio=1
kernel=vibeos-kernel8.img
kernel_address=0x200000
initramfs vibeos-system.img followkernel
cmdline=cmdline-vibeos.txt
enable_uart=1
dtoverlay=disable-bt
gpu_mem=128
";

/// Switches a shared card's boot partition between vibeOS, the JTAG stub and Raspberry Pi OS,
/// from any computer the card is mounted on.
pub const CARD_SCRIPT: &str = r#"#!/bin/sh
# Raspberry Pi 3 card shared by Raspberry Pi OS and vibeOS (RustPi): picks what the next boot
# starts by copying one saved config.txt over config.txt on the card's boot partition.
#
#   ./vibeos-card.sh BOOTDIR install   copy the vibeOS files (vibeos-*, config-vibeos.txt,
#                                      cmdline-vibeos.txt) next to this script onto the card;
#                                      backs up config.txt as config-rpios.txt if not yet done
#   ./vibeos-card.sh BOOTDIR vibeos    next boot: vibeOS from the card
#   ./vibeos-card.sh BOOTDIR jtag      next boot: the JTAG stub (cargo xtask rpi3-jtag boot)
#   ./vibeos-card.sh BOOTDIR rpios     next boot: Raspberry Pi OS
#   ./vibeos-card.sh BOOTDIR status
#
# BOOTDIR is where the card's FAT boot partition is mounted (e.g. /media/$USER/bootfs).
# Nothing is ever deleted.
set -eu
B=${1:?boot partition directory}
D=$(cd "$(dirname "$0")" && pwd)
[ -f "$B/start.elf" ] || { echo "$B does not look like a Pi boot partition (no start.elf)" >&2; exit 1; }
use() {
    [ -f "$B/$1" ] || { echo "missing $B/$1" >&2; exit 1; }
    cp "$B/$1" "$B/config.txt"
    sync
    echo "next boot: $2"
}
case "${2:-}" in
install)
    [ -e "$B/config-rpios.txt" ] || cp -p "$B/config.txt" "$B/config-rpios.txt"
    [ -e "$B/cmdline-rpios.txt" ] || cp -p "$B/cmdline.txt" "$B/cmdline-rpios.txt"
    cp "$D/vibeos-kernel8.img" "$D/vibeos-system.img" "$D/config-vibeos.txt" "$D/cmdline-vibeos.txt" "$B/"
    sync
    echo "installed (boot unchanged)"
    ;;
vibeos) use config-vibeos.txt "vibeOS (RustPi) from the card" ;;
jtag) use config-vibeos-jtag.txt "the vibeOS JTAG stub" ;;
rpios)
    cp "$B/cmdline-rpios.txt" "$B/cmdline.txt"
    use config-rpios.txt "Raspberry Pi OS"
    ;;
status)
    for f in config-vibeos.txt config-vibeos-jtag.txt config-rpios.txt; do
        cmp -s "$B/config.txt" "$B/$f" 2>/dev/null && echo "next boot: $f"
    done
    ls -l "$B"/vibeos-* "$B"/config*.txt "$B"/cmdline*.txt 2>/dev/null || true
    ;;
*) sed -n '2,16p' "$0"; exit 1 ;;
esac
"#;

/// The files of a shared card (`rpi3-sd --alongside`): vibeOS next to Raspberry Pi OS.
pub fn write_alongside(
    out: &Path,
    kernel: &Path,
    system: &Path,
    cmdline: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let cp = |from: &Path, name: &str| {
        std::fs::copy(from, out.join(name))
            .map(|_| ())
            .map_err(|e| format!("{} -> {name}: {e}", from.display()))
    };
    let w =
        |name: &str, s: &str| std::fs::write(out.join(name), s).map_err(|e| format!("{name}: {e}"));
    cp(kernel, "vibeos-kernel8.img")?;
    cp(system, "vibeos-system.img")?;
    w("config-vibeos.txt", CONFIG_TXT_ALONGSIDE)?;
    w("cmdline-vibeos.txt", &format!("{cmdline}\n"))?;
    w("vibeos-card.sh", CARD_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            out.join("vibeos-card.sh"),
            std::fs::Permissions::from_mode(0o755),
        );
    }
    Ok(())
}

/// Where the firmware loads `jtagstub.img` (`kernel_address`), and the stub's layout there.
pub const STUB_ADDR: u64 = 0x80000;
/// The stub stores the device tree address the firmware gave it (`x0`) here.
pub const STUB_DTB_SLOT: u64 = STUB_ADDR + 0x18;
/// `VIBESTUB`, so the JTAG side knows the parked core is in our stub.
pub const STUB_MAGIC_ADDR: u64 = STUB_ADDR + 0x20;
pub const STUB_MAGIC: &[u8; 8] = b"VIBESTUB";
/// The stub's wait loop (`wfe; b .-4`): a halted core 0 is parked when its PC is in here.
pub const STUB_LOOP: core::ops::Range<u64> = STUB_ADDR + 0xc..STUB_ADDR + 0x14;

/// The JTAG parking stub: the firmware enters it on core 0 (EL2, MMU off, `x0` = device tree);
/// it records `x0` and waits in `wfe` for the debugger to load a kernel and point the PC at
/// it. Cores 1-3 stay in the firmware's spin table, where the kernel releases them as usual.
/// Hand-encoded (verified with llvm-objdump): a dozen bytes do not justify an assembler step.
pub fn jtag_stub() -> Vec<u8> {
    let words: [u32; 6] = [
        0x1000_00c1, // adr x1, slot (+0x18)
        0xf900_0020, // str x0, [x1]
        0xd503_3f9f, // dsb sy
        0xd503_205f, // 1: wfe
        0x17ff_ffff, // b 1b
        0xd503_201f, // nop
    ];
    let mut v: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    v.extend_from_slice(&[0; 8]); // slot: the device tree address
    v.extend_from_slice(STUB_MAGIC);
    v
}

/// `config.txt` of the JTAG boot card: the firmware enables the JTAG pins, loads the device
/// tree and `system.img`, and parks core 0 in the stub; `cargo xtask rpi3-jtag boot` does the
/// rest. The system image follows the stub at ~0x81000, so kernels load at [`JTAG_KERNEL_ADDR`].
pub const CONFIG_TXT_JTAG: &str = "\
arm_64bit=1
enable_jtag_gpio=1
kernel=jtagstub.img
kernel_address=0x80000
initramfs system.img followkernel
enable_uart=1
dtoverlay=disable-bt
gpu_mem=128
";

/// Where `rpi3-jtag boot` loads the kernel: 2 MiB aligned (the kernel needs it), past the
/// system image the firmware put after the stub.
pub const JTAG_KERNEL_ADDR: u64 = 0x0200_0000;

/// Size of the QEMU SD card image (QEMU wants a power of two).
pub const CARD_BYTES: u64 = 128 << 20;
/// First sector of the card's FAT boot partition, and its size in sectors (48 MiB: FAT32 needs 65525 clusters).
const CARD_BOOT: (u32, u32) = (2048, 98304);

/// Creates the QEMU card image at `path` unless it exists: an MBR like a Raspberry Pi card's —
/// partition 1 a FAT32 boot partition, partition 2 the vibeOS data area (type 0xDA, blank: the
/// kernel formats it at first boot). It persists across runs like the virt data disk.
pub fn card_image(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    let mut fat = crate::fat::Builder::new(CARD_BOOT.1 as u64 * 512, CARD_BOOT.0, "VIBEBOOT");
    fat.add("README.TXT", b"vibeOS test card (QEMU raspi3b)\n".to_vec())?;
    let (vol, _) = fat.build()?;
    let mut img = vec![0u8; CARD_BYTES as usize];
    let data_start = CARD_BOOT.0 + CARD_BOOT.1;
    let data_len = (CARD_BYTES / 512) as u32 - data_start;
    let mut entry = |i: usize, ty: u8, start: u32, len: u32| {
        let e = 446 + 16 * i;
        img[e + 4] = ty;
        img[e + 8..e + 12].copy_from_slice(&start.to_le_bytes());
        img[e + 12..e + 16].copy_from_slice(&len.to_le_bytes());
    };
    entry(0, 0x0c, CARD_BOOT.0, CARD_BOOT.1);
    entry(1, 0xda, data_start, data_len);
    img[510] = 0x55;
    img[511] = 0xaa;
    let off = CARD_BOOT.0 as usize * 512;
    img[off..off + vol.len()].copy_from_slice(&vol);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::fs::write(path, img).map_err(|e| format!("{}: {e}", path.display()))?;
    eprintln!("xtask: created the SD card image {}", path.display());
    Ok(())
}

/// Firmware files copied from `--firmware` (relative paths).
pub const FIRMWARE: [&str; 5] = [
    "bootcode.bin",
    "start.elf",
    "fixup.dat",
    "bcm2710-rpi-3-b.dtb",
    "overlays/disable-bt.dtbo",
];

/// Writes the boot partition contents into `out`.
pub fn write_sd(
    out: &Path,
    kernel: &Path,
    system: &Path,
    cmdline: &str,
    firmware: Option<&Path>,
    jtag: bool,
) -> Result<(), String> {
    if let Some(fw) = firmware {
        let missing: Vec<&str> = FIRMWARE
            .iter()
            .copied()
            .filter(|f| !fw.join(f).is_file())
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "--firmware {}: missing {}",
                fw.display(),
                missing.join(", ")
            ));
        }
    }
    let cp = |from: &Path, to: &Path| {
        std::fs::copy(from, to)
            .map(|_| ())
            .map_err(|e| format!("{} -> {}: {e}", from.display(), to.display()))
    };
    std::fs::create_dir_all(out.join("overlays")).map_err(|e| format!("{}: {e}", out.display()))?;
    cp(system, &out.join("system.img"))?;
    let w =
        |name: &str, s: &str| std::fs::write(out.join(name), s).map_err(|e| format!("{name}: {e}"));
    if jtag {
        std::fs::write(out.join("jtagstub.img"), jtag_stub())
            .map_err(|e| format!("jtagstub.img: {e}"))?;
        w("config.txt", CONFIG_TXT_JTAG)?;
    } else {
        cp(kernel, &out.join("kernel8.img"))?;
        w("config.txt", CONFIG_TXT)?;
    }
    w("cmdline.txt", &format!("{cmdline}\n"))?;
    if let Some(fw) = firmware {
        for f in FIRMWARE {
            cp(&fw.join(f), &out.join(f))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_fdt::Fdt;

    #[test]
    fn jtag_stub_layout() {
        let s = jtag_stub();
        assert_eq!(s.len(), 0x28);
        // adr x1, +0x18 lands on the slot; the magic follows it.
        assert_eq!(&s[..4], &0x1000_00c1u32.to_le_bytes());
        assert_eq!(STUB_DTB_SLOT - STUB_ADDR, 0x18);
        assert_eq!(&s[(STUB_MAGIC_ADDR - STUB_ADDR) as usize..], STUB_MAGIC);
        assert_eq!(&s[0x0c..0x10], &0xd503_205fu32.to_le_bytes()); // wfe at the loop start
        assert!(JTAG_KERNEL_ADDR.is_multiple_of(2 << 20));
        assert!(CONFIG_TXT_JTAG.contains("enable_jtag_gpio=1"));
    }

    #[test]
    fn dtb_round_trips() {
        let blob = tree().to_blob();
        let f = Fdt::new(&blob).unwrap();
        assert_eq!(f.mem_reservations().collect::<Vec<_>>(), [(0, 0x1000)]);
        let root = f.root().unwrap();
        assert!(root.is_compatible("brcm,bcm2837"));
        assert_eq!(root.prop_str("model"), Some("Raspberry Pi 3 Model B"));
        assert_eq!(f.alias("serial0"), Some("/soc/serial@7e201000"));
        assert_eq!(
            f.chosen().unwrap().prop_str("stdout-path"),
            Some("serial0:115200n8")
        );
        assert_eq!(f.memory_regions().collect::<Vec<_>>(), [(0, 0x3c00_0000)]);
        assert!(f.find_path("/memory").is_some());
    }

    #[test]
    fn cpus_and_timer() {
        let blob = tree().to_blob();
        let f = Fdt::new(&blob).unwrap();
        let cpus = f.find_compatible("arm,cortex-a53").collect::<Vec<_>>();
        assert_eq!(cpus.len(), 4);
        for (i, c) in cpus.iter().enumerate() {
            assert_eq!(c.prop_u32("reg"), Some(i as u32));
            assert_eq!(c.prop_str("enable-method"), Some("spin-table"));
            assert_eq!(c.prop_u64("cpu-release-addr"), Some(0xd8 + 8 * i as u64));
        }
        let t = f.find_compatible("arm,armv7-timer").next().unwrap();
        assert!(t.prop("always-on").is_some());
        assert_eq!(t.prop("interrupts").map(<[u8]>::len), Some(32));
    }

    #[test]
    fn soc_devices() {
        let blob = tree().to_blob();
        let f = Fdt::new(&blob).unwrap();
        let uart = f.find_compatible("arm,pl011").next().unwrap();
        assert_eq!(uart.reg().collect::<Vec<_>>(), [(0x7e20_1000, 0x200)]);
        assert_eq!(uart.prop_str("status"), Some("okay"));
        let ic = f.find_compatible("brcm,bcm2836-armctrl-ic").next().unwrap();
        let l1 = f.find_compatible("brcm,bcm2836-l1-intc").next().unwrap();
        assert_eq!(ic.phandle(), Some(PH_INTC));
        assert_eq!(l1.phandle(), Some(PH_LOCAL_INTC));
        assert_eq!(
            f.root().unwrap().prop_u32("interrupt-parent"),
            Some(PH_INTC)
        );
        let wd = f.find_compatible("brcm,bcm2835-pm-wdt").next().unwrap();
        assert_eq!(
            wd.reg().collect::<Vec<_>>(),
            [(0x7e10_0000, 0x114), (0x7e00_a000, 0x24)]
        );
        assert!(f.find_compatible("brcm,bcm2835-rng").next().is_some());
        let soc = f.find_path("/soc").unwrap();
        assert_eq!(soc.prop("ranges").map(<[u8]>::len), Some(24));
        assert_eq!(soc.prop("dma-ranges").map(<[u8]>::len), Some(12));
    }

    /// The kernel's `dtb::dma_address` reads the parent bus's `dma-ranges` and, without one, takes
    /// bus address = physical address. Both Pi trees (the one this file generates for QEMU and the
    /// firmware's) must therefore describe the VideoCore's 0xc000_0000 alias on `/soc`, the bus
    /// of every node the kernel asks for a DMA address; and the nodes the kernel probes with a
    /// `status` check must be available in them.
    #[test]
    fn pi_trees_dma_ranges_and_status() {
        let firmware = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../firmware/rpi/boot/bcm2710-rpi-3-b.dtb"),
        )
        .expect("firmware/rpi/boot/bcm2710-rpi-3-b.dtb");
        let generated = tree().to_blob();
        // The callers of dtb::dma_address: mailbox, USB, VCHIQ, HVS.
        let dma = [
            "brcm,bcm2835-mbox",
            "brcm,bcm2835-usb",
            "brcm,bcm2708-usb",
            "brcm,bcm2835-vchiq",
            "brcm,bcm2835-hvs",
        ];
        // Probed with Fdt::find_available (I2C, SPI, PWM, HVS are deliberately not: the
        // firmware's tree has them "disabled").
        let gated = [
            "brcm,bcm2836-l1-intc",
            "brcm,bcm2836-armctrl-ic",
            "arm,armv7-timer",
            "brcm,bcm2835-mbox",
            "brcm,bcm2835-gpio",
            "brcm,bcm2835-rng",
            "brcm,bcm2835-pm-wdt",
            "brcm,bcm2835-sdhost",
            "arm,pl011",
        ];
        for (name, blob, need) in [
            (
                "firmware",
                &firmware[..],
                &["brcm,bcm2835-vchiq", "brcm,bcm2835-mmc"][..],
            ),
            ("generated", &generated[..], &["brcm,bcm2835-sdhci"][..]),
        ] {
            let f = Fdt::new(blob).unwrap();
            let mut seen = 0;
            for c in dma {
                for n in f.find_compatible(c) {
                    let bus = f.parent_of(&n).unwrap();
                    assert_eq!(bus.name(), "soc", "{name}: {c}");
                    let r = bus.prop("dma-ranges").expect("dma-ranges on /soc");
                    // <child parent size>, 1 cell each: the first maps RAM at 0 to 0xc000_0000.
                    let cell =
                        |i: usize| u32::from_be_bytes(r[4 * i..4 * i + 4].try_into().unwrap());
                    assert_eq!((cell(0), cell(1)), (0xc000_0000, 0), "{name}");
                    assert!(
                        cell(2) >= 0x3c00_0000,
                        "{name}: dma-ranges size {:#x}",
                        cell(2)
                    );
                    seen += 1;
                }
            }
            assert!(seen >= 2, "{name}: {seen} DMA masters");
            for c in gated.iter().chain(need) {
                assert!(
                    f.find_available(c).next().is_some(),
                    "{name}: no available {c}"
                );
            }
            // The DWC2 host driver's choice: available, not a device-only port.
            let usb = ["brcm,bcm2835-usb", "brcm,bcm2708-usb"]
                .iter()
                .find_map(|c| f.find_available(c).next())
                .unwrap_or_else(|| panic!("{name}: no USB controller"));
            assert_ne!(usb.prop_str("dr_mode"), Some("peripheral"), "{name}");
        }
    }

    #[test]
    fn sd_layout_and_missing_firmware() {
        let base = std::env::temp_dir().join(format!("vibe-rpi3-sd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (k, s) = (base.join("k"), base.join("s"));
        std::fs::write(&k, b"kernel").unwrap();
        std::fs::write(&s, b"system").unwrap();
        let fw = base.join("fw");
        std::fs::create_dir_all(fw.join("overlays")).unwrap();
        let out = base.join("out");
        let err = write_sd(&out, &k, &s, "net=off", Some(&fw), false).unwrap_err();
        assert!(
            err.contains("start.elf") && err.contains("disable-bt.dtbo"),
            "{err}"
        );
        for f in FIRMWARE {
            std::fs::write(fw.join(f), b"x").unwrap();
        }
        write_sd(&out, &k, &s, "net=off", Some(&fw), false).unwrap();
        assert_eq!(std::fs::read(out.join("kernel8.img")).unwrap(), b"kernel");
        assert_eq!(
            std::fs::read_to_string(out.join("cmdline.txt")).unwrap(),
            "net=off\n"
        );
        assert!(
            std::fs::read_to_string(out.join("config.txt"))
                .unwrap()
                .contains("kernel_address=0x200000")
        );
        assert!(out.join("overlays/disable-bt.dtbo").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }
}
