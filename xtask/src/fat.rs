//! FAT32 volume builder (for the EFI System Partition) and an independent reader for tests.
//!
//! FAT32 rather than FAT16: the UEFI specification asks for FAT32 on fixed disks (FAT12/16 are
//! for removable media) and some firmware refuses anything else; the cost over FAT16 is two
//! small extra sectors (FSInfo, backup boot sector) and 4-byte FAT entries. A volume is FAT32
//! only with at least 65525 clusters, so the cluster size is the largest that keeps that many
//! (512 bytes for the default 64 MiB ESP).
//!
//! 8.3 names are stored as such (lower-case ones upper-case with the NT "lower case" flags, so
//! they list as written); other names get VFAT long-name entries before a unique `BASE~N.EXT`
//! alias (the Raspberry Pi firmware loads `bcm2710-rpi-3-b.dtb` and `overlays/disable-bt.dtbo`
//! by their long names). Directories and files are laid out contiguously. Timestamps are fixed,
//! so images are reproducible.

const SECTOR: usize = 512;
const RESERVED_SECTORS: usize = 32;
const FATS: usize = 2;
const MIN_FAT32_CLUSTERS: usize = 65_525;
const EOC: u32 = 0x0fff_ffff;
/// 2026-01-01 00:00:00 in FAT date/time encoding.
const DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;
const TIME: u16 = 0;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_LFN: u8 = 0x0f;
/// UTF-16 units per long-name entry.
const LFN_CHARS: usize = 13;
/// Where an entry's 13 units sit.
const LFN_OFFSETS: [usize; LFN_CHARS] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];

enum Node {
    Dir(String, Vec<Node>),
    File(String, Vec<u8>),
}

impl Node {
    fn name(&self) -> &str {
        match self {
            Node::Dir(n, _) | Node::File(n, _) => n,
        }
    }
}

/// Builds a FAT32 volume in memory.
pub struct Builder {
    sectors: usize,
    label: [u8; 11],
    hidden_sectors: u32,
    root: Vec<Node>,
}

/// 8.3 name of `name` and its NT case flags, or an error if it does not fit 8.3.
fn short_name(name: &str) -> Result<([u8; 11], u8), String> {
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    let ok = |s: &str, max: usize| {
        !s.is_empty()
            && s.len() <= max
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-~".contains(&c))
    };
    if !ok(base, 8) || !(ext.is_empty() || ok(ext, 3)) {
        return Err(format!("{name:?} is not a valid 8.3 name"));
    }
    let case = |s: &str| -> Result<bool, String> {
        let lower = s.bytes().any(|c| c.is_ascii_lowercase());
        let upper = s.bytes().any(|c| c.is_ascii_uppercase());
        if lower && upper {
            return Err(format!("{name:?}: mixed case needs a long name"));
        }
        Ok(lower)
    };
    let mut flags = 0;
    if case(base)? {
        flags |= 0x08;
    }
    if case(ext)? {
        flags |= 0x10;
    }
    let mut n = [b' '; 11];
    for (i, c) in base.bytes().enumerate() {
        n[i] = c.to_ascii_uppercase();
    }
    for (i, c) in ext.bytes().enumerate() {
        n[8 + i] = c.to_ascii_uppercase();
    }
    Ok((n, flags))
}

/// The checksum of a short name that its long-name entries carry.
fn lfn_checksum(n: &[u8; 11]) -> u8 {
    n.iter()
        .fold(0u8, |s, &c| s.rotate_right(1).wrapping_add(c))
}

/// A directory entry's names: the 8.3 name and its case flags, and the long-name entries that
/// precede it (none for an 8.3 name).
struct Names {
    short: [u8; 11],
    case: u8,
    long: Vec<[u8; 32]>,
}

/// Names for every node of a directory, aliases unique within it.
fn names(nodes: &[Node]) -> Result<Vec<Names>, String> {
    let mut taken: Vec<[u8; 11]> = nodes
        .iter()
        .filter_map(|n| short_name(n.name()).ok().map(|s| s.0))
        .collect();
    let mut out = Vec::new();
    for n in nodes {
        let name = n.name();
        let bad = |c: char| c.is_control() || "\\/:*?\"<>|".contains(c);
        if name.is_empty()
            || name.len() > 255
            || name.chars().any(bad)
            || name.ends_with(['.', ' '])
        {
            return Err(format!("{name:?} is not a valid file name"));
        }
        if let Ok((short, case)) = short_name(name) {
            out.push(Names {
                short,
                case,
                long: Vec::new(),
            });
            continue;
        }
        let (base, ext) = match name.rsplit_once('.') {
            Some((b, e)) if !b.is_empty() => (b, e),
            _ => (name, ""),
        };
        let clean = |s: &str| -> Vec<u8> {
            s.bytes()
                .filter(|c| !b". ".contains(c))
                .map(|c| {
                    let c = c.to_ascii_uppercase();
                    if c.is_ascii_alphanumeric() || b"_-~".contains(&c) {
                        c
                    } else {
                        b'_'
                    }
                })
                .collect()
        };
        let (b, e) = (clean(base), clean(ext));
        let mut short = None;
        for k in 1..1_000_000u32 {
            let tail = format!("~{k}");
            let keep = (8 - tail.len()).min(b.len()).max(1);
            let mut n = [b' '; 11];
            let stem: Vec<u8> = if b.is_empty() {
                vec![b'_']
            } else {
                b[..keep].to_vec()
            };
            n[..stem.len()].copy_from_slice(&stem);
            n[stem.len()..stem.len() + tail.len()].copy_from_slice(tail.as_bytes());
            for (i, c) in e.iter().take(3).enumerate() {
                n[8 + i] = *c;
            }
            if !taken.contains(&n) {
                short = Some(n);
                break;
            }
        }
        let short = short.ok_or("too many similar names")?;
        taken.push(short);
        let mut units: Vec<u16> = name.encode_utf16().collect();
        if !units.len().is_multiple_of(LFN_CHARS) {
            units.push(0);
        }
        while !units.len().is_multiple_of(LFN_CHARS) {
            units.push(0xffff);
        }
        let count = units.len() / LFN_CHARS;
        let sum = lfn_checksum(&short);
        // Stored last part first; the first stored carries 0x40.
        let long = (1..=count)
            .rev()
            .map(|k| {
                let mut e = [0u8; 32];
                e[0] = k as u8 | if k == count { 0x40 } else { 0 };
                e[11] = ATTR_LFN;
                e[13] = sum;
                for (j, &o) in LFN_OFFSETS.iter().enumerate() {
                    let u = units[(k - 1) * LFN_CHARS + j];
                    e[o..o + 2].copy_from_slice(&u.to_le_bytes());
                }
                e
            })
            .collect();
        out.push(Names {
            short,
            case: 0,
            long,
        });
    }
    Ok(out)
}

/// Directory entries a directory of `nodes` needs (long-name entries included), plus `extra`.
fn slots(nodes: &[Node], extra: usize) -> Result<usize, String> {
    Ok(names(nodes)?
        .iter()
        .map(|n| 1 + n.long.len())
        .sum::<usize>()
        + extra)
}

fn dir_entry(name: [u8; 11], attr: u8, case: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(&name);
    e[11] = attr;
    e[12] = case;
    e[14..16].copy_from_slice(&TIME.to_le_bytes());
    e[16..18].copy_from_slice(&DATE.to_le_bytes());
    e[18..20].copy_from_slice(&DATE.to_le_bytes());
    e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    e[22..24].copy_from_slice(&TIME.to_le_bytes());
    e[24..26].copy_from_slice(&DATE.to_le_bytes());
    e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

/// Geometry of a volume of `sectors`.
struct Geometry {
    spc: usize,
    fat_sectors: usize,
    clusters: usize,
}

fn geometry(sectors: usize) -> Result<Geometry, String> {
    let mut spc = 64;
    while spc >= 1 {
        // FAT size and cluster count depend on each other: iterate to a fixed point.
        let mut fat = 1;
        loop {
            let data = sectors.saturating_sub(RESERVED_SECTORS + FATS * fat);
            let clusters = data / spc;
            let need = ((clusters + 2) * 4).div_ceil(SECTOR);
            if need <= fat {
                if clusters >= MIN_FAT32_CLUSTERS + 16 {
                    return Ok(Geometry {
                        spc,
                        fat_sectors: fat,
                        clusters,
                    });
                }
                break;
            }
            fat = need;
        }
        spc /= 2;
    }
    Err(format!(
        "a FAT32 volume needs at least {} clusters: {} KiB is too small",
        MIN_FAT32_CLUSTERS,
        sectors * SECTOR / 1024
    ))
}

/// A volume being laid out: contiguous cluster allocation, directories written once their
/// children have clusters.
struct Volume {
    img: Vec<u8>,
    fat: Vec<u32>,
    next: u32,
    /// Bytes per cluster.
    cb: usize,
    /// Byte offset of cluster 2.
    data_off: usize,
}

impl Volume {
    fn alloc(&mut self, bytes: usize) -> Result<u32, String> {
        let n = bytes.div_ceil(self.cb).max(1) as u32;
        if (self.next + n) as usize > self.fat.len() {
            return Err("the volume is full".into());
        }
        let first = self.next;
        for c in first..first + n {
            self.fat[c as usize] = if c + 1 == first + n { EOC } else { c + 1 };
        }
        self.next += n;
        Ok(first)
    }

    fn at(&mut self, cluster: u32) -> &mut [u8] {
        let off = self.data_off + (cluster as usize - 2) * self.cb;
        &mut self.img[off..]
    }

    /// Writes directory `me` (the root when `label` is given) and everything below it.
    fn dir(
        &mut self,
        nodes: &[Node],
        me: u32,
        parent: u32,
        label: Option<[u8; 11]>,
    ) -> Result<(), String> {
        let mut entries: Vec<[u8; 32]> = Vec::new();
        match label {
            Some(l) => entries.push(dir_entry(l, ATTR_VOLUME, 0, 0, 0)),
            None => {
                entries.push(dir_entry(*b".          ", ATTR_DIR, 0, me, 0));
                entries.push(dir_entry(*b"..         ", ATTR_DIR, 0, parent, 0));
            }
        }
        let mut subdirs = Vec::new();
        for (
            n,
            Names {
                short: name,
                case,
                long,
            },
        ) in nodes.iter().zip(names(nodes)?)
        {
            entries.extend(long);
            match n {
                Node::File(_, data) => {
                    let c = if data.is_empty() {
                        0
                    } else {
                        let c = self.alloc(data.len())?;
                        self.at(c)[..data.len()].copy_from_slice(data);
                        c
                    };
                    entries.push(dir_entry(name, ATTR_ARCHIVE, case, c, data.len() as u32));
                }
                Node::Dir(_, children) => {
                    let c = self.alloc(slots(children, 2)? * 32)?;
                    entries.push(dir_entry(name, ATTR_DIR, case, c, 0));
                    subdirs.push((c, children));
                }
            }
        }
        let d = self.at(me);
        for (i, e) in entries.iter().enumerate() {
            d[32 * i..32 * (i + 1)].copy_from_slice(e);
        }
        // ".." of a directory in the root is cluster 0 by convention.
        let parent = if label.is_some() { 0 } else { me };
        for (c, children) in subdirs {
            self.dir(children, c, parent, None)?;
        }
        Ok(())
    }
}

impl Builder {
    /// A volume of `bytes` (a multiple of 512) whose first sector is at LBA `hidden_sectors`
    /// on its disk.
    pub fn new(bytes: u64, hidden_sectors: u32, label: &str) -> Builder {
        let mut l = [b' '; 11];
        for (i, c) in label.bytes().take(11).enumerate() {
            l[i] = c.to_ascii_uppercase();
        }
        Builder {
            sectors: bytes as usize / SECTOR,
            label: l,
            hidden_sectors,
            root: Vec::new(),
        }
    }

    /// Adds a file at `path` (`/`-separated, 8.3 components), creating directories.
    pub fn add(&mut self, path: &str, data: Vec<u8>) -> Result<(), String> {
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let (file, dirs) = comps.split_last().ok_or("empty path")?;
        let mut cur = &mut self.root;
        let check = |c: &str| names(&[Node::File(c.to_string(), Vec::new())]).map(|_| ());
        for d in dirs {
            check(d)?;
            let i = match cur.iter().position(|n| n.name().eq_ignore_ascii_case(d)) {
                Some(i) => i,
                None => {
                    cur.push(Node::Dir(d.to_string(), Vec::new()));
                    cur.len() - 1
                }
            };
            cur = match &mut cur[i] {
                Node::Dir(_, c) => c,
                Node::File(..) => return Err(format!("{d} is a file")),
            };
        }
        check(file)?;
        if cur.iter().any(|n| n.name().eq_ignore_ascii_case(file)) {
            return Err(format!("{path} added twice"));
        }
        cur.push(Node::File(file.to_string(), data));
        Ok(())
    }

    /// Lays the volume out: `(volume bytes, bytes used by data)`.
    pub fn build(self) -> Result<(Vec<u8>, u64), String> {
        let g = geometry(self.sectors)?;
        let cb = g.spc * SECTOR;
        let mut v = Volume {
            img: vec![0u8; self.sectors * SECTOR],
            fat: vec![0u32; g.clusters + 2],
            next: 2,
            cb,
            data_off: (RESERVED_SECTORS + FATS * g.fat_sectors) * SECTOR,
        };
        v.fat[0] = 0x0fff_fff8;
        v.fat[1] = EOC;
        let root = v.alloc(slots(&self.root, 1)? * 32)?;
        v.dir(&self.root, root, 0, Some(self.label))?;
        let Volume {
            mut img, fat, next, ..
        } = v;
        let used = next as usize - 2;
        // Boot sector + FSInfo, and their backups at sector 6.
        let mut bs = [0u8; SECTOR];
        bs[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        bs[3..11].copy_from_slice(b"VIBEOS  ");
        bs[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
        bs[13] = g.spc as u8;
        bs[14..16].copy_from_slice(&(RESERVED_SECTORS as u16).to_le_bytes());
        bs[16] = FATS as u8;
        bs[21] = 0xf8;
        bs[24..26].copy_from_slice(&63u16.to_le_bytes());
        bs[26..28].copy_from_slice(&255u16.to_le_bytes());
        bs[28..32].copy_from_slice(&self.hidden_sectors.to_le_bytes());
        bs[32..36].copy_from_slice(&(self.sectors as u32).to_le_bytes());
        bs[36..40].copy_from_slice(&(g.fat_sectors as u32).to_le_bytes());
        bs[44..48].copy_from_slice(&root.to_le_bytes());
        bs[48..50].copy_from_slice(&1u16.to_le_bytes());
        bs[50..52].copy_from_slice(&6u16.to_le_bytes());
        bs[64] = 0x80;
        bs[66] = 0x29;
        bs[67..71].copy_from_slice(&0x7669_6265u32.to_le_bytes());
        bs[71..82].copy_from_slice(&self.label);
        bs[82..90].copy_from_slice(b"FAT32   ");
        bs[510] = 0x55;
        bs[511] = 0xaa;
        let mut fsinfo = [0u8; SECTOR];
        fsinfo[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        fsinfo[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        fsinfo[488..492].copy_from_slice(&((g.clusters - used) as u32).to_le_bytes());
        fsinfo[492..496].copy_from_slice(&next.to_le_bytes());
        fsinfo[508..512].copy_from_slice(&0xaa55_0000u32.to_le_bytes());
        for base in [0, 6] {
            img[base * SECTOR..(base + 1) * SECTOR].copy_from_slice(&bs);
            img[(base + 1) * SECTOR..(base + 2) * SECTOR].copy_from_slice(&fsinfo);
            // Sector 2 of each boot record set carries only the signature.
            img[(base + 2) * SECTOR + 510] = 0x55;
            img[(base + 2) * SECTOR + 511] = 0xaa;
        }
        for k in 0..FATS {
            let off = (RESERVED_SECTORS + k * g.fat_sectors) * SECTOR;
            for (i, v) in fat.iter().enumerate() {
                img[off + 4 * i..off + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        Ok((img, (used * cb) as u64))
    }
}

/// An independent FAT32 reader (tests, `cargo xtask image --check`): validates the boot
/// sector, both FATs and every chain, and reads files by path.
pub struct Reader<'a> {
    img: &'a [u8],
    spc: usize,
    fat: Vec<u32>,
    data_off: usize,
    root: u32,
    clusters: usize,
}

impl<'a> Reader<'a> {
    pub fn new(img: &'a [u8]) -> Result<Reader<'a>, String> {
        let u16_at = |o: usize| u16::from_le_bytes([img[o], img[o + 1]]) as usize;
        let u32_at = |o: usize| u32::from_le_bytes(img[o..o + 4].try_into().unwrap()) as usize;
        if img.len() < SECTOR || img[510..512] != [0x55, 0xaa] || &img[82..90] != b"FAT32   " {
            return Err("not a FAT32 boot sector".into());
        }
        let bps = u16_at(11);
        let spc = img[13] as usize;
        let reserved = u16_at(14);
        let nfats = img[16] as usize;
        let total = u32_at(32);
        let fatsz = u32_at(36);
        let root = u32_at(44) as u32;
        if bps != SECTOR || !spc.is_power_of_two() || nfats == 0 || u16_at(17) != 0 {
            return Err("unsupported FAT32 geometry".into());
        }
        if total * SECTOR > img.len() {
            return Err("volume larger than the image".into());
        }
        let data_sec = reserved + nfats * fatsz;
        let clusters = (total - data_sec) / spc;
        if clusters < MIN_FAT32_CLUSTERS {
            return Err(format!("{clusters} clusters: that is FAT16, not FAT32"));
        }
        if (clusters + 2) * 4 > fatsz * SECTOR {
            return Err("FAT too small for the cluster count".into());
        }
        let fat_at = |k: usize| -> Vec<u32> {
            let off = (reserved + k * fatsz) * SECTOR;
            (0..clusters + 2)
                .map(|i| {
                    u32::from_le_bytes(img[off + 4 * i..off + 4 * i + 4].try_into().unwrap()) & EOC
                })
                .collect()
        };
        let fat = fat_at(0);
        for k in 1..nfats {
            if fat_at(k) != fat {
                return Err(format!("FAT copy {k} differs"));
            }
        }
        let fsinfo = u16_at(48) * SECTOR;
        if u32_at(fsinfo) != 0x4161_5252 || u32_at(fsinfo + 484) != 0x6141_7272 {
            return Err("bad FSInfo sector".into());
        }
        let r = Reader {
            img,
            spc,
            fat,
            data_off: data_sec * SECTOR,
            root,
            clusters,
        };
        // Free count in FSInfo matches the FAT.
        let free = r.fat[2..].iter().filter(|&&v| v == 0).count();
        if u32_at(fsinfo + 488) != free {
            return Err(format!(
                "FSInfo free count {} != {free}",
                u32_at(fsinfo + 488)
            ));
        }
        Ok(r)
    }

    fn chain(&self, first: u32) -> Result<Vec<u32>, String> {
        let mut v = Vec::new();
        let mut c = first;
        while c < 0x0fff_fff8 {
            if c < 2 || c as usize >= self.clusters + 2 || v.len() > self.clusters {
                return Err(format!("broken cluster chain at {c}"));
            }
            v.push(c);
            c = self.fat[c as usize];
        }
        Ok(v)
    }

    fn read_chain(&self, first: u32, len: Option<usize>) -> Result<Vec<u8>, String> {
        let cb = self.spc * SECTOR;
        let mut out = Vec::new();
        for c in self.chain(first)? {
            let off = self.data_off + (c as usize - 2) * cb;
            out.extend_from_slice(&self.img[off..off + cb]);
        }
        if let Some(n) = len {
            if n > out.len() || out.len() - n >= cb {
                return Err(format!(
                    "file size {n} does not match its {} clusters",
                    out.len() / cb
                ));
            }
            out.truncate(n);
        }
        Ok(out)
    }

    /// `(name as listed, is_dir, first cluster, size)` of a directory's entries.
    fn entries(&self, cluster: u32) -> Result<Vec<(String, bool, u32, usize)>, String> {
        let d = self.read_chain(cluster, None)?;
        let mut v = Vec::new();
        // Long-name units gathered so far (entries come last part first) and their checksum.
        let mut long: Vec<u16> = Vec::new();
        let mut long_sum = None;
        for e in d.chunks(32) {
            if e[0] == 0 {
                break;
            }
            if e[0] != 0xe5 && e[11] == ATTR_LFN {
                if e[0] & 0x40 != 0 {
                    long.clear();
                }
                let part: Vec<u16> = LFN_OFFSETS
                    .iter()
                    .map(|&o| u16::from_le_bytes([e[o], e[o + 1]]))
                    .collect();
                long.splice(0..0, part);
                long_sum = Some(e[13]);
                continue;
            }
            let pending = core::mem::take(&mut long);
            let pending_sum = long_sum.take();
            if e[0] == 0xe5 || e[11] & ATTR_VOLUME != 0 || e[0] == b'.' {
                continue;
            }
            let trim = |b: &[u8], lower: bool| {
                let s: String = b
                    .iter()
                    .map(|&c| c as char)
                    .collect::<String>()
                    .trim_end()
                    .to_string();
                if lower { s.to_ascii_lowercase() } else { s }
            };
            let mut name = trim(&e[0..8], e[12] & 0x08 != 0);
            let ext = trim(&e[8..11], e[12] & 0x10 != 0);
            if !ext.is_empty() {
                name = format!("{name}.{ext}");
            }
            let short: [u8; 11] = e[0..11].try_into().unwrap();
            if !pending.is_empty() && pending_sum == Some(lfn_checksum(&short)) {
                let end = pending
                    .iter()
                    .position(|&u| u == 0)
                    .unwrap_or(pending.len());
                name = String::from_utf16(&pending[..end])
                    .map_err(|_| "a long name that is not UTF-16".to_string())?;
            }
            let cl = (u16::from_le_bytes([e[20], e[21]]) as u32) << 16
                | u16::from_le_bytes([e[26], e[27]]) as u32;
            let size = u32::from_le_bytes(e[28..32].try_into().unwrap()) as usize;
            v.push((name, e[11] & ATTR_DIR != 0, cl, size));
        }
        Ok(v)
    }

    /// Reads the file at `path` (case-insensitive, as UEFI does).
    pub fn read(&self, path: &str) -> Result<Vec<u8>, String> {
        let mut cluster = self.root;
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for (i, comp) in comps.iter().enumerate() {
            let e = self
                .entries(cluster)?
                .into_iter()
                .find(|e| e.0.eq_ignore_ascii_case(comp))
                .ok_or_else(|| format!("{path}: {comp} not found"))?;
            if i + 1 == comps.len() {
                if e.1 {
                    return Err(format!("{path} is a directory"));
                }
                if e.3 == 0 {
                    return Ok(Vec::new());
                }
                return self.read_chain(e.2, Some(e.3));
            }
            if !e.1 {
                return Err(format!("{comp} is not a directory"));
            }
            cluster = e.2;
        }
        Err(format!("{path}: not a file"))
    }

    /// Every file path in the volume (lower/upper case as listed).
    pub fn list(&self) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let mut stack = vec![(String::new(), self.root)];
        while let Some((prefix, c)) = stack.pop() {
            for (name, dir, cl, _) in self.entries(c)? {
                let p = format!("{prefix}/{name}");
                if dir {
                    stack.push((p, cl));
                } else {
                    out.push(p);
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect()
    }

    #[test]
    fn short_names() {
        assert_eq!(short_name("BOOTAA64.EFI").unwrap(), (*b"BOOTAA64EFI", 0));
        assert_eq!(short_name("kernel").unwrap(), (*b"KERNEL     ", 0x08));
        assert_eq!(short_name("system.img").unwrap(), (*b"SYSTEM  IMG", 0x18));
        assert!(short_name("toolongname.txt").is_err());
        assert!(short_name("Mixed").is_err());
        assert!(short_name("a.b.c").is_err());
        assert!(short_name("").is_err());
    }

    #[test]
    fn long_names() {
        let mut b = Builder::new(64 << 20, 2048, "BOOT");
        let files = [
            ("/bcm2710-rpi-3-b.dtb", pattern(30_000, 4)),
            ("/overlays/disable-bt.dtbo", pattern(1_000, 5)),
            ("/overlays/disable-bt-pi5.dtbo", pattern(900, 6)),
            ("/kernel8.img", pattern(5_000, 7)),
            ("/LICENCE.broadcom", pattern(1_500, 8)),
            (
                "/brcmfmac43430-sdio.raspberrypi,3-model-b.txt",
                pattern(2_000, 9),
            ),
        ];
        for (p, d) in &files {
            b.add(p, d.clone()).unwrap();
        }
        // Many files in one directory (it grows past a cluster with long-name entries).
        for i in 0..40 {
            b.add(
                &format!("/many/a-rather-long-file-name-{i:02}.data"),
                vec![i as u8; 10],
            )
            .unwrap();
        }
        assert!(b.add("/bad:name", Vec::new()).is_err());
        assert!(b.add("/trailing.", Vec::new()).is_err());
        let (img, _) = b.build().unwrap();
        let r = Reader::new(&img).unwrap();
        for (p, d) in &files {
            assert_eq!(&r.read(p).unwrap(), d, "{p}");
        }
        for i in 0..40 {
            let p = format!("/many/a-rather-long-file-name-{i:02}.data");
            assert_eq!(r.read(&p).unwrap(), vec![i as u8; 10], "{p}");
        }
        let list = r.list().unwrap();
        assert!(
            list.contains(&"/overlays/disable-bt.dtbo".to_string()),
            "{list:?}"
        );
        assert_eq!(list.len(), files.len() + 40);
        // Aliases are unique: DISABL~1.DTB and DISABL~2.DTB.
        let n = names(&[
            Node::File("disable-bt.dtbo".into(), Vec::new()),
            Node::File("disable-bt-pi5.dtbo".into(), Vec::new()),
        ])
        .unwrap();
        assert_eq!(&n[0].short, b"DISABL~1DTB");
        assert_eq!(&n[1].short, b"DISABL~2DTB");
        assert_eq!(n[0].long.len(), 2);
    }

    #[test]
    fn geometry_is_fat32() {
        let g = geometry(64 << 20 >> 9).unwrap();
        assert_eq!(g.spc, 1);
        assert!(g.clusters >= MIN_FAT32_CLUSTERS);
        let g = geometry(512 << 20 >> 9).unwrap();
        assert_eq!(g.spc, 8);
        assert!(geometry(16 << 20 >> 9).is_err());
    }

    #[test]
    fn build_then_read_back() {
        let files = [
            ("/EFI/BOOT/BOOTAA64.EFI", pattern(48_000, 1)),
            ("/vibeos/kernel", pattern(640 * 1024 + 3, 2)),
            ("/vibeos/system.img", pattern(3 << 20, 3)),
            ("/vibeos/cmdline.txt", b"scale=150\n".to_vec()),
            ("/vibeos/empty", Vec::new()),
        ];
        let mut b = Builder::new(64 << 20, 2048, "VIBEOS-ESP");
        for (p, d) in &files {
            b.add(p, d.clone()).unwrap();
        }
        assert!(b.add("/vibeos/kernel", Vec::new()).is_err());
        assert!(b.add("/vibeos/kernel/x", Vec::new()).is_err());
        let (img, used) = b.build().unwrap();
        assert_eq!(img.len(), 64 << 20);
        let r = Reader::new(&img).unwrap();
        assert!(used >= (3 << 20) + 640 * 1024);
        for (p, d) in &files {
            assert_eq!(&r.read(p).unwrap(), d, "{p}");
            // Case-insensitive like the firmware.
            assert_eq!(&r.read(&p.to_ascii_uppercase()).unwrap(), d, "{p}");
        }
        assert_eq!(
            r.list().unwrap(),
            [
                "/EFI/BOOT/BOOTAA64.EFI",
                "/vibeos/cmdline.txt",
                "/vibeos/empty",
                "/vibeos/kernel",
                "/vibeos/system.img"
            ]
        );
        assert!(r.read("/vibeos/nothing").is_err());
        assert!(r.read("/vibeos").is_err());
        // A broken chain or a FAT copy mismatch is caught.
        let mut bad = img.clone();
        bad[32 * 512 + 4 * 10] = 0x55;
        let e = Reader::new(&bad).err().unwrap();
        assert!(e.contains("FAT copy"), "{e}");
    }

    #[test]
    fn full_volume_is_an_error() {
        let mut b = Builder::new(40 << 20, 0, "X");
        b.add("/big", vec![1; 40 << 20]).unwrap();
        assert!(b.build().is_err());
    }
}
