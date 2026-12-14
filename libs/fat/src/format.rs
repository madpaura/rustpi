//! Making new volumes: FAT (FAT32 when the volume has room for its 65525 clusters, else FAT16
//! or FAT12, as other systems choose) and exFAT, with the cluster sizes Microsoft's tools use.
//! Everything the format needs is written (boot sectors, FATs, the root directory, exFAT's
//! bitmap and up-case table); the data area is not cleared.

use alloc::vec;
use alloc::vec::Vec;

use crate::{Disk, Error, SECTOR, put16, put32, time};

/// Which filesystem to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// FAT32 (FAT16/FAT12 on volumes too small for it).
    Fat,
    ExFat,
}

/// Checks a volume label for `kind`: FAT, 1..=11 characters of upper-case letters, digits,
/// space and `!#$%&'()-@^_\`{}~` (lower case is made upper case); exFAT, 1..=11 UTF-16 units,
/// no control characters or `"*/:<>?\|`. Returns the label as it will be stored (FAT: upper
/// case).
pub fn check_label(kind: Kind, label: &str) -> Result<alloc::string::String, Error> {
    let l = label.trim_end();
    if l.is_empty() || l.starts_with(' ') {
        return Err(Error::BadName);
    }
    match kind {
        Kind::Fat => {
            let up = l.to_ascii_uppercase();
            let ok = up.len() <= 11
                && up.bytes().all(|b| {
                    b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || b == b' '
                        || b"!#$%&'()-@^_`{}~".contains(&b)
                });
            if ok { Ok(up) } else { Err(Error::BadName) }
        }
        Kind::ExFat => {
            let bad = l
                .chars()
                .any(|c| (c as u32) < 0x20 || c == '\u{7f}' || "\"*/:<>?\\|".contains(c));
            if bad || l.encode_utf16().count() > 11 {
                Err(Error::BadName)
            } else {
                Ok(alloc::string::String::from(l))
            }
        }
    }
}

fn write(d: &mut impl Disk, sector: u64, buf: &[u8]) -> Result<(), Error> {
    d.write(sector, buf)
}

/// Writes zeros over `count` sectors from `first`, in large pieces.
fn zero(d: &mut impl Disk, first: u64, count: u64) -> Result<(), Error> {
    const CHUNK: u64 = 128; // 64 KiB
    let z = vec![0u8; CHUNK as usize * SECTOR];
    let mut s = first;
    while s < first + count {
        let n = (first + count - s).min(CHUNK);
        write(d, s, &z[..n as usize * SECTOR])?;
        s += n;
    }
    Ok(())
}

/// A volume serial number from the time (as other tools do).
fn serial(now: u64) -> u32 {
    let (d, t, _) = time::to_fat(now);
    ((d as u32) << 16 | t as u32) ^ (now as u32).rotate_left(13)
}

/// Formats the whole of `d` as `kind`, labelled `label` (see [`check_label`]); `now` is Unix
/// seconds. The volume's previous contents are lost.
pub fn format(d: &mut impl Disk, kind: Kind, label: &str, now: u64) -> Result<(), Error> {
    let label = check_label(kind, label)?;
    match kind {
        Kind::Fat => fat(d, &label, now),
        Kind::ExFat => exfat(d, &label, now),
    }
}

// ---- FAT --------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FatType {
    F12,
    F16,
    F32,
}

struct FatLayout {
    ty: FatType,
    spc: u64,
    reserved: u64,
    fat_sectors: u64,
    root_entries: u64,
    clusters: u64,
}

/// The layout for `total` 512-byte sectors: FAT32 with Microsoft's cluster sizes when it has
/// room for 65525 clusters, else FAT16 (from 4085 clusters), else FAT12.
fn fat_layout(total: u64) -> Result<FatLayout, Error> {
    let mb = total / 2048;
    let fit = |ty: FatType, spc: u64| -> Option<FatLayout> {
        let (reserved, root_entries) = match ty {
            FatType::F32 => (32, 0),
            _ => (1, 512),
        };
        let root_sectors = root_entries * 32 / SECTOR as u64;
        let mut fat_sectors = 1;
        for _ in 0..8 {
            let data = total.checked_sub(reserved + root_sectors + 2 * fat_sectors)?;
            let clusters = data / spc;
            let bytes = match ty {
                FatType::F12 => (clusters + 2) * 3 / 2 + 1,
                FatType::F16 => (clusters + 2) * 2,
                FatType::F32 => (clusters + 2) * 4,
            };
            let need = bytes.div_ceil(SECTOR as u64);
            if need == fat_sectors {
                break;
            }
            fat_sectors = need;
        }
        let clusters = (total.checked_sub(reserved + root_sectors + 2 * fat_sectors)?) / spc;
        let ok = match ty {
            FatType::F12 => (16..4085).contains(&clusters),
            FatType::F16 => (4085..65525).contains(&clusters),
            FatType::F32 => (65525..0x0fff_fff5).contains(&clusters),
        };
        ok.then_some(FatLayout {
            ty,
            spc,
            reserved,
            fat_sectors,
            root_entries,
            clusters,
        })
    };
    // FAT32: 4 KiB clusters up to 8 GiB, then 8, 16, 32 KiB (below 260 MiB, 512 bytes).
    let spc32 = match mb {
        0..=259 => 1,
        260..=8191 => 8,
        8192..=16383 => 16,
        16384..=32767 => 32,
        _ => 64,
    };
    if let Some(l) = fit(FatType::F32, spc32) {
        return Ok(l);
    }
    for spc in [4u64, 8, 16, 32, 64, 2, 1] {
        if let Some(l) = fit(FatType::F16, spc) {
            return Ok(l);
        }
    }
    for spc in [1u64, 2, 4, 8] {
        if let Some(l) = fit(FatType::F12, spc) {
            return Ok(l);
        }
    }
    Err(Error::NoSpace)
}

fn fat(d: &mut impl Disk, label: &str, now: u64) -> Result<(), Error> {
    let total = d.sectors();
    if total > u32::MAX as u64 {
        return Err(Error::TooBig);
    }
    let l = fat_layout(total)?;
    let f32 = l.ty == FatType::F32;
    let mut lab = [b' '; 11];
    lab[..label.len()].copy_from_slice(label.as_bytes());

    let mut bs = [0u8; SECTOR];
    bs[..3].copy_from_slice(if f32 {
        &[0xeb, 0x58, 0x90]
    } else {
        &[0xeb, 0x3c, 0x90]
    });
    bs[3..11].copy_from_slice(b"RUSTPI  ");
    put16(&mut bs, 11, SECTOR as u16);
    bs[13] = l.spc as u8;
    put16(&mut bs, 14, l.reserved as u16);
    bs[16] = 2;
    put16(&mut bs, 17, l.root_entries as u16);
    if total < 0x10000 && !f32 {
        put16(&mut bs, 19, total as u16);
    } else {
        put32(&mut bs, 32, total as u32);
    }
    bs[21] = 0xf8;
    if !f32 {
        put16(&mut bs, 22, l.fat_sectors as u16);
    }
    put16(&mut bs, 24, 63);
    put16(&mut bs, 26, 255);
    let ext = if f32 {
        put32(&mut bs, 36, l.fat_sectors as u32);
        put32(&mut bs, 44, 2); // root cluster
        put16(&mut bs, 48, 1); // FSInfo
        put16(&mut bs, 50, 6); // backup boot sector
        64
    } else {
        36
    };
    bs[ext] = 0x80;
    bs[ext + 2] = 0x29;
    put32(&mut bs, ext + 3, serial(now));
    bs[ext + 7..ext + 18].copy_from_slice(&lab);
    bs[ext + 18..ext + 26].copy_from_slice(match l.ty {
        FatType::F12 => b"FAT12   ",
        FatType::F16 => b"FAT16   ",
        FatType::F32 => b"FAT32   ",
    });
    bs[510] = 0x55;
    bs[511] = 0xaa;

    // Reserved sectors, FATs and the root directory start zeroed.
    let root_sectors = l.root_entries * 32 / SECTOR as u64;
    let fat_start = l.reserved;
    let data_start = fat_start + 2 * l.fat_sectors + root_sectors;
    zero(d, 0, data_start)?;
    if f32 {
        zero(d, data_start, l.spc)?; // the root directory's cluster
    }
    write(d, 0, &bs)?;
    if f32 {
        write(d, 6, &bs)?;
        let mut fi = [0u8; SECTOR];
        put32(&mut fi, 0, 0x4161_5252);
        put32(&mut fi, 484, 0x6141_7272);
        put32(&mut fi, 488, (l.clusters - 1) as u32); // the root takes one
        put32(&mut fi, 492, 3);
        put32(&mut fi, 508, 0xaa55_0000);
        write(d, 1, &fi)?;
        write(d, 7, &fi)?;
    }
    // First FAT sector: the media and end-of-chain entries (and FAT32's root cluster).
    let mut f = [0u8; SECTOR];
    match l.ty {
        FatType::F12 => f[..3].copy_from_slice(&[0xf8, 0xff, 0xff]),
        FatType::F16 => {
            put16(&mut f, 0, 0xfff8);
            put16(&mut f, 2, 0xffff);
        }
        FatType::F32 => {
            put32(&mut f, 0, 0x0fff_fff8);
            put32(&mut f, 4, 0x0fff_ffff);
            put32(&mut f, 8, 0x0fff_ffff);
        }
    }
    write(d, fat_start, &f)?;
    write(d, fat_start + l.fat_sectors, &f)?;
    // The label's directory entry.
    let mut root = [0u8; SECTOR];
    root[..11].copy_from_slice(&lab);
    root[11] = 0x08;
    let (dt, tm, _) = time::to_fat(now);
    put16(&mut root, 22, tm);
    put16(&mut root, 24, dt);
    let root_at = if f32 {
        data_start
    } else {
        fat_start + 2 * l.fat_sectors
    };
    write(d, root_at, &root)
}

// ---- exFAT ------------------------------------------------------------------------------------

/// Boot region checksum (sectors 0..=10, without VolumeFlags and PercentInUse).
fn boot_checksum(sectors: &[u8]) -> u32 {
    let mut c = 0u32;
    for (i, &b) in sectors.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(b as u32);
    }
    c
}

/// The up-case table, compressed: explicit for U+0000..U+017F (ASCII and the Latin-1 and
/// Latin Extended-A letters), then the rest identity (one 0xFFFF run).
fn upcase_table() -> Vec<u8> {
    let mut v: Vec<u16> = Vec::new();
    for c in 0u32..0x180 {
        let up = match c {
            0x61..=0x7a => c - 0x20,
            0xe0..=0xfe if c != 0xf7 => c - 0x20,
            0xff => 0x178,
            // Latin Extended-A: pairs (upper even, lower odd), except where the order flips.
            0x131 => c, // dotless i: no upper case of its own here
            0x100..=0x137 | 0x14a..=0x177 if c % 2 == 1 => c - 1,
            0x139..=0x148 | 0x179..=0x17e if c % 2 == 0 => c - 1,
            _ => c,
        };
        v.push(up as u16);
    }
    v.push(0xffff);
    v.push((0x10000 - 0x180) as u16);
    let mut out = Vec::with_capacity(v.len() * 2);
    for u in v {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn table_checksum(b: &[u8]) -> u32 {
    b.iter()
        .fold(0u32, |c, &x| c.rotate_right(1).wrapping_add(x as u32))
}

fn exfat(d: &mut impl Disk, label: &str, now: u64) -> Result<(), Error> {
    let total = d.sectors();
    let mb = total / 2048;
    if mb < 2 {
        return Err(Error::NoSpace);
    }
    // Microsoft's defaults: 4 KiB clusters up to 256 MiB, 32 KiB up to 32 GiB, then 128 KiB.
    let spc_shift: u32 = match mb {
        0..=256 => 3,
        257..=32768 => 6,
        _ => 8,
    };
    let spc = 1u64 << spc_shift;
    let fat_offset = 128u64;
    let mut fat_len = 1u64;
    let mut heap;
    let mut clusters;
    loop {
        heap = (fat_offset + fat_len).div_ceil(spc) * spc;
        clusters = total.checked_sub(heap).ok_or(Error::NoSpace)? / spc;
        let need = ((clusters + 2) * 4).div_ceil(SECTOR as u64);
        if need <= fat_len {
            break;
        }
        fat_len = need;
    }
    if !(16..=0xffff_fff5).contains(&clusters) {
        return Err(Error::NoSpace);
    }
    let cb = spc as usize * SECTOR;
    let bitmap_len = clusters.div_ceil(8);
    let upcase = upcase_table();
    let bitmap_clusters = bitmap_len.div_ceil(cb as u64);
    let upcase_clusters = (upcase.len() as u64).div_ceil(cb as u64);
    let bitmap_at = 2u32;
    let upcase_at = bitmap_at + bitmap_clusters as u32;
    let root_at = upcase_at + upcase_clusters as u32;
    let used = (root_at + 1 - 2) as u64;

    // Boot region: boot sector, 8 extended boot sectors, OEM parameters, reserved, checksum.
    let mut region = vec![0u8; 12 * SECTOR];
    {
        let bs = &mut region[..SECTOR];
        bs[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        bs[3..11].copy_from_slice(b"EXFAT   ");
        bs[72..80].copy_from_slice(&total.to_le_bytes());
        put32(bs, 80, fat_offset as u32);
        put32(bs, 84, fat_len as u32);
        put32(bs, 88, heap as u32);
        put32(bs, 92, clusters as u32);
        put32(bs, 96, root_at);
        put32(bs, 100, serial(now));
        put16(bs, 104, 0x0100);
        bs[108] = 9;
        bs[109] = spc_shift as u8;
        bs[110] = 1;
        bs[111] = 0x80;
        bs[112] = (used * 100 / clusters) as u8;
        bs[510] = 0x55;
        bs[511] = 0xaa;
    }
    for s in 1..=8 {
        let e = &mut region[s * SECTOR..(s + 1) * SECTOR];
        e[510] = 0x55;
        e[511] = 0xaa;
    }
    let sum = boot_checksum(&region[..11 * SECTOR]);
    for k in 0..SECTOR / 4 {
        put32(&mut region[11 * SECTOR..], k * 4, sum);
    }
    // Everything before the cluster heap starts zeroed (old boot sectors, the FAT).
    zero(d, 0, heap)?;
    write(d, 12, &region)?; // backup first, so a cut never leaves a main without one
    write(d, 0, &region)?;

    // The FAT: media entries, then each system structure as a chain.
    let mut fat = vec![0u8; ((root_at as usize + 1) * 4).div_ceil(SECTOR) * SECTOR];
    put32(&mut fat, 0, 0xffff_fff8);
    put32(&mut fat, 4, 0xffff_ffff);
    let mut chain = |first: u32, n: u32| {
        for c in first..first + n {
            let next = if c + 1 == first + n {
                0xffff_ffff
            } else {
                c + 1
            };
            put32(&mut fat, c as usize * 4, next);
        }
    };
    chain(bitmap_at, bitmap_clusters as u32);
    chain(upcase_at, upcase_clusters as u32);
    chain(root_at, 1);
    write(d, fat_offset, &fat)?;

    let cluster_sector = |c: u32| heap + (c as u64 - 2) * spc;
    // Bitmap: the system structures' clusters in use.
    let mut bm = vec![0u8; bitmap_clusters as usize * cb];
    for i in 0..used as usize {
        bm[i / 8] |= 1 << (i % 8);
    }
    write(d, cluster_sector(bitmap_at), &bm)?;
    let mut uc = vec![0u8; upcase_clusters as usize * cb];
    uc[..upcase.len()].copy_from_slice(&upcase);
    write(d, cluster_sector(upcase_at), &uc)?;

    // Root directory: label, bitmap, up-case table.
    let mut root = vec![0u8; cb];
    let units: Vec<u16> = label.encode_utf16().collect();
    root[0] = 0x83;
    root[1] = units.len() as u8;
    for (i, u) in units.iter().enumerate() {
        put16(&mut root, 2 + 2 * i, *u);
    }
    root[32] = 0x81;
    put32(&mut root, 32 + 20, bitmap_at);
    root[32 + 24..32 + 32].copy_from_slice(&bitmap_len.to_le_bytes());
    root[64] = 0x82;
    put32(&mut root, 64 + 4, table_checksum(&upcase));
    put32(&mut root, 64 + 20, upcase_at);
    root[64 + 24..64 + 32].copy_from_slice(&(upcase.len() as u64).to_le_bytes());
    write(d, cluster_sector(root_at), &root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        // 1.44 MB floppy: FAT12; 20 MiB: FAT16; 64 MiB (512-byte clusters), 300 MiB, 32 GiB: FAT32.
        assert_eq!(fat_layout(2880).unwrap().ty, FatType::F12);
        assert_eq!(fat_layout(20 << 11).unwrap().ty, FatType::F16);
        assert_eq!(fat_layout(64 << 11).unwrap().ty, FatType::F32);
        let l = fat_layout(300 << 11).unwrap();
        assert_eq!((l.ty, l.spc), (FatType::F32, 8));
        let l = fat_layout(32 << 21).unwrap();
        assert_eq!(l.ty, FatType::F32);
        assert!(l.clusters >= 65525);
    }

    #[test]
    fn labels() {
        assert_eq!(check_label(Kind::Fat, "my stick").unwrap(), "MY STICK");
        assert!(check_label(Kind::Fat, "twelve chars").is_err());
        assert!(check_label(Kind::Fat, "ünï").is_err());
        assert_eq!(
            check_label(Kind::ExFat, "Fotos 2026").unwrap(),
            "Fotos 2026"
        );
        assert!(check_label(Kind::ExFat, "a/b").is_err());
        assert!(check_label(Kind::ExFat, "").is_err());
    }
}
