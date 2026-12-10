//! Talking to the running firmware over SDIO function 2: SDPCM frames (a 4-byte length tag, a
//! software header with sequence number, channel and transmit credit) carrying
//! - channel 0, control: BCDC ioctls ("get/set this firmware variable") and their answers;
//! - channel 1, events: Broadcom event frames (an Ethernet frame of type 0x886c);
//! - channel 2, data: Ethernet frames behind a 4-byte BDC header.
//!
//! The firmware raises bits in the SDIO core's interrupt status when it has frames (FRAME_IND) or
//! a mailbox message (HOST_INT); the host reads that register, clears it, then reads frames from
//! the function-2 FIFO until a zero-length tag.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use super::super::sdhci::{Sdhci, SdioError};
use super::chip::{Chip, F2_BLOCK};
use crate::sched;
use crate::time::Instant;

/// SDIO device core registers (offsets from its base, which the chip's enumeration gives).
const SDIO_INTSTATUS: u32 = 0x20;
const SDIO_TOSBMAILBOX: u32 = 0x40;
const SDIO_TOHOSTMAILBOXDATA: u32 = 0x4c;
const I_HMB_FC_CHANGE: u32 = 1 << 5;
const I_HMB_FRAME_IND: u32 = 1 << 6;
const I_HMB_HOST_INT: u32 = 1 << 7;
const SMB_INT_ACK: u32 = 1 << 1;

/// Function-2 transfers: fixed (FIFO) address in the backplane window's 32-bit space.
const F2_ADDR: u32 = 0x8000;
/// First read of a frame: enough for every header; the rest follows.
const FIRST_READ: usize = 32;
const SW_HEADER: usize = 12;

const CHAN_CONTROL: u8 = 0;
const CHAN_EVENT: u8 = 1;
const CHAN_DATA: u8 = 2;
/// Superframes: a frame on this channel with [`GLOM_DESC`] set lists the lengths of the
/// sub-frames packed into the next transfer.
const CHAN_GLOM: u8 = 3;
const GLOM_DESC: u8 = 0x80;

const BCDC_HEADER: usize = 16;
const BCDC_FLAG_ERROR: u32 = 1 << 0;
const BCDC_FLAG_SET: u32 = 1 << 1;
const BDC_HEADER: usize = 4;
const BDC_VERSION: u8 = 2 << 4;

pub const WLC_UP: u32 = 2;
pub const WLC_DOWN: u32 = 3;
pub const WLC_SET_INFRA: u32 = 20;
pub const WLC_SET_AUTH: u32 = 22;
pub const WLC_SET_SSID: u32 = 26;
pub const WLC_SET_PM: u32 = 86;
pub const WLC_DISASSOC: u32 = 52;
pub const WLC_GET_VAR: u32 = 262;
pub const WLC_SET_VAR: u32 = 263;
pub const WLC_SET_WSEC_PMK: u32 = 268;

const IOCTL_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Debug)]
pub enum BusError {
    Sdio(SdioError),
    /// The firmware refused the ioctl (its status, a negative BCME_ code).
    Firmware(i32),
    Timeout,
    /// A frame whose tag or header does not hold together.
    Protocol,
}

impl From<SdioError> for BusError {
    fn from(e: SdioError) -> Self {
        BusError::Sdio(e)
    }
}

/// A frame from the firmware that is not an ioctl answer.
pub enum Rx {
    /// An event: the Ethernet frame (with its 0x886c header).
    Event(Vec<u8>),
    /// A data frame: Ethernet.
    Data(Vec<u8>),
}

pub struct Bus {
    pub h: Sdhci,
    pub chip: Chip,
    tx_seq: u8,
    tx_max: u8,
    ioctl_id: u16,
    pending: VecDeque<Rx>,
    pub stats: Stats,
    /// The last frame read stopped at the per-pass cap: frames are still waiting, whatever the
    /// interrupt status says (the firmware announces them once).
    more: bool,
    /// The interrupt status seen last (diagnosis).
    last_st: u32,
}

/// Counters for diagnosis (logged by the driver while traffic flows).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames read per SDPCM channel (0 control, 1 event, 2 data, 3 glom, other).
    pub rx: [u64; 5],
    pub tx: u64,
    /// Sends that had to wait for the firmware's credit, and the longest wait (us).
    pub credit_waits: u64,
    /// Headers whose credit window made no sense (more than 0x40 ahead): two frames assumed.
    pub bad_credit: u64,
    pub credit_wait_max_us: u64,
    /// Reads with no frame (empty FIFO at the first tag).
    pub empty: u64,
    /// Frames that did not parse (the FIFO was resynchronised, the firmware asked to resend).
    pub rxfail: u64,
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Rounds a function-2 transfer: 4-byte multiple up to a block, whole blocks above.
fn transfer_len(n: usize) -> usize {
    if n > F2_BLOCK {
        n.next_multiple_of(F2_BLOCK)
    } else {
        n.next_multiple_of(4)
    }
}

impl Bus {
    pub fn new(h: Sdhci, chip: Chip) -> Bus {
        Bus {
            h,
            chip,
            tx_seq: 0,
            // Until the first frame tells: the firmware grants a few frames at start.
            tx_max: 4,
            ioctl_id: 0,
            pending: VecDeque::new(),
            more: false,
            last_st: 0,
            stats: Stats::default(),
        }
    }

    fn have_credit(&self) -> bool {
        let d = self.tx_max.wrapping_sub(self.tx_seq);
        d != 0 && d & 0x80 == 0
    }

    fn send(&mut self, chan: u8, payload: &[u8]) -> Result<(), BusError> {
        let start = Instant::now();
        if !self.have_credit() {
            self.stats.credit_waits += 1;
        }
        while !self.have_credit() {
            if start.elapsed() > IOCTL_TIMEOUT {
                return Err(BusError::Timeout);
            }
            self.service()?;
            if !self.have_credit() {
                sched::sleep(Duration::from_millis(1));
            }
        }
        let waited = start.elapsed().as_micros() as u64;
        self.stats.credit_wait_max_us = self.stats.credit_wait_max_us.max(waited);
        self.stats.tx += 1;
        let len = SW_HEADER + payload.len();
        let mut f = vec![0u8; transfer_len(len)];
        f[0..2].copy_from_slice(&(len as u16).to_le_bytes());
        f[2..4].copy_from_slice(&(!(len as u16)).to_le_bytes());
        f[4] = self.tx_seq;
        f[5] = chan & 0x0f;
        f[7] = SW_HEADER as u8;
        f[SW_HEADER..len].copy_from_slice(payload);
        self.tx_seq = self.tx_seq.wrapping_add(1);
        self.h.cmd53(true, 2, F2_ADDR, &mut f, F2_BLOCK, true)?;
        Ok(())
    }

    /// Reads one frame from the FIFO; `None` at a zero-length tag (nothing more).
    /// Reads one frame from the FIFO; returns its channel byte (channel and flags) and payload.
    fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, BusError> {
        let mut head = [0u8; FIRST_READ];
        self.h.cmd53(false, 2, F2_ADDR, &mut head, F2_BLOCK, true)?;
        let len = u16::from_le_bytes([head[0], head[1]]) as usize;
        let check = u16::from_le_bytes([head[2], head[3]]);
        if len == 0 && check == 0 {
            return Ok(None);
        }
        if len as u16 ^ check != 0xffff || len < SW_HEADER {
            return Err(BusError::Protocol);
        }
        let mut f = vec![0u8; FIRST_READ + transfer_len(len.saturating_sub(FIRST_READ))];
        f[..FIRST_READ].copy_from_slice(&head);
        if len > FIRST_READ {
            self.h
                .cmd53(false, 2, F2_ADDR, &mut f[FIRST_READ..], F2_BLOCK, true)?;
        }
        f.truncate(len);
        self.header(&f).map(Some)
    }

    /// A frame's SDPCM header (`f` truncated to its tag's length): credit, channel byte and
    /// payload.
    fn header(&mut self, f: &[u8]) -> Result<(u8, Vec<u8>), BusError> {
        let len = f.len();
        if len < SW_HEADER {
            return Err(BusError::Protocol);
        }
        let max = f[9];
        if max.wrapping_sub(self.tx_seq) <= 0x40 {
            self.tx_max = max;
        } else {
            // A window wider than 0x40 is not a credit the firmware means (its counter went
            // elsewhere). Ignoring it kept the old maximum: out of credit then, every send
            // waited its 2 s and failed ("send failed: Timeout", over and over). Linux's
            // brcmfmac assumes two frames instead and lets the next header correct it.
            self.stats.bad_credit += 1;
            self.tx_max = self.tx_seq.wrapping_add(2);
        }
        let doff = f[7] as usize;
        if doff < SW_HEADER || doff > len {
            return Err(BusError::Protocol);
        }
        Ok((f[5], f[doff..].to_vec()))
    }

    /// After a glom descriptor (`desc`: the sub-frames' lengths, 16-bit each): reads the
    /// superframe in one transfer and splits it into its frames.
    fn read_superframe(
        &mut self,
        desc: &[u8],
        out: &mut Vec<(u8, Vec<u8>)>,
    ) -> Result<(), BusError> {
        let lens: Vec<usize> = desc
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c) as usize)
            .filter(|&l| l > 0)
            .collect();
        let total: usize = lens.iter().sum();
        if total == 0 || total > 64 * 1024 {
            return Err(BusError::Protocol);
        }
        // Read whole blocks: the firmware pads the superframe to them.
        let mut buf = vec![0u8; total.next_multiple_of(F2_BLOCK)];
        self.h.cmd53(false, 2, F2_ADDR, &mut buf, F2_BLOCK, true)?;
        // The superframe's own header (channel 3) comes first; the first sub-frame starts at
        // its data offset, inside the first listed chunk.
        let stag = u16::from_le_bytes([buf[0], buf[1]]);
        let scheck = u16::from_le_bytes([buf[2], buf[3]]);
        let sdoff = buf[7] as usize;
        if stag ^ scheck != 0xffff || buf[5] & 0x0f != CHAN_GLOM || sdoff < SW_HEADER {
            return Err(BusError::Protocol);
        }
        let max = buf[9];
        if max.wrapping_sub(self.tx_seq) <= 0x40 {
            self.tx_max = max;
        }
        let mut off = 0;
        for (i, l) in lens.into_iter().enumerate() {
            let skip = if i == 0 { sdoff } else { 0 };
            let Some(sub) = buf.get(off + skip..off + l) else {
                return Err(BusError::Protocol);
            };
            off += l;
            if sub.len() < SW_HEADER {
                return Err(BusError::Protocol);
            }
            let tag = u16::from_le_bytes([sub[0], sub[1]]) as usize;
            let check = u16::from_le_bytes([sub[2], sub[3]]);
            if tag as u16 ^ check != 0xffff || tag > sub.len() {
                return Err(BusError::Protocol);
            }
            out.push(self.header(&sub[..tag])?);
        }
        Ok(())
    }

    /// After a frame that did not parse: abort function 2's transfer, terminate the frame in
    /// the FIFO, wait for it to drain, and ask the firmware to send it again (NAK), so the next
    /// read starts at a frame boundary.
    fn rxfail(&mut self) {
        const CCCR_IOABORT: u32 = 0x06;
        const SBSDIO_FUNC1_FRAMECTRL: u32 = 0x1000d;
        const SFC_RF_TERM: u8 = 1 << 0;
        const SBSDIO_FUNC1_RFRAMEBCHI: u32 = 0x1001b;
        const SBSDIO_FUNC1_RFRAMEBCLO: u32 = 0x1001c;
        const SMB_NAK: u32 = 1 << 0;
        self.stats.rxfail += 1;
        let _ = self.h.cmd52_write(0, CCCR_IOABORT, 2);
        let _ = self.h.cmd52_write(1, SBSDIO_FUNC1_FRAMECTRL, SFC_RF_TERM);
        for _ in 0..0xff {
            let hi = self.h.cmd52_read(1, SBSDIO_FUNC1_RFRAMEBCHI).unwrap_or(0);
            let lo = self.h.cmd52_read(1, SBSDIO_FUNC1_RFRAMEBCLO).unwrap_or(0);
            if hi == 0 && lo == 0 {
                break;
            }
        }
        let _ = self.chip.write32(&self.h, self.chip.sdio + SDIO_TOSBMAILBOX, SMB_NAK);
    }

    /// Reads the firmware's interrupt status and every frame it announces. Control answers are
    /// returned (in order); events and data go to the pending queue.
    fn service(&mut self) -> Result<Vec<Vec<u8>>, BusError> {
        let mut answers = Vec::new();
        let st = self.chip.read32(&self.h, self.chip.sdio + SDIO_INTSTATUS)?;
        if st != 0 {
            self.chip.write32(&self.h, self.chip.sdio + SDIO_INTSTATUS, st)?;
        }
        if st & I_HMB_HOST_INT != 0 {
            let _ = self.chip.read32(&self.h, self.chip.sdio + SDIO_TOHOSTMAILBOXDATA)?;
            self.chip.write32(&self.h, self.chip.sdio + SDIO_TOSBMAILBOX, SMB_INT_ACK)?;
        }
        if st != 0 {
            self.last_st = st;
        }
        if st & (I_HMB_FRAME_IND | I_HMB_FC_CHANGE) == 0 && !self.more {
            return Ok(answers);
        }
        let mut frames = Vec::new();
        self.more = true;
        for _ in 0..64 {
            let r = match self.read_frame() {
                Ok(Some((cb, p))) if cb & 0x0f == CHAN_GLOM => {
                    self.stats.rx[3] += 1;
                    if cb & GLOM_DESC == 0 {
                        Err(BusError::Protocol) // a superframe without its descriptor
                    } else {
                        self.read_superframe(&p, &mut frames)
                    }
                }
                Ok(Some(f)) => {
                    frames.push(f);
                    Ok(())
                }
                Ok(None) => {
                    self.more = false;
                    break;
                }
                Err(e) => Err(e),
            };
            if r.is_err() {
                // Keep what was read; resynchronise the FIFO for the next one.
                self.rxfail();
                self.more = false;
                break;
            }
        }
        for (cb, p) in frames {
            let chan = cb & 0x0f;
            self.stats.rx[(chan as usize).min(4)] += 1;
            match chan {
                CHAN_CONTROL => answers.push(p),
                CHAN_EVENT | CHAN_DATA if p.len() >= BDC_HEADER => {
                    let off = BDC_HEADER + p[3] as usize * 4;
                    if off <= p.len() {
                        let eth = p[off..].to_vec();
                        self.pending.push_back(if chan == CHAN_EVENT {
                            Rx::Event(eth)
                        } else {
                            Rx::Data(eth)
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(answers)
    }

    /// The next event or data frame, if any (reading the bus once).
    pub fn poll(&mut self) -> Result<Option<Rx>, BusError> {
        if self.pending.is_empty() {
            let _ = self.service()?;
        }
        Ok(self.pending.pop_front())
    }

    /// One ioctl: `data` goes out (a GET's buffer is also where the answer lands, up to
    /// `data.len()` bytes).
    pub fn ioctl(&mut self, cmd: u32, set: bool, data: &mut [u8]) -> Result<(), BusError> {
        self.ioctl_id = self.ioctl_id.wrapping_add(1);
        let id = self.ioctl_id;
        let mut msg = vec![0u8; BCDC_HEADER + data.len()];
        msg[0..4].copy_from_slice(&cmd.to_le_bytes());
        msg[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
        let flags = (id as u32) << 16 | if set { BCDC_FLAG_SET } else { 0 };
        msg[8..12].copy_from_slice(&flags.to_le_bytes());
        msg[BCDC_HEADER..].copy_from_slice(data);
        self.send(CHAN_CONTROL, &msg)?;
        let start = Instant::now();
        let mut others: Vec<u16> = Vec::new();
        loop {
            for a in self.service()? {
                if a.len() < BCDC_HEADER || (le32(&a, 8) >> 16) as u16 != id {
                    // A late answer to an ioctl that timed out.
                    if a.len() >= BCDC_HEADER && others.len() < 8 {
                        others.push((le32(&a, 8) >> 16) as u16);
                    }
                    continue;
                }
                if le32(&a, 8) & BCDC_FLAG_ERROR != 0 {
                    return Err(BusError::Firmware(le32(&a, 12) as i32));
                }
                let body = &a[BCDC_HEADER..];
                let n = body.len().min(data.len());
                data[..n].copy_from_slice(&body[..n]);
                return Ok(());
            }
            if start.elapsed() > IOCTL_TIMEOUT {
                crate::warn!(
                    "wifi: ioctl {} (id {}) unanswered in {} ms; other answers {:?}; last status {:#x}; tx {}/{}",
                    cmd,
                    id,
                    IOCTL_TIMEOUT.as_millis(),
                    others,
                    self.last_st,
                    self.tx_seq,
                    self.tx_max
                );
                return Err(BusError::Timeout);
            }
            sched::sleep(Duration::from_millis(1));
        }
    }

    pub fn set_u32(&mut self, cmd: u32, v: u32) -> Result<(), BusError> {
        self.ioctl(cmd, true, &mut v.to_le_bytes())
    }

    /// Reads firmware variable `name` into `out`.
    pub fn get_var(&mut self, name: &str, out: &mut [u8]) -> Result<(), BusError> {
        let mut buf = vec![0u8; (name.len() + 1).max(out.len())];
        buf[..name.len()].copy_from_slice(name.as_bytes());
        self.ioctl(WLC_GET_VAR, false, &mut buf)?;
        let n = out.len();
        out.copy_from_slice(&buf[..n]);
        Ok(())
    }

    pub fn set_var(&mut self, name: &str, value: &[u8]) -> Result<(), BusError> {
        let mut buf = Vec::with_capacity(name.len() + 1 + value.len());
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(value);
        self.ioctl(WLC_SET_VAR, true, &mut buf)
    }

    pub fn set_var_u32(&mut self, name: &str, v: u32) -> Result<(), BusError> {
        self.set_var(name, &v.to_le_bytes())
    }

    /// Sends an Ethernet frame on the data channel.
    pub fn send_data(&mut self, eth: &[u8]) -> Result<(), BusError> {
        let mut p = Vec::with_capacity(BDC_HEADER + eth.len());
        p.extend_from_slice(&[BDC_VERSION, 0, 0, 0]);
        p.extend_from_slice(eth);
        self.send(CHAN_DATA, &p)
    }
}

/// A firmware event, decoded from its Ethernet frame (fields are big-endian there).
pub struct Event<'a> {
    pub kind: u32,
    pub status: u32,
    pub reason: u32,
    pub flags: u16,
    pub data: &'a [u8],
}

pub const E_SET_SSID: u32 = 0;
pub const E_AUTH: u32 = 3;
pub const E_DEAUTH: u32 = 5;
pub const E_DEAUTH_IND: u32 = 6;
pub const E_ASSOC: u32 = 7;
pub const E_DISASSOC: u32 = 11;
pub const E_DISASSOC_IND: u32 = 12;
pub const E_LINK: u32 = 16;
pub const E_PSK_SUP: u32 = 46;
pub const E_ESCAN_RESULT: u32 = 69;

pub fn parse_event(eth: &[u8]) -> Option<Event<'_>> {
    // Ethernet (14) + Broadcom header (10) + event message (48).
    const MSG: usize = 14 + 10;
    if eth.len() < MSG + 48 || eth[12..14] != [0x88, 0x6c] {
        return None;
    }
    let be32 = |o: usize| u32::from_be_bytes([eth[o], eth[o + 1], eth[o + 2], eth[o + 3]]);
    let m = MSG;
    // version, flags, type, status, reason, auth type, data length, address, ifname, ifidx...
    let datalen = be32(m + 20) as usize;
    let data = eth.get(m + 48..m + 48 + datalen)?;
    Some(Event {
        flags: u16::from_be_bytes([eth[m + 2], eth[m + 3]]),
        kind: be32(m + 4),
        status: be32(m + 8),
        reason: be32(m + 12),
        data,
    })
}

/// The event mask: one bit per event type the host wants.
pub fn event_mask(kinds: &[u32]) -> [u8; 18] {
    let mut m = [0u8; 18];
    for &k in kinds {
        if (k as usize) < m.len() * 8 {
            m[k as usize / 8] |= 1 << (k % 8);
        }
    }
    m
}
