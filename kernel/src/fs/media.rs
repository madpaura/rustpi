//! Removable media: the FAT and exFAT volumes of USB disks, mounted at `/media/<label>` when
//! the disk is plugged in and unmounted when it is pulled out or ejected ([`eject`],
//! `FS_EJECT`).
//!
//! A disk is a volume itself (a "superfloppy": what many sticks and cameras have), or holds an
//! MBR or GPT whose FAT/exFAT partitions are each a volume (MBR types 0x01, 0x04, 0x06, 0x07,
//! 0x0B, 0x0C, 0x0E, 0xEF; GPT basic data and EFI system partitions). Nothing else on a disk
//! is touched, nothing is ever formatted, and a volume that does not mount is left alone
//! (logged). The mount point is the volume label (a `/` or control character becomes `_`),
//! else the partition's device name (`sda1`); a name already taken gets the device name
//! appended.
//!
//! `/media` itself is an empty, read-only directory whose listing shows the mounted volumes.

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;

use vibe_abi::{DirEntry, fs as vfs, obj, signals};

use super::fat::FatFs;
use super::{FileSystem, Node};
use crate::drivers::block::BlockDevice;
use crate::drivers::partition::Partition;
use crate::object::{Error, KResult, KernelObject, SignalState, new_koid};
use crate::sync::SpinLock;
use crate::{info, warn};

/// MBR partition types that may hold FAT or exFAT.
const MBR_FAT: [u8; 8] = [0x01, 0x04, 0x06, 0x07, 0x0b, 0x0c, 0x0e, 0xef];
/// GPT: Microsoft basic data (`EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`) and the EFI system
/// partition (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`), in on-disk byte order.
const GPT_FAT: [[u8; 16]; 2] = [
    [
        0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99,
        0xc7,
    ],
    [
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ],
];

struct Mounted {
    /// The whole disk (`sda`).
    disk: String,
    /// `/media/NAME`.
    path: String,
    fs: Arc<FatFs>,
}

static MEDIA: SpinLock<Vec<Mounted>> = SpinLock::new(Vec::new());

static WATCHES: SpinLock<Vec<Weak<MediaWatch>>> = SpinLock::new(Vec::new());

/// A media watch (`obj::MEDIA_WATCH`): its own level-triggered `SIGNALED`, asserted on every
/// mount and unmount under `/media`, cleared by its owner before it lists `/media`.
pub struct MediaWatch {
    koid: u64,
    signals: SignalState,
}

impl MediaWatch {
    pub fn new() -> Arc<MediaWatch> {
        let w = Arc::new(MediaWatch {
            koid: new_koid(),
            signals: SignalState::new(0),
        });
        let mut ws = WATCHES.lock();
        ws.retain(|w| w.strong_count() > 0);
        ws.push(Arc::downgrade(&w));
        w
    }

    pub fn clear(&self) {
        self.signals.update(signals::SIGNALED, 0);
    }
}

impl KernelObject for MediaWatch {
    fn obj_type(&self) -> u32 {
        obj::MEDIA_WATCH
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}

/// Something was mounted or unmounted under `/media`.
fn changed() {
    CHANGES.store(crate::time::now_ns(), core::sync::atomic::Ordering::Release);
    let ws: Vec<Arc<MediaWatch>> = {
        let mut ws = WATCHES.lock();
        ws.retain(|w| w.strong_count() > 0);
        ws.iter().filter_map(|w| w.upgrade()).collect()
    };
    for w in ws {
        w.signals.update(0, signals::SIGNALED);
    }
}

/// Counts mounts and unmounts under `/media` (the directory's mtime moves with it).
static CHANGES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

struct MediaDir;

struct MediaRoot;

impl Node for MediaRoot {
    fn kind(&self) -> u32 {
        vfs::KIND_DIR
    }
    fn size(&self) -> u64 {
        0
    }
    fn ino(&self) -> u64 {
        1
    }
    fn stat(&self) -> KResult<vibe_abi::Stat> {
        Ok(vibe_abi::Stat {
            ino: 1,
            kind: vfs::KIND_DIR,
            mode: 0o555,
            nlink: 1,
            mtime: CHANGES.load(core::sync::atomic::Ordering::Acquire),
            ..vibe_abi::Stat::default()
        })
    }
    fn lookup(&self, _name: &str) -> KResult<Arc<dyn Node>> {
        Err(Error::NOT_FOUND)
    }
    fn readdir(&self, cookie: u64, _out: &mut [DirEntry]) -> KResult<(usize, u64)> {
        Ok((0, cookie))
    }
}

impl FileSystem for MediaDir {
    fn root(&self) -> Arc<dyn Node> {
        Arc::new(MediaRoot)
    }
    fn name(&self) -> &str {
        "media"
    }
    fn read_only(&self) -> bool {
        true
    }
}

/// Mounts the empty `/media` directory (boot, after `/`).
pub fn init() {
    if let Err(e) = super::mount("/media", Arc::new(MediaDir)) {
        warn!("media: cannot mount /media: {:?}", e);
    }
}

fn mount_name(fs: &FatFs) -> String {
    let clean: String = fs
        .label()
        .unwrap_or("")
        .trim()
        .chars()
        .map(|c| if c == '/' || c.is_control() { '_' } else { c })
        .collect();
    let base = if clean.is_empty() || clean == "." || clean == ".." {
        String::from(fs.device())
    } else {
        clean
    };
    let taken = |n: &str| {
        let p = alloc::format!("/media/{n}");
        MEDIA.lock().iter().any(|m| m.path == p)
    };
    if taken(&base) {
        alloc::format!("{} ({})", base, fs.device())
    } else {
        base
    }
}

fn mount_volume(disk: &str, fs: Arc<FatFs>) {
    let name = mount_name(&fs);
    let path = alloc::format!("/media/{name}");
    let st = fs.statfs().unwrap_or_default();
    if let Err(e) = super::mount(&path, fs.clone()) {
        warn!("media: cannot mount {} at {}: {:?}", fs.name(), path, e);
        return;
    }
    info!(
        "media: {} ({} MiB, {} MiB free{}) at {}",
        fs.name(),
        (st.total_blocks * st.block_size as u64) >> 20,
        (st.free_blocks * st.block_size as u64) >> 20,
        if fs.read_only() { ", read-only" } else { "" },
        path
    );
    MEDIA.lock().push(Mounted {
        disk: String::from(disk),
        path,
        fs,
    });
    changed();
}

/// The FAT/exFAT partitions of `disk` from its MBR or GPT: `(name, start, blocks)`.
fn partitions(disk: &Arc<dyn BlockDevice>) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for ty in &GPT_FAT {
        if let Some(found) = crate::drivers::partition::find(&**disk, ty) {
            for (i, start, len) in found {
                out.push((alloc::format!("{}{}", disk.name(), i), start, len));
            }
        }
    }
    if !out.is_empty() {
        out.sort_by_key(|p| p.1);
        return out;
    }
    let bs = disk.block_size();
    let mut b = vec![0u8; bs];
    if disk.read_blocks(0, &mut b).is_err() || b[510..512] != [0x55, 0xaa] {
        return out;
    }
    for i in 0..4 {
        let e = &b[446 + 16 * i..462 + 16 * i];
        if e[4] == 0xee {
            return Vec::new(); // a GPT that did not validate: leave it alone
        }
        let start = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
        let len = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as u64;
        // In the disk's own blocks (4 KiB on 4K-sector disks).
        if MBR_FAT.contains(&e[4]) && start != 0 && len != 0 {
            out.push((alloc::format!("{}{}", disk.name(), i + 1), start, len));
        }
    }
    out
}

/// A USB disk appeared (thread context; after `/data` had its chance at it): mounts its FAT
/// and exFAT volumes.
pub fn disk_added(disk: Arc<dyn BlockDevice>) {
    let name = String::from(disk.name());
    // The whole disk first: a superfloppy's boot sector also ends in 0x55AA.
    if let Some(fs) = FatFs::open(disk.clone()) {
        mount_volume(&name, fs);
        return;
    }
    let mut any = false;
    for (pname, start, len) in partitions(&disk) {
        let Some(p) = Partition::new(disk.clone(), pname.clone(), start, len) else {
            info!("media: {}: partition outside the disk, skipped", pname);
            continue;
        };
        match FatFs::open(Arc::new(p)) {
            Some(fs) => {
                mount_volume(&name, fs);
                any = true;
            }
            None => info!("media: {}: no FAT or exFAT volume", pname),
        }
    }
    if !any {
        info!("media: {}: nothing to mount", name);
    }
}

fn unmount_disk(disk: &str) -> Vec<Mounted> {
    let gone: Vec<Mounted> = {
        let mut m = MEDIA.lock();
        let (gone, keep) = core::mem::take(&mut *m)
            .into_iter()
            .partition(|x| x.disk == disk);
        *m = keep;
        gone
    };
    for g in &gone {
        let _ = super::unmount(&g.path);
    }
    if !gone.is_empty() {
        changed();
    }
    gone
}

/// A USB disk went away: its volumes are unmounted; open files on them fail from now on.
/// What had not been written yet is lost (eject first).
pub fn disk_removed(disk: &str) {
    for g in unmount_disk(disk) {
        g.fs.detach();
        info!("media: {} removed without eject ({})", g.path, g.fs.name());
    }
}

/// The mounted removable volume at `comps`: its disk, mount path, filesystem and every volume
/// of its disk. Refused with `UNSUPPORTED` when the disk also holds the data volume, `BUSY`
/// while a file on the disk is open.
fn removable(comps: &[&str]) -> KResult<(String, String, Arc<FatFs>, Vec<Arc<FatFs>>)> {
    let mut p = String::from("/");
    p.push_str(&comps.join("/"));
    let m = MEDIA.lock();
    let me = m.iter().find(|x| x.path == p).ok_or(Error::NOT_FOUND)?;
    let disk = me.disk.clone();
    let fs = me.fs.clone();
    let vols: Vec<Arc<FatFs>> = m
        .iter()
        .filter(|x| x.disk == disk)
        .map(|x| x.fs.clone())
        .collect();
    drop(m);
    // The disk may also hold the data volume (the Pi card image on a stick: `sda2` is
    // `/data`), which stays mounted for as long as the system runs: never "safe to remove".
    let holds_data = super::mounted().iter().any(|(path, f)| {
        path == "/data"
            && f.name().rsplit(' ').next().is_some_and(|dev| {
                dev.strip_prefix(disk.as_str())
                    .is_some_and(|rest| rest.bytes().all(|c| c.is_ascii_digit()))
            })
    });
    if holds_data {
        return Err(Error::UNSUPPORTED);
    }
    if vols.iter().any(|v| v.open_files() > 0) {
        return Err(Error::BUSY);
    }
    Ok((disk, p, fs, vols))
}

/// `FS_FORMAT`: erases the removable volume at `comps` and makes a new one of `kind` named
/// `label` in its place, then mounts it (see `sys::FS_FORMAT`).
pub fn format(comps: &[&str], kind: vibe_fat::format::Kind, label: &str) -> KResult<()> {
    vibe_fat::format::check_label(kind, label).map_err(|_| Error::INVALID)?;
    let (disk, path, fs, _) = removable(comps)?;
    let dev = fs.block_device().clone();
    if dev.read_only() {
        return Err(Error::READ_ONLY);
    }
    // This volume only goes: the disk's other volumes stay mounted.
    MEDIA.lock().retain(|x| x.path != path);
    let _ = super::unmount(&path);
    fs.detach();
    changed();
    let t = crate::time::Instant::now();
    let mut d = super::fat::BlkDisk(dev.clone());
    let r = vibe_fat::format::format(&mut d, kind, label, super::fat::now_s())
        .map_err(super::fat::map_err)
        .and_then(|_| dev.flush().map_err(|_| Error::IO));
    match &r {
        Ok(()) => info!(
            "media: {} formatted as {} \"{}\" in {} ms",
            dev.name(),
            if kind == vibe_fat::format::Kind::Fat {
                "FAT"
            } else {
                "exFAT"
            },
            label,
            t.elapsed().as_millis()
        ),
        Err(e) => warn!("media: formatting {} failed: {:?}", dev.name(), e),
    }
    // Whatever is there now (the new volume; after a failure, what is left, if it mounts).
    if let Some(fs) = FatFs::open(dev) {
        mount_volume(&disk, fs);
    }
    r
}

/// `FS_EJECT`: makes every volume of the disk holding the mount `path` durable and unmounts
/// them, so the disk can be pulled out. `BUSY` (nothing changed) while a file on one of them
/// is open; `UNSUPPORTED` (nothing changed) when the disk also holds the data volume;
/// `NOT_FOUND` if `path` is not a removable volume; `IO` if a volume cannot be written (it
/// stays mounted).
pub fn eject(comps: &[&str]) -> KResult<()> {
    let (disk, _, _, vols) = removable(comps)?;
    for v in &vols {
        v.sync()?;
    }
    for g in unmount_disk(&disk) {
        g.fs.detach();
        info!("media: {} ejected", g.path);
    }
    Ok(())
}
