//! exFAT (Microsoft's exFAT file system specification, published 2019): the boot sector, the
//! FAT, the allocation bitmap, the up-case table, directory entry sets (File, Stream
//! Extension, File Name) with their checksums and name hashes, contiguous (`NoFatChain`) and
//! FAT-chained data. One FAT and one bitmap (no TexFAT). The boot region is never written.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::{Dir, Disk, Entry, Error, Loc, SECTOR, Usage, le16, le32, name, put16, put32, time};

const REC: usize = 32;
const T_BITMAP: u8 = 0x81;
const T_UPCASE: u8 = 0x82;
const T_LABEL: u8 = 0x83;
const T_FILE: u8 = 0x85;
const T_STREAM: u8 = 0xc0;
const T_NAME: u8 = 0xc1;
const ATTR_RO: u16 = 0x01;
const ATTR_HIDDEN: u16 = 0x02;
const ATTR_DIR: u16 = 0x10;
const ATTR_ARCHIVE: u16 = 0x20;
const FLAG_ALLOC: u8 = 0x01;
const FLAG_NOFATCHAIN: u8 = 0x02;
const EOC: u32 = 0xffff_ffff;
const CACHE: usize = 32;

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

struct Cached {
    sector: u64,
    data: Vec<u8>,
    dirty: bool,
    used: u64,
}

pub struct ExFat<D: Disk> {
    disk: D,
    bps: usize,
    spd: u64,
    spc: u64,
    cb: usize,
    fat_start: u64,
    fat_len: u64,
    heap: u64,
    clusters: u32,
    root: u32,
    /// The allocation bitmap, its clusters (for writing back) and the dirty byte range.
    bitmap: Vec<u8>,
    bitmap_clusters: Vec<u32>,
    bitmap_dirty: Option<(usize, usize)>,
    upcase: Vec<u16>,
    label: Option<String>,
    cache: Vec<Cached>,
    tick: u64,
    next_free: u32,
    free: u32,
    /// What is known of each directory: size, contiguous, owner entry.
    dirs: BTreeMap<u32, (u64, bool, Option<Loc>)>,
}

impl<D: Disk> ExFat<D> {
    pub fn open(mut disk: D) -> Result<ExFat<D>, (Error, D)> {
        let mut b = [0u8; SECTOR];
        if let Err(e) = disk.read(0, &mut b) {
            return Err((e, disk));
        }
        if &b[3..11] != b"EXFAT   " || le16(&b, 510) != 0xaa55 {
            return Err((Error::NotFat, disk));
        }
        let bps_shift = b[108] as u32;
        let spc_shift = b[109] as u32;
        if !(9..=12).contains(&bps_shift) || bps_shift + spc_shift > 25 {
            return Err((Error::Corrupt("exFAT sector or cluster size"), disk));
        }
        if b[110] != 1 {
            return Err((Error::Unsupported("exFAT with two FATs (TexFAT)"), disk));
        }
        let bps = 1usize << bps_shift;
        let spc = 1u64 << spc_shift;
        let spd = (bps / SECTOR) as u64;
        let volume = le64(&b, 72);
        let fat_start = le32(&b, 80) as u64;
        let fat_len = le32(&b, 84) as u64;
        let heap = le32(&b, 88) as u64;
        let clusters = le32(&b, 92);
        let root = le32(&b, 96);
        let disk_sectors = disk.sectors();
        let bad = clusters == 0
            || fat_len * bps as u64 / 4 < clusters as u64 + 2
            || heap + clusters as u64 * spc > volume
            || (disk_sectors != 0 && volume * spd > disk_sectors)
            || root < 2
            || root >= clusters + 2;
        if bad {
            return Err((Error::Corrupt("exFAT geometry"), disk));
        }
        let mut f = ExFat {
            disk,
            bps,
            spd,
            spc,
            cb: bps * spc as usize,
            fat_start,
            fat_len,
            heap,
            clusters,
            root,
            bitmap: Vec::new(),
            bitmap_clusters: Vec::new(),
            bitmap_dirty: None,
            upcase: Vec::new(),
            label: None,
            cache: Vec::new(),
            tick: 0,
            next_free: 2,
            free: 0,
            dirs: BTreeMap::new(),
        };
        match f.load_root() {
            Ok(()) => Ok(f),
            Err(e) => Err((e, f.disk)),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        "exFAT"
    }

    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub fn root(&self) -> Dir {
        Dir::chain(self.root)
    }

    pub fn into_disk(self) -> D {
        self.disk
    }

    fn rd(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.disk.read(sector * self.spd, buf)
    }

    fn wr(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error> {
        self.disk.write(sector * self.spd, buf)
    }

    fn valid(&self, c: u32) -> bool {
        c >= 2 && c < self.clusters + 2
    }

    fn cluster_sector(&self, c: u32) -> u64 {
        self.heap + (c as u64 - 2) * self.spc
    }

    // ---- the FAT ----------------------------------------------------------------------------

    fn fat_slot(&mut self, rel: u64) -> Result<usize, Error> {
        self.tick += 1;
        if let Some(i) = self.cache.iter().position(|c| c.sector == rel) {
            self.cache[i].used = self.tick;
            return Ok(i);
        }
        if rel >= self.fat_len {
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
        let v = (0..self.cache.len())
            .min_by_key(|&i| self.cache[i].used)
            .unwrap();
        self.write_back(v)?;
        self.cache[v] = c;
        Ok(v)
    }

    fn write_back(&mut self, i: usize) -> Result<(), Error> {
        if self.cache[i].dirty {
            let data = core::mem::take(&mut self.cache[i].data);
            let r = self.wr(self.fat_start + self.cache[i].sector, &data);
            self.cache[i].data = data;
            r?;
            self.cache[i].dirty = false;
        }
        Ok(())
    }

    fn fat_get(&mut self, c: u32) -> Result<u32, Error> {
        let off = c as u64 * 4;
        let i = self.fat_slot(off / self.bps as u64)?;
        Ok(le32(&self.cache[i].data, (off % self.bps as u64) as usize))
    }

    fn fat_set(&mut self, c: u32, v: u32) -> Result<(), Error> {
        let off = c as u64 * 4;
        let i = self.fat_slot(off / self.bps as u64)?;
        put32(&mut self.cache[i].data, (off % self.bps as u64) as usize, v);
        self.cache[i].dirty = true;
        Ok(())
    }

    /// Cluster `idx` of data starting at `first` (contiguous, or through the FAT).
    fn cluster_at(&mut self, first: u32, contig: bool, idx: u64) -> Result<Option<u32>, Error> {
        if !self.valid(first) {
            return Err(Error::Corrupt("data at an invalid cluster"));
        }
        if contig {
            let c = first as u64 + idx;
            return Ok((c < self.clusters as u64 + 2).then_some(c as u32));
        }
        let mut c = first;
        for _ in 0..idx {
            let n = self.fat_get(c)?;
            if n == EOC {
                return Ok(None);
            }
            if !self.valid(n) {
                return Err(Error::Corrupt("a cluster chain leads nowhere"));
            }
            c = n;
        }
        Ok(Some(c))
    }

    /// Every cluster of data (`len` bytes when contiguous; the whole chain otherwise).
    fn clusters_of(&mut self, first: u32, contig: bool, len: u64) -> Result<Vec<u32>, Error> {
        let mut out = Vec::new();
        if first == 0 {
            return Ok(out);
        }
        if !self.valid(first) {
            return Err(Error::Corrupt("data at an invalid cluster"));
        }
        if contig {
            let n = len.div_ceil(self.cb as u64);
            if first as u64 + n > self.clusters as u64 + 2 {
                return Err(Error::Corrupt("contiguous data past the volume"));
            }
            out.extend((0..n).map(|i| first + i as u32));
            return Ok(out);
        }
        let mut c = first;
        loop {
            out.push(c);
            if out.len() > self.clusters as usize {
                return Err(Error::Corrupt("a cluster chain loops"));
            }
            let n = self.fat_get(c)?;
            if n == EOC {
                break;
            }
            if !self.valid(n) {
                return Err(Error::Corrupt("a cluster chain leads nowhere"));
            }
            c = n;
        }
        Ok(out)
    }

    // ---- the allocation bitmap --------------------------------------------------------------

    fn used(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        self.bitmap[i / 8] & (1 << (i % 8)) != 0
    }

    fn set_used(&mut self, c: u32, on: bool) {
        if self.used(c) == on {
            return;
        }
        let i = (c - 2) as usize;
        if on {
            self.bitmap[i / 8] |= 1 << (i % 8);
            self.free -= 1;
        } else {
            self.bitmap[i / 8] &= !(1 << (i % 8));
            self.free += 1;
        }
        let b = i / 8;
        self.bitmap_dirty = Some(match self.bitmap_dirty {
            None => (b, b + 1),
            Some((s, e)) => (s.min(b), e.max(b + 1)),
        });
    }

    /// A free cluster, marked used and (when `chain`) as the end of a FAT chain linked after
    /// `prev`.
    fn alloc(&mut self, prev: Option<u32>) -> Result<u32, Error> {
        let start = if self.valid(self.next_free) {
            self.next_free
        } else {
            2
        };
        let mut c = start;
        while self.used(c) {
            c += 1;
            if c >= self.clusters + 2 {
                c = 2;
            }
            if c == start {
                return Err(Error::NoSpace);
            }
        }
        self.set_used(c, true);
        self.fat_set(c, EOC)?;
        if let Some(p) = prev {
            self.fat_set(p, c)?;
        }
        self.next_free = c + 1;
        Ok(c)
    }

    fn free_data(&mut self, first: u32, contig: bool, len: u64) -> Result<(), Error> {
        for c in self.clusters_of(first, contig, len)? {
            self.set_used(c, false);
            if !contig {
                self.fat_set(c, 0)?;
            }
        }
        Ok(())
    }

    /// Writes contiguous data's clusters into the FAT as a chain (before it grows elsewhere).
    fn chain_up(&mut self, first: u32, len: u64) -> Result<(), Error> {
        let cl = self.clusters_of(first, true, len)?;
        for w in cl.windows(2) {
            self.fat_set(w[0], w[1])?;
        }
        if let Some(&l) = cl.last() {
            self.fat_set(l, EOC)?;
        }
        Ok(())
    }

    // ---- loading ----------------------------------------------------------------------------

    fn read_data(&mut self, first: u32, contig: bool, len: u64) -> Result<Vec<u8>, Error> {
        let cl = self.clusters_of(first, contig, len)?;
        let mut out = vec![0u8; cl.len() * self.cb];
        for (i, c) in cl.iter().enumerate() {
            let s = self.cluster_sector(*c);
            let at = i * self.cb;
            self.rd(s, &mut out[at..at + self.cb])?;
        }
        out.truncate(len.min(out.len() as u64) as usize);
        Ok(out)
    }

    fn load_root(&mut self) -> Result<(), Error> {
        let root = self.root;
        let recs = self.records(Dir::chain(root))?;
        let (mut bitmap, mut upcase) = (None, None);
        for r in recs.iter() {
            match r[0] {
                0 => break,
                T_BITMAP if r[1] & 1 == 0 => bitmap = Some((le32(r, 20), le64(r, 24))),
                T_UPCASE => upcase = Some((le32(r, 4), le32(r, 20), le64(r, 24))),
                T_LABEL => {
                    let n = (r[1] as usize).min(11);
                    let u: Vec<u16> = (0..n).map(|i| le16(r, 2 + 2 * i)).collect();
                    let l = String::from_utf16_lossy(&u);
                    if !l.is_empty() {
                        self.label = Some(l);
                    }
                }
                _ => {}
            }
        }
        let (bc, blen) = bitmap.ok_or(Error::Corrupt("exFAT without an allocation bitmap"))?;
        if blen < (self.clusters as u64).div_ceil(8) || blen > 1 << 28 {
            return Err(Error::Corrupt("exFAT allocation bitmap size"));
        }
        self.bitmap_clusters = self.clusters_of(bc, false, blen)?;
        self.bitmap = self.read_data(bc, false, blen)?;
        if (self.bitmap.len() as u64) < blen {
            return Err(Error::Corrupt("exFAT allocation bitmap shorter than said"));
        }
        let used = (2..self.clusters + 2).filter(|&c| self.used(c)).count() as u32;
        self.free = self.clusters - used;
        let (chk, uc, ulen) = upcase.ok_or(Error::Corrupt("exFAT without an up-case table"))?;
        if ulen > 1 << 18 || ulen % 2 != 0 {
            return Err(Error::Corrupt("exFAT up-case table size"));
        }
        let raw = self.read_data(uc, false, ulen)?;
        let mut sum = 0u32;
        for &b in &raw {
            sum = sum.rotate_right(1).wrapping_add(b as u32);
        }
        if sum != chk {
            return Err(Error::Corrupt("exFAT up-case table checksum"));
        }
        let mut table: Vec<u16> = (0..=0xffff).collect();
        let mut ch = 0usize;
        let mut i = 0;
        while i + 1 < raw.len() && ch < 0x10000 {
            let v = le16(&raw, i);
            i += 2;
            if v == 0xffff && i + 1 < raw.len() {
                ch += le16(&raw, i) as usize;
                i += 2;
            } else {
                table[ch] = v;
                ch += 1;
            }
        }
        self.upcase = table;
        Ok(())
    }

    // ---- directories ------------------------------------------------------------------------

    /// What is known of a directory: the given value refreshed by what this volume learned.
    fn known(&self, dir: Dir) -> Dir {
        match self.dirs.get(&dir.cluster) {
            Some(&(size, contig, owner)) => Dir {
                cluster: dir.cluster,
                size,
                contig,
                owner,
            },
            None => dir,
        }
    }

    fn records(&mut self, dir: Dir) -> Result<Vec<[u8; REC]>, Error> {
        // A directory the caller describes (from `dir_of`) is remembered: entries inside it are
        // later found by their cluster alone.
        if dir.size != 0 && !self.dirs.contains_key(&dir.cluster) {
            self.dirs
                .insert(dir.cluster, (dir.size, dir.contig, dir.owner));
        }
        let d = self.known(dir);
        if d.contig && d.size == 0 {
            return Err(Error::Corrupt("a contiguous directory without a size"));
        }
        let raw = self.read_data(
            d.cluster,
            d.contig,
            if d.contig { d.size } else { u64::MAX },
        )?;
        let (recs, _) = raw.as_chunks::<REC>();
        Ok(recs.to_vec())
    }

    fn record_pos(&mut self, dir: Dir, index: u32) -> Result<(u64, usize), Error> {
        let d = self.known(dir);
        let byte = index as u64 * REC as u64;
        let c = self
            .cluster_at(d.cluster, d.contig, byte / self.cb as u64)?
            .ok_or(Error::Corrupt("a directory record past its data"))?;
        let in_c = byte % self.cb as u64;
        Ok((
            self.cluster_sector(c) + in_c / self.bps as u64,
            (in_c % self.bps as u64) as usize,
        ))
    }

    fn read_record(&mut self, dir: Dir, index: u32) -> Result<[u8; REC], Error> {
        let (s, off) = self.record_pos(dir, index)?;
        let mut sec = vec![0u8; self.bps];
        self.rd(s, &mut sec)?;
        Ok(sec[off..off + REC].try_into().unwrap())
    }

    fn write_record(&mut self, dir: Dir, index: u32, rec: &[u8; REC]) -> Result<(), Error> {
        let (s, off) = self.record_pos(dir, index)?;
        let mut sec = vec![0u8; self.bps];
        self.rd(s, &mut sec)?;
        sec[off..off + REC].copy_from_slice(rec);
        self.wr(s, &sec)
    }

    fn up(&self, u: u16) -> u16 {
        self.upcase[u as usize]
    }

    fn name_hash(&self, n: &str) -> u16 {
        let mut h = 0u16;
        for u in n.encode_utf16() {
            for b in self.up(u).to_le_bytes() {
                h = h.rotate_right(1).wrapping_add(b as u16);
            }
        }
        h
    }

    fn same(&self, a: &str, b: &str) -> bool {
        a.encode_utf16()
            .map(|u| self.up(u))
            .eq(b.encode_utf16().map(|u| self.up(u)))
    }

    fn set_checksum(set: &[[u8; REC]]) -> u16 {
        let mut c = 0u16;
        for (k, r) in set.iter().enumerate() {
            for (i, &b) in r.iter().enumerate() {
                if k == 0 && (i == 2 || i == 3) {
                    continue;
                }
                c = c.rotate_right(1).wrapping_add(b as u16);
            }
        }
        c
    }

    fn ts(b: &[u8], at: usize, ms10: u8, tz: u8) -> u64 {
        let v = le32(b, at);
        let mut t = time::from_fat((v >> 16) as u16, v as u16, 0) + ms10 as u64 / 100;
        if tz & 0x80 != 0 {
            // A signed count of 15 minutes east of UTC.
            let q = ((tz << 1) as i8 >> 1) as i64;
            t = (t as i64 - q * 900).max(0) as u64;
        }
        t
    }

    fn put_ts(b: &mut [u8], at: usize, ms10_at: Option<usize>, tz_at: usize, unix: u64) {
        let (d, t, tenth) = time::to_fat(unix);
        put32(b, at, (d as u32) << 16 | t as u32);
        if let Some(m) = ms10_at {
            b[m] = tenth;
        }
        b[tz_at] = 0x80; // UTC
    }

    pub fn list(&mut self, dir: Dir) -> Result<Vec<Entry>, Error> {
        let d = self.known(dir);
        let recs = self.records(d)?;
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < recs.len() {
            let r = &recs[i];
            if r[0] == 0 {
                break;
            }
            if r[0] != T_FILE {
                i += 1;
                continue;
            }
            let n = r[1] as usize;
            if n < 2 || i + n >= recs.len() {
                i += 1;
                continue;
            }
            let set = &recs[i..=i + n];
            let ok = set[1][0] == T_STREAM && Self::set_checksum(set) == le16(&set[0], 2);
            if !ok {
                i += 1;
                continue;
            }
            let s = &set[1];
            let name_len = s[3] as usize;
            let mut u = Vec::with_capacity(name_len);
            for nr in &set[2..] {
                if nr[0] != T_NAME {
                    continue;
                }
                for k in 0..15 {
                    if u.len() < name_len {
                        u.push(le16(nr, 2 + 2 * k));
                    }
                }
            }
            let attr = le16(r, 4);
            let is_dir = attr & ATTR_DIR != 0;
            let e = Entry {
                name: String::from_utf16_lossy(&u),
                dir: is_dir,
                size: le64(s, 24),
                mtime: Self::ts(r, 12, r[21], r[23]),
                ctime: Self::ts(r, 8, r[20], r[22]),
                read_only: attr & ATTR_RO != 0,
                hidden: attr & ATTR_HIDDEN != 0,
                cluster: le32(s, 20),
                contig: s[1] & FLAG_NOFATCHAIN != 0,
                valid: le64(s, 8),
                loc: Loc {
                    dir: d.cluster,
                    index: i as u32,
                    extra: n as u32,
                },
            };
            if is_dir && e.cluster != 0 {
                self.dirs.insert(e.cluster, (e.size, e.contig, Some(e.loc)));
            }
            out.push(e);
            i += n + 1;
        }
        Ok(out)
    }

    pub fn lookup(&mut self, dir: Dir, n: &str) -> Result<Entry, Error> {
        let l = self.list(dir)?;
        l.into_iter()
            .find(|e| self.same(&e.name, n))
            .ok_or(Error::NotFound)
    }

    pub fn dir_of(&self, e: &Entry) -> Result<Dir, Error> {
        if !e.dir {
            return Err(Error::NotDir);
        }
        Ok(Dir {
            cluster: e.cluster,
            size: e.size,
            contig: e.contig,
            owner: Some(e.loc),
        })
    }

    /// The directory an entry's records live in.
    fn dir_at(&self, loc: Loc) -> Dir {
        self.known(Dir::chain(loc.dir))
    }

    /// Rewrites the entry set of `e` from its fields (size, cluster, flags, times).
    fn update_set(&mut self, e: &Entry) -> Result<(), Error> {
        let d = self.dir_at(e.loc);
        let mut set = Vec::with_capacity(e.loc.extra as usize + 1);
        for k in 0..=e.loc.extra {
            set.push(self.read_record(d, e.loc.index + k)?);
        }
        if set[0][0] != T_FILE || set[1][0] != T_STREAM {
            return Err(Error::Corrupt("an exFAT entry set changed under us"));
        }
        let mut attr = le16(&set[0], 4);
        if !e.dir {
            attr |= ATTR_ARCHIVE;
        }
        put16(&mut set[0], 4, attr);
        Self::put_ts(&mut set[0], 12, Some(21), 23, e.mtime);
        Self::put_ts(&mut set[0], 16, None, 24, e.mtime);
        let s = &mut set[1];
        s[1] = FLAG_ALLOC | if e.contig { FLAG_NOFATCHAIN } else { 0 };
        put64(s, 8, e.valid);
        put32(s, 20, e.cluster);
        put64(s, 24, e.size);
        let c = Self::set_checksum(&set);
        put16(&mut set[0], 2, c);
        for (k, r) in set.iter().enumerate() {
            self.write_record(d, e.loc.index + k as u32, r)?;
        }
        Ok(())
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
            let take = ((cb - pos % cb) as usize).min(n - done);
            if pos >= e.valid {
                // Past what was written: zeros.
                buf[done..done + take].fill(0);
                done += take;
                continue;
            }
            let c = self
                .cluster_at(e.cluster, e.contig, pos / cb)?
                .ok_or(Error::Corrupt("a file shorter than its size"))?;
            let in_c = (pos % cb) as usize;
            let first_sec = in_c / self.bps;
            let last_sec = (in_c + take - 1) / self.bps;
            let mut tmp = vec![0u8; (last_sec - first_sec + 1) * self.bps];
            let s = self.cluster_sector(c) + first_sec as u64;
            self.rd(s, &mut tmp)?;
            let from = in_c - first_sec * self.bps;
            buf[done..done + take].copy_from_slice(&tmp[from..from + take]);
            // Bytes past the valid length inside this piece read as zeros.
            let valid_end = e.valid.saturating_sub(pos).min(take as u64) as usize;
            buf[done + valid_end..done + take].fill(0);
            done += take;
        }
        Ok(n)
    }

    /// Makes `e`'s data hold `bytes` (converting contiguous data to a FAT chain to grow it).
    fn ensure_len(&mut self, e: &mut Entry, bytes: u64) -> Result<(), Error> {
        let need = bytes.div_ceil(self.cb as u64);
        let have = e
            .size
            .div_ceil(self.cb as u64)
            .max(if e.cluster != 0 { 1 } else { 0 });
        if need <= have && e.cluster != 0 || need == 0 {
            return Ok(());
        }
        if e.cluster == 0 {
            e.cluster = self.alloc(None)?;
            e.contig = false;
        } else if e.contig {
            self.chain_up(e.cluster, e.size.max(1))?;
            e.contig = false;
        }
        let chain = self.clusters_of(e.cluster, false, 0)?;
        let mut last = *chain.last().unwrap();
        for _ in chain.len() as u64..need {
            last = self.alloc(Some(last))?;
        }
        Ok(())
    }

    fn write_data(&mut self, e: &Entry, offset: u64, data: &[u8]) -> Result<(), Error> {
        let cb = self.cb as u64;
        let mut done = 0usize;
        while done < data.len() {
            let pos = offset + done as u64;
            let c = self
                .cluster_at(e.cluster, e.contig, pos / cb)?
                .ok_or(Error::Corrupt("data shorter than allocated"))?;
            let in_c = (pos % cb) as usize;
            let take = (self.cb - in_c).min(data.len() - done);
            let first_sec = in_c / self.bps;
            let last_sec = (in_c + take - 1) / self.bps;
            let mut tmp = vec![0u8; (last_sec - first_sec + 1) * self.bps];
            let s = self.cluster_sector(c) + first_sec as u64;
            let from = in_c - first_sec * self.bps;
            if from != 0 || !take.is_multiple_of(self.bps) {
                self.rd(s, &mut tmp)?;
            }
            tmp[from..from + take].copy_from_slice(&data[done..done + take]);
            self.wr(s, &tmp)?;
            done += take;
        }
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
        self.ensure_len(e, end.max(e.size))?;
        // What lies between the valid length and the write becomes zeros now.
        if offset > e.valid {
            let zeros = vec![0u8; 64 << 10];
            let mut at = e.valid;
            while at < offset {
                let n = ((offset - at) as usize).min(zeros.len());
                self.write_data(e, at, &zeros[..n])?;
                at += n as u64;
            }
        }
        self.write_data(e, offset, data)?;
        e.size = e.size.max(end);
        e.valid = e.valid.max(end);
        e.mtime = now;
        self.update_set(e)?;
        Ok(data.len())
    }

    pub fn truncate(&mut self, e: &mut Entry, size: u64, now: u64) -> Result<(), Error> {
        if e.dir {
            return Err(Error::IsDir);
        }
        if size > e.size {
            self.ensure_len(e, size)?;
            // The new part reads as zeros: past the valid length.
            e.size = size;
        } else {
            let keep = size.div_ceil(self.cb as u64);
            if keep == 0 {
                if e.cluster != 0 {
                    self.free_data(e.cluster, e.contig, e.size)?;
                }
                e.cluster = 0;
                e.contig = false;
            } else if e.contig {
                let first = e.cluster;
                for k in keep..e.size.div_ceil(self.cb as u64) {
                    self.set_used(first + k as u32, false);
                }
            } else {
                let last = self
                    .cluster_at(e.cluster, false, keep - 1)?
                    .ok_or(Error::Corrupt("a file shorter than its size"))?;
                let rest = self.fat_get(last)?;
                self.fat_set(last, EOC)?;
                if self.valid(rest) {
                    self.free_data(rest, false, 0)?;
                }
            }
            e.size = size;
            e.valid = e.valid.min(size);
        }
        e.mtime = now;
        self.update_set(e)
    }

    pub fn set_times(
        &mut self,
        e: &mut Entry,
        ctime: Option<u64>,
        mtime: Option<u64>,
    ) -> Result<(), Error> {
        if let Some(c) = ctime {
            let d = self.dir_at(e.loc);
            let mut r = self.read_record(d, e.loc.index)?;
            Self::put_ts(&mut r, 8, Some(20), 22, c);
            self.write_record(d, e.loc.index, &r)?;
            e.ctime = c;
        }
        if let Some(m) = mtime {
            e.mtime = m;
        }
        self.update_set(e)
    }

    // ---- creating, removing, renaming ---------------------------------------------------------

    /// `count` consecutive free records in `dir` (growing it); the first's index.
    fn free_records(&mut self, dir: Dir, count: usize) -> Result<u32, Error> {
        let recs = self.records(dir)?;
        let end = recs.iter().position(|r| r[0] == 0).unwrap_or(recs.len());
        let free = |i: usize| i >= end || recs[i][0] & 0x80 == 0;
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
        // Grow: one cluster at a time, zeroed; the directory becomes a FAT chain.
        let d = self.known(dir);
        let start = recs.len() - run;
        let per = self.cb / REC;
        let mut size = recs.len() as u64 * REC as u64;
        if d.contig {
            self.chain_up(d.cluster, size)?;
        }
        let mut last = *self.clusters_of(d.cluster, false, 0)?.last().unwrap();
        let mut have = run;
        while have < count {
            last = self.alloc(Some(last))?;
            let z = vec![0u8; self.cb];
            self.wr(self.cluster_sector(last), &z)?;
            have += per;
            size += self.cb as u64;
        }
        self.dirs.insert(d.cluster, (size, false, d.owner));
        // The directory's own entry says its new size (the root has none).
        if let Some(owner) = d.owner {
            let od = self.dir_at(owner);
            let mut set = Vec::new();
            for k in 0..=owner.extra {
                set.push(self.read_record(od, owner.index + k)?);
            }
            set[1][1] = FLAG_ALLOC;
            put64(&mut set[1], 8, size);
            put64(&mut set[1], 24, size);
            let c = Self::set_checksum(&set);
            put16(&mut set[0], 2, c);
            for (k, r) in set.iter().enumerate() {
                self.write_record(od, owner.index + k as u32, r)?;
            }
        }
        Ok(start as u32)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_set(
        &mut self,
        dir: Dir,
        n: &str,
        attr: u16,
        cluster: u32,
        contig: bool,
        size: u64,
        valid: u64,
        ctime: u64,
        mtime: u64,
    ) -> Result<Loc, Error> {
        let units: Vec<u16> = n.encode_utf16().collect();
        let names = units.len().div_ceil(15);
        let count = 2 + names;
        let start = self.free_records(dir, count)?;
        let mut set = vec![[0u8; REC]; count];
        set[0][0] = T_FILE;
        set[0][1] = (count - 1) as u8;
        put16(&mut set[0], 4, attr);
        Self::put_ts(&mut set[0], 8, Some(20), 22, ctime);
        Self::put_ts(&mut set[0], 12, Some(21), 23, mtime);
        Self::put_ts(&mut set[0], 16, None, 24, mtime);
        set[1][0] = T_STREAM;
        set[1][1] = FLAG_ALLOC | if contig { FLAG_NOFATCHAIN } else { 0 };
        set[1][3] = units.len() as u8;
        put16(&mut set[1], 4, self.name_hash(n));
        put64(&mut set[1], 8, valid);
        put32(&mut set[1], 20, cluster);
        put64(&mut set[1], 24, size);
        for (k, chunk) in units.chunks(15).enumerate() {
            let r = &mut set[2 + k];
            r[0] = T_NAME;
            for (i, &u) in chunk.iter().enumerate() {
                put16(r, 2 + 2 * i, u);
            }
        }
        let c = Self::set_checksum(&set);
        put16(&mut set[0], 2, c);
        let d = self.known(dir);
        for (k, r) in set.iter().enumerate() {
            self.write_record(d, start + k as u32, r)?;
        }
        Ok(Loc {
            dir: d.cluster,
            index: start,
            extra: (count - 1) as u32,
        })
    }

    pub fn create(&mut self, dir: Dir, n: &str, is_dir: bool, now: u64) -> Result<Entry, Error> {
        name::check(n)?;
        if self.lookup(dir, n).is_ok() {
            return Err(Error::Exists);
        }
        let (mut cluster, mut size) = (0, 0);
        if is_dir {
            cluster = self.alloc(None)?;
            let z = vec![0u8; self.cb];
            self.wr(self.cluster_sector(cluster), &z)?;
            size = self.cb as u64;
        }
        let attr = if is_dir { ATTR_DIR } else { ATTR_ARCHIVE };
        let loc = match self.add_set(dir, n, attr, cluster, false, size, size, now, now) {
            Ok(l) => l,
            Err(e) => {
                if cluster != 0 {
                    let _ = self.free_data(cluster, false, 0);
                }
                return Err(e);
            }
        };
        if is_dir {
            self.dirs.insert(cluster, (size, false, Some(loc)));
        }
        Ok(Entry {
            name: String::from(n),
            dir: is_dir,
            size,
            mtime: now,
            ctime: now,
            read_only: false,
            hidden: false,
            cluster,
            contig: false,
            valid: size,
            loc,
        })
    }

    fn drop_set(&mut self, loc: Loc) -> Result<(), Error> {
        let d = self.dir_at(loc);
        for k in 0..=loc.extra {
            let mut r = self.read_record(d, loc.index + k)?;
            r[0] &= 0x7f;
            self.write_record(d, loc.index + k, &r)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, e: &Entry) -> Result<(), Error> {
        if e.dir {
            if e.cluster == self.root {
                return Err(Error::Corrupt("removing the root"));
            }
            if e.cluster != 0 && !self.list(self.dir_of(e)?)?.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        self.drop_set(e.loc)?;
        if e.cluster != 0 {
            self.free_data(e.cluster, e.contig, e.size)?;
            self.dirs.remove(&e.cluster);
        }
        Ok(())
    }

    /// Whether directory `inner` is `outer` or below it (exFAT keeps no `..`: the owners are
    /// followed up, as far as they are known).
    fn below(&self, inner: u32, outer: u32) -> bool {
        let mut d = inner;
        for _ in 0..4096 {
            if d == outer {
                return true;
            }
            match self.dirs.get(&d) {
                Some(&(_, _, Some(owner))) => d = owner.dir,
                _ => return false,
            }
        }
        true
    }

    pub fn rename(&mut self, e: &Entry, to: Dir, n: &str, now: u64) -> Result<Entry, Error> {
        name::check(n)?;
        if e.dir && self.below(to.cluster, e.cluster) {
            return Err(Error::Loop);
        }
        if let Ok(x) = self.lookup(to, n)
            && x.loc != e.loc
        {
            if x.dir || e.dir {
                return Err(Error::Exists);
            }
            self.remove(&x)?;
        }
        let d = self.dir_at(e.loc);
        let first = self.read_record(d, e.loc.index)?;
        let attr = le16(&first, 4);
        // A directory may have grown since `e` was read: its size and layout as known now.
        let (size, contig, valid) = if e.dir && e.cluster != 0 {
            let d = self.known(self.dir_of(e)?);
            (d.size, d.contig, d.size)
        } else {
            (e.size, e.contig, e.valid)
        };
        let loc = self.add_set(to, n, attr, e.cluster, contig, size, valid, e.ctime, now)?;
        // The old set: if it was in the same directory, its place did not move.
        self.drop_set(e.loc)?;
        let mut out = e.clone();
        out.name = String::from(n);
        out.loc = loc;
        out.mtime = now;
        out.size = size;
        out.contig = contig;
        out.valid = valid;
        if e.dir && e.cluster != 0 {
            self.dirs.insert(e.cluster, (size, contig, Some(loc)));
        }
        Ok(out)
    }

    // ---- usage and flushing -----------------------------------------------------------------

    pub fn usage(&mut self) -> Result<Usage, Error> {
        Ok(Usage {
            cluster_bytes: self.cb as u32,
            clusters: self.clusters,
            free: self.free,
        })
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        for i in 0..self.cache.len() {
            self.write_back(i)?;
        }
        if let Some((s, e)) = self.bitmap_dirty.take() {
            // The bitmap's sectors covering the changed bytes.
            let first = s / self.bps;
            let last = (e - 1) / self.bps;
            let per = self.spc as usize;
            for sec in first..=last {
                let c = self.bitmap_clusters[sec / per];
                let at = sec * self.bps;
                let mut buf = vec![0u8; self.bps];
                let n = self.bitmap.len().saturating_sub(at).min(self.bps);
                buf[..n].copy_from_slice(&self.bitmap[at..at + n]);
                if n < self.bps {
                    // The bitmap's last sector: keep what follows its end.
                    let mut old = vec![0u8; self.bps];
                    let s = self.cluster_sector(c) + (sec % per) as u64;
                    self.rd(s, &mut old)?;
                    buf[n..].copy_from_slice(&old[n..]);
                }
                let s = self.cluster_sector(c) + (sec % per) as u64;
                self.wr(s, &buf)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    struct Mem(Vec<u8>);

    impl Disk for Mem {
        fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error> {
            let at = sector as usize * SECTOR;
            buf.copy_from_slice(self.0.get(at..at + buf.len()).ok_or(Error::Io)?);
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

    fn tool(n: &str) -> Option<PathBuf> {
        ["/usr/sbin", "/sbin"]
            .iter()
            .map(|d| PathBuf::from(d).join(n))
            .find(|p| p.exists())
    }

    /// Stores `e` the way other systems write exFAT: contiguous, `NoFatChain`, FAT entries
    /// left zero (the library allocated its clusters in order on a fresh volume).
    fn make_contiguous(f: &mut ExFat<Mem>, e: &mut Entry) {
        let cl = f.clusters_of(e.cluster, false, 0).unwrap();
        assert!(
            cl.windows(2).all(|w| w[1] == w[0] + 1),
            "not contiguous: {cl:?}"
        );
        for c in cl {
            f.fat_set(c, 0).unwrap();
        }
        e.contig = true;
        if e.dir {
            f.dirs.insert(e.cluster, (e.size, true, Some(e.loc)));
        }
        f.update_set(e).unwrap();
    }

    const NOW: u64 = 1_797_100_000;

    #[test]
    fn contiguous_files_and_directories() {
        let (Some(mkfs), Some(fsck)) = (tool("mkfs.exfat"), tool("fsck.exfat")) else {
            return;
        };
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/fat-images");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("exfat_contig.img");
        std::fs::File::create(&p)
            .unwrap()
            .set_len(16 << 20)
            .unwrap();
        let ok = Command::new(mkfs)
            .args(["-c", "4096"])
            .arg(&p)
            .output()
            .unwrap();
        assert!(ok.status.success());
        let mut f = match ExFat::open(Mem(std::fs::read(&p).unwrap())) {
            Ok(f) => f,
            Err((e, _)) => panic!("{e:?}"),
        };
        let root = f.root();
        let data: Vec<u8> = (0..40_000u32).map(|i| (i * 7 + i / 300) as u8).collect();
        let mut a = f.create(root, "contiguous.bin", false, NOW).unwrap();
        f.write(&mut a, 0, &data, NOW).unwrap();
        let mut b = f.create(root, "shrinks.bin", false, NOW).unwrap();
        f.write(&mut b, 0, &data, NOW).unwrap();
        let mut d = f.create(root, "A Directory", true, NOW).unwrap();
        make_contiguous(&mut f, &mut a);
        make_contiguous(&mut f, &mut b);
        make_contiguous(&mut f, &mut d);
        f.flush().unwrap();

        // Read back as contiguous data, in pieces.
        let a2 = f.lookup(root, "CONTIGUOUS.BIN").unwrap();
        assert!(a2.contig);
        let mut back = vec![0u8; data.len()];
        for (k, piece) in back.chunks_mut(3001).enumerate() {
            f.read(&a2, k as u64 * 3001, piece).unwrap();
        }
        assert!(back == data);

        // Overwrite inside (stays contiguous), then grow past its clusters (becomes a chain).
        let mut a2 = a2;
        f.write(&mut a2, 5000, b"inside", NOW).unwrap();
        assert!(a2.contig);
        let more: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        f.write(&mut a2, data.len() as u64, &more, NOW).unwrap();
        assert!(!a2.contig);
        let mut want = data.clone();
        want[5000..5006].copy_from_slice(b"inside");
        want.extend_from_slice(&more);

        // Shrink a contiguous file, then grow it again past its valid length (zeros).
        let mut b2 = f.lookup(root, "shrinks.bin").unwrap();
        f.truncate(&mut b2, 5000, NOW).unwrap();
        assert!(b2.contig);
        f.truncate(&mut b2, 9000, NOW).unwrap();
        let mut bb = vec![1u8; 9000];
        f.read(&b2, 0, &mut bb).unwrap();
        assert!(bb[..5000] == data[..5000] && bb[5000..].iter().all(|&x| x == 0));

        // A contiguous directory grows past its one cluster.
        let de = f.lookup(root, "a directory").unwrap();
        let dd = f.dir_of(&de).unwrap();
        assert!(dd.contig);
        for i in 0..60 {
            f.create(
                dd,
                &std::format!("a file with a long name, number {i}"),
                false,
                NOW,
            )
            .unwrap();
        }
        assert_eq!(f.list(dd).unwrap().len(), 60);
        f.flush().unwrap();

        // Reopened: the same, and fsck.exfat agrees.
        let disk = f.into_disk();
        let mut f = match ExFat::open(disk) {
            Ok(f) => f,
            Err((e, _)) => panic!("{e:?}"),
        };
        let a3 = f.lookup(root, "contiguous.bin").unwrap();
        let mut got = vec![0u8; a3.size as usize];
        f.read(&a3, 0, &mut got).unwrap();
        assert!(got == want);
        let de = f.lookup(root, "A DIRECTORY").unwrap();
        let dd = f.dir_of(&de).unwrap();
        assert_eq!(f.list(dd).unwrap().len(), 60);
        assert!(f.lookup(dd, "A FILE WITH A LONG NAME, NUMBER 59").is_ok());
        std::fs::write(&p, &f.into_disk().0).unwrap();
        let o = Command::new(fsck).arg("-n").arg(&p).output().unwrap();
        assert!(
            o.status.success(),
            "{}{}",
            std::string::String::from_utf8_lossy(&o.stdout),
            std::string::String::from_utf8_lossy(&o.stderr)
        );
    }
}
