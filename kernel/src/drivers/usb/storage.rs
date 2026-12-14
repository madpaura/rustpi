//! USB mass storage (class 8, SCSI transparent command set, Bulk-Only Transport): USB sticks
//! and card readers as block devices (`sda`, `sdb`, ...).
//!
//! Bulk-Only Transport (USB MSC BOT 1.0): every SCSI command is a 31-byte Command Block Wrapper
//! on the bulk OUT endpoint, then the data stage (IN or OUT), then a 13-byte Command Status
//! Wrapper on bulk IN. A stalled endpoint is cleared (CLEAR_FEATURE ENDPOINT_HALT); a confused
//! device gets the class's Bulk-Only Mass Storage Reset and both halts cleared ("reset
//! recovery"; the controller restarts its data toggle with the halt). A read or
//! write that fails transiently (phase error, transfer error, unit attention) is retried after
//! reset recovery, up to [`RETRIES`] times, before the block layer sees an I/O error.
//!
//! Commands: INQUIRY (name), TEST UNIT READY (until the medium is ready), READ CAPACITY(10),
//! READ(10), WRITE(10), SYNCHRONIZE CACHE(10) (flush), REQUEST SENSE after a failed command.
//! LUN 0 only; media up to 2 TiB.
//!
//! The device registers as a writable block device; `fs::disk` mounts it at `/data` if it holds
//! a vibe-fs volume or is blank (first 8 KiB zero), else `fs::media` mounts its FAT and exFAT
//! volumes under `/media` — a stick with files on it is never formatted. Unplugged, its I/O
//! fails (`/data` goes read-only, by design; `/media` volumes are unmounted).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use super::bus::UsbDevice;
use super::hcd::{DeviceId, Hcd, PipeId, XferError};
use crate::drivers::block::{self, BlockDevice, BlockError};
use crate::sync::Mutex;
use crate::{info, sched, warn};
use vibe_usb::desc::{Interface, TransferType};
use vibe_usb::setup::Setup;

const CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC"
const CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS"
/// Largest single READ(10)/WRITE(10): 64 KiB.
const MAX_COMMAND_BYTES: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
/// A failed READ(10)/WRITE(10) is tried this many more times after reset recovery.
const RETRIES: u32 = 3;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Pipes {
    hc: &'static Hcd,
    dev: DeviceId,
    bulk_in: PipeId,
    bulk_out: PipeId,
    interface: u16,
    tag: u32,
    /// `usbbench`: microseconds spent in the CBW, data and CSW stages (when `Some`).
    timing: Option<[u64; 3]>,
}

pub struct Storage {
    name: String,
    pipes: Mutex<Pipes>,
    block_size: usize,
    blocks: u64,
    gone: AtomicBool,
}

/// A mass-storage interface in use.
pub struct Handle(Arc<Storage>);

#[derive(Debug)]
enum CmdError {
    Usb(XferError),
    /// CSW status 1: the command failed (see REQUEST SENSE).
    Failed,
    /// CSW status 2 or a malformed CSW: reset recovery needed.
    Phase,
}

impl From<XferError> for CmdError {
    fn from(e: XferError) -> Self {
        CmdError::Usb(e)
    }
}

impl Pipes {
    fn bulk(&mut self, dir_in: bool, buf: &mut [u8]) -> Result<usize, XferError> {
        let hc = self.hc;
        let pipe = if dir_in { self.bulk_in } else { self.bulk_out };
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(hc.max_transfer());
            let got = hc.transfer(pipe, &mut buf[done..done + n], TIMEOUT)?;
            done += got;
            if dir_in && got < n {
                break; // short packet: the device has no more
            }
        }
        Ok(done)
    }

    fn clear_halt(&mut self, dir_in: bool) {
        // CLEAR_FEATURE(ENDPOINT_HALT) to the endpoint; its toggle restarts at DATA0.
        let _ = self
            .hc
            .clear_halt(if dir_in { self.bulk_in } else { self.bulk_out });
    }

    fn reset_recovery(&mut self) {
        // Bulk-Only Mass Storage Reset (class, interface), then both halts.
        let s = Setup {
            request_type: 0x21,
            request: 0xff,
            value: 0,
            index: self.interface,
            length: 0,
        };
        let _ = self.hc.control(self.dev, s, &mut []);
        self.clear_halt(true);
        self.clear_halt(false);
    }

    /// One SCSI command: CBW, data stage into/from `data`, CSW. Returns the bytes moved.
    fn command(&mut self, cdb: &[u8], data: &mut [u8], dir_in: bool) -> Result<usize, CmdError> {
        self.tag = self.tag.wrapping_add(1);
        let mut cbw = [0u8; 31];
        cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = if dir_in { 0x80 } else { 0 };
        cbw[13] = 0; // LUN
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        let mut t = crate::time::Instant::now();
        let mut lap = |p: &mut Pipes, k: usize| {
            if let Some(tm) = &mut p.timing {
                tm[k] += t.elapsed().as_micros() as u64;
                t = crate::time::Instant::now();
            }
        };
        let r = self.bulk(false, &mut cbw);
        lap(self, 0);
        if let Err(e) = r {
            if e == XferError::Stall {
                self.reset_recovery();
            }
            return Err(e.into());
        }
        let mut moved = 0;
        if !data.is_empty() {
            let r = self.bulk(dir_in, data);
            lap(self, 1);
            match r {
                Ok(n) => moved = n,
                // A stalled data stage: clear it and read the CSW anyway (BOT 6.7.2).
                Err(XferError::Stall) => self.clear_halt(dir_in),
                Err(e) => return Err(e.into()),
            }
        }
        let mut csw = [0u8; 13];
        let r = self.bulk(true, &mut csw);
        lap(self, 2);
        let n = match r {
            Ok(n) => n,
            Err(XferError::Stall) => {
                self.clear_halt(true);
                self.bulk(true, &mut csw)?
            }
            Err(e) => return Err(e.into()),
        };
        let sig = u32::from_le_bytes([csw[0], csw[1], csw[2], csw[3]]);
        let tag = u32::from_le_bytes([csw[4], csw[5], csw[6], csw[7]]);
        if n != 13 || sig != CSW_SIGNATURE || tag != self.tag || csw[12] >= 2 {
            self.reset_recovery();
            return Err(CmdError::Phase);
        }
        if csw[12] == 1 {
            return Err(CmdError::Failed);
        }
        Ok(moved)
    }

    /// The sense key of the last failure (REQUEST SENSE), for the log.
    fn sense(&mut self) -> Option<(u8, u8, u8)> {
        let mut s = [0u8; 18];
        self.command(&[0x03, 0, 0, 0, 18, 0], &mut s, true).ok()?;
        Some((s[2] & 0xf, s[12], s[13]))
    }
}

impl Storage {
    fn io(&self, lba: u64, buf: &mut [u8], write: bool) -> Result<(), BlockError> {
        self.io_in(lba, buf, write, MAX_COMMAND_BYTES)
    }

    /// I/O in SCSI commands of at most `max_command` bytes.
    fn io_in(
        &self,
        lba: u64,
        buf: &mut [u8],
        write: bool,
        max_command: usize,
    ) -> Result<(), BlockError> {
        if self.gone.load(Ordering::Acquire) {
            return Err(BlockError::Io);
        }
        let mut p = self.pipes.lock();
        let per = (max_command / self.block_size).clamp(1, 0xffff);
        for (k, chunk) in buf.chunks_mut(per * self.block_size).enumerate() {
            let at = lba + (k * per) as u64;
            let at32 = u32::try_from(at).map_err(|_| BlockError::OutOfRange)?;
            let count = (chunk.len() / self.block_size) as u16;
            let mut cdb = [0u8; 10];
            cdb[0] = if write { 0x2a } else { 0x28 };
            cdb[2..6].copy_from_slice(&at32.to_be_bytes());
            cdb[7..9].copy_from_slice(&count.to_be_bytes());
            // A transient failure (a phase error, a lost or garbled transfer, a unit attention)
            // is retried after reset recovery, as Linux's usb-storage does: a stick that
            // reports a phase error with no sense data in the middle of a long write takes the
            // same command again. Reads and writes of whole blocks are idempotent.
            let mut attempt = 0;
            loop {
                let r = p.command(&cdb, chunk, !write);
                if matches!(r, Ok(n) if n == chunk.len()) {
                    break;
                }
                let sense = p.sense();
                let what = if write { "write" } else { "read" };
                let transient = match &r {
                    Ok(_) | Err(CmdError::Phase) | Err(CmdError::Usb(_)) => true,
                    // No sense, recovered error, not ready, unit attention, aborted command.
                    Err(CmdError::Failed) => {
                        matches!(sense, None | Some((0 | 1 | 2 | 6 | 0xb, _, _)))
                    }
                };
                if !transient || attempt == RETRIES {
                    warn!(
                        "usb: {}: {} {} block(s) at {}: {:?}, sense {:x?}",
                        self.name, what, count, at, r, sense
                    );
                    return Err(BlockError::Io);
                }
                attempt += 1;
                warn!(
                    "usb: {}: {} {} block(s) at {}: {:?}, sense {:x?}: retrying ({}/{})",
                    self.name, what, count, at, r, sense, attempt, RETRIES
                );
                if !matches!(r, Err(CmdError::Phase)) {
                    // A phase error has had its reset recovery already.
                    p.reset_recovery();
                }
                sched::sleep(Duration::from_millis(50 << attempt));
            }
        }
        Ok(())
    }
}

impl BlockDevice for Storage {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_only(&self) -> bool {
        false
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        crate::drivers::leds::activity();
        self.io(lba, buf, false)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        crate::drivers::leds::activity();
        let mut copy = buf.to_vec();
        self.io(lba, &mut copy, true)
    }
    fn flush(&self) -> Result<(), BlockError> {
        if self.gone.load(Ordering::Acquire) {
            return Err(BlockError::Io);
        }
        let mut p = self.pipes.lock();
        // SYNCHRONIZE CACHE(10); devices without a cache may refuse it, which is fine.
        let _ = p.command(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut [], false);
        Ok(())
    }
}

/// Sets up mass-storage interface `iface` (SCSI over Bulk-Only) and registers it as a block
/// device; `None` if it is not one or does not come up (logged).
pub fn attach(usb: &UsbDevice, iface: &Interface) -> Option<Handle> {
    if iface.class != 8 || iface.subclass != 6 || iface.protocol != 0x50 {
        info!(
            "usb: mass-storage interface {} with subclass {:#x} protocol {:#x}: not supported",
            iface.number, iface.subclass, iface.protocol
        );
        return None;
    }
    let ep = |dir_in: bool| {
        iface
            .endpoints
            .iter()
            .flatten()
            .find(|e| e.transfer == TransferType::Bulk && e.is_in() == dir_in)
            .copied()
    };
    let (ein, eout) = (ep(true)?, ep(false)?);
    let mut p = Pipes {
        hc: usb.hc,
        dev: usb.id,
        bulk_in: usb.pipe(&ein)?,
        bulk_out: usb.pipe(&eout)?,
        interface: iface.number as u16,
        tag: 0,
        timing: None,
    };
    let mut inq = [0u8; 36];
    let name_str = match p.command(&[0x12, 0, 0, 0, 36, 0], &mut inq, true) {
        Ok(_) => {
            let text = |b: &[u8]| {
                String::from_utf8_lossy(b)
                    .trim_matches(|c: char| c == ' ' || c == '\0')
                    .into()
            };
            let (v, m): (String, String) = (text(&inq[8..16]), text(&inq[16..32]));
            format!("{v} {m}")
        }
        Err(e) => {
            warn!("usb: mass storage: INQUIRY failed: {:?}", e);
            return None;
        }
    };
    // Media spin up / card readers settle: TEST UNIT READY until it passes (up to ~10 s).
    let mut ready = false;
    for _ in 0..40 {
        if p.command(&[0; 6], &mut [], false).is_ok() {
            ready = true;
            break;
        }
        let _ = p.sense();
        sched::sleep(Duration::from_millis(250));
    }
    if !ready {
        info!("usb: \"{}\": no medium", name_str);
        return None;
    }
    let mut cap = [0u8; 8];
    if let Err(e) = p.command(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut cap, true) {
        warn!("usb: \"{}\": READ CAPACITY failed: {:?}", name_str, e);
        return None;
    }
    let last = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]);
    let bs = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]) as usize;
    if last == u32::MAX || !(512..=4096).contains(&bs) || !bs.is_power_of_two() {
        warn!(
            "usb: \"{}\": unsupported capacity ({} blocks of {} bytes)",
            name_str,
            last as u64 + 1,
            bs
        );
        return None;
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("sd{}", (b'a' + (n % 26) as u8) as char);
    let blocks = last as u64 + 1;
    crate::hwinfo::set(
        &format!("storage.usb_{name}"),
        &format!("{} ({} MiB)", name_str.trim(), (blocks * bs as u64) >> 20),
    );
    info!(
        "usb: {} \"{}\": {} MiB ({} blocks of {} bytes)",
        name,
        name_str,
        (blocks * bs as u64) >> 20,
        blocks,
        bs
    );
    let s = Arc::new(Storage {
        name,
        pipes: Mutex::new(p),
        block_size: bs,
        blocks,
        gone: AtomicBool::new(false),
    });
    block::register(s.clone());
    if crate::bootargs::has("usbbench") {
        let b = s.clone();
        let _ = sched::spawn("usb-bench", move || bench(&b));
    }
    // The Pi card image on a stick (booting from USB): its data partition first.
    let disk: Arc<dyn block::BlockDevice> = s.clone();
    for p in crate::drivers::partition::scan_mbr(&disk) {
        crate::fs::disk::device_added(p);
    }
    // Not the data volume itself: its FAT/exFAT volumes go under /media.
    if !crate::fs::disk::device_added(s.clone()) {
        crate::fs::media::disk_added(disk);
    }
    Some(Handle(s))
}

/// `usbbench`: reads the first 64 MiB of the disk (or all of a smaller one) once with each
/// SCSI command size and logs the speeds. Read-only: no filesystem is involved, nothing is
/// written.
fn bench(s: &Storage) {
    let total = (64usize << 20).min(s.blocks as usize * s.block_size);
    let mut buf = alloc::vec![0u8; 1 << 20];
    let mut line = String::new();
    for cmd in [64usize << 10, 256 << 10, 1 << 20] {
        let t = crate::time::Instant::now();
        let mut at = 0usize;
        let mut ok = true;
        while at < total {
            let n = (total - at).min(buf.len());
            let lba = (at / s.block_size) as u64;
            if s.io_in(lba, &mut buf[..n], false, cmd).is_err() {
                ok = false;
                break;
            }
            at += n;
        }
        let us = t.elapsed().as_micros() as u64;
        if ok {
            line.push_str(&format!(
                ", {} KiB commands {} MB/s",
                cmd >> 10,
                total as u64 / us.max(1)
            ));
        } else {
            line.push_str(&format!(", {} KiB commands failed", cmd >> 10));
        }
    }
    info!(
        "usb: {} bench: read {} MiB{}",
        s.name,
        total >> 20,
        line
    );
    // Where the time goes: 256 commands of 64 KiB, each stage timed; USB 3 link errors
    // counted meanwhile.
    let hc = s.pipes.lock().hc;
    let before = hc.link_errors();
    s.pipes.lock().timing = Some([0; 3]);
    let n = 256u64;
    // 1 GiB in when the disk is that large (another region than the passes above).
    let base = if s.blocks * s.block_size as u64 > 2 << 30 {
        (1u64 << 30) / s.block_size as u64
    } else {
        0
    };
    for k in 0..n {
        let lba = base + k * (65536 / s.block_size as u64);
        if s.io_in(lba, &mut buf[..65536], false, 65536).is_err() {
            break;
        }
    }
    let tm = s.pipes.lock().timing.take().unwrap_or_default();
    for (p, e, sc) in hc.link_errors() {
        if sc & 1 != 0 {
            let e0 = before.iter().find(|b| b.0 == p).map_or(0, |b| b.1);
            info!(
                "usb: {} bench: USB 3 root port {}: link errors {} -> {}, PORTSC {:#010x}",
                s.name, p, e0, e, sc
            );
        }
    }
    info!(
        "usb: {} bench: per 64 KiB command: CBW {} us, data {} us, CSW {} us",
        s.name,
        tm[0] / n,
        tm[1] / n,
        tm[2] / n
    );
}

/// The device went away: its I/O fails from now on.
pub fn detach(h: Handle) {
    h.0.gone.store(true, Ordering::Release);
    crate::fs::media::disk_removed(&h.0.name);
    crate::hwinfo::remove_prefix(&format!("storage.usb_{}", h.0.name));
    info!("usb: {} removed", h.0.name);
}
