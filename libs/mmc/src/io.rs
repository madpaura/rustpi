//! Block transfers on an initialised card, recovery after an error, the read self-check, and
//! the first-boot grow of a vibeOS data partition.
//!
//! A transfer is cut into requests of at most [`Host::max_blocks`] blocks: CMD17/CMD24 for one
//! block, CMD18/CMD25 for more, each multi-block request ended by CMD12 (R1b). After a write
//! the card programs its flash: CMD13 is polled until it is ready for data and out of the
//! programming state (at most [`BUSY_TIMEOUT_MS`]), so a returned write is on the card.

use crate::BLOCK;
use crate::card::r1;
use crate::cmd::{Buf, Command, Data, Error, Host, Request, Resp, cmd, poll};
use crate::init::Card;
use crate::mbr;

/// Longest a card may stay busy after a write or a stop (SD: 250 ms for SDHC, 500 ms for
/// SDXC writes; doubled).
pub const BUSY_TIMEOUT_MS: u32 = 1000;

/// A failed transfer: the request that failed and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError {
    /// First block of the failed request.
    pub lba: u64,
    pub blocks: u32,
    pub write: bool,
    pub error: Error,
}

fn check_range(card: &Card, lba: u64, len: usize) -> Result<u64, Error> {
    if !len.is_multiple_of(BLOCK) {
        return Err(Error::OutOfRange);
    }
    let n = (len / BLOCK) as u64;
    match lba.checked_add(n) {
        Some(end) if end <= card.blocks => Ok(n),
        _ => Err(Error::OutOfRange),
    }
}

/// Reads `buf.len() / 512` blocks from `lba`.
pub fn read<H: Host + ?Sized>(
    h: &mut H,
    card: &Card,
    lba: u64,
    buf: &mut [u8],
) -> Result<(), IoError> {
    let fail = |lba, blocks, error| IoError {
        lba,
        blocks,
        write: false,
        error,
    };
    check_range(card, lba, buf.len()).map_err(|e| fail(lba, 0, e))?;
    let max = h.max_blocks().max(1) as usize;
    for (k, chunk) in buf.chunks_mut(max * BLOCK).enumerate() {
        let at = lba + (k * max) as u64;
        let n = (chunk.len() / BLOCK) as u32;
        let arg = card.address(at).ok_or(fail(at, n, Error::OutOfRange))?;
        let multi = n > 1;
        let r = h.request(Request {
            cmd: Command::new(if multi { 18 } else { 17 }, arg, Resp::R1),
            data: Some(Data {
                buf: Buf::Read(chunk),
                block_size: BLOCK as u32,
            }),
            stop: multi.then_some(Command::STOP),
        });
        match r {
            Ok(r) if r[0] & r1::DATA_ERRORS != 0 => {
                return Err(fail(at, n, Error::CardStatus(r[0])));
            }
            Ok(_) => {}
            Err(e) => return Err(fail(at, n, e)),
        }
    }
    Ok(())
}

/// Writes `buf.len() / 512` blocks at `lba`; returns once the card has programmed them.
pub fn write<H: Host + ?Sized>(
    h: &mut H,
    card: &Card,
    lba: u64,
    buf: &[u8],
) -> Result<(), IoError> {
    let fail = |lba, blocks, error| IoError {
        lba,
        blocks,
        write: true,
        error,
    };
    check_range(card, lba, buf.len()).map_err(|e| fail(lba, 0, e))?;
    let max = h.max_blocks().max(1) as usize;
    for (k, chunk) in buf.chunks(max * BLOCK).enumerate() {
        let at = lba + (k * max) as u64;
        let n = (chunk.len() / BLOCK) as u32;
        let arg = card.address(at).ok_or(fail(at, n, Error::OutOfRange))?;
        let multi = n > 1;
        let r = h.request(Request {
            cmd: Command::new(if multi { 25 } else { 24 }, arg, Resp::R1),
            data: Some(Data {
                buf: Buf::Write(chunk),
                block_size: BLOCK as u32,
            }),
            stop: multi.then_some(Command::STOP),
        });
        // A refused write never reached the card: nothing to wait for.
        if r == Err(Error::WriteProtected) {
            return Err(fail(at, n, Error::WriteProtected));
        }
        // Until the card has programmed the blocks, whatever the transfer's outcome.
        let ready = wait_ready(h, card, BUSY_TIMEOUT_MS);
        let r = match r {
            Ok(r) if r[0] & r1::DATA_ERRORS != 0 => Err(Error::CardStatus(r[0])),
            Ok(_) => ready.map(|_| ()),
            Err(e) => Err(e),
        };
        r.map_err(|e| fail(at, n, e))?;
    }
    Ok(())
}

/// Polls CMD13 until the card is ready for data and not programming; returns its status.
pub fn wait_ready<H: Host + ?Sized>(h: &mut H, card: &Card, timeout_ms: u32) -> Result<u32, Error> {
    let mut last = Err(Error::Busy);
    poll(h, timeout_ms as u64 * 1000, 1000, |h| {
        let r = cmd(h, 13, (card.rca as u32) << 16, Resp::R1).map(|r| r[0]);
        let ready = r.is_ok_and(|s| s & r1::READY_FOR_DATA != 0 && r1::state(s) != r1::PRG);
        last = r;
        ready.then_some(())
    })
    .map_or_else(
        || match last {
            Ok(_) => Err(Error::Busy),
            Err(e) => Err(e),
        },
        |_| last,
    )
}

/// Brings the card back to the transfer state after a failed transfer: CMD12 when it is still
/// sending or receiving, then CMD13 until it is in `tran` again.
pub fn recover<H: Host + ?Sized>(h: &mut H, card: &Card) -> Result<(), Error> {
    let status = cmd(h, 13, (card.rca as u32) << 16, Resp::R1)?[0];
    if matches!(r1::state(status), r1::DATA | r1::RCV) {
        cmd(h, 12, 0, Resp::R1b)?;
    }
    poll(h, BUSY_TIMEOUT_MS as u64 * 1000, 1000, |h| {
        match cmd(h, 13, (card.rca as u32) << 16, Resp::R1) {
            Ok(r) if r1::state(r[0]) == r1::TRAN => Some(Ok(())),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        }
    })
    .unwrap_or(Err(Error::Busy))
}

/// Blocks read as one multi-block request and again one at a time by [`self_check`].
pub const CHECK_BLOCKS: usize = 32;
/// Scratch [`self_check`] needs.
pub const CHECK_SCRATCH: usize = 2 * CHECK_BLOCKS * BLOCK + 2 * BLOCK;

/// Why the read self-check failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    /// A read failed.
    Read(IoError),
    /// Sector 0 read twice gave different bytes.
    MbrUnstable,
    /// Sector 0 has no 0x55AA signature.
    NoSignature,
    /// The multi-block read of blocks 0.. and the single-block reads differ at this block.
    MultiDiffers(u64),
    /// The scratch buffer is shorter than [`CHECK_SCRATCH`].
    Scratch,
}

/// The read self-check a driver passes before it ever writes to a card it booted from: sector 0
/// read twice, identical and with the MBR signature; blocks 0..[`CHECK_BLOCKS`] read as one
/// multi-block request and one block at a time, identical. Proves commands, both read paths,
/// addressing and the DMA/cache handling on data the card already holds.
pub fn self_check<H: Host + ?Sized>(
    h: &mut H,
    card: &Card,
    scratch: &mut [u8],
) -> Result<(), CheckError> {
    if scratch.len() < CHECK_SCRATCH {
        return Err(CheckError::Scratch);
    }
    let (a, rest) = scratch.split_at_mut(BLOCK);
    let (b, rest) = rest.split_at_mut(BLOCK);
    read(h, card, 0, a).map_err(CheckError::Read)?;
    read(h, card, 0, b).map_err(CheckError::Read)?;
    if a != b {
        return Err(CheckError::MbrUnstable);
    }
    if !mbr::has_signature(a) {
        return Err(CheckError::NoSignature);
    }
    let n = CHECK_BLOCKS.min(card.blocks as usize);
    let (multi, single) = rest.split_at_mut(CHECK_BLOCKS * BLOCK);
    let multi = &mut multi[..n * BLOCK];
    read(h, card, 0, multi).map_err(CheckError::Read)?;
    for i in 0..n {
        let one = &mut single[i * BLOCK..(i + 1) * BLOCK];
        read(h, card, i as u64, one).map_err(CheckError::Read)?;
        if one[..] != multi[i * BLOCK..(i + 1) * BLOCK] {
            return Err(CheckError::MultiDiffers(i as u64));
        }
    }
    Ok(())
}

/// What [`grow_data_partition`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grown {
    /// The entry was extended.
    Done(mbr::Grow),
    /// Nothing to do (the rule's conditions do not all hold).
    NotNeeded,
    /// The partition's first blocks are not all zeros (or could not be read): it was used.
    NotBlank,
    /// The write failed; the table is as it was (the error).
    WriteFailed(IoError),
    /// The write was accepted but sector 0 reads back differently.
    VerifyFailed,
}

/// First boot of a flashed card image: when [`mbr::plan_grow`] says so and the partition is
/// still blank ([`mbr::BLANK_BLOCKS`] blocks of zeros), sector 0 is rewritten with only that
/// entry's size changed ([`mbr::grown`]) and read back. `mbr` is updated on success.
/// `scratch` holds at least `BLANK_BLOCKS + 1` blocks.
pub fn grow_data_partition<H: Host + ?Sized>(
    h: &mut H,
    card: &Card,
    mbr: &mut [u8; BLOCK],
    scratch: &mut [u8],
) -> Grown {
    let Some(plan) = mbr::plan_grow(mbr, card.blocks) else {
        return Grown::NotNeeded;
    };
    let need = (mbr::BLANK_BLOCKS as usize + 1) * BLOCK;
    if scratch.len() < need {
        return Grown::NotNeeded;
    }
    let (head, back) = scratch[..need].split_at_mut(mbr::BLANK_BLOCKS as usize * BLOCK);
    if read(h, card, plan.start, head).is_err() || !mbr::is_blank(head) {
        return Grown::NotBlank;
    }
    let new = mbr::grown(mbr, &plan);
    if let Err(e) = write(h, card, 0, &new) {
        return Grown::WriteFailed(e);
    }
    if read(h, card, 0, back).is_err() || back[..] != new[..] {
        return Grown::VerifyFailed;
    }
    *mbr = new;
    Grown::Done(plan)
}
