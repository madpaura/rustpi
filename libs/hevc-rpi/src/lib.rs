// SPDX-License-Identifier: GPL-2.0-or-later
//
// Command lists for the Raspberry Pi 4's HEVC decoder block, following Linux's hevc_dec driver
// (hevc_d_h265.c): Copyright (C) 2020 Raspberry Pi Ltd; based on the Cedrus VPU driver,
// Copyright (C) 2016 Florent Revest, (C) 2018 Paul Kocialkowski, (C) 2018 Bootlin. See
// COPYING.md: this crate is GPL-2.0-or-later, unlike the rest of vibeOS.

//! # vibe-hevc-rpi — phase-1 command lists for the BCM2711 HEVC block
//!
//! A pure library (`no_std` + `alloc`): from one picture's parameter sets and slice headers
//! (parsed by `vibe-hevc`) and its reference pictures, [`build`] makes what `HEVC_DECODE` takes:
//! the register writes of phase 1 ([`Cmd`]s: CABAC initial states, scaling factors, slice
//! messages, the slices' places in the bitstream buffer, the entry points of tiles and
//! wavefront rows) and phase 2's configuration word. The kernel checks the list
//! (`vibe_abi::hevc`); this crate is what knows what to put in it.
//!
//! Main and Main 10 (4:2:0), tiles or wavefronts (not both: Main does not allow it).

#![no_std]

extern crate alloc;

pub mod session;

use alloc::vec::Vec;

use vibe_abi::hevc::{self as abi, Cmd};
use vibe_hevc::pps::Pps;
use vibe_hevc::scaling::ScalingList;
use vibe_hevc::slice::{SliceHeader, SliceType};
use vibe_hevc::sps::Sps;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Something the block cannot do (tiles with wavefronts, 4:2:2...).
    Unsupported(&'static str),
    /// Inconsistent input (a slice past the picture, a list naming a missing reference).
    Invalid(&'static str),
    /// The list would be longer than the kernel takes.
    TooLong,
}

/// One slice segment of the picture.
pub struct SliceIn<'a> {
    pub sh: &'a SliceHeader,
    /// Where its NAL unit (from the NAL header, escaped bytes) starts in the bitstream buffer.
    pub offset: u32,
    /// Its reference lists, as indices into the picture's reference table.
    pub list0: &'a [u8],
    pub list1: &'a [u8],
}

/// A reference picture, by its index in the table the lists use (`HEVC_DECODE`'s `refs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefPic {
    pub poc: i32,
    pub long_term: bool,
}

/// What `HEVC_DECODE` needs besides the buffers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub cmds: Vec<Cmd>,
    /// Phase 2's configuration (bit 15 is the kernel's, from `write_mv`).
    pub config2: u32,
    /// Keep the picture's motion vectors: later pictures may use it as collocated.
    pub write_mv: bool,
    /// The collocated picture, as an index into the reference table.
    pub col: Option<u8>,
    pub currpoc: u32,
}

const PROB_BACKUP: u32 = (20 << 12) + (20 << 6);
const PROB_RELOAD: u32 = (20 << 12) + 20;
const PAUSE_MODE_WPP: u32 = 1;
const PAUSE_MODE_TILE: u32 = 0xffff;
const SLICE_MSGS_MAX: usize = (abi::SLICE_MSG_BYTES / 4) as usize;
const NUM_SCALING_FACTORS: usize = abi::SCALING_BYTES as usize;

/// CABAC initial values (H.265 tables 9-5 to 9-37) in the block's order, by initialisation
/// type.
const PROB_INIT: [[u8; 156]; 3] = [
    [
        153, 200, 139, 141, 157, 154, 154, 154, 154, 154, 184, 154, 154, 154, 184, 63, 154, 154,
        154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 153, 138, 138, 111, 141, 94, 138,
        182, 154, 154, 154, 140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122,
        152, 140, 179, 166, 182, 140, 227, 122, 197, 110, 110, 124, 125, 140, 153, 125, 127, 140,
        109, 111, 143, 127, 111, 79, 108, 123, 63, 110, 110, 124, 125, 140, 153, 125, 127, 140,
        109, 111, 143, 127, 111, 79, 108, 123, 63, 91, 171, 134, 141, 138, 153, 136, 167, 152, 152,
        139, 139, 111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107,
        125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152,
        136, 153, 136, 139, 111, 136, 139, 111, 0, 0,
    ],
    [
        153, 185, 107, 139, 126, 197, 185, 201, 154, 149, 154, 139, 154, 154, 154, 152, 110, 122,
        95, 79, 63, 31, 31, 153, 153, 168, 140, 198, 79, 124, 138, 94, 153, 111, 149, 107, 167,
        154, 154, 154, 154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136,
        137, 169, 194, 166, 167, 154, 167, 137, 182, 125, 110, 94, 110, 95, 79, 125, 111, 110, 78,
        110, 111, 111, 95, 94, 108, 123, 108, 125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110,
        111, 111, 95, 94, 108, 123, 108, 121, 140, 61, 154, 107, 167, 91, 122, 107, 167, 139, 139,
        155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140,
        136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107, 121, 167,
        151, 183, 140, 151, 183, 140, 0, 0,
    ],
    [
        153, 160, 107, 139, 126, 197, 185, 201, 154, 134, 154, 139, 154, 154, 183, 152, 154, 137,
        95, 79, 63, 31, 31, 153, 153, 168, 169, 198, 79, 224, 167, 122, 153, 111, 149, 92, 167,
        154, 154, 154, 154, 196, 167, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136,
        122, 169, 208, 166, 167, 154, 152, 167, 182, 125, 110, 124, 110, 95, 94, 125, 111, 111, 79,
        125, 126, 111, 111, 79, 108, 123, 93, 125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125,
        126, 111, 111, 79, 108, 123, 93, 121, 140, 61, 154, 107, 167, 91, 107, 107, 167, 139, 139,
        170, 154, 139, 153, 139, 123, 123, 63, 124, 166, 183, 140, 136, 153, 154, 166, 183, 140,
        136, 153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 138, 138, 122, 121, 122, 121, 167,
        151, 183, 140, 151, 183, 140, 0, 0,
    ],
];
const PROB_VALS: usize = 154;

/// The picture's CTB grid and tiles.
struct Geometry {
    log2_ctb: u32,
    ctb_w: u32,
    ctb_h: u32,
    /// Tile column and row boundaries in CTBs (`tiles + 1` entries, the last the picture's).
    col_bd: Vec<u32>,
    row_bd: Vec<u32>,
    rs_to_ts: Vec<u32>,
    ts_to_rs: Vec<u32>,
}

impl Geometry {
    fn new(sps: &Sps, pps: &Pps) -> Geometry {
        let (ctb_w, ctb_h) = (sps.width_in_ctbs(), sps.height_in_ctbs());
        let bounds = |sizes: &[u32]| {
            let mut v = Vec::with_capacity(sizes.len() + 1);
            v.push(0);
            let mut at = 0;
            for &s in sizes {
                at += s;
                v.push(at);
            }
            v
        };
        let col_bd = bounds(&pps.column_widths);
        let row_bd = bounds(&pps.row_heights);
        let n = (ctb_w * ctb_h) as usize;
        let mut rs_to_ts = alloc::vec![0; n];
        let mut ts_to_rs = alloc::vec![0; n];
        let mut ts = 0;
        for ty in 0..row_bd.len() - 1 {
            for tx in 0..col_bd.len() - 1 {
                for y in row_bd[ty]..row_bd[ty + 1] {
                    for x in col_bd[tx]..col_bd[tx + 1] {
                        let rs = y * ctb_w + x;
                        rs_to_ts[rs as usize] = ts;
                        ts_to_rs[ts as usize] = rs;
                        ts += 1;
                    }
                }
            }
        }
        Geometry {
            log2_ctb: sps.log2_ctb_size as u32,
            ctb_w,
            ctb_h,
            col_bd,
            row_bd,
            rs_to_ts,
            ts_to_rs,
        }
    }

    fn tiles_x(&self) -> u32 {
        self.col_bd.len() as u32 - 1
    }

    fn tiles_y(&self) -> u32 {
        self.row_bd.len() as u32 - 1
    }

    fn tile_of(bd: &[u32], ctb: u32) -> u32 {
        let mut i = 1;
        while i < bd.len() - 1 && ctb >= bd[i] {
            i += 1;
        }
        i as u32 - 1
    }

    fn tile_x(&self, ctb_x: u32) -> u32 {
        Self::tile_of(&self.col_bd, ctb_x)
    }

    fn tile_y(&self, ctb_y: u32) -> u32 {
        Self::tile_of(&self.row_bd, ctb_y)
    }
}

/// One slice's derived values.
struct Slice<'a> {
    sh: &'a SliceHeader,
    offset: u32,
    list0: &'a [u8],
    list1: &'a [u8],
    idx: u32,
    qp: u32,
    max_merge: u32,
    dependent: bool,
    nb_refs: [u32; 2],
    start_ts: u32,
    start_x: u32,
    start_y: u32,
    prev_x: u32,
    prev_y: u32,
}

/// The list being built, with the state carried from slice to slice.
struct Env<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    g: Geometry,
    refs: &'a [RefPic],
    poc: i32,
    temporal_mvp: bool,
    cmds: Vec<Cmd>,
    msgs: Vec<u16>,
    reg_slicestart: u32,
    entry_x: u32,
    entry_y: u32,
    tile_x: u32,
    tile_y: u32,
    entry_qp: u32,
    entry_slice: u32,
    col: Option<u8>,
    scaling: Option<[u8; NUM_SCALING_FACTORS]>,
}

impl Env<'_> {
    fn w(&mut self, addr: u32, data: u32) {
        self.cmds.push(Cmd { addr, data });
    }

    fn write_prob(&mut self, s: &Slice) {
        let t = s.sh.slice_type as usize;
        let init_type = if s.sh.cabac_init && s.sh.slice_type != SliceType::I {
            t + 1
        } else {
            2 - t
        };
        let q = s.qp.min(51) as i32;
        let mut dst = [0u8; 156];
        for (d, &v) in dst.iter_mut().zip(&PROB_INIT[init_type][..PROB_VALS]) {
            let m = (v as i32 >> 4) * 5 - 45;
            let n = ((v as i32 & 15) << 3) - 16;
            let mut pre = 2 * (((m * q) >> 4) + n) - 127;
            pre ^= pre >> 31;
            if pre > 124 {
                pre = 124 + (pre & 1);
            }
            *d = pre as u8;
        }
        for (i, c) in dst.chunks(4).enumerate() {
            self.w(
                abi::PROB_BASE + 4 * i as u32,
                u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
            );
        }
        // Saved straight away: tiles and wavefront rows reload this state.
        self.w(abi::REG_TRANSFER, PROB_BACKUP);
    }

    fn write_bitstream(&mut self, s: &Slice) {
        let off = s.offset + s.sh.data_offset as u32;
        let len = (s.sh.nal_size - s.sh.data_offset) as u32;
        self.w(abi::REG_BFBASE, off);
        self.w(abi::REG_BFNUM, len);
        self.w(abi::REG_BFCONTROL, (off & 63) | (1 << 7));
        // Bit 6: the data still has its emulation prevention bytes.
        self.w(abi::REG_BFCONTROL, (off & 63) | (1 << 6));
    }

    /// The SLICE register's per-slice part (the CTB's size is added per entry point).
    fn slice_const(&self, s: &Slice) -> u32 {
        let sh = s.sh;
        let mut x = s.max_merge
            | (s.nb_refs[0] << 4)
            | (s.nb_refs[1] << 8)
            | ((sh.slice_type as u32) << 12);
        if sh.sao_luma {
            x |= 1 << 14;
        }
        if sh.sao_chroma {
            x |= 1 << 15;
        }
        if sh.slice_type == SliceType::B && sh.mvd_l1_zero {
            x |= 1 << 16;
        }
        x
    }

    fn new_slice_segment(&mut self, s: &Slice) {
        let (sps, pps) = (self.sps, self.pps);
        self.w(
            abi::REG_SPS0,
            sps.log2_min_cb_size as u32
                | (self.g.log2_ctb << 4)
                | (sps.log2_min_tb_size as u32) << 8
                | (sps.log2_max_tb_size as u32) << 12
                | (sps.bit_depth_luma as u32) << 16
                | (sps.bit_depth_chroma as u32) << 20
                | (sps.max_transform_hierarchy_depth_intra as u32) << 24
                | (sps.max_transform_hierarchy_depth_inter as u32) << 28,
        );
        let (pcm_l, pcm_c, pcm_min, pcm_max) = match &sps.pcm {
            Some(p) => (
                p.bit_depth_luma,
                p.bit_depth_chroma,
                p.log2_min_size,
                p.log2_max_size,
            ),
            None => (1, 1, 3, 3),
        };
        let chroma = if sps.separate_colour_plane {
            0
        } else {
            sps.chroma_format_idc as u32
        };
        self.w(
            abi::REG_SPS1,
            pcm_l as u32
                | (pcm_c as u32) << 4
                | (pcm_min as u32) << 8
                | (pcm_max as u32) << 12
                | chroma << 16
                | (sps.amp as u32) << 18
                | (sps.pcm.is_some() as u32) << 19
                | (sps.scaling_list_enabled as u32) << 20
                | (sps.strong_intra_smoothing as u32) << 21,
        );
        let cb = (pps.cb_qp_offset as i32 + s.sh.cb_qp_offset as i32) as u32 & 255;
        let cr = (pps.cr_qp_offset as i32 + s.sh.cr_qp_offset as i32) as u32 & 255;
        self.w(
            abi::REG_PPS,
            (self.g.log2_ctb - pps.diff_cu_qp_delta_depth as u32)
                | (pps.cu_qp_delta_enabled as u32) << 4
                | (pps.transquant_bypass as u32) << 5
                | (pps.transform_skip as u32) << 6
                | (pps.sign_data_hiding as u32) << 7
                | cb << 8
                | cr << 16
                | (pps.constrained_intra_pred as u32) << 24,
        );
        if s.start_ts == 0
            && let Some(f) = self.scaling
        {
            for (i, c) in f.chunks(4).enumerate() {
                self.w(
                    abi::SCALING_BASE + 4 * i as u32,
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                );
            }
        }
        if !s.dependent {
            let a = s.sh.segment_address;
            self.reg_slicestart = (a % self.g.ctb_w) | (a / self.g.ctb_w) << 16;
        }
        self.w(abi::REG_SLICESTART, self.reg_slicestart);
    }

    fn program_slicecmds(&mut self, slice_idx: u32) {
        self.w(
            abi::REG_SLICECMDS,
            self.msgs.len() as u32 + (slice_idx << 8),
        );
        for i in 0..self.msgs.len() {
            let m = self.msgs[i] as u32;
            self.w(abi::SLICE_MSG_BASE + 4 * i as u32, m);
        }
    }

    fn pre_slice_decode(&mut self, s: &Slice) -> Result<(), Error> {
        let sh = s.sh;
        self.msgs.clear();
        let mut cmd_slice: u32 = match sh.slice_type {
            SliceType::I => 1,
            SliceType::P => 2,
            SliceType::B => 3,
        };
        cmd_slice |= (s.nb_refs[0] << 2) | (s.nb_refs[1] << 6) | (s.max_merge << 11);
        let from_l0 = !self.temporal_mvp || sh.slice_type != SliceType::B || sh.collocated_from_l0;
        cmd_slice |= (from_l0 as u32) << 14;
        if sh.slice_type != SliceType::I {
            let lists = [
                &s.list0[..s.nb_refs[0] as usize],
                &s.list1[..s.nb_refs[1] as usize],
            ];
            let poc_of = |i: u8| -> Result<RefPic, Error> {
                self.refs
                    .get(i as usize)
                    .copied()
                    .ok_or(Error::Invalid("a list names a missing reference"))
            };
            // NoBackwardPredFlag (8.3.5): every reference precedes the picture.
            let mut no_backward = true;
            for &i in lists.iter().flat_map(|l| l.iter()) {
                if poc_of(i)?.poc > self.poc {
                    no_backward = false;
                }
            }
            self.msgs
                .push((cmd_slice | (no_backward as u32) << 10) as u16);
            if self.temporal_mvp {
                let l = if from_l0 { lists[0] } else { lists[1] };
                let c = *l
                    .get(sh.collocated_ref_idx as usize)
                    .ok_or(Error::Invalid("collocated_ref_idx"))?;
                self.col = Some(c);
            }
            let weighted = if sh.slice_type == SliceType::P {
                self.pps.weighted_pred
            } else {
                self.pps.weighted_bipred
            };
            for (li, list) in lists.iter().enumerate() {
                for (idx, &dpb) in list.iter().enumerate() {
                    let r = poc_of(dpb)?;
                    self.msgs.push(
                        (dpb as u32 | (r.long_term as u32) << 4 | if weighted { 3 << 5 } else { 0 })
                            as u16,
                    );
                    self.msgs.push(r.poc as u16);
                    if weighted {
                        let t = sh
                            .pred_weight_table
                            .as_ref()
                            .ok_or(Error::Invalid("weighted prediction without a table"))?;
                        let wl = if li == 0 { &t.l0 } else { &t.l1 };
                        let ld = t.luma_log2_denom as i32;
                        let cd = t.chroma_log2_denom as i32;
                        let lw = ((wl.delta_luma_weight[idx] as i32 + (1 << ld)) & 0x1ff) as u32;
                        self.msgs.push((ld as u32 | lw << 3) as u16);
                        self.msgs.push((wl.luma_offset[idx] as i32 & 0xff) as u16);
                        for j in 0..2 {
                            let cw = ((wl.delta_chroma_weight[idx][j] as i32 + (1 << cd)) & 0x1ff)
                                as u32;
                            self.msgs.push((cd as u32 | cw << 3) as u16);
                            self.msgs
                                .push((wl.chroma_offset[idx][j] as i32 & 0xff) as u16);
                        }
                    }
                }
            }
        } else {
            self.msgs.push(cmd_slice as u16);
        }
        self.msgs.push(
            ((sh.beta_offset_div2 as i32 & 15)
                | (sh.tc_offset_div2 as i32 & 15) << 4
                | (sh.deblocking_disabled as i32) << 8
                | (sh.loop_filter_across_slices as i32) << 9
                | (self.pps.loop_filter_across_tiles as i32) << 10) as u16,
        );
        self.msgs
            .push((((sh.cr_qp_offset as i32 & 31) << 5) + (sh.cb_qp_offset as i32 & 31)) as u16);
        if self.msgs.len() > SLICE_MSGS_MAX {
            return Err(Error::Invalid("too many slice messages"));
        }
        Ok(())
    }

    fn write_slice(&mut self, slice_const: u32, ctb_col: u32, ctb_row: u32) {
        let cs = 1 << self.g.log2_ctb;
        let w_last = self.sps.width & (cs - 1);
        let h_last = self.sps.height & (cs - 1);
        let w = if ctb_col + 1 < self.g.ctb_w || w_last == 0 {
            cs
        } else {
            w_last
        };
        let h = if ctb_row + 1 < self.g.ctb_h || h_last == 0 {
            cs
        } else {
            h_last
        };
        self.w(abi::REG_SLICE, slice_const | w << 17 | h << 24);
    }

    #[allow(clippy::too_many_arguments)]
    fn new_entry_point(
        &mut self,
        do_bte: bool,
        reset_qp_y: bool,
        pause_mode: u32,
        tile_x: u32,
        tile_y: u32,
        ctb_col: u32,
        ctb_row: u32,
        slice_qp: u32,
        slice_const: u32,
    ) {
        let endx = self.g.col_bd[tile_x as usize + 1] - 1;
        let endy = if pause_mode == PAUSE_MODE_WPP {
            ctb_row
        } else {
            self.g.row_bd[tile_y as usize + 1] - 1
        };
        self.w(
            abi::REG_TILESTART,
            self.g.col_bd[tile_x as usize] | self.g.row_bd[tile_y as usize] << 16,
        );
        self.w(abi::REG_TILEEND, endx | endy << 16);
        if do_bte {
            self.w(abi::REG_BEGINTILEEND, endx | endy << 16);
        }
        self.write_slice(slice_const, endx, endy);
        if reset_qp_y {
            let qp_bd_offset = 6 * (self.sps.bit_depth_luma as u32 - 8);
            self.w(abi::REG_QP, qp_bd_offset + slice_qp);
        }
        self.w(
            abi::REG_MODE,
            pause_mode
                | ((endx == self.g.ctb_w - 1) as u32) << 17
                | ((endy == self.g.ctb_h - 1) as u32) << 18,
        );
        self.w(abi::REG_CONTROL, ctb_col | ctb_row << 16);
        self.tile_x = tile_x;
        self.tile_y = tile_y;
        self.entry_x = ctb_col;
        self.entry_y = ctb_row;
        self.entry_qp = slice_qp;
        self.entry_slice = slice_const;
    }

    // Wavefronts.

    fn wpp_pause(&mut self, ctb_row: u32) {
        self.w(abi::REG_STATUS, (ctb_row << 18) | 0x25);
        self.w(abi::REG_TRANSFER, PROB_BACKUP);
        let last = ctb_row == self.g.ctb_h - 1;
        self.w(abi::REG_MODE, if last { 0x70000 } else { 0x30000 });
        self.w(abi::REG_CONTROL, (ctb_row << 16) + 2);
    }

    fn wpp_entry_fill(&mut self, last_y: u32) {
        let last_x = self.g.ctb_w - 1;
        while self.entry_y < last_y {
            if self.g.ctb_w > 2 {
                self.wpp_pause(self.entry_y);
            }
            self.w(abi::REG_STATUS, (self.entry_y << 18) | (last_x << 5) | 2);
            // A picture two CTBs wide: the state saved is the initial one.
            if self.g.ctb_w == 2 {
                self.w(abi::REG_TRANSFER, PROB_BACKUP);
            } else {
                self.w(abi::REG_TRANSFER, PROB_RELOAD);
            }
            let (qp, sc) = (self.entry_qp, self.entry_slice);
            self.new_entry_point(
                false,
                true,
                PAUSE_MODE_WPP,
                0,
                0,
                0,
                self.entry_y + 1,
                qp,
                sc,
            );
        }
    }

    fn wpp_end_previous_slice(&mut self, s: &Slice) {
        self.wpp_entry_fill(s.prev_y);
        if self.entry_x < 2 && (self.entry_y < s.start_y || s.start_x > 2) && self.g.ctb_w > 2 {
            self.wpp_pause(s.prev_y);
        }
        self.w(abi::REG_STATUS, 1 | (s.prev_x << 5) | (s.prev_y << 18));
        if s.start_x == 2 || (self.g.ctb_w == 2 && self.entry_y < s.start_y) {
            self.w(abi::REG_TRANSFER, PROB_BACKUP);
        }
    }

    fn wpp_decode_slice(&mut self, s: &Slice, last: bool) -> Result<(), Error> {
        let mut reset_qp_y = true;
        let indep = !s.dependent;
        if s.start_ts != 0 {
            self.wpp_end_previous_slice(s);
        }
        self.pre_slice_decode(s)?;
        self.write_bitstream(s);
        if s.start_ts == 0 || indep || self.g.ctb_w == 1 {
            self.write_prob(s);
        } else if s.start_x == 0 {
            self.w(abi::REG_TRANSFER, PROB_RELOAD);
        } else {
            reset_qp_y = false;
        }
        self.program_slicecmds(s.idx);
        self.new_slice_segment(s);
        let sc = self.slice_const(s);
        self.new_entry_point(
            indep,
            reset_qp_y,
            PAUSE_MODE_WPP,
            0,
            0,
            s.start_x,
            s.start_y,
            s.qp,
            sc,
        );
        if last {
            self.wpp_entry_fill(self.g.ctb_h - 1);
            if self.entry_x < 2 && self.g.ctb_w > 2 {
                self.wpp_pause(self.g.ctb_h - 1);
            }
            self.w(
                abi::REG_STATUS,
                1 | ((self.g.ctb_w - 1) << 5) | ((self.g.ctb_h - 1) << 18),
            );
        }
        Ok(())
    }

    // Tiles (and the plain case: one tile).

    fn tile_entry_fill(&mut self, last_tile_x: u32, last_tile_y: u32) {
        while self.tile_y < last_tile_y || (self.tile_y == last_tile_y && self.tile_x < last_tile_x)
        {
            let (mut tx, mut ty) = (self.tile_x, self.tile_y);
            let last_x = self.g.col_bd[tx as usize + 1] - 1;
            let last_y = self.g.row_bd[ty as usize + 1] - 1;
            self.w(abi::REG_STATUS, 2 | (last_x << 5) | (last_y << 18));
            self.w(abi::REG_TRANSFER, PROB_RELOAD);
            tx += 1;
            if tx >= self.g.tiles_x() {
                tx = 0;
                ty += 1;
            }
            let (cx, cy) = (self.g.col_bd[tx as usize], self.g.row_bd[ty as usize]);
            let (qp, sc) = (self.entry_qp, self.entry_slice);
            self.new_entry_point(false, true, PAUSE_MODE_TILE, tx, ty, cx, cy, qp, sc);
        }
    }

    fn end_previous_slice(&mut self, s: &Slice) {
        let (tx, ty) = (self.g.tile_x(s.prev_x), self.g.tile_y(s.prev_y));
        self.tile_entry_fill(tx, ty);
        self.w(abi::REG_STATUS, 1 | (s.prev_x << 5) | (s.prev_y << 18));
    }

    fn decode_slice(&mut self, s: &Slice, last: bool) -> Result<(), Error> {
        let tx = self.g.tile_x(s.start_x);
        let ty = self.g.tile_y(s.start_y);
        if s.start_ts != 0 {
            self.end_previous_slice(s);
        }
        self.pre_slice_decode(s)?;
        self.write_bitstream(s);
        let reset_qp_y = s.start_ts == 0
            || !s.dependent
            || tx != self.g.tile_x(s.prev_x)
            || ty != self.g.tile_y(s.prev_y);
        if reset_qp_y {
            self.write_prob(s);
        }
        self.program_slicecmds(s.idx);
        self.new_slice_segment(s);
        let sc = self.slice_const(s);
        self.new_entry_point(
            !s.dependent,
            reset_qp_y,
            PAUSE_MODE_TILE,
            tx,
            ty,
            s.start_x,
            s.start_y,
            s.qp,
            sc,
        );
        if last {
            self.tile_entry_fill(self.g.tiles_x() - 1, self.g.tiles_y() - 1);
            self.w(
                abi::REG_STATUS,
                1 | ((self.g.ctb_w - 1) << 5) | ((self.g.ctb_h - 1) << 18),
            );
        }
        Ok(())
    }
}

/// The up-right diagonal scan of a `blk`×`blk` block (6.5.3): position `i` of the scan is at
/// raster index `scan[i]`.
fn diagonal_scan(blk: usize) -> [u8; 64] {
    let mut scan = [0u8; 64];
    let (mut i, mut x, mut y) = (0usize, 0isize, 0isize);
    while i < blk * blk {
        while y >= 0 {
            if (x as usize) < blk && (y as usize) < blk {
                scan[i] = (y as usize * blk + x as usize) as u8;
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    scan
}

/// The block's 4064 bytes of scaling factors: every list in raster order, the 16×16 and 32×32
/// ones expanded from their 8×8 bases with their DC in place.
fn scaling_factors(sl: &ScalingList) -> [u8; NUM_SCALING_FACTORS] {
    const OFFSETS: [[usize; 6]; 4] = [
        [0x0000, 0x0010, 0x0020, 0x0030, 0x0040, 0x0050],
        [0x0060, 0x00a0, 0x00e0, 0x0120, 0x0160, 0x01a0],
        [0x01e0, 0x02e0, 0x03e0, 0x04e0, 0x05e0, 0x06e0],
        [0x07e0, 0x0be0, 0, 0, 0, 0],
    ];
    let mut out = [0u8; NUM_SCALING_FACTORS];
    let (scan4, scan8) = (diagonal_scan(4), diagonal_scan(8));
    let raster = |list: &[u8; 64], n: usize| {
        let mut r = [0u8; 64];
        let scan = if n == 16 { &scan4 } else { &scan8 };
        for i in 0..n {
            r[scan[i] as usize] = list[i];
        }
        r
    };
    for m in 0..6 {
        let r = raster(&sl.lists[0][m], 16);
        out[OFFSETS[0][m]..][..16].copy_from_slice(&r[..16]);
        let r = raster(&sl.lists[1][m], 64);
        out[OFFSETS[1][m]..][..64].copy_from_slice(&r);
        let r = raster(&sl.lists[2][m], 64);
        let d = &mut out[OFFSETS[2][m]..][..256];
        for y in 0..16 {
            for x in 0..16 {
                d[y * 16 + x] = r[(y / 2) * 8 + x / 2];
            }
        }
        d[0] = sl.dc[0][m];
    }
    // 32×32: intra and inter luma (matrixId 0 and 3).
    for (k, m) in [0usize, 3].into_iter().enumerate() {
        let r = raster(&sl.lists[3][m], 64);
        let d = &mut out[OFFSETS[3][k]..][..1024];
        for y in 0..32 {
            for x in 0..32 {
                d[y * 32 + x] = r[(y / 4) * 8 + x / 4];
            }
        }
        d[0] = sl.dc[1][m];
    }
    out
}

/// Builds the command list and phase-2 parameters of the picture whose slice segments are
/// `slices` (in order, the first with `first_slice_segment_in_pic`), at POC `poc`, with the
/// reference table `refs` the slices' lists index.
pub fn build(
    sps: &Sps,
    pps: &Pps,
    poc: i32,
    refs: &[RefPic],
    slices: &[SliceIn],
) -> Result<Built, Error> {
    let first = slices.first().ok_or(Error::Invalid("no slices"))?;
    if !first.sh.first_slice_segment_in_pic || first.sh.segment_address != 0 {
        return Err(Error::Invalid(
            "the picture does not start with its first slice",
        ));
    }
    if pps.tiles_enabled && pps.entropy_coding_sync {
        return Err(Error::Unsupported("tiles and wavefronts together"));
    }
    if sps.chroma_format_idc != 1 || sps.bit_depth_luma != sps.bit_depth_chroma {
        return Err(Error::Unsupported("only 4:2:0 with equal bit depths"));
    }
    if refs.len() > 16 {
        return Err(Error::Invalid("more than 16 references"));
    }
    let g = Geometry::new(sps, pps);
    let temporal_mvp = first.sh.temporal_mvp;
    let mut e = Env {
        sps,
        pps,
        g,
        refs,
        poc,
        temporal_mvp,
        cmds: Vec::new(),
        msgs: Vec::new(),
        reg_slicestart: 0,
        entry_x: 0,
        entry_y: 0,
        tile_x: 0,
        tile_y: 0,
        entry_qp: 0,
        entry_slice: 0,
        col: None,
        scaling: pps.effective_scaling_list(sps).map(|l| scaling_factors(&l)),
    };
    let ctbs = e.g.ctb_w * e.g.ctb_h;
    let mut last_ts = None;
    for (i, si) in slices.iter().enumerate() {
        let sh = si.sh;
        if sh.segment_address >= ctbs || sh.data_offset >= sh.nal_size {
            return Err(Error::Invalid("slice"));
        }
        let start_ts = e.g.rs_to_ts[sh.segment_address as usize];
        if i > 0 && last_ts.is_some_and(|t| start_ts <= t) {
            return Err(Error::Invalid("slices out of order"));
        }
        last_ts = Some(start_ts);
        let prev_rs = if start_ts == 0 {
            0
        } else {
            e.g.ts_to_rs[start_ts as usize - 1]
        };
        let intra = sh.slice_type == SliceType::I;
        let nb_refs = [
            if intra {
                0
            } else {
                sh.num_ref_idx_l0_active as u32
            },
            if sh.slice_type == SliceType::B {
                sh.num_ref_idx_l1_active as u32
            } else {
                0
            },
        ];
        if si.list0.len() < nb_refs[0] as usize || si.list1.len() < nb_refs[1] as usize {
            return Err(Error::Invalid("reference lists shorter than the slice's"));
        }
        let s = Slice {
            sh,
            offset: si.offset,
            list0: si.list0,
            list1: si.list1,
            idx: i as u32,
            qp: (pps.init_qp + sh.qp_delta as i32).max(0) as u32,
            max_merge: if intra {
                0
            } else {
                sh.max_num_merge_cand as u32
            },
            dependent: sh.dependent,
            nb_refs,
            start_ts,
            start_x: sh.segment_address % e.g.ctb_w,
            start_y: sh.segment_address / e.g.ctb_w,
            prev_x: prev_rs % e.g.ctb_w,
            prev_y: prev_rs / e.g.ctb_w,
        };
        let last = i + 1 == slices.len();
        if pps.entropy_coding_sync {
            e.wpp_decode_slice(&s, last)?;
        } else {
            e.decode_slice(&s, last)?;
        }
        if e.cmds.len() > abi::CMDS_MAX as usize {
            return Err(Error::TooLong);
        }
    }
    let h = first.sh.nal;
    // Motion vectors are kept when later pictures may use this one as collocated: it is a
    // reference picture, or not the highest sub-layer.
    let is_ref_type = h.kind & !0xe != 0;
    let write_mv = sps.temporal_mvp
        && (sps.max_sub_layers_minus1 as u32 > h.temporal_id as u32 || is_ref_type);
    let depth = |d: u8| d as u32;
    let mut c = depth(sps.bit_depth_luma) | depth(sps.bit_depth_chroma) << 4;
    if sps.bit_depth_luma > 8 {
        c |= 1 << 8;
    }
    if sps.bit_depth_chroma > 8 {
        c |= 1 << 9;
    }
    c |= e.g.log2_ctb << 10;
    c |= (pps.constrained_intra_pred as u32) << 13;
    c |= (sps.strong_intra_smoothing as u32) << 14;
    c |= (pps.log2_parallel_merge_level as u32) << 16;
    c |= (temporal_mvp as u32) << 19;
    c |= (sps.pcm.is_some_and(|p| p.loop_filter_disabled) as u32) << 20;
    c |= (pps.cb_qp_offset as i32 as u32 & 31) << 21;
    c |= (pps.cr_qp_offset as i32 as u32 & 31) << 26;
    Ok(Built {
        cmds: e.cmds,
        config2: c,
        write_mv,
        col: e.col,
        currpoc: poc as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagonal_scans_match_the_standard() {
        // 6.5.3 for a 4x4 block: (0,0) (0,1) (1,0) (0,2) (1,1) (2,0) ... as raster indices.
        assert_eq!(
            &diagonal_scan(4)[..16],
            &[0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15]
        );
        let s8 = diagonal_scan(8);
        let mut seen = [false; 64];
        for &i in &s8 {
            seen[i as usize] = true;
        }
        assert!(seen.iter().all(|&s| s));
        assert_eq!(s8[63], 63);
    }

    #[test]
    fn default_scaling_factors() {
        let f = scaling_factors(&ScalingList::default());
        // 4x4 lists are flat 16; the 8x8 intra default's raster corner is 16, its far corner
        // 115; the expanded 32x32 keeps the DC (16) first.
        assert!(f[..0x60].iter().all(|&v| v == 16));
        assert_eq!(f[0x60], 16);
        assert_eq!(f[0x60 + 63], 115);
        assert_eq!(f[0x7e0], 16);
        assert_eq!(f[0x7e0 + 1023], 115);
    }

    #[test]
    fn prob_tables_have_154_values() {
        for t in &PROB_INIT {
            assert!(t[..PROB_VALS].iter().all(|&v| v != 0));
            assert_eq!(&t[PROB_VALS..], &[0, 0]);
        }
    }
}
