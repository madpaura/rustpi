//! # vibe-fat — FAT12/16/32 and exFAT, read and write
//!
//! A pure library (`no_std` + `alloc`, no syscalls): the filesystems of ordinary USB sticks,
//! SD cards and card readers, so RustPi can open what other computers wrote. Original code
//! following Microsoft's FAT specification (FAT12/16/32, VFAT long names) and exFAT
//! specification (published 2019). The caller gives a [`Disk`] (sectors of 512 bytes: a
//! partition) and the current time; [`Volume`] does the rest.
//!
//! What is kept from the formats: long and short names, sizes, creation and modification
//! times, the read-only attribute (shown, not enforced on the owner), the volume label. Not
//! written: access dates, the archive bit beyond setting it on change, exFAT's TexFAT, ACLs,
//! the "volume dirty" flag (a removed-without-eject stick is checked by its next host anyway).

#![no_std]

extern crate alloc;

pub mod exfat;
pub mod fat;
pub mod format;
pub mod name;
pub mod time;

use alloc::string::String;
use alloc::vec::Vec;

/// Errors a volume operation gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The disk failed a read or a write.
    Io,
    /// The on-disk structures are inconsistent (what was found, roughly).
    Corrupt(&'static str),
    /// Not a FAT or exFAT filesystem.
    NotFat,
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    /// No free cluster (or the fixed FAT12/16 root directory is full).
    NoSpace,
    /// A name FAT cannot hold (empty, too long, a reserved character, `.`/`..`).
    BadName,
    /// The file would exceed the format's size limit (4 GiB - 1 on FAT).
    TooBig,
    /// Moving a directory into itself.
    Loop,
    Unsupported(&'static str),
}

/// Sectors of 512 bytes, numbered from the start of the filesystem (a partition).
pub trait Disk {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), Error>;
    /// Sectors in the partition.
    fn sectors(&self) -> u64;
}

/// Bytes per disk sector ([`Disk`]).
pub const SECTOR: usize = 512;

/// A file or directory: what a listing gives and what operations take. `loc` names the
/// directory entry (it changes when the entry is renamed or moved).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds (UTC: FAT keeps no time zone).
    pub mtime: u64,
    pub ctime: u64,
    pub read_only: bool,
    pub hidden: bool,
    /// First cluster (0: an empty file).
    pub cluster: u32,
    /// exFAT: the clusters are contiguous and the FAT is not used for them (`NoFatChain`).
    pub contig: bool,
    /// exFAT: the bytes written so far (`ValidDataLength`); past them a file reads as zeros.
    /// FAT: the size.
    pub valid: u64,
    pub loc: Loc,
}

/// Where an entry's directory record is: its directory and its place there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Loc {
    /// The directory's first cluster (0: FAT12/16's fixed root directory).
    pub dir: u32,
    /// Index of the entry's main (short-name / file) record in the directory.
    pub index: u32,
    /// Records before it that belong to it (long-name parts, exFAT's set before the name).
    pub extra: u32,
}

/// A directory to list or create in: its first cluster (0: FAT12/16's fixed root) and, on
/// exFAT, its size in bytes, whether it is contiguous without a FAT chain, and the entry that
/// describes it (none for the root).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Dir {
    pub cluster: u32,
    pub size: u64,
    pub contig: bool,
    pub owner: Option<Loc>,
}

impl Dir {
    /// A directory reached through the FAT (all of FAT12/16/32's).
    pub fn chain(cluster: u32) -> Dir {
        Dir {
            cluster,
            size: 0,
            contig: false,
            owner: None,
        }
    }
}

/// Usage figures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub cluster_bytes: u32,
    pub clusters: u32,
    pub free: u32,
}

/// A mounted FAT or exFAT volume.
pub enum Volume<D: Disk> {
    Fat(fat::Fat<D>),
    ExFat(exfat::ExFat<D>),
}

impl<D: Disk> Volume<D> {
    /// Recognises the filesystem on `disk`.
    pub fn open(disk: D) -> Result<Volume<D>, (Error, D)> {
        match fat::Fat::open(disk) {
            Ok(f) => Ok(Volume::Fat(f)),
            Err((Error::NotFat, disk)) => exfat::ExFat::open(disk).map(Volume::ExFat),
            Err(e) => Err(e),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Volume::Fat(f) => f.kind_name(),
            Volume::ExFat(f) => f.kind_name(),
        }
    }

    /// The volume label, if it has one.
    pub fn label(&self) -> Option<&str> {
        match self {
            Volume::Fat(f) => f.label(),
            Volume::ExFat(f) => f.label(),
        }
    }

    pub fn root(&self) -> Dir {
        match self {
            Volume::Fat(f) => f.root(),
            Volume::ExFat(f) => f.root(),
        }
    }

    /// The directory an entry is (it must be one).
    pub fn dir_of(&self, e: &Entry) -> Result<Dir, Error> {
        match self {
            Volume::Fat(f) => f.dir_of(e),
            Volume::ExFat(f) => f.dir_of(e),
        }
    }

    pub fn list(&mut self, dir: Dir) -> Result<Vec<Entry>, Error> {
        match self {
            Volume::Fat(f) => f.list(dir),
            Volume::ExFat(f) => f.list(dir),
        }
    }

    /// `name` in `dir`, compared without regard to case (as the formats do).
    pub fn lookup(&mut self, dir: Dir, name: &str) -> Result<Entry, Error> {
        match self {
            Volume::Fat(f) => f.lookup(dir, name),
            Volume::ExFat(f) => f.lookup(dir, name),
        }
    }

    pub fn read(&mut self, e: &Entry, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        match self {
            Volume::Fat(f) => f.read(e, offset, buf),
            Volume::ExFat(f) => f.read(e, offset, buf),
        }
    }

    /// Writes `data` at `offset` (a gap is zero-filled), updating `e` (size, cluster, mtime).
    pub fn write(
        &mut self,
        e: &mut Entry,
        offset: u64,
        data: &[u8],
        now: u64,
    ) -> Result<usize, Error> {
        match self {
            Volume::Fat(f) => f.write(e, offset, data, now),
            Volume::ExFat(f) => f.write(e, offset, data, now),
        }
    }

    pub fn truncate(&mut self, e: &mut Entry, size: u64, now: u64) -> Result<(), Error> {
        match self {
            Volume::Fat(f) => f.truncate(e, size, now),
            Volume::ExFat(f) => f.truncate(e, size, now),
        }
    }

    pub fn set_times(
        &mut self,
        e: &mut Entry,
        ctime: Option<u64>,
        mtime: Option<u64>,
    ) -> Result<(), Error> {
        match self {
            Volume::Fat(f) => f.set_times(e, ctime, mtime),
            Volume::ExFat(f) => f.set_times(e, ctime, mtime),
        }
    }

    pub fn create(&mut self, dir: Dir, name: &str, is_dir: bool, now: u64) -> Result<Entry, Error> {
        match self {
            Volume::Fat(f) => f.create(dir, name, is_dir, now),
            Volume::ExFat(f) => f.create(dir, name, is_dir, now),
        }
    }

    /// Removes a file, or an empty directory.
    pub fn remove(&mut self, e: &Entry) -> Result<(), Error> {
        match self {
            Volume::Fat(f) => f.remove(e),
            Volume::ExFat(f) => f.remove(e),
        }
    }

    /// Renames `e` to `name` in `to`; an existing file of that name is replaced (an existing
    /// directory is `Exists`). Returns the entry at its new place.
    pub fn rename(&mut self, e: &Entry, to: Dir, name: &str, now: u64) -> Result<Entry, Error> {
        match self {
            Volume::Fat(f) => f.rename(e, to, name, now),
            Volume::ExFat(f) => f.rename(e, to, name, now),
        }
    }

    pub fn usage(&mut self) -> Result<Usage, Error> {
        match self {
            Volume::Fat(f) => f.usage(),
            Volume::ExFat(f) => f.usage(),
        }
    }

    /// Writes everything held back (FAT sectors, the free count) to the disk.
    pub fn flush(&mut self) -> Result<(), Error> {
        match self {
            Volume::Fat(f) => f.flush(),
            Volume::ExFat(f) => f.flush(),
        }
    }

    pub fn into_disk(self) -> D {
        match self {
            Volume::Fat(f) => f.into_disk(),
            Volume::ExFat(f) => f.into_disk(),
        }
    }
}

/// Little-endian helpers.
pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
