//! The Raspberry Pi 4 Model B (BCM2711): QEMU `raspi4b` (`--board rpi4`). The port's plan and
//! the board's facts: `docs/rpi4-port.md`.
//!
//! Unlike `rpi3.rs`, which writes a small tree of its own for `raspi3b`, the Pi 4 boots with the
//! real device tree from `firmware/rpi/boot` (QEMU adds the memory, initrd and command line, and
//! disables the nodes it has no model for), changed only the way the card's
//! `dtoverlay=disable-bt` changes it on the board: the PL011 becomes `serial0`, the console.

use std::path::{Path, PathBuf};

use vibe_fdt::tree::Tree;

/// QEMU `raspi4b`'s CPUs (fixed by the machine).
pub const CPUS: u32 = 4;
/// RAM given to `raspi4b` (it models the 1, 2, 4 and 8 GiB boards; 2 GiB is the smallest with
/// RAM above the 1 GiB hole).
pub const MEM_MB: u32 = 2048;

/// The PL011 and the mini UART, by path under `/soc`.
const PL011: &str = "/soc/serial@7e201000";
const MINI_UART: &str = "/soc/serial@7e215040";

/// The firmware's tree with the console on the PL011.
pub fn tree() -> Result<Tree, String> {
    let p = root().join("firmware/rpi/boot/bcm2711-rpi-4-b.dtb");
    let blob = std::fs::read(&p)
        .map_err(|e| format!("{}: {e} (firmware/rpi: see its README.md)", p.display()))?;
    let mut t = Tree::from_blob(&blob).map_err(|e| format!("{}: {e:?}", p.display()))?;
    let aliases = t
        .root
        .child_mut("aliases")
        .ok_or("bcm2711-rpi-4-b.dtb: no /aliases")?;
    aliases.set_str("serial0", PL011);
    aliases.set_str("serial1", MINI_UART);
    Ok(t)
}

/// Writes `rpi4.dtb` into `dir` (the profile directory, `target/vibeos/<profile>`).
pub fn write_dtb(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let p = dir.join("rpi4.dtb");
    std::fs::write(&p, tree()?.to_blob()).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// Where the firmware puts the JTAG stub: a 64-bit image with this header goes 2 MiB aligned
/// (`kernel_address=0x80000` was ignored on the bench board), the address the config also names.
pub const STUB_ADDR: u64 = 0x20_0000;
/// The stub's parking code, after its 64-byte arm64 Image header.
const STUB_CODE: u64 = STUB_ADDR + 0x40;
/// The stub stores the device tree address the firmware gave it (`x0`) here.
pub const STUB_DTB_SLOT: u64 = STUB_CODE + 0x18;
/// `VIBESTUB`, so the JTAG side knows the parked core is in our stub.
pub const STUB_MAGIC_ADDR: u64 = STUB_CODE + 0x20;
/// The stub's wait loop (`wfe; b .-4`).
pub const STUB_LOOP: core::ops::Range<u64> = STUB_CODE + 0xc..STUB_CODE + 0x14;

/// Size of the Pi 4's stub file, which its header declares as the image size.
const STUB_SIZE: usize = 0x1_0000;

/// The Pi 4's JTAG parking stub: the Pi 3's (`rpi3::jtag_stub`) behind an arm64 Image header
/// like the kernel's (`text_offset` 0, flags 0xa: little-endian, 4 KiB pages, anywhere), padded
/// to the image size the header declares. Raspberry Pi OS's Pi 4 firmware started the bare
/// stub (no header), and then one with a minimal header (image size 4 KiB in a 104-byte file),
/// in 32-bit mode despite `arm_64bit=1`: a 32-bit armstub at 0, core 0 in AArch32 Hyp mode.
pub fn jtag_stub() -> Vec<u8> {
    let mut v = Vec::with_capacity(STUB_SIZE);
    v.extend_from_slice(&0x1400_0010u32.to_le_bytes()); // b +0x40 (past the header)
    v.extend_from_slice(&0xd503_201fu32.to_le_bytes()); // nop
    v.extend_from_slice(&0u64.to_le_bytes()); // text_offset
    v.extend_from_slice(&(STUB_SIZE as u64).to_le_bytes()); // image_size
    v.extend_from_slice(&0xau64.to_le_bytes()); // flags
    v.extend_from_slice(&[0; 24]); // res2..res4
    v.extend_from_slice(b"ARM\x64");
    v.extend_from_slice(&[0; 4]); // res5
    v.extend_from_slice(&crate::rpi3::jtag_stub());
    v.resize(STUB_SIZE, 0);
    v
}

/// `config.txt` of the JTAG stub on a card shared with Raspberry Pi OS (`rpi4-jtag card`): the
/// firmware enables the JTAG pins, loads the device tree and the system image, and parks core 0
/// in the stub; `cargo xtask rpi4-jtag boot` does the rest.
pub const CONFIG_TXT_JTAG_ALONGSIDE: &str = "\
# vibeOS (RustPi) JTAG stub on a Raspberry Pi 4 card shared with Raspberry Pi OS: the firmware
# enables the JTAG pins, loads the device tree and the system image and parks core 0 in the stub;
# cargo xtask rpi4-jtag boot does the rest. Back to Raspberry Pi OS: vibeos-card.sh BOOTDIR rpios.
# The GPU firmware and device tree are vibeOS's own (firmware/rpi, pinned), not Raspberry Pi OS's.
start_file=vibeos-start4.elf
fixup_file=vibeos-fixup4.dat
device_tree=vibeos-bcm2711-rpi-4-b.dtb
arm_64bit=1
enable_jtag_gpio=1
kernel=vibeos-jtagstub.img
kernel_address=0x200000
initramfs vibeos-system.img followkernel
cmdline=cmdline-vibeos.txt
enable_uart=1
dtoverlay=disable-bt
gpu_mem=256
";

/// Writes the JTAG stub's files for a card shared with Raspberry Pi OS into `out` (its mounted
/// boot partition, or a directory to copy from): the stub, its `config.txt` as
/// `config-vibeos-jtag.txt`, the command line, `system.img` and `vibeos-card.sh`, which switches
/// the card between them and Raspberry Pi OS. Nothing of Raspberry Pi OS is overwritten.
pub fn write_jtag_card(out: &Path, system: &Path, cmdline: &str) -> Result<(), String> {
    let w = |name: &str, data: &[u8]| {
        std::fs::write(out.join(name), data).map_err(|e| format!("{}: {e}", out.join(name).display()))
    };
    w("vibeos-jtagstub.img", &jtag_stub())?;
    w("config-vibeos-jtag.txt", CONFIG_TXT_JTAG_ALONGSIDE.as_bytes())?;
    w("cmdline-vibeos.txt", format!("{cmdline}\n").as_bytes())?;
    std::fs::copy(system, out.join("vibeos-system.img"))
        .map_err(|e| format!("{} -> vibeos-system.img: {e}", system.display()))?;
    let fw = root().join("firmware/rpi/boot");
    for f in ["start4.elf", "fixup4.dat", "bcm2711-rpi-4-b.dtb"] {
        std::fs::copy(fw.join(f), out.join(format!("vibeos-{f}")))
            .map_err(|e| format!("{} -> vibeos-{f}: {e}", fw.join(f).display()))?;
    }
    let script = crate::rpi3::CARD_SCRIPT
        .replace("Raspberry Pi 3 card", "Raspberry Pi card")
        .replace("cargo xtask rpi3-jtag boot", "cargo xtask rpi3-jtag/rpi4-jtag boot");
    w("vibeos-card.sh", script.as_bytes())?;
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

/// `config.txt` of the Pi 4 card (`rpi4-image`): the kernel 64-bit with the system image behind
/// it, the PL011 on GPIO 14/15 as the console (`disable-bt`). 256 MiB for the VideoCore (the
/// Pi 3's 128 leave room for three 1080p decoders at about 35 MiB each; every Pi 4 has 1 GiB
/// or more, and the kernel's device memory still has most of the first GiB).
/// `hdmi_enable_4kp60`: the first HDMI port may run 3840x2160 at 60 Hz (a 594 MHz pixel clock;
/// the firmware raises the core clock for it); without it 4K is offered at 30 Hz only.
/// `max_framebuffers=2`: the firmware drives a monitor on the second HDMI port too (the kernel's
/// second screen, `bcm2835_hvs::register_second`).
/// `avoid_warnings`: the firmware draws no warning icons (too hot, supply too weak). It puts them
/// into the display list the kernel writes too, and the picture flickers; the panel's lightning
/// bolt and `hwinfo` tell the same. The firmware still slows a hot chip down.
pub const CONFIG_TXT_CARD: &str = "\
arm_64bit=1
kernel=kernel8.img
initramfs system.img followkernel
enable_uart=1
dtoverlay=disable-bt
gpu_mem=256
disable_splash=1
avoid_warnings=1
hdmi_enable_4kp60=1
max_framebuffers=2
";

/// The Pi 4 card's command line: the Pi 3's (`/data` on the card or a stick, Bluetooth on).
pub fn card_cmdline() -> String {
    crate::rpi3card::CMDLINE.to_string()
}

const CARD_README: &str = "\
RustPi - an OS for the Raspberry Pi, written in Rust: this card is for the Raspberry Pi 4
Model B (experimental: docs/rpi4-port.md). https://github.com/madpaura/rustpi

This is the card's boot partition. cmdline.txt holds the kernel's options:
  data=mmc0p2,sda2  /data on this card's second partition, or a USB stick's when the board
                booted from the stick
  bt=on         Bluetooth keyboards and mice (bt=off to leave it off and keep the PL011 as
                the serial console on GPIO 14/15)
The firmware files (start4.elf, fixup4.dat, *.dtb, overlays/) are Raspberry Pi's, under
LICENCE.broadcom. The Pi 4's bootloader lives in the board's EEPROM.
";

/// The Pi 4 card image: a FAT32 boot partition with the firmware, `config.txt`, the command
/// line, the kernel and the system image, then a blank vibeOS data partition (as the Pi 3's,
/// `rpi3card::card`). `jtag` keeps the JTAG pins on.
pub fn card_image(
    kernel: &[u8],
    system: &[u8],
    cmdline: &str,
    boot_firmware: &Path,
    jtag: bool,
) -> Result<Vec<u8>, String> {
    use crate::rpi3card::{BOOT_MIB, BOOT_START, card};
    let mut fat = crate::fat::Builder::new((BOOT_MIB as u64) << 20, BOOT_START, "RUSTPI");
    for f in NETBOOT_FILES {
        let p = boot_firmware.join(f);
        let d = std::fs::read(&p).map_err(|e| {
            format!("{}: {e} (the Pi's firmware is committed under firmware/rpi: see its README.md)", p.display())
        })?;
        fat.add(f, d)?;
    }
    let config = if jtag {
        CONFIG_TXT_CARD.replace("arm_64bit=1\n", "arm_64bit=1\nenable_jtag_gpio=1\n")
    } else {
        String::from(CONFIG_TXT_CARD)
    };
    fat.add("config.txt", config.into_bytes())?;
    fat.add("cmdline.txt", format!("{cmdline}\n").into_bytes())?;
    fat.add("kernel8.img", kernel.to_vec())?;
    fat.add("system.img", system.to_vec())?;
    fat.add("README.txt", CARD_README.as_bytes().to_vec())?;
    card(fat, b"RPi4")
}

/// `config.txt` for booting the Pi 4 from the network (`rpi4-netboot`). JTAG stays enabled so
/// `rpi4-jtag log` can read the kernel's log; the console UART is the PL011 (`disable-bt`).
pub const CONFIG_TXT_NETBOOT: &str = "\
arm_64bit=1
enable_jtag_gpio=1
kernel=kernel8.img
initramfs system.img followkernel
enable_uart=1
dtoverlay=disable-bt
gpu_mem=256
disable_splash=1
avoid_warnings=1
hdmi_enable_4kp60=1
max_framebuffers=2
";

/// The Pi 4's firmware files a network boot fetches (from `firmware/rpi/boot`).
pub const NETBOOT_FILES: [&str; 5] = [
    "start4.elf",
    "fixup4.dat",
    "bcm2711-rpi-4-b.dtb",
    "overlays/disable-bt.dtbo",
    "LICENCE.broadcom",
];

/// The files a Pi 4 fetches over TFTP, written into `dir`: firmware, `config.txt`,
/// `cmdline.txt`, the kernel and the system image. The bootloader asks for them under the
/// board's serial number (8 hex digits, its default `TFTP_PREFIX`): `serial` adds that name as
/// a link to `dir` itself.
pub fn netboot_dir(
    dir: &Path,
    kernel: &[u8],
    system: &[u8],
    cmdline: &str,
    serial: Option<&str>,
) -> Result<(), String> {
    // Each file is written beside its name and renamed into place: dnsmasq serves the folder as
    // it is, and a board that resets during a rebuild must never fetch half a kernel (seen once:
    // the kernel stopped at its first instructions).
    let put = |name: &str, data: &[u8]| {
        let p = dir.join(name);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let tmp = p.with_extension("part");
        std::fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
    };
    let fw = root().join("firmware/rpi/boot");
    for f in NETBOOT_FILES {
        let d = std::fs::read(fw.join(f)).map_err(|e| format!("{}: {e}", fw.join(f).display()))?;
        put(f, &d)?;
    }
    put("config.txt", CONFIG_TXT_NETBOOT.as_bytes())?;
    put("cmdline.txt", format!("{cmdline}\n").as_bytes())?;
    put("kernel8.img", kernel)?;
    put("system.img", system)?;
    if let Some(serial) = serial {
        if serial.len() != 8 || !serial.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("--serial {serial}: 8 hex digits (the board's serial number)"));
        }
        let link = dir.join(serial.to_ascii_lowercase());
        if std::fs::symlink_metadata(&link).is_err() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(".", &link).map_err(|e| format!("{}: {e}", link.display()))?;
        }
    }
    Ok(())
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_fdt::Fdt;

    #[test]
    fn jtag_stub_has_an_arm64_header_and_the_pi3_layout_behind_it() {
        let s = jtag_stub();
        assert_eq!(&s[0x38..0x3c], b"ARM\x64");
        assert_eq!(u32::from_le_bytes(s[0..4].try_into().unwrap()), 0x1400_0010);
        let off = |a: u64| (a - STUB_ADDR) as usize;
        assert_eq!(&s[off(STUB_MAGIC_ADDR)..off(STUB_MAGIC_ADDR) + 8], crate::rpi3::STUB_MAGIC);
        assert_eq!(off(STUB_DTB_SLOT) - 0x40, (crate::rpi3::STUB_DTB_SLOT - crate::rpi3::STUB_ADDR) as usize);
        assert_eq!(STUB_LOOP.start - STUB_CODE, crate::rpi3::STUB_LOOP.start - crate::rpi3::STUB_ADDR);
    }

    #[test]
    fn console_is_the_pl011_and_the_gic_is_the_root_controller() {
        let blob = tree().unwrap().to_blob();
        let f = Fdt::new(&blob).unwrap();
        assert_eq!(f.alias("serial0"), Some(PL011));
        assert_eq!(
            f.chosen().unwrap().prop_str("stdout-path"),
            Some("serial0:115200n8")
        );
        let ph = f.root().unwrap().prop_u32("interrupt-parent").unwrap();
        assert!(f.find_phandle(ph).unwrap().is_compatible("arm,gic-400"));
    }
}
