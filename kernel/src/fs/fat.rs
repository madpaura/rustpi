//! FAT12/16/32 and exFAT volumes (removable media, mounted under `/media` by [`super::media`])
//! as a [`FileSystem`], on the pure `vibe-fat` library.
//!
//! One sleeping lock per volume around the library. Nodes are numbered in memory: a node's
//! number maps to the library's [`Entry`] (where its directory record is, its first cluster
//! and size), kept up to date as the node is written, renamed or moved, so every handle to a
//! file sees the same state. Data goes to the disk as it is written; the FAT and the free
//! counts the library holds back are written [`SYNC_DELAY_NS`] after the first change (and on
//! `sync`, eject and power off), short because removable media are pulled out.
//!
//! Differences from vibe-fs a program may notice: names are compared without regard to case;
//! times have FAT's 2 s granularity (exFAT: 10 ms); no permissions (read-only attribute shown as
//! mode 0o444); an unlinked or replaced file is gone at once, also for handles still open on it
//! (`NOT_FOUND` from then on), since FAT has no inodes to keep it alive; files up to 4 GiB - 1
//! on FAT (exFAT: no practical limit). Once the device is unplugged or ejected, every operation
//! fails with `IO` (`PEER_CLOSED`-like: the node outlives its volume).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use vibe_abi::{DirEntry, Stat, StatFs, fs as vfs, limits};
use vibe_fat::{Dir, Entry, Loc, Volume};

use super::{FileSystem, Node, dirent, put_name};
use crate::drivers::block::BlockDevice;
use crate::object::vmo::Vmo;
use crate::object::{Error, KResult};
use crate::sync::Mutex;
use crate::{time, warn};

/// Commit delay after the first change.
pub const SYNC_DELAY_NS: u64 = 1_000_000_000;
const ROOT_INO: u64 = 1;
const VMO_CHUNK: usize = 256 * 1024;

/// A kernel block device as 512-byte sectors (devices with larger blocks: read-modify-write
/// for pieces that do not cover whole blocks; FAT on them normally uses their sector size).
pub struct BlkDisk(pub Arc<dyn BlockDevice>);

impl BlkDisk {
    fn span(&self, sector: u64, len: usize) -> (u64, usize, usize) {
        let bs = self.0.block_size();
        let byte = sector * vibe_fat::SECTOR as u64;
        let first = byte / bs as u64;
        let skip = (byte % bs as u64) as usize;
        let blocks = (skip + len).div_ceil(bs);
        (first, skip, blocks * bs)
    }
}

impl vibe_fat::Disk for BlkDisk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), vibe_fat::Error> {
        let (first, skip, total) = self.span(sector, buf.len());
        if skip == 0 && total == buf.len() {
            return self
                .0
                .read_blocks(first, buf)
                .map_err(|_| vibe_fat::Error::Io);
        }
        let mut b = vec![0u8; total];
        self.0
            .read_blocks(first, &mut b)
            .map_err(|_| vibe_fat::Error::Io)?;
        buf.copy_from_slice(&b[skip..skip + buf.len()]);
        Ok(())
    }
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), vibe_fat::Error> {
        let (first, skip, total) = self.span(sector, buf.len());
        if skip == 0 && total == buf.len() {
            return self
                .0
                .write_blocks(first, buf)
                .map_err(|_| vibe_fat::Error::Io);
        }
        let mut b = vec![0u8; total];
        self.0
            .read_blocks(first, &mut b)
            .map_err(|_| vibe_fat::Error::Io)?;
        b[skip..skip + buf.len()].copy_from_slice(buf);
        self.0
            .write_blocks(first, &b)
            .map_err(|_| vibe_fat::Error::Io)
    }
    fn sectors(&self) -> u64 {
        self.0.num_blocks() * self.0.block_size() as u64 / vibe_fat::SECTOR as u64
    }
}

pub(crate) fn map_err(e: vibe_fat::Error) -> Error {
    use vibe_fat::Error as E;
    match e {
        E::Io => Error::IO,
        E::Corrupt(what) => {
            warn!("fat: damaged volume: {}", what);
            Error::IO
        }
        E::NotFat => Error::INVALID,
        E::NotFound => Error::NOT_FOUND,
        E::Exists => Error::ALREADY_EXISTS,
        E::NotDir => Error::NOT_DIR,
        E::IsDir => Error::IS_DIR,
        E::NotEmpty => Error::NOT_EMPTY,
        E::NoSpace => Error::NO_SPACE,
        E::BadName | E::Loop => Error::INVALID,
        E::TooBig => Error::OUT_OF_RANGE,
        E::Unsupported(_) => Error::UNSUPPORTED,
    }
}

/// Timestamps: wall clock when known, else monotonic (as vibe-fs).
pub(crate) fn now_s() -> u64 {
    crate::drivers::rtc::wall_ns().unwrap_or_else(time::now_ns) / 1_000_000_000
}

struct Known {
    node: Weak<FatNode>,
    /// `None`: the root directory.
    entry: Option<Entry>,
}

struct Inner {
    vol: Volume<BlkDisk>,
    nodes: BTreeMap<u64, Known>,
    by_loc: BTreeMap<Loc, u64>,
    next_ino: u64,
    /// Size of `nodes` after the last sweep of dead entries.
    swept: usize,
}

pub struct FatFs {
    me: Weak<FatFs>,
    /// `FAT32 sda1` (statfs, logs).
    name: String,
    label: Option<String>,
    ro: bool,
    dev: Arc<dyn BlockDevice>,
    inner: Mutex<Inner>,
    /// Commit deadline (ns), 0 when clean.
    due: AtomicU64,
    /// Regular files open (eject refuses while any is).
    opens: AtomicUsize,
    /// Unplugged or ejected: every operation fails.
    gone: AtomicBool,
}

impl FatFs {
    /// Opens the FAT or exFAT volume on `dev`; `None` (nothing written) if there is none.
    pub fn open(dev: Arc<dyn BlockDevice>) -> Option<Arc<FatFs>> {
        let vol = match Volume::open(BlkDisk(dev.clone())) {
            Ok(v) => v,
            Err((vibe_fat::Error::NotFat, _)) => return None,
            Err((e, _)) => {
                warn!("fat: {}: does not mount: {:?}", dev.name(), e);
                return None;
            }
        };
        let name = alloc::format!("{} {}", vol.kind(), dev.name());
        let label = vol.label().map(String::from);
        let fs = Arc::new_cyclic(|me| FatFs {
            me: me.clone(),
            name,
            label,
            ro: dev.read_only(),
            dev: dev.clone(),
            inner: Mutex::new(Inner {
                vol,
                nodes: BTreeMap::new(),
                by_loc: BTreeMap::new(),
                next_ino: ROOT_INO + 1,
                swept: 0,
            }),
            due: AtomicU64::new(0),
            opens: AtomicUsize::new(0),
            gone: AtomicBool::new(false),
        });
        super::writeback::register(&fs);
        Some(fs)
    }

    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// The block device the volume is on.
    pub fn block_device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    pub fn device(&self) -> &str {
        self.dev.name()
    }

    pub fn open_files(&self) -> usize {
        self.opens.load(Ordering::Acquire)
    }

    /// The device went away (or was ejected): nothing reaches it any more.
    pub fn detach(&self) {
        self.gone.store(true, Ordering::Release);
        self.due.store(0, Ordering::Release);
    }

    fn arc(&self) -> Arc<FatFs> {
        self.me.upgrade().expect("FatFs alive while used")
    }

    fn lock(&self) -> KResult<crate::sync::MutexGuard<'_, Inner>> {
        if self.gone.load(Ordering::Acquire) {
            return Err(Error::IO);
        }
        Ok(self.inner.lock())
    }

    fn changed(&self) {
        let deadline = time::now_ns() + SYNC_DELAY_NS;
        if self
            .due
            .compare_exchange(0, deadline, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            super::writeback::kick();
        }
    }

    fn writable(&self) -> KResult<()> {
        if self.ro {
            Err(Error::READ_ONLY)
        } else {
            Ok(())
        }
    }

    /// The node for `entry` (the one already known at its place, or a new one).
    fn node_for(&self, g: &mut Inner, entry: Entry) -> Arc<FatNode> {
        if let Some(&ino) = g.by_loc.get(&entry.loc)
            && let Some(n) = g.nodes.get(&ino).and_then(|k| k.node.upgrade())
        {
            return n;
        }
        if g.nodes.len() > 64 && g.nodes.len() > 2 * g.swept {
            let dead: Vec<u64> = g
                .nodes
                .iter()
                .filter(|(_, k)| k.node.strong_count() == 0)
                .map(|(&i, _)| i)
                .collect();
            for i in dead {
                if let Some(k) = g.nodes.remove(&i)
                    && let Some(e) = k.entry
                {
                    g.by_loc.remove(&e.loc);
                }
            }
            g.swept = g.nodes.len();
        }
        let ino = g.next_ino;
        g.next_ino += 1;
        let n = Arc::new(FatNode {
            fs: self.arc(),
            ino,
            kind: if entry.dir {
                vfs::KIND_DIR
            } else {
                vfs::KIND_FILE
            },
        });
        g.by_loc.insert(entry.loc, ino);
        g.nodes.insert(
            ino,
            Known {
                node: Arc::downgrade(&n),
                entry: Some(entry),
            },
        );
        n
    }

    /// Forgets the node at `loc` (removed or replaced): its handles fail from now on.
    fn forget(g: &mut Inner, loc: Loc) {
        if let Some(ino) = g.by_loc.remove(&loc) {
            g.nodes.remove(&ino);
        }
    }

    fn entry(g: &Inner, ino: u64) -> KResult<Option<Entry>> {
        match g.nodes.get(&ino) {
            Some(k) => Ok(k.entry.clone()),
            None if ino == ROOT_INO => Ok(None),
            None => Err(Error::NOT_FOUND),
        }
    }

    fn dir(g: &Inner, ino: u64) -> KResult<Dir> {
        match Self::entry(g, ino)? {
            None => Ok(g.vol.root()),
            Some(e) => g.vol.dir_of(&e).map_err(map_err),
        }
    }

    fn file(g: &Inner, ino: u64) -> KResult<Entry> {
        match Self::entry(g, ino)? {
            Some(e) if !e.dir => Ok(e),
            _ => Err(Error::IS_DIR),
        }
    }

    fn store(g: &mut Inner, ino: u64, e: Entry) {
        if let Some(k) = g.nodes.get_mut(&ino) {
            k.entry = Some(e);
        }
    }

    fn root_node(&self) -> Arc<FatNode> {
        // The root's node is made once and kept by the map (its entry is `None`).
        let mut g = self.inner.lock();
        if let Some(n) = g.nodes.get(&ROOT_INO).and_then(|k| k.node.upgrade()) {
            return n;
        }
        let n = Arc::new(FatNode {
            fs: self.arc(),
            ino: ROOT_INO,
            kind: vfs::KIND_DIR,
        });
        g.nodes.insert(
            ROOT_INO,
            Known {
                node: Arc::downgrade(&n),
                entry: None,
            },
        );
        n
    }

    /// Writes what the library holds back, then flushes the device.
    fn flush_now(&self) -> KResult<()> {
        if self.gone.load(Ordering::Acquire) {
            return Err(Error::IO);
        }
        self.due.store(0, Ordering::Release);
        let mut g = self.inner.lock();
        g.vol.flush().map_err(map_err)?;
        drop(g);
        self.dev.flush().map_err(|_| Error::IO)
    }
}

impl super::writeback::Committer for FatFs {
    fn due(&self) -> u64 {
        self.due.load(Ordering::Acquire)
    }
    fn commit(&self, _background: bool) -> KResult<()> {
        self.flush_now()
    }
}

pub struct FatNode {
    fs: Arc<FatFs>,
    ino: u64,
    kind: u32,
}

fn to_ns(s: u64) -> u64 {
    s.saturating_mul(1_000_000_000)
}

impl Node for FatNode {
    fn kind(&self) -> u32 {
        self.kind
    }

    fn size(&self) -> u64 {
        self.stat().map_or(0, |s| s.size)
    }

    fn ino(&self) -> u64 {
        self.ino
    }

    fn stat(&self) -> KResult<Stat> {
        let mut g = self.fs.lock()?;
        let e = FatFs::entry(&g, self.ino)?;
        let dir = self.kind == vfs::KIND_DIR;
        let size = if dir {
            let d = FatFs::dir(&g, self.ino)?;
            g.vol.list(d).map_err(map_err)?.len() as u64
        } else {
            e.as_ref().map_or(0, |e| e.size)
        };
        let ro = e.as_ref().is_some_and(|e| e.read_only);
        Ok(Stat {
            ino: self.ino,
            size,
            alloc_bytes: if dir { 0 } else { size },
            crtime: e.as_ref().map_or(0, |e| to_ns(e.ctime)),
            mtime: e.as_ref().map_or(0, |e| to_ns(e.mtime)),
            kind: self.kind,
            mode: match (dir, ro) {
                (true, _) => 0o755,
                (false, true) => 0o444,
                (false, false) => 0o644,
            },
            nlink: 1,
            flags: 0,
            fs_id: 0,
        })
    }

    fn lookup(&self, name: &str) -> KResult<Arc<dyn Node>> {
        if self.kind != vfs::KIND_DIR {
            return Err(Error::NOT_DIR);
        }
        let mut g = self.fs.lock()?;
        let d = FatFs::dir(&g, self.ino)?;
        let e = g.vol.lookup(d, name).map_err(map_err)?;
        Ok(self.fs.node_for(&mut g, e))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<usize> {
        let mut g = self.fs.lock()?;
        let e = FatFs::file(&g, self.ino)?;
        g.vol.read(&e, offset, buf).map_err(map_err)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> KResult<usize> {
        self.fs.writable()?;
        let mut g = self.fs.lock()?;
        let mut e = FatFs::file(&g, self.ino)?;
        let r = g.vol.write(&mut e, offset, buf, now_s());
        // Clusters may have been added even when the write failed part-way.
        FatFs::store(&mut g, self.ino, e);
        drop(g);
        self.fs.changed();
        r.map_err(map_err)
    }

    fn append(&self, buf: &[u8]) -> KResult<(usize, u64)> {
        self.fs.writable()?;
        let mut g = self.fs.lock()?;
        let mut e = FatFs::file(&g, self.ino)?;
        let at = e.size;
        let r = g.vol.write(&mut e, at, buf, now_s());
        let end = e.size;
        FatFs::store(&mut g, self.ino, e);
        drop(g);
        self.fs.changed();
        Ok((r.map_err(map_err)?, end))
    }

    fn truncate(&self, size: u64) -> KResult<()> {
        self.fs.writable()?;
        let mut g = self.fs.lock()?;
        let mut e = FatFs::file(&g, self.ino)?;
        let r = g.vol.truncate(&mut e, size, now_s());
        FatFs::store(&mut g, self.ino, e);
        drop(g);
        self.fs.changed();
        r.map_err(map_err)
    }

    fn set_times(&self, crtime: Option<u64>, mtime: Option<u64>) -> KResult<()> {
        self.fs.writable()?;
        let mut g = self.fs.lock()?;
        let Some(mut e) = FatFs::entry(&g, self.ino)? else {
            return Err(Error::UNSUPPORTED); // the root has no record
        };
        let r = g.vol.set_times(
            &mut e,
            crtime.map(|t| t / 1_000_000_000),
            mtime.map(|t| t / 1_000_000_000),
        );
        FatFs::store(&mut g, self.ino, e);
        drop(g);
        self.fs.changed();
        r.map_err(map_err)
    }

    fn readdir(&self, cookie: u64, out: &mut [DirEntry]) -> KResult<(usize, u64)> {
        if self.kind != vfs::KIND_DIR {
            return Err(Error::NOT_DIR);
        }
        let mut g = self.fs.lock()?;
        let d = FatFs::dir(&g, self.ino)?;
        let list = g.vol.list(d).map_err(map_err)?;
        let mut n = 0;
        let mut next = cookie;
        for e in list.iter().skip(cookie as usize) {
            if n == out.len() {
                break;
            }
            next += 1;
            // A name longer than the ABI allows (UTF-8 of 255 UTF-16 units) is left out.
            if e.name.len() > limits::NAME_MAX {
                continue;
            }
            let kind = if e.dir { vfs::KIND_DIR } else { vfs::KIND_FILE };
            // A directory's size is its number of entries (as on vibe-fs): FAT keeps no count,
            // so it is listed (one directory read each).
            let size = if e.dir {
                match g.vol.dir_of(e) {
                    Ok(sd) => g.vol.list(sd).map_or(0, |l| l.len() as u64),
                    Err(_) => 0,
                }
            } else {
                e.size
            };
            out[n] = dirent(&e.name, kind, size, to_ns(e.mtime));
            n += 1;
        }
        Ok((n, next))
    }

    fn vmo(&self) -> KResult<Arc<Vmo>> {
        if self.kind != vfs::KIND_FILE {
            return Err(Error::IS_DIR);
        }
        let size = self.stat()?.size;
        if size == 0 {
            return Err(Error::INVALID);
        }
        if size > limits::VMO_MAX as u64 {
            return Err(Error::NO_MEMORY);
        }
        let size = size as usize;
        let v = Vmo::new_anon(size)?;
        let mut buf = vec![0u8; size.min(VMO_CHUNK)];
        let mut off = 0;
        while off < size {
            let want = (size - off).min(buf.len());
            let n = self.read_at(off as u64, &mut buf[..want])?;
            if n == 0 {
                break;
            }
            v.write(off, &buf[..n])?;
            off += n;
        }
        Ok(v)
    }

    fn open(&self) -> KResult<()> {
        if self.kind == vfs::KIND_FILE {
            self.fs.opens.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn close(&self) {
        if self.kind == vfs::KIND_FILE {
            self.fs.opens.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl FatFs {
    fn ino_of(n: &dyn Node) -> u64 {
        n.ino()
    }
}

impl FileSystem for FatFs {
    fn root(&self) -> Arc<dyn Node> {
        self.root_node()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn read_only(&self) -> bool {
        self.ro
    }

    fn create(&self, dir: &dyn Node, name: &str, kind: u32, excl: bool) -> KResult<Arc<dyn Node>> {
        let d = Self::ino_of(dir);
        let mut g = self.lock()?;
        let dd = Self::dir(&g, d)?;
        let node = match g.vol.lookup(dd, name) {
            Ok(e) => {
                if excl {
                    return Err(Error::ALREADY_EXISTS);
                }
                self.node_for(&mut g, e)
            }
            Err(vibe_fat::Error::NotFound) => {
                self.writable()?;
                let e = g
                    .vol
                    .create(dd, name, kind == vfs::KIND_DIR, now_s())
                    .map_err(map_err)?;
                let n = self.node_for(&mut g, e);
                drop(g);
                self.changed();
                n
            }
            Err(e) => return Err(map_err(e)),
        };
        if node.kind == vfs::KIND_FILE {
            node.open()?;
        }
        Ok(node)
    }

    fn unlink(&self, dir: &dyn Node, name: &str) -> KResult<()> {
        self.writable()?;
        let d = Self::ino_of(dir);
        let mut g = self.lock()?;
        let dd = Self::dir(&g, d)?;
        let e = g.vol.lookup(dd, name).map_err(map_err)?;
        if e.dir {
            return Err(Error::IS_DIR);
        }
        let r = g.vol.remove(&e).map_err(map_err);
        Self::forget(&mut g, e.loc);
        drop(g);
        self.changed();
        r
    }

    fn rmdir(&self, dir: &dyn Node, name: &str) -> KResult<()> {
        self.writable()?;
        let d = Self::ino_of(dir);
        let mut g = self.lock()?;
        let dd = Self::dir(&g, d)?;
        let e = g.vol.lookup(dd, name).map_err(map_err)?;
        if !e.dir {
            return Err(Error::NOT_DIR);
        }
        g.vol.remove(&e).map_err(map_err)?;
        Self::forget(&mut g, e.loc);
        drop(g);
        self.changed();
        Ok(())
    }

    fn rename(&self, sdir: &dyn Node, sname: &str, ddir: &dyn Node, dname: &str) -> KResult<()> {
        self.writable()?;
        let (s, d) = (Self::ino_of(sdir), Self::ino_of(ddir));
        let mut g = self.lock()?;
        let sd = Self::dir(&g, s)?;
        let dd = Self::dir(&g, d)?;
        let src = g.vol.lookup(sd, sname).map_err(map_err)?;
        // A node already known keeps its fresher state (sizes written through it).
        let src = match g.by_loc.get(&src.loc).and_then(|i| g.nodes.get(i)) {
            Some(Known { entry: Some(e), .. }) => e.clone(),
            _ => src,
        };
        match g.vol.lookup(dd, dname) {
            Ok(t) if t.loc == src.loc => {} // a case change of the same name
            Ok(t) => {
                match (src.dir, t.dir) {
                    (true, false) => return Err(Error::NOT_DIR),
                    (false, true) => return Err(Error::IS_DIR),
                    _ => {}
                }
                if t.dir {
                    // An empty directory is replaced (vibe-fat refuses to: removed first).
                    let td = g.vol.dir_of(&t).map_err(map_err)?;
                    if src.dir && td == g.vol.dir_of(&src).map_err(map_err)? {
                        return Ok(());
                    }
                    g.vol.remove(&t).map_err(map_err)?;
                }
                Self::forget(&mut g, t.loc);
            }
            Err(vibe_fat::Error::NotFound) => {}
            Err(e) => return Err(map_err(e)),
        }
        let moved = g.vol.rename(&src, dd, dname, now_s()).map_err(map_err)?;
        if let Some(ino) = g.by_loc.remove(&src.loc) {
            g.by_loc.insert(moved.loc, ino);
            Self::store(&mut g, ino, moved);
        }
        drop(g);
        self.changed();
        Ok(())
    }

    fn sync(&self) -> KResult<()> {
        if self.gone.load(Ordering::Acquire) || self.due.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        self.flush_now()
    }

    fn statfs(&self) -> KResult<StatFs> {
        let mut g = self.lock()?;
        let u = g.vol.usage().map_err(map_err)?;
        let mut s = StatFs {
            block_size: u.cluster_bytes,
            flags: if self.ro { vfs::FLAG_READ_ONLY } else { 0 },
            total_blocks: u.clusters as u64,
            free_blocks: u.free as u64,
            avail_blocks: u.free as u64,
            ..StatFs::default()
        };
        put_name(&mut s.name, &self.name);
        Ok(s)
    }
}
