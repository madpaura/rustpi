//! Userland build and system-image packing.
//!
//! Every crate under `user/` is a program: it is built for `aarch64-unknown-none`, stripped
//! (only what the loader needs: ELF header, program headers, loadable segments) and installed
//! as `/bin/<name>`. Files under `assets/` (except `*.md`) are installed at the same relative
//! path (e.g. `/fonts/Lato-Regular.ttf`). The image format is `vibe_abi::image`. The test
//! suite (`user/tests`, `/bin/tests`) is only built and installed in the test configuration
//! (`crate::selftest()`).

use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_abi::image::{ALIGN, ENTRY_SIZE, Entry, HEADER_SIZE, Header, MAGIC, VERSION};

pub const USER_TARGET: &str = "aarch64-unknown-none";

/// User program package names (directories under `user/` with a Cargo.toml).
pub fn programs(root: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let dir = root.join("user");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(out);
    };
    for e in rd.flatten() {
        let manifest = e.path().join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let name = text
            .lines()
            .map(str::trim)
            .find_map(|l| {
                l.strip_prefix("name")
                    .map(str::trim_start)
                    .and_then(|r| r.strip_prefix('='))
                    .map(|r| r.trim().trim_matches('"').to_string())
            })
            .ok_or_else(|| format!("{}: no package name", manifest.display()))?;
        out.push(name);
    }
    out.sort();
    Ok(out)
}

/// Keeps only the ELF header, program headers and loadable segment contents.
pub fn strip_elf(elf: &[u8]) -> Result<Vec<u8>, String> {
    let rd16 = |o: usize| -> Result<u16, String> {
        elf.get(o..o + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or_else(|| "truncated ELF".to_string())
    };
    let rd32 = |o: usize| -> Result<u32, String> {
        elf.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .ok_or_else(|| "truncated ELF".to_string())
    };
    let rd64 = |o: usize| -> Result<u64, String> {
        elf.get(o..o + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
            .ok_or_else(|| "truncated ELF".to_string())
    };
    if elf.get(0..4) != Some(b"\x7fELF") {
        return Err("not an ELF file".into());
    }
    let phoff = rd64(0x20)? as usize;
    let phentsize = rd16(0x36)? as usize;
    let phnum = rd16(0x38)? as usize;
    let mut end = phoff + phentsize * phnum;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if rd32(ph)? == 1 {
            let off = rd64(ph + 8)? as usize;
            let filesz = rd64(ph + 32)? as usize;
            end = end.max(off + filesz);
        }
    }
    let mut out = elf.get(..end).ok_or("segment beyond end of file")?.to_vec();
    // No section headers any more.
    out[0x28..0x30].fill(0); // e_shoff
    out[0x3a..0x40].fill(0); // e_shentsize, e_shnum, e_shstrndx
    Ok(out)
}

fn as_bytes<T>(v: &T) -> &[u8] {
    // SAFETY: only used on the image's repr(C) integer structs.
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, std::mem::size_of::<T>()) }
}

/// Packs `(path, contents)` pairs into a system image.
pub fn pack(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let align = ALIGN as usize;
    let entries_off = align;
    let names_off = entries_off + files.len() * ENTRY_SIZE;
    let names_len: usize = files.iter().map(|f| f.0.len()).sum();
    let mut data_off = (names_off + names_len).next_multiple_of(align);
    let mut entries = Vec::new();
    let mut names = Vec::new();
    let mut placed = Vec::new();
    for (path, data) in files {
        entries.push(Entry {
            name_off: names.len() as u32,
            name_len: path.len() as u32,
            data_off: data_off as u64,
            size: data.len() as u64,
            _reserved: 0,
        });
        names.extend_from_slice(path.as_bytes());
        placed.push(data_off);
        data_off = (data_off + data.len()).next_multiple_of(align);
    }
    let total = data_off.max(align);
    let mut out = vec![0u8; total];
    let h = Header {
        magic: MAGIC,
        version: VERSION,
        entry_count: files.len() as u32,
        total_size: total as u64,
        entries_off: entries_off as u64,
        names_off: names_off as u64,
        names_len: names_len as u64,
    };
    out[..HEADER_SIZE].copy_from_slice(as_bytes(&h));
    for (i, e) in entries.iter().enumerate() {
        let o = entries_off + i * ENTRY_SIZE;
        out[o..o + ENTRY_SIZE].copy_from_slice(as_bytes(e));
    }
    out[names_off..names_off + names_len].copy_from_slice(&names);
    for ((_, data), off) in files.iter().zip(placed) {
        out[off..off + data.len()].copy_from_slice(data);
    }
    out
}

fn collect_assets(dir: &Path, rel: &str, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut ents: Vec<_> = rd.flatten().collect();
    ents.sort_by_key(|e| e.file_name());
    for e in ents {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name.ends_with(".md") {
            continue;
        }
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if e.path().is_dir() {
            collect_assets(&e.path(), &path, out)?;
        } else {
            let data = std::fs::read(e.path()).map_err(|err| format!("{path}: {err}"))?;
            out.push((path, data));
        }
    }
    Ok(())
}

/// Builds all user programs and packs the system image; returns its path.
pub fn build(root: &Path, release: bool) -> Result<PathBuf, String> {
    let profile = if release { "release" } else { "debug" };
    let mut progs = programs(root)?;
    if !crate::selftest() {
        progs.retain(|p| p != TEST_PROGRAM);
    }
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    if !progs.is_empty() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.current_dir(root)
            .args(["build", "--target", USER_TARGET]);
        crate::set_git_version(&mut cmd, root);
        for p in &progs {
            cmd.args(["-p", p]);
        }
        if REMOTE_INPUT.load(std::sync::atomic::Ordering::Relaxed) {
            cmd.args(["--features", "compositor/remote-input"]);
            eprintln!(
                "xtask: debug screencast and remote input in the compositor (port 7070, no \
                 authentication: anyone on the network can watch and control the desktop)"
            );
        } else if SCREENCAST.load(std::sync::atomic::Ordering::Relaxed) {
            cmd.args(["--features", "compositor/screencast"]);
            eprintln!(
                "xtask: debug screencast server in the compositor (port 7070, no authentication)"
            );
        }
        if release {
            cmd.arg("--release");
        }
        let st = cmd.status().map_err(|e| format!("cargo: {e}"))?;
        if !st.success() {
            return Err("userland build failed".into());
        }
        let bin_dir = root.join("target").join(USER_TARGET).join(profile);
        let mut sizes = Vec::new();
        for p in &progs {
            let elf = std::fs::read(bin_dir.join(p)).map_err(|e| format!("{p}: {e}"))?;
            let stripped = strip_elf(&elf).map_err(|e| format!("{p}: {e}"))?;
            sizes.push(format!("{p} {} KiB", stripped.len().div_ceil(1024)));
            files.push((format!("bin/{p}"), stripped));
        }
        eprintln!("xtask: user programs: {}", sizes.join(", "));
    }
    collect_assets(&root.join("assets"), "", &mut files)?;
    if WIFI_FIRMWARE.load(std::sync::atomic::Ordering::Relaxed) {
        wifi_firmware(&mut files);
    }
    if AMLOGIC_FIRMWARE.load(std::sync::atomic::Ordering::Relaxed) {
        amlogic_firmware(&mut files)?;
    }
    if TEST_FILMS.load(std::sync::atomic::Ordering::Relaxed) {
        test_films(root, &mut files)?;
    }
    let list = image_path(root, release).with_file_name(if crate::selftest() {
        "roots-selftest.txt"
    } else {
        "roots.txt"
    });
    if let Some(roots) = crate::tlsserve::image_roots(root, &list)? {
        files.push(("etc/ssl/roots.bin".into(), roots));
    }
    if crate::selftest() {
        // The TLS test servers' names, so that no test query leaves for the host's DNS.
        if let Some((_, hosts)) = files.iter_mut().find(|(n, _)| n == "etc/hosts") {
            hosts.extend_from_slice(crate::tlsserve::TEST_HOSTS.as_bytes());
        }
    }
    let img = pack(&files);
    let out = image_path(root, release);
    std::fs::create_dir_all(out.parent().expect("dir")).map_err(|e| e.to_string())?;
    std::fs::write(&out, &img).map_err(|e| e.to_string())?;
    eprintln!(
        "xtask: system image {} ({} files, {} KiB)",
        out.display(),
        files.len(),
        img.len().div_ceil(1024)
    );
    Ok(out)
}

/// `--screencast`: the compositor's debug capture server (`cargo xtask capture`).
pub static SCREENCAST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--remote-input`: the capture server also takes mouse and keyboard input
/// (`cargo xtask input`).
pub static REMOTE_INPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Raspberry Pi builds: install the WiFi chip's firmware (see [`wifi_firmware`]).
pub static WIFI_FIRMWARE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The Pi 3's WiFi chip (BCM43430) firmware, installed at `/lib/firmware/brcm/` in the image:
/// the firmware, its regulatory data (CLM) and the Pi 3 Model B's radio calibration (NVRAM).
/// From the repository's `firmware/rpi/brcm` (committed, pinned: see its README.md), else
/// `VIBEOS_WIFI_FIRMWARE=DIR` when set, else the build host's `/lib/firmware/brcm` (`.zst` files
/// are decompressed with the host's `zstd`). Missing files: a warning, and no WiFi.
///
/// Also the Bluetooth half's patch, `BCM43430A1.hcd`: optional, the chip runs its ROM firmware
/// without it, but that one shares the antenna badly with WiFi (LE links fail with 0x3e while
/// WiFi is up).
///
/// And the same set for the Pi 3 Model B+'s CYW43455 (experimental: the kernel picks by chip
/// and board), its calibration installed as `brcmfmac43455-sdio.txt`.
fn wifi_firmware(files: &mut Vec<(String, Vec<u8>)>) {
    let committed = crate::root().join("firmware").join("rpi").join("brcm");
    let base = std::env::var_os("VIBEOS_WIFI_FIRMWARE")
        .map(PathBuf::from)
        .or_else(|| {
            committed
                .join("brcmfmac43430-sdio.bin")
                .exists()
                .then_some(committed)
        })
        .unwrap_or_else(|| PathBuf::from("/lib/firmware/brcm"));
    let wanted = [
        ("brcmfmac43430-sdio.bin", "brcmfmac43430-sdio.bin"),
        ("brcmfmac43430-sdio.clm_blob", "brcmfmac43430-sdio.clm_blob"),
        (
            "brcmfmac43430-sdio.raspberrypi,3-model-b.txt",
            "brcmfmac43430-sdio.txt",
        ),
        ("BCM43430A1.hcd", "BCM43430A1.hcd"),
        ("brcmfmac43455-sdio.bin", "brcmfmac43455-sdio.bin"),
        ("brcmfmac43455-sdio.clm_blob", "brcmfmac43455-sdio.clm_blob"),
        (
            "brcmfmac43455-sdio.raspberrypi,3-model-b-plus.txt",
            "brcmfmac43455-sdio.txt",
        ),
        (
            "brcmfmac43455-sdio.raspberrypi,4-model-b.txt",
            "brcmfmac43455-sdio.raspberrypi,4-model-b.txt",
        ),
        ("BCM4345C0.hcd", "BCM4345C0.hcd"),
    ];
    let mut got = Vec::new();
    for (src, dst) in wanted {
        let plain = base.join(src);
        let zst = base.join(format!("{src}.zst"));
        let data = if plain.exists() {
            std::fs::read(&plain).ok()
        } else if zst.exists() {
            // zstd skips symbolic links (linux-firmware's brcm/ names point into cypress/).
            let real = std::fs::canonicalize(&zst).unwrap_or(zst.clone());
            Command::new("zstd")
                .args(["-dc", "--"])
                .arg(&real)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| o.stdout)
        } else {
            None
        };
        match data {
            Some(d) if !d.is_empty() => {
                got.push(format!("{dst} {} KiB", d.len().div_ceil(1024)));
                files.push((format!("lib/firmware/brcm/{dst}"), d));
            }
            _ if src.contains("4345") => eprintln!(
                "xtask: warning: no {} under {} (the Pi 3 B+'s WiFi/Bluetooth will not work)",
                src,
                base.display()
            ),
            _ if src.ends_with(".hcd") => eprintln!(
                "xtask: warning: no {} under {} (Bluetooth runs its ROM firmware, which loses \
                 LE links while WiFi is up: install bluez-firmware)",
                src,
                base.display()
            ),
            _ => eprintln!(
                "xtask: warning: no {} under {} (WiFi will not work)",
                src,
                base.display()
            ),
        }
    }
    if !got.is_empty() {
        eprintln!("xtask: WiFi firmware: {}", got.join(", "));
    }
}

/// Amlogic builds (`bpi-m5-sd`, `bpi-m5-image`): install the video decoder's firmware (see
/// [`amlogic_firmware`]).
pub static AMLOGIC_FIRMWARE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The H.264 decoder's firmware of the S905X3 boards, from the repository's `firmware/amlogic`
/// (committed, pinned: see its README.md) into `/lib/firmware/meson/vdec/` in the image, byte for
/// byte (its licence allows redistribution unmodified). The kernel loads it when a decoding session
/// opens (`kernel/src/drivers/meson_vdec`). Missing: an error, the build does not go on without it.
/// Also the two encoder clips the board check decodes, at `/lib/vdec-test/` (66 KiB).
fn amlogic_firmware(files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    const FILE: &str = "meson/vdec/g12a_h264.bin";
    let p = crate::root().join("firmware").join("amlogic").join(FILE);
    let d = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if d.len() != 36_864 {
        return Err(format!(
            "{}: {} bytes, 36864 expected",
            p.display(),
            d.len()
        ));
    }
    eprintln!(
        "xtask: video decoder firmware: {FILE} {} KiB",
        d.len() / 1024
    );
    files.push((format!("lib/firmware/{FILE}"), d));
    // The encoder clips of the board check (`vdec=test`; libs/vdec/tests/data/README.md).
    let data = crate::root()
        .join("libs")
        .join("vdec")
        .join("tests")
        .join("data");
    for name in ["x264-baseline", "x264-high"] {
        for ext in ["h264", "fnv"] {
            let p = data.join(format!("{name}.{ext}"));
            let d = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            files.push((format!("lib/vdec-test/{name}.{ext}"), d));
        }
    }
    Ok(())
}

/// `--test-films`: bench images only. The Video app's test films, made with the host's ffmpeg
/// (libx264, AAC) at build time and kept under `target/video-test/` (never committed), installed
/// at `/lib/video-test/`; the normal image is unchanged without the option.
pub static TEST_FILMS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The films: name, size, video bit rate (kbit/s), length (s). 30 pictures a second, H.264 High
/// with three B pictures and a key frame every two seconds, a 440 Hz AAC track.
const FILMS: &[(&str, u32, u32, u32, u32)] = &[
    ("film720", 1280, 720, 2500, 8),
    ("film1080", 1920, 1080, 5000, 8),
];
/// Bumped when the recipe changes (the cached files are made again).
const FILMS_RECIPE: u32 = 1;

fn test_films(root: &Path, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let dir = root.join("target").join("video-test");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut got = Vec::new();
    for &(name, w, h, kbps, secs) in FILMS {
        let out = dir.join(format!("{name}-r{FILMS_RECIPE}.mp4"));
        if !out.exists() {
            let tmp = dir.join(format!("{name}.tmp.mp4"));
            let status = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!("testsrc2=size={w}x{h}:rate=30"))
                .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
                .args(["-t", &secs.to_string(), "-map", "0:v", "-map", "1:a"])
                .args([
                    "-c:v",
                    "libx264",
                    "-profile:v",
                    "high",
                    "-preset",
                    "veryfast",
                ])
                .args(["-bf", "3", "-g", "60", "-pix_fmt", "yuv420p"])
                .args(["-b:v", &format!("{kbps}k")])
                .args(["-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart"])
                .arg(&tmp)
                .status()
                .map_err(|e| format!("--test-films needs ffmpeg on the host: {e}"))?;
            if !status.success() {
                return Err(format!("ffmpeg could not make {name} ({status})"));
            }
            std::fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
        }
        let d = std::fs::read(&out).map_err(|e| format!("{}: {e}", out.display()))?;
        got.push(format!("{name}.mp4 {} KiB", d.len().div_ceil(1024)));
        files.push((format!("lib/video-test/{name}.mp4"), d));
    }
    eprintln!("xtask: test films in /lib/video-test: {}", got.join(", "));
    Ok(())
}

/// The test suite program, installed only in the test configuration.
const TEST_PROGRAM: &str = "tests";

/// Path of the packed image for a profile and configuration (whether or not it exists).
pub fn image_path(root: &Path, release: bool) -> PathBuf {
    root.join("target")
        .join("vibeos")
        .join(if release { "release" } else { "debug" })
        .join(if crate::selftest() {
            "system-selftest.img"
        } else {
            "system.img"
        })
}
