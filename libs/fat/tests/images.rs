//! Volumes made by the host's mkfs.vfat (FAT12, FAT16, FAT32, 512- and 4096-byte sectors):
//! everything the library writes is read back after a reopen and must pass `fsck.vfat -n`,
//! which also lists the names it sees. Skipped when mkfs.vfat/fsck.vfat are missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_fat::{Disk, Error, SECTOR, Volume};

struct Mem(Vec<u8>);

impl Disk for Mem {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        let at = sector as usize * SECTOR;
        let src = self.0.get(at..at + buf.len()).ok_or(Error::Io)?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
        let at = sector as usize * SECTOR;
        self.0
            .get_mut(at..at + buf.len())
            .ok_or(Error::Io)?
            .copy_from_slice(buf);
        Ok(())
    }
    fn sectors(&self) -> u64 {
        (self.0.len() / SECTOR) as u64
    }
}

fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin"]
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|p| p.exists())
}

/// exFAT images are named `exfat*` (mkfs.exfat formats a file of the given size).
fn is_exfat(p: &Path) -> bool {
    p.file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("exfat")
}

fn mkfs(name: &str, kib: u64, args: &[&str]) -> Option<(PathBuf, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fat-images");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{name}.img"));
    let _ = std::fs::remove_file(&p);
    let st = if is_exfat(&p) {
        let mkfs = tool("mkfs.exfat")?;
        std::fs::File::create(&p)
            .unwrap()
            .set_len(kib << 10)
            .unwrap();
        Command::new(mkfs).args(args).arg(&p).output().unwrap()
    } else {
        let mkfs = tool("mkfs.vfat")?;
        Command::new(mkfs)
            .arg("-C")
            .args(args)
            .arg(&p)
            .arg(kib.to_string())
            .output()
            .unwrap()
    };
    assert!(
        st.status.success(),
        "mkfs {args:?}: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let b = std::fs::read(&p).unwrap();
    Some((p, b))
}

fn fsck(p: &Path, bytes: &[u8]) -> String {
    std::fs::write(p, bytes).unwrap();
    let o = if is_exfat(p) {
        Command::new(tool("fsck.exfat").unwrap())
            .args(["-n", "-v"])
            .arg(p)
            .output()
            .unwrap()
    } else {
        Command::new(tool("fsck.vfat").unwrap())
            .args(["-n", "-l", "-v"])
            .arg(p)
            .output()
            .unwrap()
    };
    let out = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "fsck found problems:\n{out}");
    out
}

/// A test pattern: byte i of file `seed` is a function of both.
fn pattern(seed: u32, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| ((i as u32).wrapping_mul(2654435761).wrapping_add(seed) >> 13) as u8)
        .collect()
}

const NOW: u64 = 1_797_100_000; // 2026-12-13

fn read_all(v: &mut Volume<Mem>, e: &vibe_fat::Entry) -> Vec<u8> {
    let mut out = vec![0u8; e.size as usize];
    // In odd-sized pieces, to cross sector and cluster edges.
    let mut at = 0;
    while at < out.len() {
        let n = (out.len() - at).min(7777);
        let got = v.read(e, at as u64, &mut out[at..at + n]).unwrap();
        assert_eq!(got, n);
        at += n;
    }
    out
}

fn exercise(name: &str, kib: u64, args: &[&str], kind: &str) {
    let Some((path, img)) = mkfs(name, kib, args) else {
        eprintln!("mkfs.vfat missing: {name} skipped");
        return;
    };
    let mut v = match Volume::open(Mem(img)) {
        Ok(v) => v,
        Err((e, _)) => panic!("{name}: {e:?}"),
    };
    assert_eq!(v.kind(), kind, "{name}");
    assert_eq!(v.label(), Some("RUSTPI"), "{name}");
    let root = v.root();
    assert!(v.list(root).unwrap().is_empty());
    let cb = v.usage().unwrap().cluster_bytes as usize;

    // Directories and names.
    let docs = v.create(root, "Documents", true, NOW).unwrap();
    let docs_d = v.dir_of(&docs).unwrap();
    let deep = v.create(docs_d, "Projekte für 2026", true, NOW).unwrap();
    let deep_d = v.dir_of(&deep).unwrap();
    assert_eq!(v.create(root, "documents", true, NOW), Err(Error::Exists));
    assert_eq!(v.create(root, "bad:name", false, NOW), Err(Error::BadName));

    // Files of sizes around sector and cluster edges.
    let sizes = [
        0usize,
        1,
        511,
        512,
        513,
        cb - 1,
        cb,
        cb + 1,
        3 * cb + 17,
        300_000,
    ];
    let mut files = Vec::new();
    for (i, &n) in sizes.iter().enumerate() {
        let fname = format!("file number {i} with a long name.bin");
        let dir = if i % 2 == 0 { root } else { deep_d };
        let mut e = v.create(dir, &fname, false, NOW).unwrap();
        let data = pattern(i as u32, n);
        // Written in uneven pieces.
        let mut at = 0;
        while at < n {
            let k = (n - at).min(1000 + 333 * i);
            v.write(&mut e, at as u64, &data[at..at + k], NOW).unwrap();
            at += k;
        }
        assert_eq!(e.size as usize, n);
        files.push((dir, fname, data));
    }
    let short = v.create(root, "README.TXT", false, NOW).unwrap();
    if kind != "exFAT" {
        assert_eq!(
            short.loc.extra, 0,
            "an exact 8.3 name needs no long-name records"
        );
    }

    // Overwrite in the middle, extend past a gap, truncate down and up.
    let (dir, fname, mut data) = files[8].clone();
    let mut e = v.lookup(dir, &fname.to_uppercase()).unwrap();
    v.write(&mut e, 100, b"HELLO, FAT", NOW).unwrap();
    data[100..110].copy_from_slice(b"HELLO, FAT");
    let gap_at = data.len() + 5000;
    v.write(&mut e, gap_at as u64, b"tail", NOW).unwrap();
    data.resize(gap_at, 0);
    data.extend_from_slice(b"tail");
    files[8].2 = data.clone();
    let (dir9, fname9, data9) = files[9].clone();
    let mut e9 = v.lookup(dir9, &fname9).unwrap();
    v.truncate(&mut e9, 1234, NOW).unwrap();
    v.truncate(&mut e9, 2000, NOW).unwrap();
    let mut d9 = data9[..1234].to_vec();
    d9.resize(2000, 0);
    files[9].2 = d9;

    // A directory growing past one cluster.
    let many = v.create(root, "many", true, NOW).unwrap();
    let many_d = v.dir_of(&many).unwrap();
    for i in 0..(cb / 32) {
        v.create(many_d, &format!("entry {i:04} of many.txt"), false, NOW)
            .unwrap();
    }
    assert_eq!(v.list(many_d).unwrap().len(), cb / 32);

    // Renames: in place (case only), across directories, replacing a file, a directory move.
    let (d0, n0, data0) = files[0].clone();
    let e0 = v.lookup(d0, &n0).unwrap();
    let e0 = v.rename(&e0, d0, &n0.to_uppercase(), NOW).unwrap();
    assert_eq!(
        v.list(d0)
            .unwrap()
            .iter()
            .filter(|x| x.name.eq_ignore_ascii_case(&n0))
            .count(),
        1
    );
    let e0 = v.rename(&e0, deep_d, "moved here.bin", NOW).unwrap();
    files[0] = (deep_d, "moved here.bin".into(), data0);
    let _ = e0;
    let (d2, n2, data2) = files[2].clone();
    let e2 = v.lookup(d2, &n2).unwrap();
    v.rename(&e2, deep_d, "moved here.bin", NOW).unwrap();
    files[2] = (deep_d, "moved here.bin".into(), data2);
    files.remove(0);
    let moved = v.rename(&deep, root, "Top level now", NOW).unwrap();
    assert_eq!(
        v.rename(&docs, v.dir_of(&docs).unwrap(), "x", NOW),
        Err(Error::Loop)
    );
    let moved_d = v.dir_of(&moved).unwrap();
    for f in files.iter_mut() {
        if f.0 == deep_d {
            f.0 = moved_d;
        }
    }

    // Removal: a non-empty directory refused, then emptied.
    let many = v.lookup(root, "MANY").unwrap();
    assert_eq!(v.remove(&many), Err(Error::NotEmpty));
    for e in v.list(many_d).unwrap() {
        v.remove(&e).unwrap();
    }
    v.remove(&many).unwrap();
    assert_eq!(v.lookup(root, "many"), Err(Error::NotFound));

    v.flush().unwrap();
    let free_before = v.usage().unwrap().free;
    let Mem(bytes) = v.into_disk();

    // Reopened: everything as written.
    let mut v = match Volume::open(Mem(bytes)) {
        Ok(v) => v,
        Err((e, _)) => panic!("{e:?}"),
    };
    for (dir, fname, data) in &files {
        let e = v
            .lookup(*dir, fname)
            .unwrap_or_else(|e| panic!("{name}: {fname}: {e:?}"));
        assert_eq!(e.size as usize, data.len(), "{name}: {fname}");
        assert!(read_all(&mut v, &e) == *data, "{name}: {fname} contents");
        assert_eq!(e.mtime, NOW, "{name}: {fname} time");
    }
    let top = v.lookup(v.root(), "top level NOW").unwrap();
    assert!(top.dir);
    assert_eq!(v.usage().unwrap().free, free_before);
    let Mem(bytes) = v.into_disk();
    let out = fsck(&path, &bytes);
    if kind != "exFAT" {
        // fsck.vfat -l lists the names it read.
        assert!(
            out.contains("Projekte") || out.contains("Top level now"),
            "{name}: names fsck saw:\n{out}"
        );
        assert!(out.contains("moved here.bin"), "{name}: {out}");
    }
    println!("{name}: {kind}, {} files, fsck clean", files.len());
}

#[test]
fn fat12_floppy() {
    exercise("fat12", 1440, &["-F", "12", "-n", "RUSTPI"], "FAT12");
}

#[test]
fn fat16() {
    exercise("fat16", 64 << 10, &["-F", "16", "-n", "RUSTPI"], "FAT16");
}

#[test]
fn fat32() {
    exercise("fat32", 300 << 10, &["-F", "32", "-n", "RUSTPI"], "FAT32");
}

#[test]
fn fat32_4k_sectors() {
    exercise(
        "fat32_4k",
        600 << 10,
        &["-F", "32", "-S", "4096", "-n", "RUSTPI"],
        "FAT32",
    );
}

#[test]
fn exfat() {
    exercise("exfat", 64 << 10, &["-L", "RUSTPI"], "exFAT");
}

#[test]
fn exfat_small_clusters() {
    exercise(
        "exfat_512",
        32 << 10,
        &["-L", "RUSTPI", "-c", "512"],
        "exFAT",
    );
}

#[test]
fn exfat_4k_sectors() {
    exercise(
        "exfat_4k",
        64 << 10,
        &["-L", "RUSTPI", "-s", "4096"],
        "exFAT",
    );
}

#[test]
fn fixed_root_fills_and_disk_fills() {
    let Some((path, img)) = mkfs("full", 1440, &["-F", "12", "-r", "16", "-n", "RUSTPI"]) else {
        return;
    };
    let mut v = Volume::open(Mem(img)).map_err(|(e, _)| e).unwrap();
    let root = v.root();
    // 16 root records, the label takes one: 15 short names fit, then none.
    let mut made = 0;
    loop {
        match v.create(root, &format!("F{made}.TXT"), false, NOW) {
            Ok(_) => made += 1,
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert_eq!(made, 15);
    // Fill the data area: a write past the space is NoSpace, what fit stays readable.
    let mut e = v.lookup(root, "F0.TXT").unwrap();
    let chunk = vec![0xa5u8; 64 << 10];
    let mut at = 0u64;
    loop {
        match v.write(&mut e, at, &chunk, NOW) {
            Ok(n) => at += n as u64,
            Err(Error::NoSpace) => break,
            Err(x) => panic!("{x:?}"),
        }
    }
    assert!(at > 1_300_000, "{at}");
    assert_eq!(v.usage().unwrap().free, 0);
    v.remove(&e).unwrap();
    v.flush().unwrap();
    let Mem(bytes) = v.into_disk();
    fsck(&path, &bytes);
}

/// Damaged volumes give errors, never panics or endless loops (run in the dev profile: overflow
/// checks on). A populated image of each kind has random bytes changed in its metadata (boot
/// sector, FATs, directories), then is opened, walked and read whole.
#[test]
fn damaged_volumes_never_panic() {
    for (name, kib, args) in [
        ("mut12", 1440u64, &["-F", "12", "-n", "RUSTPI"][..]),
        (
            "mut32",
            40 << 10,
            &["-F", "32", "-n", "RUSTPI", "-s", "1"][..],
        ),
        ("exfat_mut", 16 << 10, &["-L", "RUSTPI", "-c", "512"][..]),
    ] {
        let Some((_, img)) = mkfs(name, kib, args) else {
            return;
        };
        // Populate.
        let mut v = Volume::open(Mem(img)).map_err(|(e, _)| e).unwrap();
        let root = v.root();
        let d = v.create(root, "some directory", true, NOW).unwrap();
        let dd = v.dir_of(&d).unwrap();
        for i in 0..40 {
            let mut e = v
                .create(
                    if i % 2 == 0 { root } else { dd },
                    &format!("file {i} long name.dat"),
                    false,
                    NOW,
                )
                .unwrap();
            v.write(&mut e, 0, &pattern(i, 3000 + i as usize * 700), NOW)
                .unwrap();
        }
        v.flush().unwrap();
        let Mem(good) = v.into_disk();
        // The metadata area: everything before the first file data, roughly.
        let meta = good.len().min(match name {
            "mut12" => 64 << 10,
            "mut32" => 1 << 20,
            // The FAT and the cluster heap's start (bitmap, up-case table, root).
            _ => 4 << 20,
        });
        let mut seed = 0x9e37_79b9u64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut opened = 0;
        for _ in 0..400 {
            let mut img = good.clone();
            for _ in 0..1 + rnd(8) {
                let at = rnd(meta);
                img[at] ^= 1 << rnd(8);
                if rnd(4) == 0 {
                    img[at] = rnd(256) as u8;
                }
            }
            let Ok(mut v) = Volume::open(Mem(img)) else {
                continue;
            };
            opened += 1;
            // Walk (depth-limited: a damaged '..' may make a cycle) and read everything.
            let mut stack = vec![(v.root(), 0)];
            let mut seen = 0;
            while let Some((dir, depth)) = stack.pop() {
                let Ok(list) = v.list(dir) else { continue };
                for e in list {
                    seen += 1;
                    if seen > 5000 {
                        break;
                    }
                    if e.dir {
                        if depth < 4
                            && let Ok(d) = v.dir_of(&e)
                        {
                            stack.push((d, depth + 1));
                        }
                    } else {
                        let mut buf = vec![0u8; (e.size as usize).min(1 << 20)];
                        let _ = v.read(&e, 0, &mut buf);
                    }
                }
            }
            let _ = v.usage();
            // And a write or two.
            let r = v.root();
            if let Ok(mut e) = v.create(r, "after damage.txt", false, NOW) {
                let _ = v.write(&mut e, 0, b"still no panic", NOW);
            }
            let _ = v.flush();
        }
        println!("{name}: {opened} of 400 damaged images opened, none panicked");
    }
}

/// Volumes made by the library itself ([`vibe_fat::format`]): the host's fsck finds them
/// clean, before and after files are written, and they open with the right kind and label.
#[test]
fn formatted_volumes_pass_fsck() {
    use vibe_fat::format::{Kind, format};
    if tool("fsck.vfat").is_none() || tool("fsck.exfat").is_none() {
        eprintln!("fsck.vfat/fsck.exfat missing: skipped");
        return;
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fat-images");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, kib, kind, want) in [
        ("fmt12", 1440u64, Kind::Fat, "FAT12"),
        ("fmt16", 20 << 10, Kind::Fat, "FAT16"),
        ("fmt32", 300 << 10, Kind::Fat, "FAT32"),
        ("fmt32big", 1200 << 10, Kind::Fat, "FAT32"),
        ("exfat_fmt", 64 << 10, Kind::ExFat, "exFAT"),
        ("exfat_fmtbig", 600 << 10, Kind::ExFat, "exFAT"),
    ] {
        // Old contents first: a format must not depend on zeros.
        let mut disk = Mem(vec![0x5a; (kib << 10) as usize]);
        format(&mut disk, kind, "New Stick", NOW).unwrap();
        let path = dir.join(format!("{name}.img"));
        fsck(&path, &disk.0);
        let mut v = Volume::open(disk).map_err(|(e, _)| e).unwrap();
        assert_eq!(v.kind(), want, "{name}");
        let label = if kind == Kind::Fat { "NEW STICK" } else { "New Stick" };
        assert_eq!(v.label(), Some(label), "{name}");
        let root = v.root();
        assert!(v.list(root).unwrap().is_empty(), "{name}: not empty");
        let u = v.usage().unwrap();
        assert!(u.free > u.clusters - 300, "{name}: {u:?}");
        let d = v.create(root, "A folder", true, NOW).unwrap();
        let dd = v.dir_of(&d).unwrap();
        let mut e = v.create(dd, "some data.bin", false, NOW).unwrap();
        let data = pattern(7, 100_000.min(u.free as usize * u.cluster_bytes as usize / 2));
        v.write(&mut e, 0, &data, NOW).unwrap();
        v.flush().unwrap();
        let Mem(bytes) = v.into_disk();
        fsck(&path, &bytes);
        let mut v = Volume::open(Mem(bytes)).map_err(|(e, _)| e).unwrap();
        let r = v.root();
        let d = v.lookup(r, "a folder").unwrap();
        let dd = v.dir_of(&d).unwrap();
        let e = v.lookup(dd, "SOME DATA.BIN").unwrap();
        assert!(read_all(&mut v, &e) == data, "{name}: data");
        println!("{name}: {want} formatted, written, fsck clean");
    }
}
