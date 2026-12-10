//! Memory cards (SD, eMMC) as block devices, shared by the card controller drivers: the
//! Raspberry Pi's SDHOST ([`super::sdhost`]) and the Amlogic `meson-gx-mmc` of the Banana Pi
//! boards ([`super::meson_mmc`]). The protocol (initialisation, transfers, recovery, the MBR
//! rule, the grow) is the pure `vibe-mmc` library; a controller implements its [`Host`] trait
//! (plus [`CardHost`] here) and this module registers what the card holds.
//!
//! Safety of the card's contents: the whole card is registered **read-only** (`mmc0`), so
//! nothing generic (the data-disk probe, which formats blank devices) can write it. Only MBR
//! partitions of type 0xDA ("non-filesystem data", vibeOS's data volume) that lie inside the
//! card, after sector 0, overlapping no other partition, are registered writable (`mmc0pN`),
//! and only when the driver's [`Policy`] allows writes at all. A card without one is only ever
//! read. One exception: a flashed image's data partition, while still blank and last on the
//! card, has its MBR entry's size extended to the end of the card at first boot
//! ([`vibe_mmc::io::grow_data_partition`]: only that field changes, read back after the write).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;

use vibe_mmc::io::{self, Grown, IoError};
use vibe_mmc::{BLOCK, Card, Error, Host, mbr};

use super::block::{self, BlockDevice, BlockError};
use crate::sync::Mutex;
use crate::{info, warn};

/// What a controller adds to [`Host`] for the write fence. The defaults do nothing (the Pi's
/// SDHOST relies on the block devices' read-only flags alone).
pub trait CardHost: Host + Send + 'static {
    /// The card is initialised (its addressing is known).
    fn attach(&mut self, _card: &Card) {}
    /// Writes to blocks `[start, start + len)` are allowed from now on (a data partition).
    fn allow_writes(&mut self, _start: u64, _len: u64) {}
    /// Writes to sector 0 are allowed while `open` (the grow only).
    fn allow_mbr(&mut self, _open: bool) {}
}

/// What a driver allows on a card.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Data partitions may be registered writable.
    pub writes: bool,
    /// The first-boot grow may rewrite sector 0 (only with `writes`).
    pub grow: bool,
    /// Tries again after a failed transfer, each after the card was brought back to `tran`.
    pub retries: u32,
}

/// A card and its controller.
pub struct MmcCard<H: CardHost> {
    host: Mutex<H>,
    pub info: Card,
    /// The whole card's device name (`mmc0`).
    pub name: String,
    /// The log lines' prefix (`sd` on the Pi, the device name elsewhere).
    pub log: &'static str,
    retries: u32,
}

fn block_error(e: Error) -> BlockError {
    match e {
        Error::OutOfRange => BlockError::OutOfRange,
        Error::WriteProtected => BlockError::ReadOnly,
        Error::NoMemory => BlockError::NoMemory,
        _ => BlockError::Io,
    }
}

impl<H: CardHost> MmcCard<H> {
    pub fn new(mut host: H, info: Card, name: &str, log: &'static str, retries: u32) -> MmcCard<H> {
        host.attach(&info);
        MmcCard {
            host: Mutex::new(host),
            info,
            name: String::from(name),
            log,
            retries,
        }
    }

    fn report(&self, e: &IoError) {
        if e.error != Error::OutOfRange {
            warn!(
                "{}: {} {} block(s) at {}: {:?}",
                self.log,
                if e.write { "write" } else { "read" },
                e.blocks,
                e.lba,
                e.error
            );
        }
    }

    /// `f` once, and again after a recovery up to `retries` times while it fails with an error
    /// worth retrying.
    fn retried(
        &self,
        mut f: impl FnMut(&mut H, &Card) -> Result<(), IoError>,
    ) -> Result<(), BlockError> {
        let mut host = self.host.lock();
        let mut tries = 0;
        loop {
            let e = match f(&mut host, &self.info) {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            self.report(&e);
            let again = !matches!(
                e.error,
                Error::OutOfRange | Error::WriteProtected | Error::NoMemory
            );
            if !again || tries >= self.retries {
                return Err(block_error(e.error));
            }
            tries += 1;
            if let Err(r) = io::recover(&mut *host, &self.info) {
                warn!("{}: recovery after the error failed: {:?}", self.log, r);
            }
        }
    }

    pub fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.retried(|h, c| io::read(h, c, lba, buf))
    }

    pub fn write(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.retried(|h, c| io::write(h, c, lba, buf))
    }

    /// Runs `f` with the controller locked (self-checks, the grow).
    pub fn with_host<R>(&self, f: impl FnOnce(&mut H, &Card) -> R) -> R {
        let mut h = self.host.lock();
        f(&mut h, &self.info)
    }
}

/// The whole card, read-only.
struct Whole<H: CardHost>(Arc<MmcCard<H>>);

impl<H: CardHost> BlockDevice for Whole<H> {
    fn name(&self) -> &str {
        &self.0.name
    }
    fn block_size(&self) -> usize {
        BLOCK
    }
    fn num_blocks(&self) -> u64 {
        self.0.info.blocks
    }
    fn read_only(&self) -> bool {
        true
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.0.read(lba, buf)
    }
    fn write_blocks(&self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::ReadOnly)
    }
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// A vibeOS data partition (MBR type 0xDA): writable, unless the card's policy forbids writes.
struct DataPart<H: CardHost> {
    card: Arc<MmcCard<H>>,
    name: String,
    start: u64,
    blocks: u64,
    read_only: bool,
}

impl<H: CardHost> BlockDevice for DataPart<H> {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        BLOCK
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.card.read(self.start + lba, buf)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        block::check_range(self, lba, buf.len())?;
        self.card.write(self.start + lba, buf)
    }
    fn flush(&self) -> Result<(), BlockError> {
        // Writes return once the card reports the blocks programmed (CMD13).
        Ok(())
    }
}

/// Registers the whole card (read-only), then reads its MBR, grows a blank data partition when
/// the policy allows (see the module docs), logs every partition and registers the data
/// partitions writable when the policy allows. Thread context.
pub fn register<H: CardHost>(card: Arc<MmcCard<H>>, policy: Policy) {
    let log = card.log;
    block::register(Arc::new(Whole(card.clone())));
    let mut mbr = [0u8; BLOCK];
    if card.read(0, &mut mbr).is_err() || !mbr::has_signature(&mbr) {
        info!("{}: no MBR partition table", log);
        return;
    }
    let blocks = card.info.blocks;
    if policy.writes && policy.grow {
        let mut scratch = vec![0u8; (mbr::BLANK_BLOCKS as usize + 1) * BLOCK];
        let grown = card.with_host(|h, c| {
            h.allow_mbr(true);
            let g = io::grow_data_partition(h, c, &mut mbr, &mut scratch);
            h.allow_mbr(false);
            g
        });
        match grown {
            Grown::Done(g) => info!(
                "{}: data partition {} grown from {} MiB to {} MiB to fill the card",
                log,
                g.index + 1,
                g.old_len / 2048,
                g.new_len / 2048
            ),
            // Registered at its old size.
            Grown::WriteFailed(e) => warn!(
                "{}: cannot grow data partition: {:?} (left as it was)",
                log, e.error
            ),
            Grown::VerifyFailed => warn!(
                "{}: grow of the data partition did not read back as written: the card's sector 0 may be changed; registered at its old size",
                log
            ),
            Grown::NotNeeded | Grown::NotBlank => {}
        }
    }
    for e in mbr::used(&mbr) {
        info!(
            "{}: partition {}: type {:#04x} ({}), {} MiB at block {}",
            log,
            e.index + 1,
            e.ty,
            mbr::type_name(e.ty),
            e.len / 2048,
            e.start
        );
        if e.ty != mbr::VIBE_DATA {
            continue;
        }
        if !mbr::writable(&mbr, &e, blocks) {
            warn!(
                "{}: partition {} is vibeOS data but outside the card, at sector 0 or overlapping another: not used",
                log,
                e.index + 1
            );
            continue;
        }
        if policy.writes {
            card.with_host(|h, _| h.allow_writes(e.start, e.len));
        } else {
            info!(
                "{}: partition {} registered read-only (writes not allowed on this card)",
                log,
                e.index + 1
            );
        }
        block::register(Arc::new(DataPart {
            card: card.clone(),
            name: format!("{}p{}", card.name, e.index + 1),
            start: e.start,
            blocks: e.len,
            read_only: !policy.writes,
        }));
    }
}
