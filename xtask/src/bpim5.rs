//! Banana Pi BPI-M5 (Amlogic S905X3) support: the boot files for a microSD card that already
//! carries mainline U-Boot for the board, such as an Armbian card (`cargo xtask bpi-m5-sd`),
//! and a complete card image around a bootloader the user supplies (`cargo xtask
//! bpi-m5-image`, [`read_bootloader`], [`card_image`]).
//!
//! U-Boot's distro boot (`include/config_distro_bootcmd.h`) scans each partition for
//! `${prefix}extlinux/extlinux.conf` with `prefix` in `/` then `/boot/`, before that prefix's
//! `boot.scr`, and hands it to `sysboot`. `sysboot` (`boot/pxe_utils.c`, `get_relfile`) reads a
//! path starting with `/` from the partition's root and any other path relative to the
//! directory holding `extlinux.conf`. So the configuration names its files `../rustpi/...`:
//! the same two directories work at the root of the boot partition and under `/boot/` (U-Boot's
//! FAT and ext4 readers both follow `..`: `fat_itr_resolve`, the directories' own entries).
//!
//! No `fdt`/`fdtdir` line: U-Boot then boots with its own control tree (`fdtcontroladdr`),
//! which carries the `/chosen` simple-framebuffer nodes U-Boot fills in, the reserved memory
//! and `stdout-path`, and does not depend on which DTB files the card happens to hold.

use std::path::Path;

/// The kernel command line of a BPI-M5 card (before the user's options): the RustPi look with
/// the Banana Pi's banana (`wallpaper=banana`; the desktop also finds it from the board's model,
/// this names it explicitly, as the Pi's line names `rustpi`), and `/data` on the card's vibeOS
/// data partition (`data=mmc0p2`, as the Pi's card image): the image's partition 2, type 0xDA,
/// grown to the end of the card and formatted at first boot. A card without one (the files of
/// `bpi-m5-sd` on an Armbian card) has no `mmc0p2`: the kernel says so and boots without
/// `/data`, never touching the card's other partitions. No `bt=`: there is no Bluetooth driver
/// for this board. (A USB stick can hold the volume instead: `--append data=sda`.)
pub const DEFAULT_CMDLINE: &str = "deftheme=dark wallpaper=banana bootanim data=mmc0p2";

/// The directory holding the kernel and the system image, beside `extlinux/`.
pub const DIR: &str = "rustpi";
pub const KERNEL: &str = "Image";
pub const SYSTEM: &str = "system.img";
/// Where distro boot looks, relative to the prefix (`boot_syslinux_conf`).
pub const CONF: &str = "extlinux/extlinux.conf";

/// U-Boot's load addresses on this SoC family (`include/configs/meson64.h`).
pub const KERNEL_ADDR_R: u64 = 0x0808_0000;
pub const RAMDISK_ADDR_R: u64 = 0x1300_0000;
/// The secure firmware's region (`/reserved-memory`, `no-map`): BL31 and BL32.
const FIRMWARE_HOLE: (u64, u64) = (0x0500_0000, 0x0730_0000);

/// Longest `append` line accepted. U-Boot copies it into a `CONFIG_SYS_CBSIZE` buffer (512 or
/// 1024 bytes depending on the configuration); staying below the smaller keeps it whole.
const CMDLINE_MAX: usize = 500;

/// What the kernel image's arm64 header says, and where `booti` will run it.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub image_size: u64,
    pub flags: u64,
    /// The address `booti` moves the image to from [`KERNEL_ADDR_R`] (`booti_setup`).
    pub entry: u64,
}

/// Checks the kernel's Linux arm64 `Image` header the way U-Boot's `booti_setup`
/// (`arch/arm/lib/image.c`) reads it, and that the kernel, once moved, stays clear of the
/// firmware's memory and of the system image loaded at [`RAMDISK_ADDR_R`].
pub fn check_image(kernel: &[u8]) -> Result<ImageInfo, String> {
    let u64_at = |o: usize| u64::from_le_bytes(kernel[o..o + 8].try_into().unwrap());
    if kernel.len() < 64 || kernel[56..60] != *b"ARM\x64" {
        return Err("the kernel has no Linux arm64 Image header (magic ARM\\x64 at 56)".into());
    }
    let (text_offset, image_size, flags) = (u64_at(8), u64_at(16), u64_at(24));
    if image_size == 0 {
        return Err(
            "the kernel's Image header has image_size 0 (U-Boot would assume 16 MiB)".into(),
        );
    }
    if image_size < kernel.len() as u64 {
        return Err(format!(
            "the kernel's image_size {image_size:#x} is smaller than the file ({:#x} bytes)",
            kernel.len()
        ));
    }
    if flags & 1 != 0 {
        return Err("the kernel's Image header says big-endian".into());
    }
    // Without bit 3 ("anywhere") booti moves the kernel to the start of RAM, physical 0 here.
    if flags & 8 == 0 {
        return Err("the kernel's Image header lacks flag bit 3 (place anywhere)".into());
    }
    let two_mib = 2 << 20;
    let dst = KERNEL_ADDR_R - text_offset;
    let entry = dst.div_ceil(two_mib) * two_mib + text_offset;
    let end = entry + image_size;
    if entry < FIRMWARE_HOLE.1 && end > FIRMWARE_HOLE.0 {
        return Err(format!(
            "the kernel would run at {entry:#x}..{end:#x}, over the secure firmware"
        ));
    }
    if end > RAMDISK_ADDR_R {
        return Err(format!(
            "the kernel ({image_size:#x} bytes at {entry:#x}) would overlap the system image \
             U-Boot loads at {RAMDISK_ADDR_R:#x}"
        ));
    }
    Ok(ImageInfo {
        image_size,
        flags,
        entry,
    })
}

/// Refuses command lines U-Boot would change or cut: `$` (the `append` line is expanded like
/// a U-Boot variable), `initrd=` (pxe_utils takes it as the initrd's file name), line breaks and
/// other control characters (the line ends there), and lines past [`CMDLINE_MAX`].
pub fn check_cmdline(cmdline: &str) -> Result<(), String> {
    if cmdline.chars().any(|c| c.is_control()) {
        return Err("the kernel command line holds a control character or line break".into());
    }
    if cmdline.contains('$') {
        return Err("the kernel command line holds `$`, which U-Boot expands as a variable".into());
    }
    if cmdline.split(' ').any(|w| w.starts_with("initrd=")) {
        return Err(
            "`initrd=` on the command line: U-Boot's extlinux parser takes it as a file".into(),
        );
    }
    if cmdline.len() > CMDLINE_MAX {
        return Err(format!(
            "the kernel command line is {} bytes: U-Boot keeps at most {CMDLINE_MAX} here",
            cmdline.len()
        ));
    }
    Ok(())
}

/// `extlinux/extlinux.conf`. Written with LF line ends (pxe_utils keeps a CR as part of the
/// file names), no top-level `menu` line (it would turn on the prompt) and no `timeout`.
pub fn extlinux_conf(cmdline: &str) -> Result<String, String> {
    conf_with(
        cmdline,
        "..",
        "# Paths are relative to this directory: keep extlinux/ and {DIR}/ side by side, at the root
# of the boot partition or under /boot/.",
    )
}

/// `extlinux/extlinux.conf` of the card image ([`card_image`]): the files are at the boot
/// partition's root, so the paths are absolute, which `sysboot` reads from the partition's root
/// (`get_relfile`) without needing U-Boot's FAT reader to follow `..`.
pub fn image_extlinux_conf(cmdline: &str) -> Result<String, String> {
    conf_with(
        cmdline,
        "",
        "# Paths start at the root of this partition (the RUSTPI drive): keep {DIR}/ there.",
    )
}

/// The configuration with the files named `{base}/{DIR}/...` and `paths` as the comment on them.
fn conf_with(cmdline: &str, base: &str, paths: &str) -> Result<String, String> {
    check_cmdline(cmdline)?;
    let paths = paths.replace("{DIR}", DIR);
    Ok(format!(
        "\
# RustPi (vibeOS) for the Banana Pi BPI-M5, read by U-Boot's distro boot (sysboot).
{paths}
# No fdt or fdtdir line: U-Boot passes its own device tree. To boot with the card's DTB
# instead, add a line such as `fdtdir /boot/dtb/` to the label (docs/bpi-m5.md).
default rustpi

label rustpi
\tmenu label RustPi (vibeOS)
\tkernel {base}/{DIR}/{KERNEL}
\tinitrd {base}/{DIR}/{SYSTEM}
\tappend {cmdline}
"
    ))
}

/// `README.txt` beside the two directories.
pub fn readme(cmdline: &str) -> String {
    format!(
        "\
RustPi (vibeOS) for the Banana Pi BPI-M5 - boot files for a microSD card that already
boots mainline U-Boot (an Armbian card for the BPI-M5, for example).
Full guide: docs/bpi-m5.md in the RustPi repository.

Copy
  Copy the two directories extlinux/ and {DIR}/ onto the card's boot filesystem, side by
  side, either at its root or under /boot/ (Armbian: the first partition, ext4, under
  /boot/). If the card already has an extlinux/ directory at that place, rename it first
  (extlinux.orig): the files here replace it.
  U-Boot finds extlinux/extlinux.conf before the card's boot.scr and starts RustPi.

Serial console: header CON2 (pin 1 GND, pin 2 RX, pin 3 TX), 3.3 V, 115200 8N1.
For a picture, plug HDMI in before power-on: U-Boot sets the screen up only then.

Kernel command line (the append line of extlinux/extlinux.conf):
  {cmdline}

Go back to the card's own system
  Delete extlinux/ and {DIR}/ again (or rename extlinux/ to anything else); restore
  extlinux.orig/ if you renamed one. Nothing else on the card was changed.
"
    )
}

/// Writes the boot files into `out`: `extlinux/extlinux.conf`, `rustpi/Image`,
/// `rustpi/system.img`, `README.txt`. Returns what the kernel's header says.
pub fn write_sd(
    out: &Path,
    kernel: &Path,
    system: &Path,
    cmdline: &str,
) -> Result<ImageInfo, String> {
    let conf = extlinux_conf(cmdline)?;
    let image = std::fs::read(kernel).map_err(|e| format!("{}: {e}", kernel.display()))?;
    let info = check_image(&image)?;
    let mkdir = |d: &Path| std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()));
    let write = |p: &Path, data: &[u8]| {
        std::fs::write(p, data).map_err(|e| format!("{}: {e}", p.display()))
    };
    mkdir(&out.join("extlinux"))?;
    mkdir(&out.join(DIR))?;
    write(&out.join(DIR).join(KERNEL), &image)?;
    let sys = out.join(DIR).join(SYSTEM);
    std::fs::copy(system, &sys)
        .map_err(|e| format!("{} -> {}: {e}", system.display(), sys.display()))?;
    write(&out.join(CONF), conf.as_bytes())?;
    write(&out.join("README.txt"), readme(cmdline).as_bytes())?;
    Ok(info)
}

// The complete card image (`cargo xtask bpi-m5-image --bootloader FILE`).
//
// The boot ROM loads Amlogic's signed chain (BL2, BL30/BL301, BL31, then U-Boot as BL33:
// `u-boot.bin.sd.bin`) from the card. It is not in the repository and never will be (closed
// Amlogic parts): the user supplies it, inside an Armbian image or a dump of a card, or bare.
// U-Boot's `doc/board/amlogic/bananapi-m5.rst` and `pre-generated-fip.rst` write it with
//   dd if=u-boot.bin.sd.bin of=$DEV conv=fsync,notrunc bs=512 skip=1 seek=1
//   dd if=u-boot.bin.sd.bin of=$DEV conv=fsync,notrunc bs=1 count=440
// so the file is sector-for-sector the card's start: its first 440 bytes go to sector 0 (the
// MBR's boot-code area, before the disk signature at 440 and the partition table at 446), the
// rest from sector 1 (byte 512) on. Armbian (`meson64_common.inc`, `write_uboot_platform`)
// writes 442 bytes instead of 440, over the first two bytes of the disk signature; U-Boot's
// 440 is what this image uses, and bytes 440..512 of sector 0 are ours.
//
// Environment: `configs/bananapi-m5_defconfig` selects no `CONFIG_ENV_IS_IN_*` and
// `arch/arm/mach-meson/Kconfig` implies none, so `ENV_IS_DEFAULT` selects `ENV_IS_NOWHERE`:
// U-Boot always starts with its built-in environment and `saveenv` writes nothing to the card.
// Whatever the bootloader area holds up to the partition is copied as it is anyway.

/// Bytes per sector.
pub const SECTOR: usize = 512;
/// The bytes of sector 0 that are the bootloader's: the MBR boot-code area (U-Boot's `count=440`).
pub const BOOT_CODE: usize = 440;
/// The image's disk signature (MBR bytes 440..444), like the Pi card's `RPi3`.
pub const DISK_SIGNATURE: [u8; 4] = *b"RPM5";
/// The tag of Amlogic's boot block header: 16 bytes into the BL2 image, which starts at sector 1
/// (byte 0x210 of the card). Seen in Armbian's image for the board; later `@AML` headers follow
/// for the other parts of the chain.
pub const AML_MAGIC: [u8; 4] = *b"@AML";
pub const AML_MAGIC_AT: usize = SECTOR + 0x10;
/// The smallest believable boot chain, from the card's start: BL2 alone is 64 KiB and U-Boot
/// itself several hundred (Armbian's whole chain ends about 1.13 MiB into the card).
pub const BLOB_MIN: usize = 256 << 10;
/// The most read from `--bootloader`: the area before the first partition of any card layout
/// for this board fits (Armbian's starts at 4 MiB).
pub const AREA_MAX: usize = 64 << 20;
/// A dump that ends before its card's first partition must end in at least this many zeros
/// (the gap after the chain), else it was cut inside the chain. Armbian's chain holds no zero
/// run longer than about 20 KiB.
const DUMP_ZERO_TAIL: usize = 64 << 10;
/// The boot partition: 4 MiB aligned like the Pi card's, at or after the end of the chain.
pub const ALIGN_SECTORS: u32 = 8192;
/// Its size (as the Pi card's: the files take about 20 MiB; FAT32 needs at least 33 MiB).
pub const BOOT_MIB: u32 = 128;
/// FAT32 with LBA addressing.
pub const PART_TYPE: u8 = 0x0c;
/// The vibeOS data partition after the boot partition: type 0xDA, blank, [`DATA_MIB`] in the image;
/// the kernel's card driver grows it to the end of the card at first boot (only while blank and
/// last), then formats it as `/data` (`kernel/src/drivers/mmc.rs`).
pub const DATA_TYPE: u8 = 0xda;
pub const DATA_MIB: u32 = 64;
pub const IMAGE_NAME: &str = "rustpi-bpi-m5.img";
/// The volume label (what Windows Explorer shows).
pub const LABEL: &str = "RUSTPI";

/// Where a `--bootloader` file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A card image or dump with an MBR: the chain is what precedes its first partition.
    Card { first_partition: u32 },
    /// `u-boot.bin.sd.bin` as U-Boot's build makes it: all of it.
    Bare,
}

/// The bootloader taken from a `--bootloader` file.
#[derive(Debug)]
pub struct Bootloader {
    pub source: Source,
    /// Sector 0's boot-code bytes.
    pub boot_code: [u8; BOOT_CODE],
    /// From sector 1 to the chain's last non-zero byte, padded with zeros to whole sectors.
    pub blob: Vec<u8>,
    /// Where the chain's bytes end in the file (one past its last non-zero byte).
    pub end: usize,
    /// Where the area examined ended: the first partition, or the end of the file.
    pub area_end: usize,
}

impl Bootloader {
    /// The first sector after the chain.
    pub fn end_sector(&self) -> u32 {
        (1 + self.blob.len() / SECTOR) as u32
    }

    /// Where the boot partition starts: the first 4 MiB boundary at or after the chain.
    pub fn partition_start(&self) -> u32 {
        self.end_sector().div_ceil(ALIGN_SECTORS).max(1) * ALIGN_SECTORS
    }

    /// One line on what was taken, for the command's report.
    pub fn describe(&self) -> String {
        let from = match self.source {
            Source::Card { first_partition } => format!(
                "a card image (MBR, first partition at sector {first_partition}, {} MiB)",
                (first_partition as usize * SECTOR) >> 20
            ),
            Source::Bare => "a bare bootloader (no partition table)".to_string(),
        };
        format!(
            "{from}: {BOOT_CODE} bytes of boot code from sector 0 and {} bytes from sector 1 \
             (the chain ends at byte {}; the {} bytes after it up to byte {} are zeros); its \
             disk signature, partition table and partitions were not taken",
            self.end - SECTOR,
            self.end,
            self.area_end - self.end,
            self.area_end
        )
    }
}

/// The start of the first partition of the MBR in sector 0 `s0`; `None` when `s0` holds no
/// partition table (a bare bootloader's sector 0 is boot code throughout). A table is
/// believed only with the 0x55AA signature, status bytes 0x00/0x80 and sane non-empty entries.
fn mbr_first_partition(s0: &[u8]) -> Result<Option<u32>, String> {
    if s0.len() < SECTOR || s0[510..512] != [0x55, 0xaa] {
        return Ok(None);
    }
    let mut first: Option<u32> = None;
    for i in 0..4 {
        let e = &s0[446 + 16 * i..446 + 16 * (i + 1)];
        if e[0] & 0x7f != 0 {
            return Ok(None);
        }
        let start = u32::from_le_bytes(e[8..12].try_into().unwrap());
        let len = u32::from_le_bytes(e[12..16].try_into().unwrap());
        if e[4] == 0 {
            continue;
        }
        if e[4] == 0xee {
            return Err(
                "the file is a GPT disk image: an Amlogic boot card has an MBR (its \
                 bootloader sits where a GPT's tables would be), so it holds no BPI-M5 bootloader"
                    .into(),
            );
        }
        if start == 0 || len == 0 {
            return Ok(None);
        }
        first = Some(first.map_or(start, |f| f.min(start)));
    }
    Ok(first)
}

/// Finds the bootloader in `data`, the start of a `--bootloader` file (for a card image: up to
/// its first partition or [`AREA_MAX`]; a bare bootloader: all of it) and checks it.
pub fn bootloader(data: &[u8]) -> Result<Bootloader, String> {
    if data.len() < SECTOR {
        return Err(format!(
            "{} bytes: too short to hold a bootloader (it starts at sector 1, byte 512)",
            data.len()
        ));
    }
    let (source, area_end) = match mbr_first_partition(&data[..SECTOR])? {
        Some(p) if p < 2 => {
            return Err(format!(
                "its first partition starts at sector {p}: there is no room for a bootloader \
                 before it (not a BPI-M5 card)"
            ));
        }
        Some(p) => (
            Source::Card { first_partition: p },
            (p as usize * SECTOR).min(data.len()),
        ),
        None if data.len() > AREA_MAX => {
            return Err(format!(
                "{} MiB and no partition table: too large for a bootloader (at most {} MiB), and \
                 not a card image",
                data.len() >> 20,
                AREA_MAX >> 20
            ));
        }
        None => (Source::Bare, data.len()),
    };
    if data.get(AML_MAGIC_AT..AML_MAGIC_AT + 4) != Some(&AML_MAGIC[..]) {
        if source == Source::Bare && data.get(0x10..0x14) == Some(&AML_MAGIC[..]) {
            return Err(
                "this is an Amlogic boot chain without the SD card's first sector (`@AML` at \
                 byte 0x10, not 0x210): give u-boot.bin.sd.bin, not u-boot.bin"
                    .into(),
            );
        }
        let what = match source {
            Source::Card { .. } => {
                "this card image has no Amlogic bootloader before its first \
                 partition (an image for another board?)"
            }
            Source::Bare => "not an Amlogic SD bootloader (u-boot.bin.sd.bin)",
        };
        return Err(format!(
            "{what}: the boot ROM's header tag `@AML` is not at byte {AML_MAGIC_AT:#x} (sector 1 + 16)"
        ));
    }
    let area = &data[SECTOR..area_end];
    let used = area.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let end = SECTOR + used;
    if end < BLOB_MIN {
        return Err(format!(
            "the boot chain ends {end} bytes into the {}: too short for BL2, the secure firmware \
             and U-Boot (at least {} KiB expected)",
            if source == Source::Bare {
                "file"
            } else {
                "card"
            },
            BLOB_MIN >> 10
        ));
    }
    if let Source::Card { first_partition } = source
        && area_end < first_partition as usize * SECTOR
        && area_end - end < DUMP_ZERO_TAIL
    {
        return Err(format!(
            "the file ends at byte {area_end}, before its first partition (byte {}), and the \
             bootloader runs to its end: it was cut. Dump the card up to its first partition at \
             least (dd bs=1M count=4) or give the whole image",
            first_partition as usize * SECTOR
        ));
    }
    let mut blob = area[..used].to_vec();
    blob.resize(used.div_ceil(SECTOR) * SECTOR, 0);
    Ok(Bootloader {
        source,
        boot_code: data[..BOOT_CODE].try_into().unwrap(),
        blob,
        end,
        area_end,
    })
}

/// Reads up to `limit` bytes from `r` (fewer at its end).
fn read_upto(r: &mut dyn std::io::Read, data: &mut Vec<u8>, limit: usize) -> std::io::Result<()> {
    let mut buf = vec![0u8; 1 << 16];
    while data.len() < limit {
        let want = (limit - data.len()).min(buf.len());
        let n = match r.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        data.extend_from_slice(&buf[..n]);
    }
    Ok(())
}

/// Reads as much of a `--bootloader` stream as [`bootloader`] needs: the first sector, then up
/// to the first partition when it holds an MBR (at most [`AREA_MAX`]), else everything up to one
/// byte past [`AREA_MAX`]. Returns the bytes and whether the stream ended before that.
fn read_area(r: &mut dyn std::io::Read) -> std::io::Result<(Vec<u8>, bool)> {
    let mut data = Vec::new();
    read_upto(r, &mut data, SECTOR)?;
    let need = match mbr_first_partition(&data) {
        Ok(Some(p)) => (p as usize * SECTOR).clamp(SECTOR, AREA_MAX),
        _ => AREA_MAX + 1,
    };
    read_upto(r, &mut data, need)?;
    let ended = data.len() < need;
    Ok((data, ended))
}

/// The xz stream format's magic.
const XZ_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];

/// Reads the bootloader from `path`: a card image, a dump of a card's start or a bare
/// `u-boot.bin.sd.bin`, each optionally xz-compressed (`.img.xz`, decompressed by the host's
/// `xz -dc`, stopped once enough was read). Returns it and whether it was compressed.
pub fn read_bootloader(path: &Path) -> Result<(Bootloader, bool), String> {
    use std::io::Read;
    let name = path.display();
    let mut f = std::fs::File::open(path).map_err(|e| format!("--bootloader {name}: {e}"))?;
    let mut magic = Vec::new();
    read_upto(&mut f, &mut magic, 6).map_err(|e| format!("{name}: {e}"))?;
    let refuse = |what: &str| {
        Err(format!(
            "--bootloader {name} is {what}: decompress it first (7-Zip, or `{}` on Linux), or \
             give the .img or .img.xz",
            match what {
                "gzip-compressed" => "gunzip -k FILE",
                "zstd-compressed" => "zstd -d FILE",
                _ => "unzip FILE",
            }
        ))
    };
    let compressed = magic == XZ_MAGIC;
    let (data, _) = if compressed {
        drop(f);
        let mut child = std::process::Command::new("xz")
            .args(["-dc", "--"])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "--bootloader {name} is xz-compressed and the host's xz cannot be run ({e}): \
                     install it (Debian/Ubuntu: xz-utils) or decompress the file first"
                )
            })?;
        let mut out = child.stdout.take().unwrap();
        let read = read_area(&mut out);
        drop(out);
        match read {
            Ok((data, true)) => {
                // xz finished on its own: it must have succeeded.
                let status = child.wait().map_err(|e| format!("xz: {e}"))?;
                if !status.success() {
                    let mut err = String::new();
                    if let Some(mut s) = child.stderr.take() {
                        let _ = s.read_to_string(&mut err);
                    }
                    return Err(format!(
                        "--bootloader {name}: xz -dc failed ({status}): {}",
                        err.trim()
                    ));
                }
                (data, true)
            }
            Ok((data, false)) => {
                // Enough read: the rest of the stream (the partitions) is not needed.
                let _ = child.kill();
                let _ = child.wait();
                (data, false)
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("--bootloader {name}: xz -dc: {e}"));
            }
        }
    } else if magic.starts_with(&[0x1f, 0x8b]) {
        return refuse("gzip-compressed");
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return refuse("zstd-compressed");
    } else if magic.starts_with(b"PK\x03\x04") {
        return refuse("a zip archive");
    } else {
        // Only the start of a (multi-gigabyte) image is read.
        let mut chained = std::io::Read::chain(&magic[..], &mut f);
        read_area(&mut chained).map_err(|e| format!("{name}: {e}"))?
    };
    let bl = bootloader(&data).map_err(|e| format!("--bootloader {name}: {e}"))?;
    Ok((bl, compressed))
}

/// What [`card_image`] laid out.
#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    /// First sector of the boot partition.
    pub partition_start: u32,
    pub partition_sectors: u32,
    /// First sector and length of the data partition (partition 2).
    pub data_start: u32,
    pub data_sectors: u32,
    /// Bytes of the FAT volume its files use.
    pub used: u64,
}

/// The card image: sector 0 = the bootloader's boot code, RustPi's disk signature, two MBR
/// entries (FAT32, bootable; vibeOS data, type 0xDA) and 0x55AA; the chain from sector 1; the
/// FAT32 boot partition with `extlinux/extlinux.conf`, `rustpi/Image`, `rustpi/system.img` and
/// `README.txt`; the blank data partition after it.
pub fn card_image(
    bl: &Bootloader,
    kernel: &[u8],
    system: &[u8],
    cmdline: &str,
) -> Result<(Vec<u8>, Layout), String> {
    let conf = image_extlinux_conf(cmdline)?;
    check_image(kernel)?;
    let start = bl.partition_start();
    let sectors = BOOT_MIB << 11;
    let mut fat = crate::fat::Builder::new(sectors as u64 * SECTOR as u64, start, LABEL);
    fat.add(CONF, conf.into_bytes())?;
    fat.add(&format!("{DIR}/{KERNEL}"), kernel.to_vec())?;
    fat.add(&format!("{DIR}/{SYSTEM}"), system.to_vec())?;
    fat.add("README.txt", image_readme(cmdline).into_bytes())?;
    let (vol, used) = fat
        .build()
        .map_err(|e| format!("the {BOOT_MIB} MiB boot partition: {e}"))?;
    let off = start as usize * SECTOR;
    let data_start = start + sectors;
    let data_sectors = DATA_MIB << 11;
    let mut img = vec![0u8; (data_start + data_sectors) as usize * SECTOR];
    img[..BOOT_CODE].copy_from_slice(&bl.boot_code);
    img[440..444].copy_from_slice(&DISK_SIGNATURE);
    // Entry 1, the boot partition: bootable (distro boot tries `part list -bootable` first),
    // LBA only.
    let e = 446;
    img[e] = 0x80;
    img[e + 1..e + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 4] = PART_TYPE;
    img[e + 5..e + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 8..e + 12].copy_from_slice(&start.to_le_bytes());
    img[e + 12..e + 16].copy_from_slice(&sectors.to_le_bytes());
    // The data partition: not bootable, LBA only, blank (all zeros).
    let e = 446 + 16;
    img[e + 1..e + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 4] = DATA_TYPE;
    img[e + 5..e + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    img[e + 8..e + 12].copy_from_slice(&data_start.to_le_bytes());
    img[e + 12..e + 16].copy_from_slice(&data_sectors.to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xaa;
    img[SECTOR..SECTOR + bl.blob.len()].copy_from_slice(&bl.blob);
    img[off..off + vol.len()].copy_from_slice(&vol);
    Ok((
        img,
        Layout {
            partition_start: start,
            partition_sectors: sectors,
            data_start,
            data_sectors,
            used,
        },
    ))
}

/// `README.txt` on the card image's boot partition.
pub fn image_readme(cmdline: &str) -> String {
    format!(
        "\
RustPi (vibeOS) for the Banana Pi BPI-M5 - the card's boot partition.
Full guide: docs/bpi-m5.md in the RustPi repository.

This partition (FAT32, label {LABEL}) holds
  extlinux/extlinux.conf   what U-Boot's distro boot reads
  {DIR}/{KERNEL}             the kernel
  {DIR}/{SYSTEM}        all programs (loaded into RAM)
The card's second partition (type 0xDA, not shown by Windows) is RustPi's /data: blank in
the image, the first boot extends it to the end of the card and formats it.

Update RustPi: build again (cargo xtask bpi-m5-sd DIR, or bpi-m5-image) and copy the new
{DIR}/{KERNEL} and {DIR}/{SYSTEM} over these (in Windows Explorer: the card's drive,
folder {DIR}). No need to write the whole card again.

The bootloader before this partition (Amlogic's BL2/BL30/BL31 and U-Boot) was taken from the
file given to --bootloader when the image was built: it is not part of RustPi, and the
card image is for your own use.

Serial console: header CON2 (pin 1 GND, pin 2 RX, pin 3 TX), 3.3 V, 115200 8N1.
For a picture, plug HDMI in before power-on: U-Boot sets the screen up only then.
The board tries its eMMC before the card: see docs/bpi-m5.md if the card is not used.

Kernel command line (the append line of extlinux/extlinux.conf; one line, no `$`):
  {cmdline}
"
    )
}

/// The host's FAT checker (`fsck.fat -n`, macOS `fsck_msdos -n`) on the boot partition `vol`,
/// written to a scratch file beside `path`. `Ok(None)` when the host has neither.
pub fn host_check(path: &Path, vol: &[u8]) -> Result<Option<String>, String> {
    let tool = if cfg!(target_os = "macos") {
        "fsck_msdos"
    } else {
        "fsck.fat"
    };
    let scratch = path.with_extension("boot-check");
    std::fs::write(&scratch, vol).map_err(|e| format!("{}: {e}", scratch.display()))?;
    let out = std::process::Command::new(tool)
        .arg("-n")
        .arg(&scratch)
        .output();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel file with an arm64 header: `image_size` and `flags` as given.
    fn fake_kernel(len: usize, image_size: u64, flags: u64) -> Vec<u8> {
        let mut k = vec![0u8; len.max(64)];
        k[16..24].copy_from_slice(&image_size.to_le_bytes());
        k[24..32].copy_from_slice(&flags.to_le_bytes());
        k[56..60].copy_from_slice(b"ARM\x64");
        k
    }

    #[test]
    fn image_header_as_booti_reads_it() {
        let ok = check_image(&fake_kernel(4096, 0x40_0000, 0xa)).unwrap();
        // booti moves an image loaded at 0x0808_0000 up to the next 2 MiB boundary.
        assert_eq!(ok.entry, 0x0820_0000);
        assert_eq!(ok.image_size, 0x40_0000);
        assert!(check_image(&[0u8; 100]).is_err());
        assert!(check_image(&fake_kernel(4096, 0, 0xa)).is_err());
        assert!(check_image(&fake_kernel(8192, 4096, 0xa)).is_err());
        assert!(
            check_image(&fake_kernel(4096, 0x40_0000, 0x2)).is_err(),
            "not place-anywhere"
        );
        assert!(
            check_image(&fake_kernel(4096, 0x40_0000, 0xb)).is_err(),
            "big-endian"
        );
        // The largest kernel that ends at the system image, and one byte more.
        let max = RAMDISK_ADDR_R - 0x0820_0000;
        assert!(check_image(&fake_kernel(4096, max, 0xa)).is_ok());
        assert!(check_image(&fake_kernel(4096, max + 1, 0xa)).is_err());
    }

    #[test]
    fn command_lines_u_boot_would_change_are_refused() {
        assert!(check_cmdline(DEFAULT_CMDLINE).is_ok());
        for bad in [
            "a $b",
            "a ${b}",
            "initrd=x",
            "a initrd=/x b",
            "a\nb",
            "a\rb",
            "a\tb",
        ] {
            assert!(check_cmdline(bad).is_err(), "{bad:?}");
        }
        assert!(check_cmdline(&"x".repeat(CMDLINE_MAX)).is_ok());
        assert!(check_cmdline(&"x".repeat(CMDLINE_MAX + 1)).is_err());
        assert!(extlinux_conf("a $b").is_err());
    }

    #[test]
    fn default_cmdline_names_no_missing_device() {
        let words: Vec<&str> = DEFAULT_CMDLINE.split(' ').collect();
        // /data on the card's partition 2, the image's data partition (as the Pi's card).
        assert!(words.contains(&"data=mmc0p2"));
        // The Banana Pi's own wallpaper, never the Raspberry Pi's.
        assert!(words.contains(&"wallpaper=banana") && words.contains(&"bootanim"));
        assert!(!words.iter().any(|w| w.starts_with("wallpaper=") && *w != "wallpaper=banana"));
        for w in &words {
            assert!(!w.starts_with("bt=") && !w.starts_with("netdev="), "{w}");
            assert!(!w.starts_with("data=") || *w == "data=mmc0p2", "{w}");
        }
    }

    /// The configuration read with pxe_utils' rules (`parse_pxefile_top`, `parse_label`):
    /// returns (default, label, menu label, kernel, initrd, append, fdt-like keys).
    fn parse(conf: &str) -> Vec<(String, String)> {
        assert!(!conf.contains('\r'), "CR would become part of file names");
        assert!(conf.ends_with('\n'));
        let mut keys = Vec::new();
        let mut in_label = false;
        for line in conf.split('\n') {
            let l = line.trim_start_matches([' ', '\t']);
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (kw, rest) = l.split_once([' ', '\t']).unwrap_or((l, ""));
            let kw = kw.to_ascii_lowercase();
            let rest = rest.trim_start_matches([' ', '\t']).to_string();
            match (in_label, kw.as_str()) {
                (_, "label") => {
                    in_label = true;
                    keys.push(("label".into(), rest));
                }
                (false, "default") => keys.push(("default".into(), rest)),
                (false, k) => panic!("unexpected top-level keyword {k} (menu/timeout/prompt?)"),
                (true, "menu") => {
                    let (sub, v) = rest.split_once(' ').unwrap();
                    assert_eq!(sub, "label", "only `menu label` inside a label");
                    keys.push(("menu label".into(), v.to_string()));
                }
                (true, k @ ("kernel" | "initrd" | "append" | "fdt" | "fdtdir")) => {
                    keys.push((k.to_string(), rest))
                }
                (true, k) => panic!("keyword {k} would end the label"),
            }
        }
        keys
    }

    /// `get_relfile` for a configuration found at `${prefix}extlinux/extlinux.conf`, then the
    /// `..` steps the FAT and ext4 readers follow.
    fn resolve(prefix: &str, path: &str) -> String {
        let joined = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{prefix}extlinux/{path}")
        };
        let mut parts: Vec<&str> = Vec::new();
        for p in joined.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if p == ".." {
                parts.pop();
            } else {
                parts.push(p);
            }
        }
        format!("/{}", parts.join("/"))
    }

    #[test]
    fn extlinux_conf_parses_and_resolves_at_both_prefixes() {
        let cmd = "deftheme=dark data=none kbd=fr";
        let keys = parse(&extlinux_conf(cmd).unwrap());
        let get = |k: &str| {
            keys.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or_else(|| panic!("no {k}"))
        };
        assert_eq!(get("default"), get("label"));
        assert_eq!(get("append"), cmd);
        assert!(!keys.iter().any(|(k, _)| k == "fdt" || k == "fdtdir"));
        // The `bpi-m5-sd` files keep the relative form (they may sit under /boot/).
        assert_eq!(get("kernel"), format!("../{DIR}/{KERNEL}"));
        assert_eq!(get("initrd"), format!("../{DIR}/{SYSTEM}"));
        let conf = extlinux_conf(cmd).unwrap();
        assert!(conf.contains("side by side") && !conf.contains("RUSTPI"));
        let img = image_extlinux_conf(cmd).unwrap();
        assert!(img.contains("RUSTPI") && !img.contains(".."));
        for prefix in ["/", "/boot/"] {
            assert_eq!(
                resolve(prefix, get("kernel")),
                format!("{prefix}{DIR}/{KERNEL}")
            );
            assert_eq!(
                resolve(prefix, get("initrd")),
                format!("{prefix}{DIR}/{SYSTEM}")
            );
        }
    }

    #[test]
    fn writes_the_card_files() {
        let base = std::env::temp_dir().join(format!("vibe-bpim5-sd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (k, s) = (base.join("k"), base.join("s"));
        std::fs::write(&k, fake_kernel(5000, 0x10_0000, 0xa)).unwrap();
        std::fs::write(&s, b"system").unwrap();
        let out = base.join("out");
        assert!(write_sd(&out, &base.join("missing"), &s, DEFAULT_CMDLINE).is_err());
        let info = write_sd(&out, &k, &s, DEFAULT_CMDLINE).unwrap();
        assert_eq!(info.entry, 0x0820_0000);
        assert_eq!(
            std::fs::read(out.join(DIR).join(KERNEL)).unwrap().len(),
            5000
        );
        assert_eq!(
            std::fs::read(out.join(DIR).join(SYSTEM)).unwrap(),
            b"system"
        );
        let conf = std::fs::read_to_string(out.join(CONF)).unwrap();
        assert_eq!(conf, extlinux_conf(DEFAULT_CMDLINE).unwrap());
        // Each file the configuration names exists where U-Boot will look, for both places
        // the two directories can be copied to.
        let keys = parse(&conf);
        for (k, v) in &keys {
            if k == "kernel" || k == "initrd" {
                for prefix in ["/", "/boot/"] {
                    let r = resolve(prefix, v);
                    let rel = r.strip_prefix(prefix).unwrap();
                    assert!(out.join(rel).is_file(), "{prefix}: {r}");
                }
            }
        }
        let readme = std::fs::read_to_string(out.join("README.txt")).unwrap();
        assert!(readme.contains(DEFAULT_CMDLINE) && readme.contains("CON2"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bytes no zero and unlike any other test pattern: `tag` mixed with the position.
    fn pattern(len: usize, tag: u8) -> Vec<u8> {
        (0..len)
            .map(|i| {
                let b = ((i as u32).wrapping_mul(2_654_435_761) >> 24) as u8 ^ tag;
                if b == 0 { 1 } else { b }
            })
            .collect()
    }

    /// A synthetic `u-boot.bin.sd.bin`: sector 0 boot code (bytes 440..512 too, as a real one
    /// carries data there, no 0x55AA), then the chain from sector 1 with its `@AML` tag, `len`
    /// bytes in all, a 30 KiB zero run inside (Armbian's longest is about 20 KiB).
    fn fake_sd_bin(len: usize) -> Vec<u8> {
        let mut b = pattern(len, 0x5a);
        b[510] = 0x12;
        b[AML_MAGIC_AT..AML_MAGIC_AT + 4].copy_from_slice(&AML_MAGIC);
        if len > 200_000 {
            b[100_000..130_000].fill(0);
        }
        b
    }

    const PART_MARK: &[u8] = b"SOURCE-PARTITION-DATA";

    /// A card image as Armbian's: the bootloader written over an MBR whose one partition (type
    /// 0x83, not bootable) starts at `start`, `data_mib` MiB of partition data marked
    /// [`PART_MARK`], and a second entry that must not leak either.
    fn fake_card(bl: &[u8], start: u32, data_mib: usize) -> Vec<u8> {
        let mut img = vec![0u8; start as usize * SECTOR + (data_mib << 20)];
        img[..BOOT_CODE].copy_from_slice(&bl[..BOOT_CODE]);
        img[440..444].copy_from_slice(b"SRC!");
        let mut entry = |i: usize, ty: u8, s: u32, n: u32| {
            let e = 446 + 16 * i;
            img[e + 4] = ty;
            img[e + 8..e + 12].copy_from_slice(&s.to_le_bytes());
            img[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
        };
        let part = (data_mib << 11) as u32;
        entry(0, 0x83, start, part / 2);
        entry(1, 0x07, start + part / 2, part / 2);
        img[510] = 0x55;
        img[511] = 0xaa;
        img[SECTOR..bl.len()].copy_from_slice(&bl[SECTOR..]);
        let off = start as usize * SECTOR;
        for chunk in img[off..].chunks_mut(4096) {
            chunk[..PART_MARK.len()].copy_from_slice(PART_MARK);
        }
        img
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Builds the card image from `bl` and checks everything that does not depend on the source.
    fn check_card(src: &[u8], bl: &Bootloader) -> Vec<u8> {
        let kernel = fake_kernel(300_000, 0x40_0000, 0xa);
        let system = pattern(3 << 20, 0x33);
        let (img, layout) = card_image(bl, &kernel, &system, DEFAULT_CMDLINE).unwrap();
        let start = layout.partition_start;
        assert_eq!(start % ALIGN_SECTORS, 0);
        assert!(start >= bl.end_sector() && start >= ALIGN_SECTORS);
        assert_eq!(layout.partition_sectors, BOOT_MIB << 11);
        assert_eq!(layout.data_start, start + (BOOT_MIB << 11));
        assert_eq!(layout.data_sectors, DATA_MIB << 11);
        assert_eq!(
            img.len(),
            (start as usize + ((BOOT_MIB + DATA_MIB) as usize) * 2048) * SECTOR
        );
        // Sector 0: the boot code, then ours.
        assert_eq!(img[..BOOT_CODE], src[..BOOT_CODE]);
        assert_eq!(img[440..444], DISK_SIGNATURE);
        assert_eq!(img[444..446], [0, 0]);
        let e = &img[446..462];
        assert_eq!(e[0], 0x80, "bootable");
        assert_eq!(e[4], PART_TYPE);
        assert_eq!(u32::from_le_bytes(e[8..12].try_into().unwrap()), start);
        assert_eq!(
            u32::from_le_bytes(e[12..16].try_into().unwrap()),
            BOOT_MIB << 11
        );
        // Entry 2: the blank vibeOS data partition right after, LBA only; no third or fourth.
        let d = &img[462..478];
        assert_eq!(d[0], 0, "not bootable");
        assert_eq!(
            (d[1..4].to_vec(), d[4], d[5..8].to_vec()),
            (vec![0xfe, 0xff, 0xff], DATA_TYPE, vec![0xfe, 0xff, 0xff])
        );
        assert_eq!(
            u32::from_le_bytes(d[8..12].try_into().unwrap()),
            layout.data_start
        );
        assert_eq!(
            u32::from_le_bytes(d[12..16].try_into().unwrap()),
            DATA_MIB << 11
        );
        assert!(img[478..510].iter().all(|&b| b == 0), "two entries only");
        let data = &img[layout.data_start as usize * SECTOR..];
        assert_eq!(data.len(), (DATA_MIB as usize) << 20);
        assert!(data.iter().all(|&b| b == 0), "the data partition is blank");
        // The kernel's rule (vibe-mmc, what the card driver runs): on a card larger than the
        // image the data partition is the one writable partition and is grown to the end; on a
        // card of exactly the image's size it is not grown.
        let s0: [u8; 512] = img[..512].try_into().unwrap();
        let card = 15_523_840u64;
        let used: Vec<_> = vibe_mmc::mbr::used(&s0).collect();
        assert_eq!(used.len(), 2);
        assert!(!vibe_mmc::mbr::writable(&s0, &used[0], card));
        assert!(vibe_mmc::mbr::writable(&s0, &used[1], card));
        let g = vibe_mmc::mbr::plan_grow(&s0, card).unwrap();
        assert_eq!(
            (g.index, g.start, g.new_len),
            (1, layout.data_start as u64, card - layout.data_start as u64)
        );
        let grown = vibe_mmc::mbr::grown(&s0, &g);
        assert!(
            (0..512).all(|i| grown[i] == s0[i] || (474..478).contains(&i)),
            "the grow changes the size field only"
        );
        assert_eq!(
            vibe_mmc::mbr::plan_grow(&s0, (img.len() / SECTOR) as u64),
            None
        );
        assert_eq!(img[510..512], [0x55, 0xaa]);
        // The chain, byte for byte, then zeros up to the partition.
        assert_eq!(img[SECTOR..bl.end], src[SECTOR..bl.end]);
        assert!(img[bl.end..start as usize * SECTOR].iter().all(|&b| b == 0));
        // Nothing of the source's table or partitions: not before the partition, and in no
        // sector of the image (the source marks every 4 KiB of its partitions).
        let off = start as usize * SECTOR;
        assert!(!contains(&img[..off], PART_MARK));
        assert!(
            img.chunks(SECTOR).all(|s| !s.starts_with(PART_MARK)),
            "partition data leaked"
        );
        assert!(!contains(&img[..SECTOR], b"SRC!"));
        // The boot partition read back.
        let vol = &img[start as usize * SECTOR..];
        assert_eq!(
            u32::from_le_bytes(vol[28..32].try_into().unwrap()),
            start,
            "hidden sectors"
        );
        let r = crate::fat::Reader::new(vol).unwrap();
        assert_eq!(
            r.list().unwrap(),
            [
                "/README.txt",
                "/extlinux/extlinux.conf",
                "/rustpi/Image",
                "/rustpi/system.img"
            ]
        );
        assert_eq!(r.read("/rustpi/Image").unwrap(), kernel);
        assert_eq!(r.read("/rustpi/system.img").unwrap(), system);
        let conf = String::from_utf8(r.read("/extlinux/extlinux.conf").unwrap()).unwrap();
        assert_eq!(conf, image_extlinux_conf(DEFAULT_CMDLINE).unwrap());
        // The configuration's files: absolute (from the partition's root, no `..` for U-Boot's
        // FAT reader to follow), and there.
        let keys = parse(&conf);
        let files: Vec<&str> = keys
            .iter()
            .filter(|(k, _)| k == "kernel" || k == "initrd")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            files,
            [format!("/{DIR}/{KERNEL}"), format!("/{DIR}/{SYSTEM}")]
        );
        for v in files {
            assert!(!v.contains(".."), "{v}");
            assert_eq!(resolve("/", v), v);
            assert!(r.read(v).is_ok(), "{v}");
        }
        assert!(
            keys.iter()
                .any(|(k, v)| k == "append" && v == DEFAULT_CMDLINE)
        );
        let readme = String::from_utf8(r.read("/README.txt").unwrap()).unwrap();
        assert!(readme.contains(DEFAULT_CMDLINE) && readme.contains("Explorer"));
        img
    }

    #[test]
    fn card_image_from_a_card_image() {
        let sd = fake_sd_bin(1_181_170);
        let src = fake_card(&sd, 8192, 2);
        let bl = bootloader(&src[..8192 * SECTOR]).unwrap();
        assert_eq!(
            bl.source,
            Source::Card {
                first_partition: 8192
            }
        );
        assert_eq!(bl.end, 1_181_170);
        assert_eq!(bl.area_end, 8192 * SECTOR);
        assert_eq!(bl.partition_start(), 8192);
        // The whole image gives the same; so does a dump that stops in the zeros after the chain.
        assert_eq!(bootloader(&src).unwrap().blob, bl.blob);
        assert_eq!(bootloader(&src[..2 << 20]).unwrap().blob, bl.blob);
        let img = check_card(&src, &bl);
        assert_eq!(img[8192 * SECTOR + 510..8192 * SECTOR + 512], [0x55, 0xaa]);
        // An image whose partition starts later: ours still at the first 4 MiB boundary after
        // the chain (the zeros in between are the same either way).
        let late = fake_card(&sd, 3 * 8192, 1);
        let bl = bootloader(&late).unwrap();
        assert_eq!(bl.partition_start(), 8192);
        check_card(&late, &bl);
    }

    #[test]
    fn card_image_from_a_bare_bootloader() {
        // A chain past 4 MiB moves the partition to 8 MiB.
        for (len, start) in [
            (1_181_170, 8192),
            (4 << 20, 8192),
            ((4 << 20) + 1, 16384),
            (300_000, 8192),
        ] {
            let sd = fake_sd_bin(len);
            let bl = bootloader(&sd).unwrap();
            assert_eq!(bl.source, Source::Bare);
            assert_eq!(bl.end, len);
            assert_eq!(bl.partition_start(), start, "{len}");
            let img = check_card(&sd, &bl);
            // Bytes 440..512 of the file's sector 0 are not the bootloader's.
            assert_ne!(img[440..512], sd[440..512]);
        }
        // Trailing zeros are not part of the chain.
        let mut padded = fake_sd_bin(400_000);
        padded.resize(1 << 20, 0);
        let bl = bootloader(&padded).unwrap();
        assert_eq!((bl.end, bl.area_end), (400_000, 1 << 20));
        assert_eq!(bl.blob.len(), (400_000 - SECTOR).div_ceil(SECTOR) * SECTOR);
    }

    #[test]
    fn unusable_bootloaders_are_refused() {
        let err = |d: &[u8]| bootloader(d).unwrap_err();
        assert!(err(&[]).contains("too short"));
        assert!(err(&[1u8; 300]).contains("too short"));
        // No `@AML` at sector 1 + 16.
        let mut plain = fake_sd_bin(500_000);
        plain[AML_MAGIC_AT] = b'X';
        assert!(err(&plain).contains("@AML"), "{}", err(&plain));
        // u-boot.bin without the SD card's first sector.
        let mut nohdr = fake_sd_bin(500_000)[SECTOR..].to_vec();
        nohdr[0x10..0x14].copy_from_slice(&AML_MAGIC);
        nohdr[AML_MAGIC_AT] = b'X';
        assert!(err(&nohdr).contains("u-boot.bin.sd.bin"), "{}", err(&nohdr));
        // Too short to be the whole chain.
        assert!(err(&fake_sd_bin(100_000)).contains("too short"));
        let mut short = fake_sd_bin(500_000);
        short[120_000..].fill(0);
        assert!(err(&short).contains("too short"));
        // A card without a bootloader (a Raspberry Pi card, say).
        let mut pi = fake_card(&fake_sd_bin(500_000), 8192, 1);
        pi[SECTOR..8192 * SECTOR].fill(0);
        assert!(err(&pi).contains("no Amlogic bootloader"), "{}", err(&pi));
        // A first partition with no room before it.
        let mut tight = fake_card(&fake_sd_bin(500_000), 8192, 1);
        tight[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        assert!(err(&tight).contains("no room"));
        // GPT.
        let mut gpt = fake_card(&fake_sd_bin(500_000), 8192, 1);
        gpt[446 + 4] = 0xee;
        assert!(err(&gpt).contains("GPT"));
        // A dump cut inside the chain (it ends in a short zero run of the chain).
        let card = fake_card(&fake_sd_bin(1_181_170), 8192, 1);
        assert!(err(&card[..1 << 20]).contains("was cut"));
        // Cut in the chain's own zero run (30 KiB, shorter than the 64 KiB a dump must end in).
        let mut long = fake_sd_bin(1_181_170);
        long[600_000..630_000].fill(0);
        let card2 = fake_card(&long, 8192, 1);
        assert!(err(&card2[..620_000]).contains("was cut"));
        // Too large for a bare bootloader.
        let mut big = fake_sd_bin(500_000);
        big.resize(AREA_MAX + 1, 0);
        assert!(err(&big).contains("too large"));
    }

    #[test]
    fn reads_only_what_it_needs_and_xz() {
        let base = std::env::temp_dir().join(format!("vibe-bpim5-bl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let sd = fake_sd_bin(1_181_170);
        let card = fake_card(&sd, 8192, 24);
        let (cp, sp) = (base.join("card.img"), base.join("u-boot.bin.sd.bin"));
        std::fs::write(&cp, &card).unwrap();
        std::fs::write(&sp, &sd).unwrap();
        // The card image's partitions are never read: read_area stops at the first one.
        let (data, ended) = read_area(&mut std::fs::File::open(&cp).unwrap()).unwrap();
        assert_eq!((data.len(), ended), (8192 * SECTOR, false));
        let (bl, xz) = read_bootloader(&cp).unwrap();
        assert!(!xz);
        assert_eq!(bl.blob, bootloader(&card).unwrap().blob);
        let (bare, _) = read_bootloader(&sp).unwrap();
        assert_eq!((bare.source, bare.end), (Source::Bare, sd.len()));
        // Refusals with the file's name.
        let e = read_bootloader(&base.join("missing.img")).unwrap_err();
        assert!(e.contains("missing.img"), "{e}");
        let gz = base.join("x.img.gz");
        std::fs::write(&gz, [0x1f, 0x8b, 8, 0, 0, 0, 0, 0]).unwrap();
        assert!(read_bootloader(&gz).unwrap_err().contains("gzip"));
        // xz, when the host has it: the same bootloader, the stream cut short after the area.
        let have_xz = std::process::Command::new("xz")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if have_xz {
            for p in [&cp, &sp] {
                let ok = std::process::Command::new("xz")
                    .args(["-0", "-k", "-f", "--"])
                    .arg(p)
                    .status()
                    .unwrap()
                    .success();
                assert!(ok);
                let xzp = std::path::PathBuf::from(format!("{}.xz", p.display()));
                let (b, xz) = read_bootloader(&xzp).unwrap();
                assert!(xz);
                let (plain, _) = read_bootloader(p).unwrap();
                assert_eq!(
                    (b.source, b.end, &b.blob),
                    (plain.source, plain.end, &plain.blob)
                );
                assert_eq!(b.boot_code, plain.boot_code);
            }
            // A damaged stream is an error, not a short bootloader.
            let bad = base.join("bad.xz");
            let mut bytes = std::fs::read(format!("{}.xz", sp.display())).unwrap();
            let n = bytes.len();
            bytes.truncate(n / 2);
            std::fs::write(&bad, bytes).unwrap();
            let e = read_bootloader(&bad).unwrap_err();
            assert!(e.contains("xz"), "{e}");
        } else {
            eprintln!("no xz on this host: the .xz path is not tested");
        }
        // The host's FAT checker on a built boot partition, when it has one.
        let bl = bootloader(&card).unwrap();
        let (img, layout) = card_image(
            &bl,
            &fake_kernel(5000, 0x10_0000, 0xa),
            b"sys",
            DEFAULT_CMDLINE,
        )
        .unwrap();
        let vol = &img[layout.partition_start as usize * SECTOR..];
        match host_check(&base.join("check.img"), vol).unwrap() {
            Some(note) => eprintln!("{note}"),
            None => eprintln!("no fsck.fat on this host"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
