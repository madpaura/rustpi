//! USB mass storage (class 8, SCSI transparent command set, Bulk-Only Transport): USB sticks
//! and card readers as block devices (`sda`, `sdb`, ...).
//!
//! Bulk-Only Transport (USB MSC BOT 1.0): every SCSI command is a 31-byte Command Block Wrapper
//! on the bulk OUT endpoint, then the data stage (IN or OUT), then a 13-byte Command Status
//! Wrapper on bulk IN. A stalled endpoint is cleared (CLEAR_FEATURE ENDPOINT_HALT); a confused
//! device gets the class's Bulk-Only Mass Storage Reset and both halts cleared ("reset
//! recovery"). Data toggles of the two bulk endpoints are kept here across transfers. A read or
//! write that fails transiently (phase error, transfer error, unit attention) is retried after
//! reset recovery, up to [`RETRIES`] times, before the block layer sees an I/O error.
//!
//! Commands: INQUIRY (name), TEST UNIT READY (until the medium is ready), READ CAPACITY(10),
//! READ(10), WRITE(10), SYNCHRONIZE CACHE(10) (flush), REQUEST SENSE after a failed command.
//! LUN 0 only; media up to 2 TiB.
//!
//! The device registers as a writable block device; `fs::disk` mounts it at `/data` if it holds
//! a vibe-fs volume or is blank (first 8 KiB zero), else leaves it untouched — a stick with files
//! on it is never formatted. Unplugged, its I/O fails (the volume goes read-only, by design).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use super::bus::control;
use super::dwc2::{Dwc2, EpType, MAX_XFER, Pid, Target, XferError};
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
    ctl: Target,
    bulk_in: Target,
    bulk_out: Target,
    in_pid: Pid,
    out_pid: Pid,
    interface: u16,
    tag: u32,
}

pub struct Storage {
    hc: &'static Dwc2,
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
    fn bulk(&mut self, hc: &Dwc2, dir_in: bool, buf: &mut [u8]) -> Result<usize, XferError> {
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(MAX_XFER);
            let (t, pid) = if dir_in {
                (self.bulk_in, &mut self.in_pid)
            } else {
                (self.bulk_out, &mut self.out_pid)
            };
            let got = hc.transfer(t, dir_in, *pid, &mut buf[done..done + n], TIMEOUT)?;
            let mps = t.max_packet.max(1) as usize;
            *pid = pid.after(got.div_ceil(mps).max(1));
            done += got;
            if dir_in && got < n {
                break; // short packet: the device has no more
            }
        }
        Ok(done)
    }

    fn clear_halt(&mut self, hc: &Dwc2, dir_in: bool) {
        let ep = if dir_in {
            self.bulk_in.ep | 0x80
        } else {
            self.bulk_out.ep
        };
        // CLEAR_FEATURE(ENDPOINT_HALT) to the endpoint; its toggle restarts at DATA0.
        let s = Setup {
            request_type: 0x02,
            request: 1,
            value: 0,
            index: ep as u16,
            length: 0,
        };
        let _ = control(hc, self.ctl, s, &mut []);
        if dir_in {
            self.in_pid = Pid::Data0;
        } else {
            self.out_pid = Pid::Data0;
        }
    }

    fn reset_recovery(&mut self, hc: &Dwc2) {
        // Bulk-Only Mass Storage Reset (class, interface), then both halts.
        let s = Setup {
            request_type: 0x21,
            request: 0xff,
            value: 0,
            index: self.interface,
            length: 0,
        };
        let _ = control(hc, self.ctl, s, &mut []);
        self.clear_halt(hc, true);
        self.clear_halt(hc, false);
    }

    /// One SCSI command: CBW, data stage into/from `data`, CSW. Returns the bytes moved.
    fn command(
        &mut self,
        hc: &Dwc2,
        cdb: &[u8],
        data: &mut [u8],
        dir_in: bool,
    ) -> Result<usize, CmdError> {
        self.tag = self.tag.wrapping_add(1);
        let mut cbw = [0u8; 31];
        cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = if dir_in { 0x80 } else { 0 };
        cbw[13] = 0; // LUN
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        if let Err(e) = self.bulk(hc, false, &mut cbw) {
            if e == XferError::Stall {
                self.reset_recovery(hc);
            }
            return Err(e.into());
        }
        let mut moved = 0;
        if !data.is_empty() {
            match self.bulk(hc, dir_in, data) {
                Ok(n) => moved = n,
                // A stalled data stage: clear it and read the CSW anyway (BOT 6.7.2).
                Err(XferError::Stall) => self.clear_halt(hc, dir_in),
                Err(e) => return Err(e.into()),
            }
        }
        let mut csw = [0u8; 13];
        let n = match self.bulk(hc, true, &mut csw) {
            Ok(n) => n,
            Err(XferError::Stall) => {
                self.clear_halt(hc, true);
                self.bulk(hc, true, &mut csw)?
            }
            Err(e) => return Err(e.into()),
        };
        let sig = u32::from_le_bytes([csw[0], csw[1], csw[2], csw[3]]);
        let tag = u32::from_le_bytes([csw[4], csw[5], csw[6], csw[7]]);
        if n != 13 || sig != CSW_SIGNATURE || tag != self.tag || csw[12] >= 2 {
            self.reset_recovery(hc);
            return Err(CmdError::Phase);
        }
        if csw[12] == 1 {
            return Err(CmdError::Failed);
        }
        Ok(moved)
    }

    /// The sense key of the last failure (REQUEST SENSE), for the log.
    fn sense(&mut self, hc: &Dwc2) -> Option<(u8, u8, u8)> {
        let mut s = [0u8; 18];
        self.command(hc, &[0x03, 0, 0, 0, 18, 0], &mut s, true)
            .ok()?;
        Some((s[2] & 0xf, s[12], s[13]))
    }
}

impl Storage {
    fn io(&self, lba: u64, buf: &mut [u8], write: bool) -> Result<(), BlockError> {
        if self.gone.load(Ordering::Acquire) {
            return Err(BlockError::Io);
        }
        let mut p = self.pipes.lock();
        let per = (MAX_COMMAND_BYTES / self.block_size).max(1);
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
                let r = p.command(self.hc, &cdb, chunk, !write);
                if matches!(r, Ok(n) if n == chunk.len()) {
                    break;
                }
                let sense = p.sense(self.hc);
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
                    p.reset_recovery(self.hc);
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
        let _ = p.command(self.hc, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut [], false);
        Ok(())
    }
}

/// Sets up mass-storage interface `iface` (SCSI over Bulk-Only) and registers it as a block
/// device; `None` if it is not one or does not come up (logged).
pub fn attach(hc: &'static Dwc2, ctl: &Target, iface: &Interface) -> Option<Handle> {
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
    let bulk = |e: vibe_usb::desc::Endpoint| Target {
        addr: ctl.addr,
        ep: e.number(),
        ep_type: EpType::Bulk,
        max_packet: e.max_packet,
        speed: ctl.speed,
        tt: ctl.tt,
    };
    let mut p = Pipes {
        ctl: *ctl,
        bulk_in: bulk(ein),
        bulk_out: bulk(eout),
        in_pid: Pid::Data0,
        out_pid: Pid::Data0,
        interface: iface.number as u16,
        tag: 0,
    };
    let mut inq = [0u8; 36];
    let name_str = match p.command(hc, &[0x12, 0, 0, 0, 36, 0], &mut inq, true) {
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
        if p.command(hc, &[0; 6], &mut [], false).is_ok() {
            ready = true;
            break;
        }
        let _ = p.sense(hc);
        sched::sleep(Duration::from_millis(250));
    }
    if !ready {
        info!("usb: \"{}\": no medium", name_str);
        return None;
    }
    let mut cap = [0u8; 8];
    if let Err(e) = p.command(hc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut cap, true) {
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
        hc,
        name,
        pipes: Mutex::new(p),
        block_size: bs,
        blocks,
        gone: AtomicBool::new(false),
    });
    block::register(s.clone());
    // The Pi card image on a stick (booting from USB): its data partition first.
    let disk: Arc<dyn block::BlockDevice> = s.clone();
    for p in crate::drivers::partition::scan_mbr(&disk) {
        crate::fs::disk::device_added(p);
    }
    crate::fs::disk::device_added(s.clone());
    Some(Handle(s))
}

/// The device went away: its I/O fails from now on.
pub fn detach(h: Handle) {
    h.0.gone.store(true, Ordering::Release);
    crate::hwinfo::remove_prefix(&format!("storage.usb_{}", h.0.name));
    info!("usb: {} removed", h.0.name);
}
