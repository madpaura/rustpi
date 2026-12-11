//! A simulated card behind a simulated host, for the host tests: an SD card (version 1,
//! version 2 SDSC, SDHC) or an eMMC device, with its state machine (idle, ready, ident, stby,
//! tran, data, rcv, prg), its registers, its memory, and faults to inject.
//!
//! The host side checks what a real bus would punish: data moved with the host's bus width or
//! clock not matching the card's gives a CRC error; a multi-block transfer left without its
//! CMD12 leaves the card in the data state, where any other command goes unanswered.

extern crate std;

use std::vec;
use std::vec::Vec;

use crate::card::{OCR_BUSY, OCR_CCS, r1};
use crate::cmd::{Buf, Command, Data, Error, Host, Request};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    /// SD 1.x: no answer to CMD8, byte addressed.
    SdV1,
    /// SD 2.0 standard capacity: byte addressed.
    SdV2Sdsc,
    /// SDHC/SDXC: block addressed.
    Sdhc,
    /// eMMC, sector addressed (> 2 GB) or byte addressed.
    Mmc { sector: bool },
}

pub struct Sim {
    pub model: Model,
    pub mem: Vec<u8>,
    pub blocks: u64,
    pub state: u32,
    app: bool,
    pub rca: u16,
    pub card_width: u8,
    pub card_hs: bool,
    /// ACMD41/CMD1 answers "busy" this many more times.
    pub op_busy: u32,
    pub hs_capable: bool,
    /// CMD13 polls a write keeps the card in `prg`.
    pub prg_polls: u32,
    prg_left: u32,
    switch_error: bool,
    pub ext_csd: [u8; 512],
    pub cid: [u32; 4],
    pub csd: [u32; 4],
    // Host side.
    pub clock: u32,
    pub width: u8,
    pub now: u64,
    pub max_blocks: u32,
    // Faults.
    /// The next command with this index fails with this host error (once each).
    pub fail_once: Vec<(u8, Error)>,
    /// After a write the card never leaves `prg`.
    pub stuck_busy: bool,
    /// The card is gone: nothing answers.
    pub removed: bool,
    /// Writes to block 0 are acknowledged and dropped.
    pub drop_lba0_writes: bool,
    /// Multi-block reads return block 1 with one byte changed.
    pub corrupt_multi: bool,
    /// Every read of block 0 returns a different byte 0.
    pub flaky_lba0: bool,
    /// The data lines 4..7 do not work (8-bit transfers fail).
    pub broken_upper_lines: bool,
    /// CMD8 answers with a wrong check pattern.
    pub bad_cmd8_echo: bool,
    reads_lba0: u8,
    // Records.
    /// Every command the host sent: (index, argument).
    pub log: Vec<(u8, u32)>,
    /// Every data command: (index, argument, blocks).
    pub data_cmds: Vec<(u8, u32, u32)>,
}

pub fn set_bits(r: &mut [u32; 4], hi: u32, lo: u32, v: u64) {
    for b in lo..=hi {
        let bit = (v >> (b - lo)) & 1;
        let (w, s) = ((b / 32) as usize, b % 32);
        r[w] = (r[w] & !(1 << s)) | (bit as u32) << s;
    }
}

fn put_str(r: &mut [u32; 4], hi: u32, s: &[u8]) {
    for (i, &c) in s.iter().enumerate() {
        let top = hi - 8 * i as u32;
        set_bits(r, top, top - 7, c as u64);
    }
}

impl Sim {
    pub fn new(model: Model, blocks: u64) -> Sim {
        let mut s = Sim {
            model,
            mem: vec![0; (blocks as usize) * 512],
            blocks,
            state: r1::IDLE,
            app: false,
            rca: 0,
            card_width: 1,
            card_hs: false,
            op_busy: 3,
            hs_capable: true,
            prg_polls: 2,
            prg_left: 0,
            switch_error: false,
            ext_csd: [0; 512],
            cid: [0; 4],
            csd: [0; 4],
            clock: 400_000,
            width: 1,
            now: 0,
            max_blocks: 128,
            fail_once: Vec::new(),
            stuck_busy: false,
            removed: false,
            drop_lba0_writes: false,
            corrupt_multi: false,
            flaky_lba0: false,
            broken_upper_lines: false,
            bad_cmd8_echo: false,
            reads_lba0: 0,
            log: Vec::new(),
            data_cmds: Vec::new(),
        };
        s.build_registers();
        s
    }

    fn build_registers(&mut self) {
        let mut cid = [0u32; 4];
        let mut csd = [0u32; 4];
        match self.model {
            Model::Mmc { sector } => {
                set_bits(&mut cid, 127, 120, 0x15);
                set_bits(&mut cid, 111, 104, 0x01);
                put_str(&mut cid, 103, b"8GTF4R");
                set_bits(&mut cid, 55, 48, 0x10);
                set_bits(&mut cid, 47, 16, 0xCAFE_BABE);
                set_bits(&mut cid, 15, 12, 3);
                set_bits(&mut cid, 11, 8, 7);
                set_bits(&mut csd, 127, 126, 3);
                set_bits(&mut csd, 125, 122, 4);
                set_bits(&mut csd, 103, 96, 0x32);
                if sector {
                    // Byte-mode fields at their maximum, as large devices report them.
                    set_bits(&mut csd, 73, 62, 0xFFF);
                    set_bits(&mut csd, 49, 47, 7);
                    set_bits(&mut csd, 83, 80, 9);
                } else {
                    set_bits(&mut csd, 73, 62, self.blocks / 512 - 1);
                    set_bits(&mut csd, 49, 47, 7);
                    set_bits(&mut csd, 83, 80, 9);
                }
                let e = &mut self.ext_csd;
                e[160] = 7;
                e[192] = 8;
                e[194] = 2;
                e[196] = 0x03;
                let n = if sector { self.blocks as u32 } else { 0 };
                e[212..216].copy_from_slice(&n.to_le_bytes());
                e[226] = 32;
                e[217] = 0x11;
                e[224] = 0x01;
            }
            _ => {
                set_bits(&mut cid, 127, 120, 0x03);
                put_str(&mut cid, 119, b"SD");
                put_str(&mut cid, 103, b"SU16G");
                set_bits(&mut cid, 63, 56, 0x80);
                set_bits(&mut cid, 55, 24, 0x1234_5678);
                set_bits(&mut cid, 19, 12, 19);
                set_bits(&mut cid, 11, 8, 5);
                let ccc = if self.hs_capable { 0x5B5 } else { 0x1B5 };
                set_bits(&mut csd, 95, 84, ccc);
                set_bits(&mut csd, 103, 96, 0x32);
                if self.model == Model::Sdhc {
                    set_bits(&mut csd, 127, 126, 1);
                    set_bits(&mut csd, 69, 48, self.blocks / 1024 - 1);
                } else {
                    set_bits(&mut csd, 73, 62, self.blocks / 512 - 1);
                    set_bits(&mut csd, 49, 47, 7);
                    set_bits(&mut csd, 83, 80, 9);
                }
            }
        }
        // CRC7 and the end bit (not checked by anyone here, present as on a real card).
        set_bits(&mut cid, 7, 0, 0x35);
        set_bits(&mut csd, 7, 0, 0x6B);
        self.cid = cid;
        self.csd = csd;
    }

    /// Rebuilds CID/CSD after a change of `hs_capable` or the capacity fields.
    pub fn rebuild(&mut self) {
        self.build_registers();
    }

    fn is_mmc(&self) -> bool {
        matches!(self.model, Model::Mmc { .. })
    }

    fn block_addressed(&self) -> bool {
        matches!(self.model, Model::Sdhc | Model::Mmc { sector: true })
    }

    fn status(&self) -> u32 {
        let mut s = self.state << 9;
        if !matches!(self.state, r1::PRG | r1::RCV) {
            s |= r1::READY_FOR_DATA;
        }
        s
    }

    fn card_max_hz(&self) -> u32 {
        match (self.is_mmc(), self.card_hs) {
            (true, true) => 52_000_000,
            (true, false) => 26_000_000,
            (false, true) => 50_000_000,
            (false, false) => 25_000_000,
        }
    }

    fn bus_ok(&self) -> bool {
        self.width == self.card_width
            && self.clock <= self.card_max_hz()
            && !(self.width == 8 && self.broken_upper_lines)
    }

    /// Moves a read's bytes to the host (or a CRC error on a bad bus).
    fn deliver(&self, data: Option<Data<'_>>, src: &[u8]) -> Result<(), Error> {
        let Some(Data {
            buf: Buf::Read(out),
            block_size,
        }) = data
        else {
            return Err(Error::DataTimeout);
        };
        if out.len() != src.len() || block_size as usize > src.len() {
            return Err(Error::DataTimeout);
        }
        if !self.bus_ok() {
            return Err(Error::DataCrc);
        }
        out.copy_from_slice(src);
        Ok(())
    }

    fn lba_of(&self, arg: u32) -> Option<u64> {
        if self.block_addressed() {
            Some(arg as u64)
        } else if arg.is_multiple_of(512) {
            Some(arg as u64 / 512)
        } else {
            None
        }
    }

    fn command(&mut self, c: Command, data: Option<Data<'_>>) -> Result<[u32; 4], Error> {
        self.log.push((c.index, c.arg));
        // A command without a response cannot fail on the bus.
        if self.removed && c.resp.present() {
            return Err(Error::NoResponse);
        }
        if let Some(i) = self.fail_once.iter().position(|&(ix, _)| ix == c.index) {
            let (_, e) = self.fail_once.remove(i);
            return Err(e);
        }
        let app = core::mem::take(&mut self.app);
        // A transfer still running takes only CMD12 and CMD13.
        if matches!(self.state, r1::DATA | r1::RCV) && !matches!(c.index, 12 | 13) {
            return Err(Error::NoResponse);
        }
        let r1 = |s: u32| Ok([s, 0, 0, 0]);
        match (c.index, app) {
            (0, _) => {
                self.state = r1::IDLE;
                self.rca = 0;
                self.card_width = 1;
                self.card_hs = false;
                self.ext_csd[183] = 0;
                self.ext_csd[185] = 0;
                Ok([0; 4])
            }
            (8, _) if self.is_mmc() => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                let ext = self.ext_csd;
                self.deliver(data, &ext)?;
                r1(self.status())
            }
            (8, _) => {
                if self.state != r1::IDLE || self.model == Model::SdV1 {
                    return Err(Error::NoResponse);
                }
                if self.bad_cmd8_echo {
                    return r1(0x1A5);
                }
                r1(c.arg & 0xFFF)
            }
            (55, _) => {
                if self.is_mmc() {
                    return Err(Error::NoResponse);
                }
                self.app = true;
                r1(self.status() | r1::APP_CMD)
            }
            (41, true) => {
                if !matches!(self.state, r1::IDLE | r1::READY) {
                    return Err(Error::NoResponse);
                }
                let base = 0x00FF_8000;
                if self.op_busy > 0 {
                    self.op_busy -= 1;
                    return r1(base);
                }
                // An SDHC card never finishes for a host that does not say HCS.
                if self.model == Model::Sdhc && c.arg & OCR_CCS == 0 {
                    return r1(base);
                }
                self.state = r1::READY;
                let ccs = if self.model == Model::Sdhc {
                    OCR_CCS
                } else {
                    0
                };
                r1(base | OCR_BUSY | ccs)
            }
            (1, false) if self.is_mmc() => {
                if !matches!(self.state, r1::IDLE | r1::READY) {
                    return Err(Error::NoResponse);
                }
                let base = 0x00FF_8080;
                if c.arg == 0 {
                    return r1(base);
                }
                if self.op_busy > 0 {
                    self.op_busy -= 1;
                    return r1(base);
                }
                self.state = r1::READY;
                let sector = if self.block_addressed() { OCR_CCS } else { 0 };
                r1(base | OCR_BUSY | sector)
            }
            (2, false) => {
                if self.state != r1::READY {
                    return Err(Error::NoResponse);
                }
                self.state = r1::IDENT;
                Ok(self.cid)
            }
            (3, false) => {
                if self.state != r1::IDENT {
                    return Err(Error::NoResponse);
                }
                let before = self.status();
                self.state = r1::STBY;
                if self.is_mmc() {
                    self.rca = (c.arg >> 16) as u16;
                    r1(before)
                } else {
                    self.rca = 0xB368;
                    r1((self.rca as u32) << 16 | (before & 0x1E00))
                }
            }
            (9, false) => {
                if self.state != r1::STBY || c.arg >> 16 != self.rca as u32 {
                    return Err(Error::NoResponse);
                }
                Ok(self.csd)
            }
            (7, false) => {
                if c.arg >> 16 == self.rca as u32 && self.state == r1::STBY {
                    let before = self.status();
                    self.state = r1::TRAN;
                    return r1(before);
                }
                Err(Error::NoResponse)
            }
            (6, true) => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                self.card_width = if c.arg & 3 == 2 { 4 } else { 1 };
                r1(self.status() | r1::APP_CMD)
            }
            (6, false) if self.is_mmc() => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                let (index, value) = ((c.arg >> 16) & 0xFF, (c.arg >> 8) & 0xFF);
                match index {
                    185 if value <= 1 => {
                        self.ext_csd[185] = value as u8;
                        self.card_hs = value == 1;
                    }
                    183 if value <= 2 => {
                        self.ext_csd[183] = value as u8;
                        self.card_width = [1, 4, 8][value as usize];
                    }
                    _ => self.switch_error = true,
                }
                let s = self.status();
                self.prg_left = 1;
                r1(s)
            }
            (6, false) => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                let mut st = [0u8; 64];
                st[13] = if self.hs_capable { 0x03 } else { 0x01 };
                let wanted = c.arg & 0xF;
                st[16] = if wanted == 1 && !self.hs_capable {
                    0xF
                } else {
                    wanted as u8
                };
                if c.arg & 1 << 31 != 0 && wanted == 1 && self.hs_capable {
                    self.card_hs = true;
                }
                self.deliver(data, &st)?;
                r1(self.status())
            }
            (51, true) => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                // SCR structure 0, SD 3.0x, 1- and 4-bit, CMD23.
                let scr = [0x02, 0x05, 0x80, 0x02, 0, 0, 0, 0];
                self.deliver(data, &scr)?;
                r1(self.status())
            }
            (13, _) => {
                if self.rca != 0 && c.arg >> 16 != self.rca as u32 {
                    return Err(Error::NoResponse);
                }
                if self.state == r1::PRG {
                    if self.stuck_busy {
                        return r1(self.status());
                    }
                    if self.prg_left > 0 {
                        self.prg_left -= 1;
                        return r1(self.status());
                    }
                    self.state = r1::TRAN;
                }
                if self.prg_left > 0 && self.state == r1::TRAN {
                    // A switch: programming for this poll.
                    self.prg_left -= 1;
                    return r1(r1::PRG << 9);
                }
                let mut s = self.status();
                if core::mem::take(&mut self.switch_error) {
                    s |= r1::SWITCH_ERROR;
                }
                r1(s)
            }
            (16, false) => {
                if self.state != r1::TRAN || c.arg != 512 {
                    return Err(Error::NoResponse);
                }
                r1(self.status())
            }
            (12, false) => match self.state {
                r1::DATA => {
                    let s = self.status();
                    self.state = r1::TRAN;
                    r1(s)
                }
                r1::RCV => {
                    let s = self.status();
                    self.state = r1::PRG;
                    self.prg_left = self.prg_polls;
                    r1(s)
                }
                _ => Err(Error::NoResponse),
            },
            (17 | 18, false) => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                let n = data.as_ref().map_or(0, |d| d.blocks());
                self.data_cmds.push((c.index, c.arg, n));
                let Some(lba) = self.lba_of(c.arg) else {
                    return Err(Error::DataTimeout);
                };
                if lba + n as u64 > self.blocks || (c.index == 17 && n != 1) {
                    // The card answers ADDRESS/OUT_OF_RANGE and sends nothing.
                    return Err(Error::DataTimeout);
                }
                let (a, b) = (lba as usize * 512, (lba as usize + n as usize) * 512);
                let mut src = self.mem[a..b].to_vec();
                if self.corrupt_multi && c.index == 18 && n > 1 {
                    src[512] ^= 0x40;
                }
                if self.flaky_lba0 && lba == 0 {
                    self.reads_lba0 = self.reads_lba0.wrapping_add(1);
                    src[0] ^= self.reads_lba0;
                }
                self.deliver(data, &src)?;
                if c.index == 18 {
                    self.state = r1::DATA;
                }
                r1(r1::TRAN << 9 | r1::READY_FOR_DATA)
            }
            (24 | 25, false) => {
                if self.state != r1::TRAN {
                    return Err(Error::NoResponse);
                }
                let Some(Data {
                    buf: Buf::Write(src),
                    ..
                }) = data
                else {
                    return Err(Error::DataTimeout);
                };
                let n = (src.len() / 512) as u32;
                self.data_cmds.push((c.index, c.arg, n));
                let Some(lba) = self.lba_of(c.arg) else {
                    return Err(Error::DataTimeout);
                };
                if lba + n as u64 > self.blocks || (c.index == 24 && n != 1) {
                    return Err(Error::DataTimeout);
                }
                if !self.bus_ok() {
                    return Err(Error::DataCrc);
                }
                let before = self.status();
                for i in 0..n as u64 {
                    if self.drop_lba0_writes && lba + i == 0 {
                        continue;
                    }
                    let (a, s) = ((lba + i) as usize * 512, i as usize * 512);
                    self.mem[a..a + 512].copy_from_slice(&src[s..s + 512]);
                }
                if c.index == 25 {
                    self.state = r1::RCV;
                } else {
                    self.state = r1::PRG;
                    self.prg_left = self.prg_polls;
                }
                r1(before)
            }
            _ => Err(Error::NoResponse),
        }
    }
}

impl Host for Sim {
    fn request(&mut self, req: Request<'_>) -> Result<[u32; 4], Error> {
        self.now += 50;
        let Request { cmd, data, stop } = req;
        let r = self.command(cmd, data);
        let s = stop.map(|s| {
            self.now += 30;
            self.command(s, None)
        });
        match (r, s) {
            (Err(e), _) => Err(e),
            (Ok(_), Some(Err(e))) => Err(e),
            (Ok(v), _) => Ok(v),
        }
    }

    fn set_clock(&mut self, hz: u32) -> u32 {
        self.clock = hz;
        hz
    }

    fn set_bus_width(&mut self, bits: u8) {
        self.width = bits;
    }

    fn delay_us(&mut self, us: u32) {
        self.now += us as u64;
    }

    fn now_us(&mut self) -> u64 {
        self.now
    }

    fn max_blocks(&self) -> u32 {
        self.max_blocks
    }
}
