//! FAT12, FAT16 and FAT32 with long names (Microsoft's FAT specification, "FAT: General
//! Overview of On-Disk Format", and the VFAT long-name layout).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::{Dir, Disk, Entry, Error, Loc, SECTOR, Usage, le16, le32, name, put16, put32, time};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Fat12,
    Fat16,
    Fat32,
}

const ATTR_RO: u8 = 0x01;
const ATTR_HIDDEN: u8 = 0x02;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0f;
const REC: usize = 32;
/// FAT sectors kept in memory (written back on eviction and [`Fat::flush`]).
const CACHE: usize = 32;
const FSINFO_LEAD: u32 = 0x4161_5252;
const FSINFO_STRUCT: u32 = 0x6141_7272;

struct Cached {
    sector: u64,
    data: Vec<u8>,
    dirty: bool,
    used: u64,
}

pub struct Fat<D: Disk> {
    disk: D,
    kind: Kind,
    /// Bytes per filesystem sector, and disk sectors in one.
    bps: usize,
    spd: u64,
    /// Filesystem sectors per cluster, bytes per cluster.
    spc: u64,
    cb: usize,
    fat_start: u64,
    fat_sectors: u64,
    fats: u64,
    root_start: u64,
    root_sectors: u64,
    data_start: u64,
    /// Data clusters: valid cluster numbers are 2..clusters + 2.
    clusters: u32,
    root_cluster: u32,
    fsinfo: Option<u64>,
    cache: Vec<Cached>,
    tick: u64,
    free: Option<u32>,
    next_free: u32,
    label: Option<String>,
    /// The last chain position looked up: (first cluster, index, cluster).
    cursor: Option<(u32, u64, u32)>,
}

impl<D: Disk> Fat<D> {
    pub fn open(mut disk: D) -> Result<Fat<D>, (Error, D)> {
        let mut b = [0u8; SECTOR];
        if let Err(e) = disk.read(0, &mut b) {
            return Err((e, disk));
        }
        match Self::geometry(&b, disk.sectors()) {
            Err(e) => Err((e, disk)),
            Ok(mut f) => {
                f.disk = Some(disk);
                let mut fat = f.build();
                if let Err(e) = fat.load_label() {
                    return Err((e, fat.disk));
                }
                Ok(fat)
            }
        }
    }

    fn geometry(b: &[u8], disk_sectors: u64) -> Result<Geometry<D>, Error> {
        if &b[3..11] == b"EXFAT   " || le16(b, 510) != 0xaa55 || !(b[0] == 0xeb || b[0] == 0xe9) {
            return Err(Error::NotFat);
        }
        let bps = le16(b, 11) as usize;
        let spc = b[13] as u64;
        let reserved = le16(b, 14) as u64;
        let fats = b[16] as u64;
        let root_entries = le16(b, 17) as u64;
        let total = if le16(b, 19) != 0 {
            le16(b, 19) as u64
        } else {
            le32(b, 32) as u64
        };
        let fat_sectors = if le16(b, 22) != 0 {
            le16(b, 22) as u64
        } else {
            le32(b, 36) as u64
        };
        if !matches!(bps, 512 | 1024 | 2048 | 4096)
            || spc == 0
            || !spc.is_power_of_two()
            || reserved == 0
            || fats == 0
            || fat_sectors == 0
        {
            return Err(Error::NotFat);
        }
        let spd = (bps / SECTOR) as u64;
        if disk_sectors != 0 && total * spd > disk_sectors {
            return Err(Error::Corrupt(
                "the filesystem is larger than its partition",
            ));
        }
        let root_sectors = (root_entries * REC as u64).div_ceil(bps as u64);
        let data_start = reserved + fats * fat_sectors + root_sectors;
        if total <= data_start {
            return Err(Error::NotFat);
        }
        let clusters = ((total - data_start) / spc) as u32;
        let kind = if clusters < 4085 {
            Kind::Fat12
        } else if clusters < 65525 {
            Kind::Fat16
        } else {
            Kind::Fat32
        };
        // The FAT must hold an entry for every cluster.
        let need = match kind {
            Kind::Fat12 => (clusters as u64 + 2) * 3 / 2,
            Kind::Fat16 => (clusters as u64 + 2) * 2,
            Kind::Fat32 => (clusters as u64 + 2) * 4,
        };
        if fat_sectors * (bps as u64) < need {
            return Err(Error::Corrupt("FAT too small for its clusters"));
        }
        let (root_cluster, fsinfo) = if kind == Kind::Fat32 {
            if root_entries != 0 {
                return Err(Error::Corrupt("FAT32 with a fixed root directory"));
            }
            let fi = le16(b, 48) as u64;
            (
                le32(b, 44),
                (fi != 0 && fi != 0xffff && fi < reserved).then_some(fi),
            )
        } else {
            (0, None)
        };
        let label_at = if kind == Kind::Fat32 { 66 } else { 38 };
        let label = (b[label_at] == 0x29)
            .then(|| name::display_short(&b[label_at + 5..label_at + 16], 0))
            .filter(|l| !l.is_empty() && l != "NO NAME");
        Ok(Geometry {
            disk: None,
            kind,
            bps,
            spd,
            spc,
            fat_start: reserved,
            fat_sectors,
            fats,
            root_start: reserved + fats * fat_sectors,
            root_sectors,
            data_start,
            clusters,
            root_cluster,
            fsinfo,
            label,
        })
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            Kind::Fat12 => "FAT12",
            Kind::Fat16 => "FAT16",
            Kind::Fat32 => "FAT32",
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub fn root(&self) -> Dir {
        Dir::chain(self.root_cluster)
    }

    pub fn dir_of(&self, e: &Entry) -> Result<Dir, Error> {
        if !e.dir {
            return Err(Error::NotDir);
        }
        Ok(if e.cluster == 0 {
            self.root()
        } else {
            Dir::chain(e.cluster)
        })
    }

    pub fn into_disk(self) -> D {
        self.disk
    }

    // ---- disk access in filesystem sectors -------------------------------------------------

    fn rd(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.disk.read(sector * self.spd, buf)
    }

    fn wr(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
        self.disk.write(sector * self.spd, buf)
    }

    // ---- the FAT ----------------------------------------------------------------------------

    /// The cache slot holding FAT sector `rel` (relative to the first FAT).
    fn fat_slot(&mut self, rel: u64) -> Result<usize, Error> {
        self.tick += 1;
        if let Some(i) = self.cache.iter().position(|c| c.sector == rel) {
            self.cache[i].used = self.tick;
            return Ok(i);
        }
        if rel >= self.fat_sectors {
            return Err(Error::Corrupt("cluster number beyond the FAT"));
        }
        let mut data = vec![0u8; self.bps];
        self.rd(self.fat_start + rel, &mut data)?;
        let c = Cached {
            sector: rel,
            data,
            dirty: false,
            used: self.tick,
        };
        if self.cache.len() < CACHE {
            self.cache.push(c);
            return Ok(self.cache.len() - 1);
        }
        let victim = (0..self.cache.len())
            .min_by_key(|&i| self.cache[i].used)
            .unwrap();
        self.write_back(victim)?;
        self.cache[victim] = c;
        Ok(victim)
    }

    /// Writes cached FAT sector `i` to every FAT copy if it changed.
    fn write_back(&mut self, i: usize) -> Result<(), Error> {
        if !self.cache[i].dirty {
            return Ok(());
        }
        let rel = self.cache[i].sector;
        let data = core::mem::take(&mut self.cache[i].data);
        let mut r = Ok(());
        for k in 0..self.fats {
            r = r.and(self.wr(self.fat_start + k * self.fat_sectors + rel, &data));
        }
        self.cache[i].data = data;
        r?;
        self.cache[i].dirty = false;
        Ok(())
    }

    fn fat_byte(&mut self, off: u64) -> Result<u8, Error> {
        let i = self.fat_slot(off / self.bps as u64)?;
        Ok(self.cache[i].data[(off % self.bps as u64) as usize])
    }

    fn set_fat_byte(&mut self, off: u64, v: u8) -> Result<(), Error> {
        let i = self.fat_slot(off / self.bps as u64)?;
        self.cache[i].data[(off % self.bps as u64) as usize] = v;
        self.cache[i].dirty = true;
        Ok(())
    }

    fn fat_get(&mut self, c: u32) -> Result<u32, Error> {
        let bps = self.bps as u64;
        match self.kind {
            Kind::Fat12 => {
                let off = c as u64 + c as u64 / 2;
                let v = self.fat_byte(off)? as u32 | (self.fat_byte(off + 1)? as u32) << 8;
                Ok(if c & 1 == 1 { v >> 4 } else { v & 0xfff })
            }
            Kind::Fat16 => {
                let off = c as u64 * 2;
                let i = self.fat_slot(off / bps)?;
                Ok(le16(&self.cache[i].data, (off % bps) as usize) as u32)
            }
            Kind::Fat32 => {
                let off = c as u64 * 4;
                let i = self.fat_slot(off / bps)?;
                Ok(le32(&self.cache[i].data, (off % bps) as usize) & 0x0fff_ffff)
            }
        }
    }

    fn fat_set(&mut self, c: u32, v: u32) -> Result<(), Error> {
        let bps = self.bps as u64;
        match self.kind {
            Kind::Fat12 => {
                let off = c as u64 + c as u64 / 2;
                let old = self.fat_byte(off)? as u32 | (self.fat_byte(off + 1)? as u32) << 8;
                let new = if c & 1 == 1 {
                    (old & 0x000f) | (v & 0xfff) << 4
                } else {
                    (old & 0xf000) | (v & 0xfff)
                };
                self.set_fat_byte(off, new as u8)?;
                self.set_fat_byte(off + 1, (new >> 8) as u8)
            }
            Kind::Fat16 => {
                let off = c as u64 * 2;
                let i = self.fat_slot(off / bps)?;
                put16(&mut self.cache[i].data, (off % bps) as usize, v as u16);
                self.cache[i].dirty = true;
                Ok(())
            }
            Kind::Fat32 => {
                let off = c as u64 * 4;
                let i = self.fat_slot(off / bps)?;
                let at = (off % bps) as usize;
                let keep = le32(&self.cache[i].data, at) & 0xf000_0000;
                put32(&mut self.cache[i].data, at, keep | (v & 0x0fff_ffff));
                self.cache[i].dirty = true;
                Ok(())
            }
        }
    }

    fn eoc(&self) -> u32 {
        match self.kind {
            Kind::Fat12 => 0xfff,
            Kind::Fat16 => 0xffff,
            Kind::Fat32 => 0x0fff_ffff,
        }
    }

    fn is_eoc(&self, v: u32) -> bool {
        v >= match self.kind {
            Kind::Fat12 => 0xff8,
            Kind::Fat16 => 0xfff8,
            Kind::Fat32 => 0x0fff_fff8,
        }
    }

    fn valid(&self, c: u32) -> bool {
        c >= 2 && c < self.clusters + 2
    }

    /// The cluster after `c` in its chain (`None`: the end).
    fn next(&mut self, c: u32) -> Result<Option<u32>, Error> {
        let v = self.fat_get(c)?;
        if self.is_eoc(v) {
            Ok(None)
        } else if self.valid(v) {
            Ok(Some(v))
        } else {
            Err(Error::Corrupt("a cluster chain leads nowhere"))
        }
    }

    /// Cluster number `idx` of the chain starting at `first` (`None`: the chain is shorter).
    fn cluster_at(&mut self, first: u32, idx: u64) -> Result<Option<u32>, Error> {
        if !self.valid(first) {
            return Err(Error::Corrupt("a file starts at an invalid cluster"));
        }
        let (mut i, mut c) = match self.cursor {
            Some((f, i, c)) if f == first && i <= idx => (i, c),
            _ => (0, first),
        };
        while i < idx {
            match self.next(c)? {
                Some(n) => c = n,
                None => return Ok(None),
            }
            i += 1;
            if i > self.clusters as u64 {
                return Err(Error::Corrupt("a cluster chain loops"));
            }
        }
        self.cursor = Some((first, idx, c));
        Ok(Some(c))
    }

    fn cluster_sector(&self, c: u32) -> u64 {
        self.data_start + (c as u64 - 2) * self.spc
    }

    /// A free cluster, marked as the end of a chain (and linked after `prev`).
    fn alloc(&mut self, prev: Option<u32>) -> Result<u32, Error> {
        if self.free == Some(0) {
            return Err(Error::NoSpace);
        }
        let start = if self.valid(self.next_free) {
            self.next_free
        } else {
            2
        };
        let mut c = start;
        loop {
            if self.fat_get(c)? == 0 {
                break;
            }
            c += 1;
            if c >= self.clusters + 2 {
                c = 2;
            }
            if c == start {
                self.free = Some(0);
                return Err(Error::NoSpace);
            }
        }
        self.fat_set(c, self.eoc())?;
        if let Some(p) = prev {
            self.fat_set(p, c)?;
        }
        self.free = self.free.map(|f| f.saturating_sub(1));
        self.next_free = c + 1;
        Ok(c)
    }

    fn free_chain(&mut self, mut c: u32) -> Result<(), Error> {
        let mut n = 0;
        while self.valid(c) {
            let next = self.fat_get(c)?;
            self.fat_set(c, 0)?;
            self.free = self.free.map(|f| f + 1);
            n += 1;
            if self.is_eoc(next) || n > self.clusters {
                break;
            }
            c = next;
        }
        self.cursor = None;
        Ok(())
    }

    fn zero_cluster(&mut self, c: u32) -> Result<(), Error> {
        let z = vec![0u8; self.cb];
        self.wr(self.cluster_sector(c), &z)
    }

    // ---- directory records ------------------------------------------------------------------

    fn fixed_root(&self, dir: u32) -> bool {
        dir == 0 && self.kind != Kind::Fat32
    }

    /// Every record of a directory, in order.
    fn records(&mut self, dir: u32) -> Result<Vec<[u8; REC]>, Error> {
        let mut raw = Vec::new();
        if self.fixed_root(dir) {
            raw = vec![0u8; self.root_sectors as usize * self.bps];
            self.rd(self.root_start, &mut raw)?;
        } else {
            let mut c = dir;
            let mut n = 0;
            loop {
                if !self.valid(c) {
                    return Err(Error::Corrupt("a directory at an invalid cluster"));
                }
                let at = raw.len();
                raw.resize(at + self.cb, 0);
                let s = self.cluster_sector(c);
                self.rd(s, &mut raw[at..])?;
                n += 1;
                match self.next(c)? {
                    Some(x) if n <= self.clusters => c = x,
                    Some(_) => return Err(Error::Corrupt("a directory chain loops")),
                    None => break,
                }
            }
        }
        Ok(raw.chunks(REC).map(|r| r.try_into().unwrap()).collect())
    }

    /// The filesystem sector and offset of record `index` of `dir`.
    fn record_pos(&mut self, dir: u32, index: u32) -> Result<(u64, usize), Error> {
        let byte = index as u64 * REC as u64;
        if self.fixed_root(dir) {
            if byte >= self.root_sectors * self.bps as u64 {
                return Err(Error::NoSpace);
            }
            return Ok((
                self.root_start + byte / self.bps as u64,
                (byte % self.bps as u64) as usize,
            ));
        }
        let c = self
            .cluster_at(dir, byte / self.cb as u64)?
            .ok_or(Error::Corrupt("a directory record past its chain"))?;
        let in_c = byte % self.cb as u64;
        Ok((
            self.cluster_sector(c) + in_c / self.bps as u64,
            (in_c % self.bps as u64) as usize,
        ))
    }

    fn write_record(&mut self, dir: u32, index: u32, rec: &[u8; REC]) -> Result<(), Error> {
        let (s, off) = self.record_pos(dir, index)?;
        let mut sec = vec![0u8; self.bps];
        self.rd(s, &mut sec)?;
        sec[off..off + REC].copy_from_slice(rec);
        self.wr(s, &sec)
    }

    fn read_record(&mut self, dir: u32, index: u32) -> Result<[u8; REC], Error> {
        let (s, off) = self.record_pos(dir, index)?;
        let mut sec = vec![0u8; self.bps];
        self.rd(s, &mut sec)?;
        Ok(sec[off..off + REC].try_into().unwrap())
    }

    fn load_label(&mut self) -> Result<(), Error> {
        let root = self.root().cluster;
        for r in self.records(root)? {
            if r[0] == 0 {
                break;
            }
            if r[0] != 0xe5 && r[11] & ATTR_LFN != ATTR_LFN && r[11] & ATTR_VOLUME != 0 {
                let l = name::display_short(&r[..11], 0);
                if !l.is_empty() {
                    self.label = Some(l);
                }
                break;
            }
        }
        Ok(())
    }

    fn entry_from(
        &self,
        dir: u32,
        index: u32,
        r: &[u8; REC],
        long: Option<(String, u32)>,
    ) -> Entry {
        let hi = if self.kind == Kind::Fat32 {
            le16(r, 20) as u32
        } else {
            0
        };
        let cluster = hi << 16 | le16(r, 26) as u32;
        let is_dir = r[11] & ATTR_DIR != 0;
        let (name, extra) = long.unwrap_or_else(|| (name::display_short(&r[..11], r[12]), 0));
        Entry {
            name,
            dir: is_dir,
            size: if is_dir { 0 } else { le32(r, 28) as u64 },
            mtime: time::from_fat(le16(r, 24), le16(r, 22), 0),
            ctime: time::from_fat(le16(r, 16), le16(r, 14), r[13]),
            read_only: r[11] & ATTR_RO != 0,
            hidden: r[11] & ATTR_HIDDEN != 0,
            cluster,
            contig: false,
            valid: if is_dir { 0 } else { le32(r, 28) as u64 },
            loc: Loc { dir, index, extra },
        }
    }

    pub fn list(&mut self, dir: Dir) -> Result<Vec<Entry>, Error> {
        let recs = self.records(dir.cluster)?;
        let mut out = Vec::new();
        // The long name being gathered: its parts, checksum, first record.
        let mut lfn: Option<LongName> = None;
        for (i, r) in recs.iter().enumerate() {
            if r[0] == 0 {
                break;
            }
            if r[0] == 0xe5 {
                lfn = None;
                continue;
            }
            if r[11] & 0x3f == ATTR_LFN {
                let ord = (r[0] & 0x1f) as usize;
                if r[0] & 0x40 != 0 && ord > 0 {
                    lfn = Some((vec![None; ord], r[13], i));
                }
                if let Some((parts, chk, _)) = &mut lfn
                    && ord >= 1
                    && ord <= parts.len()
                    && r[13] == *chk
                {
                    let mut u = [0u16; 13];
                    for (k, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                        .iter()
                        .enumerate()
                    {
                        u[k] = le16(r, *at);
                    }
                    parts[ord - 1] = Some(u);
                } else {
                    lfn = None;
                }
                continue;
            }
            let taken = lfn.take();
            if r[11] & ATTR_VOLUME != 0 || r[0] == b'.' {
                continue;
            }
            let short: [u8; 11] = r[..11].try_into().unwrap();
            let long = taken.and_then(|(parts, chk, start)| {
                if chk != name::checksum(&short) || start + parts.len() != i {
                    return None;
                }
                let mut u = Vec::with_capacity(parts.len() * 13);
                for p in parts {
                    u.extend_from_slice(&p?);
                }
                let end = u.iter().position(|&c| c == 0).unwrap_or(u.len());
                let s = String::from_utf16_lossy(&u[..end]);
                Some((s, (i - start) as u32))
            });
            out.push(self.entry_from(dir.cluster, i as u32, r, long));
        }
        Ok(out)
    }

    pub fn lookup(&mut self, dir: Dir, n: &str) -> Result<Entry, Error> {
        self.list(dir)?
            .into_iter()
            .find(|e| name::same(&e.name, n))
            .ok_or(Error::NotFound)
    }

    // ---- file data --------------------------------------------------------------------------

    pub fn read(&mut self, e: &Entry, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        if e.dir {
            return Err(Error::IsDir);
        }
        if offset >= e.size || buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min((e.size - offset) as usize);
        let cb = self.cb as u64;
        let mut done = 0usize;
        while done < n {
            let pos = offset + done as u64;
            let c = self
                .cluster_at(e.cluster, pos / cb)?
                .ok_or(Error::Corrupt("a file shorter than its size"))?;
            let in_c = (pos % cb) as usize;
            if in_c == 0 && n - done >= self.cb {
                // Whole clusters: as many contiguous ones as wanted in one read.
                let mut run = 1u64;
                let max = ((n - done) / self.cb) as u64;
                let mut last = c;
                while run < max {
                    match self.next(last)? {
                        Some(x) if x == last + 1 => {
                            last = x;
                            run += 1;
                        }
                        _ => break,
                    }
                }
                let bytes = (run * cb) as usize;
                let s = self.cluster_sector(c);
                self.rd(s, &mut buf[done..done + bytes])?;
                self.cursor = Some((e.cluster, pos / cb + run - 1, last));
                done += bytes;
                continue;
            }
            // Part of a cluster: its sectors around the range.
            let take = (self.cb - in_c).min(n - done);
            let first_sec = in_c / self.bps;
            let last_sec = (in_c + take - 1) / self.bps;
            let mut tmp = vec![0u8; (last_sec - first_sec + 1) * self.bps];
            let s = self.cluster_sector(c) + first_sec as u64;
            self.rd(s, &mut tmp)?;
            let from = in_c - first_sec * self.bps;
            buf[done..done + take].copy_from_slice(&tmp[from..from + take]);
            done += take;
        }
        Ok(n)
    }

    /// Makes the chain of `e` hold `bytes` (allocating; `e.cluster` set for a first cluster).
    fn ensure_len(&mut self, e: &mut Entry, bytes: u64) -> Result<(), Error> {
        let need = bytes.div_ceil(self.cb as u64);
        if need == 0 {
            return Ok(());
        }
        if e.cluster == 0 {
            e.cluster = self.alloc(None)?;
        }
        // The last cluster of the chain and its index.
        let (mut idx, mut c) = match self.cursor {
            Some((f, i, c)) if f == e.cluster => (i, c),
            _ => (0, e.cluster),
        };
        while let Some(n) = self.next(c)? {
            c = n;
            idx += 1;
            if idx > self.clusters as u64 {
                return Err(Error::Corrupt("a cluster chain loops"));
            }
        }
        while idx + 1 < need {
            c = self.alloc(Some(c))?;
            idx += 1;
        }
        self.cursor = Some((e.cluster, idx, c));
        Ok(())
    }

    pub fn write(
        &mut self,
        e: &mut Entry,
        offset: u64,
        data: &[u8],
        now: u64,
    ) -> Result<usize, Error> {
        if e.dir {
            return Err(Error::IsDir);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset + data.len() as u64;
        if end > u32::MAX as u64 {
            return Err(Error::TooBig);
        }
        if offset > e.size {
            // The gap reads as zeros.
            let zeros = vec![0u8; 64 << 10];
            let mut at = e.size;
            while at < offset {
                let n = ((offset - at) as usize).min(zeros.len());
                self.write_data(e, at, &zeros[..n])?;
                at += n as u64;
                e.size = at;
            }
        }
        self.write_data(e, offset, data)?;
        e.size = e.size.max(end);
        e.valid = e.size;
        e.mtime = now;
        self.update_record(e)?;
        Ok(data.len())
    }

    /// Writes `data` at `offset` of the chain (made long enough), without touching the record.
    fn write_data(&mut self, e: &mut Entry, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.ensure_len(e, offset + data.len() as u64)?;
        let cb = self.cb as u64;
        let mut done = 0usize;
        while done < data.len() {
            let pos = offset + done as u64;
            let c = self
                .cluster_at(e.cluster, pos / cb)?
                .ok_or(Error::Corrupt("a chain shorter than allocated"))?;
            let in_c = (pos % cb) as usize;
            if in_c == 0 && data.len() - done >= self.cb {
                let mut run = 1u64;
                let max = ((data.len() - done) / self.cb) as u64;
                let mut last = c;
                while run < max {
                    match self.next(last)? {
                        Some(x) if x == last + 1 => {
                            last = x;
                            run += 1;
                        }
                        _ => break,
                    }
                }
                let bytes = (run * cb) as usize;
                let s = self.cluster_sector(c);
                self.wr(s, &data[done..done + bytes])?;
                self.cursor = Some((e.cluster, pos / cb + run - 1, last));
                done += bytes;
                continue;
            }
            let take = (self.cb - in_c).min(data.len() - done);
            let first_sec = in_c / self.bps;
            let last_sec = (in_c + take - 1) / self.bps;
            let mut tmp = vec![0u8; (last_sec - first_sec + 1) * self.bps];
            let s = self.cluster_sector(c) + first_sec as u64;
            let from = in_c - first_sec * self.bps;
            // Partial sectors keep what they held.
            if from != 0 || !take.is_multiple_of(self.bps) {
                self.rd(s, &mut tmp)?;
            }
            tmp[from..from + take].copy_from_slice(&data[done..done + take]);
            self.wr(s, &tmp)?;
            done += take;
        }
        Ok(())
    }

    fn update_record(&mut self, e: &Entry) -> Result<(), Error> {
        let mut r = self.read_record(e.loc.dir, e.loc.index)?;
        put16(
            &mut r,
            20,
            if self.kind == Kind::Fat32 {
                (e.cluster >> 16) as u16
            } else {
                0
            },
        );
        put16(&mut r, 26, e.cluster as u16);
        if !e.dir {
            put32(&mut r, 28, e.size as u32);
            r[11] |= ATTR_ARCHIVE;
        }
        let (d, t, _) = time::to_fat(e.mtime);
        put16(&mut r, 24, d);
        put16(&mut r, 22, t);
        put16(&mut r, 18, d);
        self.write_record(e.loc.dir, e.loc.index, &r)
    }

    pub fn truncate(&mut self, e: &mut Entry, size: u64, now: u64) -> Result<(), Error> {
        if e.dir {
            return Err(Error::IsDir);
        }
        if size > u32::MAX as u64 {
            return Err(Error::TooBig);
        }
        if size > e.size {
            let zeros = vec![0u8; 64 << 10];
            let mut at = e.size;
            while at < size {
                let n = ((size - at) as usize).min(zeros.len());
                self.write_data(e, at, &zeros[..n])?;
                at += n as u64;
            }
        } else if e.cluster != 0 {
            let keep = size.div_ceil(self.cb as u64);
            if keep == 0 {
                let first = e.cluster;
                self.free_chain(first)?;
                e.cluster = 0;
            } else {
                let last = self
                    .cluster_at(e.cluster, keep - 1)?
                    .ok_or(Error::Corrupt("a file shorter than its size"))?;
                if let Some(rest) = self.next(last)? {
                    self.fat_set(last, self.eoc())?;
                    self.free_chain(rest)?;
                }
            }
        }
        e.size = size;
        e.valid = e.size;
        e.mtime = now;
        self.cursor = None;
        self.update_record(e)
    }

    pub fn set_times(
        &mut self,
        e: &mut Entry,
        ctime: Option<u64>,
        mtime: Option<u64>,
    ) -> Result<(), Error> {
        let mut r = self.read_record(e.loc.dir, e.loc.index)?;
        if let Some(c) = ctime {
            let (d, t, tenth) = time::to_fat(c);
            put16(&mut r, 16, d);
            put16(&mut r, 14, t);
            r[13] = tenth;
            e.ctime = c;
        }
        if let Some(m) = mtime {
            let (d, t, _) = time::to_fat(m);
            put16(&mut r, 24, d);
            put16(&mut r, 22, t);
            e.mtime = m;
        }
        self.write_record(e.loc.dir, e.loc.index, &r)
    }

    // ---- creating, removing, renaming ---------------------------------------------------------

    /// The short name to use for `n` in a directory whose records are `recs`, and whether
    /// long-name records are needed.
    fn short_for(n: &str, recs: &[[u8; REC]]) -> Result<([u8; 11], bool), Error> {
        let taken = |s: &[u8; 11]| {
            recs.iter()
                .take_while(|r| r[0] != 0)
                .any(|r| r[0] != 0xe5 && r[11] & 0x3f != ATTR_LFN && &r[..11] == s)
        };
        if let Some(s) = name::short_exact(n)
            && !taken(&s)
        {
            return Ok((s, false));
        }
        let (basis, _) = name::short_basis(n);
        for k in 1..1_000_000 {
            let s = name::with_tail(&basis, k);
            if !taken(&s) {
                return Ok((s, true));
            }
        }
        Err(Error::NoSpace)
    }

    /// Finds `count` consecutive free records in `dir` (growing it when it is a chain);
    /// returns the first's index.
    fn free_records(&mut self, dir: u32, count: usize) -> Result<u32, Error> {
        let recs = self.records(dir)?;
        // Free records: deleted ones, and everything from the first end marker on.
        let end = recs.iter().position(|r| r[0] == 0).unwrap_or(recs.len());
        let free = |i: usize| i >= end || recs[i][0] == 0xe5;
        let mut run = 0usize;
        for i in 0..recs.len() {
            if free(i) {
                run += 1;
                if run == count {
                    return Ok((i + 1 - count) as u32);
                }
            } else {
                run = 0;
            }
        }
        if self.fixed_root(dir) {
            return Err(Error::NoSpace);
        }
        // The free run at the end (`run` records) continues into new clusters.
        let start = recs.len() - run;
        let per = self.cb / REC;
        let mut have = recs.len() - start;
        let mut last = self
            .cluster_at(dir, (recs.len() / per - 1) as u64)?
            .ok_or(Error::Corrupt("a directory chain"))?;
        while have < count {
            let c = self.alloc(Some(last))?;
            self.zero_cluster(c)?;
            last = c;
            have += per;
        }
        self.cursor = None;
        Ok(start as u32)
    }

    fn short_record(
        short: &[u8; 11],
        attr: u8,
        cluster: u32,
        size: u32,
        ctime: u64,
        mtime: u64,
        fat32: bool,
    ) -> [u8; REC] {
        let mut r = [0u8; REC];
        r[..11].copy_from_slice(short);
        r[11] = attr;
        let (cd, ct, tenth) = time::to_fat(ctime);
        r[13] = tenth;
        put16(&mut r, 14, ct);
        put16(&mut r, 16, cd);
        let (md, mt, _) = time::to_fat(mtime);
        put16(&mut r, 18, md);
        put16(&mut r, 20, if fat32 { (cluster >> 16) as u16 } else { 0 });
        put16(&mut r, 22, mt);
        put16(&mut r, 24, md);
        put16(&mut r, 26, cluster as u16);
        put32(&mut r, 28, size);
        r
    }

    /// Writes a new entry named `n` in `dir` for an object with the given attributes.
    #[allow(clippy::too_many_arguments)]
    fn add_entry(
        &mut self,
        dir: u32,
        n: &str,
        attr: u8,
        cluster: u32,
        size: u32,
        ctime: u64,
        mtime: u64,
    ) -> Result<Loc, Error> {
        let recs = self.records(dir)?;
        let (short, long) = Self::short_for(n, &recs)?;
        let parts = if long { name::lfn_parts(n) } else { Vec::new() };
        let start = self.free_records(dir, parts.len() + 1)?;
        let chk = name::checksum(&short);
        let count = parts.len();
        for (k, part) in parts.iter().rev().enumerate() {
            let ord = (count - k) as u8 | if k == 0 { 0x40 } else { 0 };
            let mut r = [0u8; REC];
            r[0] = ord;
            r[11] = ATTR_LFN;
            r[13] = chk;
            for (i, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .iter()
                .enumerate()
            {
                put16(&mut r, *at, part[i]);
            }
            self.write_record(dir, start + k as u32, &r)?;
        }
        let rec = Self::short_record(
            &short,
            attr,
            cluster,
            size,
            ctime,
            mtime,
            self.kind == Kind::Fat32,
        );
        let index = start + count as u32;
        self.write_record(dir, index, &rec)?;
        Ok(Loc {
            dir,
            index,
            extra: count as u32,
        })
    }

    pub fn create(&mut self, dir: Dir, n: &str, is_dir: bool, now: u64) -> Result<Entry, Error> {
        name::check(n)?;
        if self.lookup(dir, n).is_ok() {
            return Err(Error::Exists);
        }
        let mut cluster = 0;
        if is_dir {
            cluster = self.alloc(None)?;
            self.zero_cluster(cluster)?;
            let fat32 = self.kind == Kind::Fat32;
            let dot = Self::short_record(b".          ", ATTR_DIR, cluster, 0, now, now, fat32);
            let parent = if dir.cluster == self.root().cluster {
                0
            } else {
                dir.cluster
            };
            let dotdot = Self::short_record(b"..         ", ATTR_DIR, parent, 0, now, now, fat32);
            self.write_record(cluster, 0, &dot)?;
            self.write_record(cluster, 1, &dotdot)?;
        }
        let attr = if is_dir { ATTR_DIR } else { ATTR_ARCHIVE };
        let loc = match self.add_entry(dir.cluster, n, attr, cluster, 0, now, now) {
            Ok(l) => l,
            Err(e) => {
                if cluster != 0 {
                    let _ = self.free_chain(cluster);
                }
                return Err(e);
            }
        };
        let r = self.read_record(loc.dir, loc.index)?;
        let mut e = self.entry_from(dir.cluster, loc.index, &r, None);
        e.name = String::from(n);
        e.loc = loc;
        Ok(e)
    }

    /// Marks `loc`'s records as deleted.
    fn drop_records(&mut self, loc: Loc) -> Result<(), Error> {
        for i in loc.index - loc.extra..=loc.index {
            let mut r = self.read_record(loc.dir, i)?;
            r[0] = 0xe5;
            self.write_record(loc.dir, i, &r)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, e: &Entry) -> Result<(), Error> {
        if e.dir {
            if e.cluster == 0 || e.cluster == self.root().cluster {
                return Err(Error::Corrupt("removing the root"));
            }
            if !self.list(Dir::chain(e.cluster))?.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        self.drop_records(e.loc)?;
        if e.cluster != 0 {
            self.free_chain(e.cluster)?;
        }
        Ok(())
    }

    /// The parent of directory `d` (`None` for the root).
    fn parent(&mut self, d: u32) -> Result<Option<u32>, Error> {
        if d == self.root().cluster {
            return Ok(None);
        }
        let r = self.read_record(d, 1)?;
        if &r[..2] != b".." {
            return Err(Error::Corrupt("a directory without '..'"));
        }
        let hi = if self.kind == Kind::Fat32 {
            le16(&r, 20) as u32
        } else {
            0
        };
        let p = hi << 16 | le16(&r, 26) as u32;
        Ok(Some(if p == 0 { self.root().cluster } else { p }))
    }

    pub fn rename(&mut self, e: &Entry, to: Dir, n: &str, now: u64) -> Result<Entry, Error> {
        name::check(n)?;
        if e.dir {
            // Not into itself or below it.
            let mut d = Some(to.cluster);
            let mut steps = 0;
            while let Some(x) = d {
                if x == e.cluster {
                    return Err(Error::Loop);
                }
                d = self.parent(x)?;
                steps += 1;
                if steps > 4096 {
                    return Err(Error::Corrupt("directories loop"));
                }
            }
        }
        if let Ok(x) = self.lookup(to, n)
            && x.loc != e.loc
        {
            if x.dir || e.dir {
                return Err(Error::Exists);
            }
            self.remove(&x)?;
        }
        let old = self.read_record(e.loc.dir, e.loc.index)?;
        let attr = old[11];
        let size = if e.dir { 0 } else { e.size as u32 };
        // The new records first, then the old ones go: never no entry at all (a case change
        // of the same name gets a short alias of its own while the old one still exists).
        let loc = self.add_entry(to.cluster, n, attr, e.cluster, size, e.ctime, now)?;
        self.drop_records(e.loc)?;
        if e.dir && e.loc.dir != to.cluster {
            let mut r = self.read_record(e.cluster, 1)?;
            let parent = if to.cluster == self.root().cluster {
                0
            } else {
                to.cluster
            };
            put16(
                &mut r,
                20,
                if self.kind == Kind::Fat32 {
                    (parent >> 16) as u16
                } else {
                    0
                },
            );
            put16(&mut r, 26, parent as u16);
            self.write_record(e.cluster, 1, &r)?;
        }
        let mut out = e.clone();
        out.name = String::from(n);
        out.loc = loc;
        out.mtime = now;
        Ok(out)
    }

    // ---- usage and flushing -----------------------------------------------------------------

    pub fn usage(&mut self) -> Result<Usage, Error> {
        if self.free.is_none() {
            let mut n = 0;
            for c in 2..self.clusters + 2 {
                if self.fat_get(c)? == 0 {
                    n += 1;
                }
            }
            self.free = Some(n);
        }
        Ok(Usage {
            cluster_bytes: self.cb as u32,
            clusters: self.clusters,
            free: self.free.unwrap_or(0),
        })
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        for i in 0..self.cache.len() {
            self.write_back(i)?;
        }
        if let (Some(s), Some(free)) = (self.fsinfo, self.free) {
            let mut b = vec![0u8; self.bps];
            self.rd(s, &mut b)?;
            if le32(&b, 0) == FSINFO_LEAD && le32(&b, 484) == FSINFO_STRUCT {
                put32(&mut b, 488, free);
                put32(&mut b, 492, self.next_free);
                self.wr(s, &b)?;
            }
        }
        Ok(())
    }
}

/// A long name being gathered from its records: the parts, the checksum, the first record.
type LongName = (Vec<Option<[u16; 13]>>, u8, usize);

/// What the boot sector says, before the disk is attached.
struct Geometry<D> {
    disk: Option<D>,
    kind: Kind,
    bps: usize,
    spd: u64,
    spc: u64,
    fat_start: u64,
    fat_sectors: u64,
    fats: u64,
    root_start: u64,
    root_sectors: u64,
    data_start: u64,
    clusters: u32,
    root_cluster: u32,
    fsinfo: Option<u64>,
    label: Option<String>,
}

impl<D: Disk> Geometry<D> {
    fn build(self) -> Fat<D> {
        let mut f = Fat {
            disk: self.disk.expect("disk attached"),
            kind: self.kind,
            bps: self.bps,
            spd: self.spd,
            spc: self.spc,
            cb: self.bps * self.spc as usize,
            fat_start: self.fat_start,
            fat_sectors: self.fat_sectors,
            fats: self.fats,
            root_start: self.root_start,
            root_sectors: self.root_sectors,
            data_start: self.data_start,
            clusters: self.clusters,
            root_cluster: self.root_cluster,
            fsinfo: self.fsinfo,
            cache: Vec::new(),
            tick: 0,
            free: None,
            next_free: 2,
            label: self.label,
            cursor: None,
        };
        // FSInfo's hints, when they look sane.
        if let Some(s) = f.fsinfo {
            let mut b = vec![0u8; f.bps];
            if f.rd(s, &mut b).is_ok()
                && le32(&b, 0) == FSINFO_LEAD
                && le32(&b, 484) == FSINFO_STRUCT
            {
                let free = le32(&b, 488);
                if free <= f.clusters {
                    f.free = Some(free);
                }
                let nf = le32(&b, 492);
                if f.valid(nf) {
                    f.next_free = nf;
                }
            }
        }
        f
    }
}
