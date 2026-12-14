//! A complete RustPi SD card for a Raspberry Pi 3 Model B (`cargo xtask rpi3-image`,
//! `rpi3-flash`): one image to write to a whole card, like Raspberry Pi OS's.
//!
//! Layout (MBR, 4 MiB aligned):
//! * partition 1, FAT32 (type 0x0c, [`BOOT_MIB`]): the GPU firmware from `firmware/rpi/boot`,
//!   `config.txt`, `cmdline.txt`, `kernel8.img`, `system.img`;
//! * partition 2, the vibeOS data volume (type 0xda, [`DATA_MIB`] in the image, all zeros). At
//!   first boot the kernel sees it blank and last, extends it to the end of the card
//!   (`kernel/src/drivers/sdhost.rs`), formats it and mounts it at `/data` (`data=mmc0p2`).
//!
//! The image is small and its empty part compresses to nothing: `rustpi-rpi3b.img.gz` is what a
//! release carries (Raspberry Pi Imager and balenaEtcher take it as is).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where partition 1 starts (sectors): 4 MiB, the erase-block alignment SD cards like.
pub const BOOT_START: u32 = 8192;
/// The boot partition's size. Its files take about 20 MiB; room for larger kernels and for
/// files a user adds (a FAT32 volume of 512-byte clusters needs at least 33 MiB anyway).
pub const BOOT_MIB: u32 = 128;
/// The data partition's size in the image (it grows to fill the card at first boot).
pub const DATA_MIB: u32 = 64;

/// The command line of a card: the RustPi look, Bluetooth on, `/data` on the card itself.
/// `data=mmc0p2,sda2`: the card's data partition, or with no card (booted from a USB stick or
/// the network) the stick's: the same image boots from an SD card or a USB stick.
pub const CMDLINE: &str = "deftheme=dark wallpaper=rustpi bootanim data=mmc0p2,sda2 bt=on";

/// The boot firmware files, relative to `firmware/rpi/boot`.
pub const BOOT_FILES: [&str; 7] = [
    "bootcode.bin",
    "start.elf",
    "fixup.dat",
    "bcm2710-rpi-3-b.dtb",
    // The Model B+ (experimental): the firmware loads this one there by itself.
    "bcm2710-rpi-3-b-plus.dtb",
    "overlays/disable-bt.dtbo",
    "LICENCE.broadcom",
];

const README_TXT: &str = "\
RustPi - an OS for the Raspberry Pi 3 Model B, written in Rust.
(The Model B+ boots from this card too: experimental, see docs/rpi3-b-plus.md.)
https://github.com/madpaura/rustpi

This is the card's boot partition. cmdline.txt holds the kernel's options:
  data=mmc0p2,sda2  /data on this card's second partition, or a USB stick's when the board
                booted from the stick (the same image boots from either; data=sda: a whole stick)
  bt=on         Bluetooth keyboards and mice (bt=off to leave it off)
The firmware files (bootcode.bin, start.elf, fixup.dat, *.dtb, overlays/) are Raspberry Pi's,
under LICENCE.broadcom.
";

/// The firmware directory in the repository.
pub fn firmware_dir(root: &Path) -> PathBuf {
    root.join("firmware").join("rpi")
}

/// The card image's bytes.
pub fn image(
    kernel: &[u8],
    system: &[u8],
    cmdline: &str,
    boot_firmware: &Path,
    jtag: bool,
    program_usb_boot: bool,
) -> Result<Vec<u8>, String> {
    let boot_sectors = BOOT_MIB << 11;
    let mut fat = crate::fat::Builder::new(boot_sectors as u64 * 512, BOOT_START, "RUSTPI");
    for f in BOOT_FILES {
        let p = boot_firmware.join(f);
        let d = std::fs::read(&p).map_err(|e| {
            format!(
                "{}: {e} (the Pi's firmware is committed under firmware/rpi: see its README.md)",
                p.display()
            )
        })?;
        fat.add(f, d)?;
    }
    // `--jtag`: the JTAG pins (GPIO 22-27) on, for `rpi3-jtag log`/`gdb` on a card boot.
    let mut config = if jtag {
        crate::rpi3::CONFIG_TXT.replace("arm_64bit=1\n", "arm_64bit=1\nenable_jtag_gpio=1\n")
    } else {
        String::from(crate::rpi3::CONFIG_TXT)
    };
    if program_usb_boot {
        // Pi 3 Model B: sets the one-time-programmable bit that lets the boot ROM try USB and
        // the network when there is no card. Permanent; the SD card still comes first.
        config.push_str("program_usb_boot_mode=1\n");
    }
    fat.add("config.txt", config.into_bytes())?;
    fat.add("cmdline.txt", format!("{cmdline}\n").into_bytes())?;
    fat.add("kernel8.img", kernel.to_vec())?;
    fat.add("system.img", system.to_vec())?;
    fat.add("README.txt", README_TXT.as_bytes().to_vec())?;
    card(fat, b"RPi3")
}

/// The boot partition `fat` holds (FAT32 at [`BOOT_START`], [`BOOT_MIB`]) and a blank vibeOS
/// data partition behind it (type 0xDA, [`DATA_MIB`], grown to the card's end at first boot),
/// under an MBR with disk signature `signature`. Shared by the Pi 3 and Pi 4 cards.
pub fn card(fat: crate::fat::Builder, signature: &[u8; 4]) -> Result<Vec<u8>, String> {
    let boot_sectors = BOOT_MIB << 11;
    let data_start = BOOT_START + boot_sectors;
    let data_sectors = DATA_MIB << 11;
    let (vol, _) = fat.build()?;
    let total = (data_start + data_sectors) as usize * 512;
    let mut img = vec![0u8; total];
    // Disk signature, then the two entries, LBA only (CHS "beyond 8 GiB").
    img[440..444].copy_from_slice(signature);
    let mut entry = |i: usize, ty: u8, start: u32, len: u32| {
        let e = 446 + 16 * i;
        img[e + 1..e + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
        img[e + 4] = ty;
        img[e + 5..e + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
        img[e + 8..e + 12].copy_from_slice(&start.to_le_bytes());
        img[e + 12..e + 16].copy_from_slice(&len.to_le_bytes());
    };
    entry(0, 0x0c, BOOT_START, boot_sectors);
    entry(1, 0xda, data_start, data_sectors);
    img[510] = 0x55;
    img[511] = 0xaa;
    let off = BOOT_START as usize * 512;
    img[off..off + vol.len()].copy_from_slice(&vol);
    Ok(img)
}

/// A card holding only the boot ROM's next stage (`bootcode.bin`) and an empty `timeout`
/// file: a Pi 3 Model B with it boots from a USB stick or the network, the way a B+ does on its
/// own, without changing the board's one-time-programmable memory (Raspberry Pi's
/// "bootcode.bin-only" method).
pub fn bootcode_image(boot_firmware: &Path) -> Result<Vec<u8>, String> {
    let p = boot_firmware.join("bootcode.bin");
    let code = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let sectors = BOOT_MIB << 11;
    let mut fat = crate::fat::Builder::new(sectors as u64 * 512, BOOT_START, "RPIBOOT");
    fat.add("bootcode.bin", code)?;
    fat.add("timeout", Vec::new())?;
    fat.add(
        "README.txt",
        b"RustPi: this card only starts the Pi 3's boot from a USB stick or the network.\n".to_vec(),
    )?;
    let (vol, _) = fat.build()?;
    let mut img = vec![0u8; (BOOT_START + sectors) as usize * 512];
    img[440..444].copy_from_slice(b"RPi3");
    let e = 446;
    img[e + 1..e + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 4] = 0x0c;
    img[e + 5..e + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 8..e + 12].copy_from_slice(&BOOT_START.to_le_bytes());
    img[e + 12..e + 16].copy_from_slice(&sectors.to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xaa;
    let off = BOOT_START as usize * 512;
    img[off..off + vol.len()].copy_from_slice(&vol);
    Ok(img)
}

/// The files a Pi fetches over TFTP to boot from the network: the boot firmware, `config.txt`,
/// `cmdline.txt`, the kernel and the system image, written into `dir` (created).
pub fn netboot_dir(dir: &Path, kernel: &[u8], system: &[u8], cmdline: &str, boot_firmware: &Path) -> Result<(), String> {
    let put = |name: &str, data: &[u8]| {
        let p = dir.join(name);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        std::fs::write(&p, data).map_err(|e| format!("{}: {e}", p.display()))
    };
    for f in BOOT_FILES {
        let p = boot_firmware.join(f);
        let d = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        put(f, &d)?;
    }
    put("config.txt", crate::rpi3::CONFIG_TXT.as_bytes())?;
    put("cmdline.txt", format!("{cmdline}\n").as_bytes())?;
    put("kernel8.img", kernel)?;
    put("system.img", system)
}

/// Writes `img` to `path` and a gzip copy beside it (`path.gz`); returns that path.
pub fn write(path: &Path, img: &[u8]) -> Result<PathBuf, String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::fs::write(path, img).map_err(|e| format!("{}: {e}", path.display()))?;
    let gz = PathBuf::from(format!("{}.gz", path.display()));
    let packed = vibe_flate::gzip::compress(img, vibe_flate::Level::BEST);
    std::fs::write(&gz, packed).map_err(|e| format!("{}: {e}", gz.display()))?;
    Ok(gz)
}

/// The host's own FAT checker on the image's boot partition (extracted to a scratch file beside
/// `path`; nothing is mounted): `fsck.fat -n` on Linux, `fsck_msdos -n` on macOS. `Ok(None)`
/// when the host has neither.
pub fn host_check(path: &Path, img: &[u8]) -> Result<Option<String>, String> {
    let tool = if cfg!(target_os = "macos") {
        "fsck_msdos"
    } else {
        "fsck.fat"
    };
    let start = BOOT_START as usize * 512;
    let end = start + ((BOOT_MIB as usize) << 20);
    let scratch = path.with_extension("boot-check");
    std::fs::write(&scratch, &img[start..end])
        .map_err(|e| format!("{}: {e}", scratch.display()))?;
    let out = Command::new(tool).arg("-n").arg(&scratch).output();
    let _ = std::fs::remove_file(&scratch);
    let Ok(out) = out else {
        return Ok(None);
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(format!("{tool} -n on the boot partition failed:\n{text}"));
    }
    Ok(Some(format!(
        "{tool} -n: {}",
        text.lines().last().unwrap_or("ok").trim()
    )))
}

/// What `rpi3-flash` learned about the target device.
struct Device {
    name: String,
    bytes: u64,
    model: String,
}

fn sys(name: &str, what: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/block/{name}/{what}"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Checks that `dev` is a whole, removable, unmounted disk of a plausible card size.
fn check_device(dev: &str, image_len: u64) -> Result<Device, String> {
    if !cfg!(target_os = "linux") {
        return Err(
            "rpi3-flash works on Linux only: write the .img.gz with Raspberry Pi Imager or \
             balenaEtcher instead (see README.md)"
                .into(),
        );
    }
    let name = dev
        .strip_prefix("/dev/")
        .ok_or_else(|| format!("{dev}: give the card's device, such as /dev/sdb or /dev/mmcblk0"))?
        .to_string();
    if name.is_empty() || name.contains('/') || !Path::new(&format!("/sys/block/{name}")).exists() {
        return Err(format!(
            "{dev} is not a whole disk (give /dev/sdb, not /dev/sdb1; `lsblk` lists them)"
        ));
    }
    let card_reader = name.starts_with("mmcblk");
    if !card_reader && sys(&name, "removable").as_deref() != Some("1") {
        return Err(format!(
            "{dev} is not a removable disk: refusing to overwrite it (is it your PC's own drive?)"
        ));
    }
    let bytes = sys(&name, "size")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        * 512;
    if bytes == 0 {
        return Err(format!("{dev}: no medium (is the card in the reader?)"));
    }
    if bytes < image_len {
        return Err(format!(
            "{dev} holds {} MiB: the image needs at least {} MiB",
            bytes >> 20,
            image_len >> 20
        ));
    }
    // RustPi's data partition (MBR) ends at 2 TiB; SD cards are far below this. A larger disk
    // is almost certainly not the card.
    if bytes > 1 << 40 {
        return Err(format!(
            "{dev} holds {} GiB: too large for an SD card, refusing",
            bytes >> 30
        ));
    }
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mounted: Vec<&str> = mounts
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|d| d.starts_with(&format!("/dev/{name}")))
        .collect();
    if !mounted.is_empty() {
        let list = mounted.join(" ");
        return Err(format!(
            "{dev} is mounted ({list}): unmount it first, e.g. `udisksctl unmount -b {}`",
            mounted[0]
        ));
    }
    let model = [sys(&name, "device/vendor"), sys(&name, "device/model")]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Device { name, bytes, model })
}

/// Writes the image at `img_path` to `dev` after checks and the user's confirmation.
pub fn flash(dev: &str, img_path: &Path, yes: bool) -> Result<(), String> {
    let len = std::fs::metadata(img_path)
        .map_err(|e| format!("{}: {e}", img_path.display()))?
        .len();
    let d = check_device(dev, len)?;
    eprintln!(
        "xtask: {dev}: {} ({:.1} GB)",
        if d.model.is_empty() {
            "removable disk"
        } else {
            &d.model
        },
        d.bytes as f64 / 1e9
    );
    eprintln!("xtask: EVERYTHING on {dev} will be erased and replaced by RustPi.");
    if !yes {
        eprint!("xtask: type the device name ({}) to go on: ", d.name);
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.trim() != d.name && line.trim() != dev {
            return Err("not confirmed: nothing written".into());
        }
    }
    let root = std::env::var("USER").is_ok_and(|u| u == "root");
    let mut cmd = if root {
        Command::new("dd")
    } else {
        eprintln!("xtask: writing with sudo dd (it may ask for your password)");
        let mut c = Command::new("sudo");
        c.arg("dd");
        c
    };
    let status = cmd
        .arg(format!("if={}", img_path.display()))
        .arg(format!("of={dev}"))
        .args(["bs=4M", "conv=fsync", "status=progress"])
        .status()
        .map_err(|e| format!("dd: {e}"))?;
    if !status.success() {
        return Err(format!("dd failed ({status})"));
    }
    let _ = Command::new("sync").status();
    eprintln!("xtask: done: put the card in the Raspberry Pi 3 and power it on.");
    eprintln!("xtask: the first boot makes /data fill the card (a few seconds), then the desktop.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_and_network_boot() {
        let dir = std::env::temp_dir().join(format!("rpi3card-boot-test-{}", std::process::id()));
        for f in BOOT_FILES {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, f.as_bytes()).unwrap();
        }
        // The command line takes the card's data partition, else a stick's.
        assert!(CMDLINE.contains("data=mmc0p2,sda2"));
        // The one-time USB boot switch only when asked.
        let otp = image(b"K", &[1u8; 100], CMDLINE, &dir, false, true).unwrap();
        let plain = image(b"K", &[1u8; 100], CMDLINE, &dir, false, false).unwrap();
        let data = (BOOT_START as usize + (BOOT_MIB as usize) * 2048) * 512;
        let config = |img: &[u8]| {
            let r = crate::fat::Reader::new(&img[BOOT_START as usize * 512..data]).unwrap();
            String::from_utf8(r.read("/config.txt").unwrap()).unwrap()
        };
        assert!(config(&otp).contains("program_usb_boot_mode=1"));
        assert!(!config(&plain).contains("program_usb_boot_mode"));
        // The bootcode-only card: bootcode.bin and `timeout`, nothing to boot by itself.
        let bc = bootcode_image(&dir).unwrap();
        assert_eq!(bc[510..512], [0x55, 0xaa]);
        let r = crate::fat::Reader::new(&bc[BOOT_START as usize * 512..]).unwrap();
        assert_eq!(r.read("/bootcode.bin").unwrap(), b"bootcode.bin");
        assert_eq!(r.read("/timeout").unwrap(), b"");
        assert!(r.read("/kernel8.img").is_err());
        // The netboot directory: every file the firmware asks for.
        let tftp = dir.join("tftp");
        netboot_dir(&tftp, b"KERNEL", b"SYSTEM", "data=sda2", &dir).unwrap();
        for f in BOOT_FILES.iter().copied().chain(["config.txt", "cmdline.txt", "kernel8.img", "system.img"]) {
            assert!(tftp.join(f).is_file(), "{f}");
        }
        assert_eq!(std::fs::read_to_string(tftp.join("cmdline.txt")).unwrap(), "data=sda2\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn layout() {
        let dir = std::env::temp_dir().join(format!("rpi3card-test-{}", std::process::id()));
        for f in BOOT_FILES {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, f.as_bytes()).unwrap();
        }
        let img = image(b"KERNEL", &[7u8; 5000], CMDLINE, &dir, false, false).unwrap();
        let jtag = image(b"KERNEL", &[7u8; 5000], CMDLINE, &dir, true, false).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(img.len(), (4 + BOOT_MIB as usize + DATA_MIB as usize) << 20);
        assert_eq!(img[510..512], [0x55, 0xaa]);
        let ent = |i: usize| {
            let e = &img[446 + 16 * i..446 + 16 * (i + 1)];
            let w = |o: usize| u32::from_le_bytes(e[o..o + 4].try_into().unwrap());
            (e[4], w(8), w(12))
        };
        assert_eq!(ent(0), (0x0c, BOOT_START, BOOT_MIB << 11));
        assert_eq!(
            ent(1),
            (0xda, BOOT_START + (BOOT_MIB << 11), DATA_MIB << 11)
        );
        // The data partition is blank: the kernel grows and formats it at first boot.
        let data = (BOOT_START as usize + (BOOT_MIB as usize) * 2048) * 512;
        assert!(img[data..].iter().all(|&b| b == 0));
        let r = crate::fat::Reader::new(&img[BOOT_START as usize * 512..data]).unwrap();
        assert_eq!(r.read("/kernel8.img").unwrap(), b"KERNEL");
        assert_eq!(
            r.read("/overlays/disable-bt.dtbo").unwrap(),
            b"overlays/disable-bt.dtbo"
        );
        assert_eq!(
            r.read("/bcm2710-rpi-3-b.dtb").unwrap(),
            b"bcm2710-rpi-3-b.dtb"
        );
        assert_eq!(
            r.read("/bcm2710-rpi-3-b-plus.dtb").unwrap(),
            b"bcm2710-rpi-3-b-plus.dtb"
        );
        let cmd = String::from_utf8(r.read("/cmdline.txt").unwrap()).unwrap();
        assert!(cmd.contains("data=mmc0p2"), "{cmd}");
        // JTAG pins: off on a release card, on with `--jtag`.
        let config = |img: &[u8]| {
            let r = crate::fat::Reader::new(&img[BOOT_START as usize * 512..data]).unwrap();
            String::from_utf8(r.read("/config.txt").unwrap()).unwrap()
        };
        assert!(!config(&img).contains("enable_jtag_gpio"));
        let c = config(&jtag);
        assert!(c.starts_with("arm_64bit=1\nenable_jtag_gpio=1\n"), "{c}");
    }

    #[test]
    fn refuses_odd_devices() {
        assert!(check_device("sdb", 1).is_err());
        assert!(check_device("/dev/", 1).is_err());
        assert!(check_device("/dev/sdb1x/../sda", 1).is_err());
        assert!(check_device("/dev/no-such-disk", 1).is_err());
    }
}
