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

const SDIO_CORE: u32 = 0x1800_2000;
const SDIO_INTSTATUS: u32 = SDIO_CORE + 0x20;
const SDIO_TOSBMAILBOX: u32 = SDIO_CORE + 0x40;
const SDIO_TOHOSTMAILBOXDATA: u32 = SDIO_CORE + 0x4c;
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

const BCDC_HEADER: usize = 16;
const BCDC_FLAG_ERROR: u32 = 1 << 0;
const BCDC_FLAG_SET: u32 = 1 << 1;
const BDC_HEADER: usize = 4;
const BDC_VERSION: u8 = 2 << 4;

pub const WLC_UP: u32 = 2;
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
        }
    }

    fn have_credit(&self) -> bool {
        let d = self.tx_max.wrapping_sub(self.tx_seq);
        d != 0 && d & 0x80 == 0
    }

    fn send(&mut self, chan: u8, payload: &[u8]) -> Result<(), BusError> {
        let start = Instant::now();
        while !self.have_credit() {
            if start.elapsed() > IOCTL_TIMEOUT {
                return Err(BusError::Timeout);
            }
            self.service()?;
            if !self.have_credit() {
                sched::sleep(Duration::from_millis(1));
            }
        }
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
        let max = f[9];
        // A credit window wider than 0x40 is a firmware glitch: ignore it.
        if max.wrapping_sub(self.tx_seq) <= 0x40 {
            self.tx_max = max;
        }
        let chan = f[5] & 0x0f;
        let doff = f[7] as usize;
        if doff < SW_HEADER || doff > len {
            return Err(BusError::Protocol);
        }
        Ok(Some((chan, f.split_off(doff))))
    }

    /// Reads the firmware's interrupt status and every frame it announces. Control answers are
    /// returned (in order); events and data go to the pending queue.
    fn service(&mut self) -> Result<Vec<Vec<u8>>, BusError> {
        let mut answers = Vec::new();
        let st = self.chip.read32(&self.h, SDIO_INTSTATUS)?;
        if st != 0 {
            self.chip.write32(&self.h, SDIO_INTSTATUS, st)?;
        }
        if st & I_HMB_HOST_INT != 0 {
            let _ = self.chip.read32(&self.h, SDIO_TOHOSTMAILBOXDATA)?;
            self.chip.write32(&self.h, SDIO_TOSBMAILBOX, SMB_INT_ACK)?;
        }
        if st & (I_HMB_FRAME_IND | I_HMB_FC_CHANGE) == 0 {
            return Ok(answers);
        }
        for _ in 0..64 {
            let Some((chan, p)) = self.read_frame()? else {
                break;
            };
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
        loop {
            for a in self.service()? {
                if a.len() < BCDC_HEADER || (le32(&a, 8) >> 16) as u16 != id {
                    continue; // a late answer to an ioctl that timed out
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
