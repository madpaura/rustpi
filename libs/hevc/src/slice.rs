//! The slice segment header (H.265 7.3.6, semantics 7.4.7), with `ref_pic_lists_modification()`
//! and `pred_weight_table()`.

use alloc::vec::Vec;

use crate::Error;
use crate::bits::Reader;
use crate::nal::{Header, kind};
use crate::pps::Pps;
use crate::rps::ShortTermRps;
use crate::sps::Sps;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceType {
    B = 0,
    P = 1,
    I = 2,
}

/// A long-term reference picture named by the slice header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LongTerm {
    /// `PocLsbLt`.
    pub poc_lsb: u32,
    pub used_by_curr_pic: bool,
    pub msb_present: bool,
    /// `DeltaPocMsbCycleLt` (7-52), accumulated.
    pub delta_poc_msb_cycle: u32,
}

/// Weighted prediction (7.3.6.3) for one list: the values as Linux's V4L2 HEVC controls
/// carry them (weights as deltas from the denominator, chroma offsets derived by 7-56).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Weights {
    pub delta_luma_weight: [i8; 16],
    pub luma_offset: [i8; 16],
    pub delta_chroma_weight: [[i8; 2]; 16],
    pub chroma_offset: [[i16; 2]; 16],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PredWeightTable {
    pub luma_log2_denom: u8,
    pub chroma_log2_denom: u8,
    pub l0: Weights,
    pub l1: Weights,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceHeader {
    pub nal: Header,
    pub first_slice_segment_in_pic: bool,
    pub no_output_of_prior_pics: bool,
    pub pps_id: u8,
    pub dependent: bool,
    /// In CTBs (raster scan).
    pub segment_address: u32,
    pub slice_type: SliceType,
    pub pic_output: bool,
    pub poc_lsb: u32,
    /// The short-term RPS in use (from the SPS or this header), and its bits in this header
    /// (0 when taken from the SPS): Linux's `short_term_ref_pic_set_size`.
    pub st_rps: ShortTermRps,
    pub st_rps_bits: u32,
    pub long_term: Vec<LongTerm>,
    /// Bits the long-term part took (Linux's `long_term_ref_pic_set_size`).
    pub lt_bits: u32,
    pub temporal_mvp: bool,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub num_ref_idx_l0_active: u8,
    pub num_ref_idx_l1_active: u8,
    /// `list_entry_lX` when the lists are modified.
    pub list_entry_l0: Option<[u8; 16]>,
    pub list_entry_l1: Option<[u8; 16]>,
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub collocated_from_l0: bool,
    pub collocated_ref_idx: u8,
    pub pred_weight_table: Option<PredWeightTable>,
    pub max_num_merge_cand: u8,
    pub qp_delta: i8,
    pub cb_qp_offset: i8,
    pub cr_qp_offset: i8,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub loop_filter_across_slices: bool,
    /// `entry_point_offset_minus1[i] + 1`: byte lengths of the substreams before the last.
    pub entry_point_offsets: Vec<u32>,
    /// Where the slice data starts in the NAL unit as given (escaped bytes, header included).
    pub data_offset: usize,
    /// The NAL unit's size in bytes.
    pub nal_size: usize,
}

impl SliceHeader {
    /// `NumPicTotalCurr` (7-55): reference pictures the current picture may use.
    pub fn num_pic_total_curr(&self) -> usize {
        self.st_rps.num_used() + self.long_term.iter().filter(|l| l.used_by_curr_pic).count()
    }

    pub fn is_intra(&self) -> bool {
        self.slice_type == SliceType::I
    }

    /// Parses the header of slice segment NAL unit `nal`. `prev`: the picture's last
    /// independent slice segment header, which a dependent segment copies.
    pub fn parse(
        nal: &[u8],
        spss: &[Option<Sps>],
        ppss: &[Option<Pps>],
        prev: Option<&SliceHeader>,
        trace: Option<crate::bits::Trace>,
    ) -> Result<SliceHeader, Error> {
        let mut rd = Reader::with_trace(nal, trace);
        let r = &mut rd;
        let h = Header::read(r)?;
        if !h.is_vcl() || h.kind > kind::RSV_IRAP_23 || (10..16).contains(&h.kind) {
            return Err(Error::Unsupported("not a slice segment NAL unit"));
        }
        let first = r.f("first_slice_segment_in_pic_flag")?;
        let no_output_of_prior_pics = h.is_irap() && r.f("no_output_of_prior_pics_flag")?;
        let pps_id = r.ue_max("slice_pic_parameter_set_id", 63)? as u8;
        let pps = ppss
            .get(pps_id as usize)
            .and_then(|p| p.as_ref())
            .ok_or(Error::Missing("the slice's PPS"))?;
        let sps = spss
            .get(pps.sps_id as usize)
            .and_then(|s| s.as_ref())
            .ok_or(Error::Missing("the slice's SPS"))?;
        let ctbs = sps.width_in_ctbs() * sps.height_in_ctbs();
        let mut dependent = false;
        let mut segment_address = 0;
        if !first {
            if pps.dependent_slice_segments_enabled {
                dependent = r.f("dependent_slice_segment_flag")?;
            }
            segment_address = r.u("slice_segment_address", ceil_log2(ctbs))?;
            if segment_address >= ctbs {
                return Err(Error::OutOfRange("slice_segment_address"));
            }
        }
        let mut s = if dependent {
            let p = prev.ok_or(Error::Missing(
                "the independent slice segment before a dependent one",
            ))?;
            let mut s = p.clone();
            s.nal = h;
            s.first_slice_segment_in_pic = false;
            s.dependent = true;
            s.segment_address = segment_address;
            s.entry_point_offsets = Vec::new();
            s
        } else {
            read_independent(
                r,
                h,
                first,
                no_output_of_prior_pics,
                pps_id,
                segment_address,
                sps,
                pps,
            )?
        };
        if pps.tiles_enabled || pps.entropy_coding_sync {
            let max = if pps.tiles_enabled && pps.entropy_coding_sync {
                pps.column_widths.len() as u32 * sps.height_in_ctbs() - 1
            } else if pps.tiles_enabled {
                (pps.column_widths.len() * pps.row_heights.len()) as u32 - 1
            } else {
                sps.height_in_ctbs() - 1
            };
            let n = r.ue_max("num_entry_point_offsets", max)?;
            if n > 0 {
                let len = r.ue_max("offset_len_minus1", 31)? + 1;
                for _ in 0..n {
                    s.entry_point_offsets
                        .push(r.u("entry_point_offset_minus1", len)? + 1);
                }
            }
        }
        if pps.slice_segment_header_extension_present {
            let n = r.ue_max("slice_segment_header_extension_length", 256)?;
            for _ in 0..n {
                r.u("slice_segment_header_extension_data_byte", 8)?;
            }
        }
        // byte_alignment()
        if !r.f("alignment_bit_equal_to_one")? {
            return Err(Error::Invalid("slice header alignment bit"));
        }
        while !r.byte_aligned() {
            if r.f("alignment_bit_equal_to_zero")? {
                return Err(Error::Invalid("slice header alignment bits"));
            }
        }
        s.data_offset = r.escaped_offset();
        s.nal_size = nal.len();
        if s.data_offset >= nal.len() {
            return Err(Error::Truncated);
        }
        Ok(s)
    }
}

/// The part of the header an independent slice segment carries.
#[allow(clippy::too_many_arguments)]
fn read_independent(
    r: &mut Reader,
    h: Header,
    first: bool,
    no_output_of_prior_pics: bool,
    pps_id: u8,
    segment_address: u32,
    sps: &Sps,
    pps: &Pps,
) -> Result<SliceHeader, Error> {
    for _ in 0..pps.num_extra_slice_header_bits {
        r.f("slice_reserved_flag")?;
    }
    let slice_type = match r.ue_max("slice_type", 2)? {
        0 => SliceType::B,
        1 => SliceType::P,
        _ => SliceType::I,
    };
    if h.is_irap() && slice_type != SliceType::I {
        return Err(Error::Invalid("an IRAP picture with a P or B slice"));
    }
    let pic_output = !pps.output_flag_present || r.f("pic_output_flag")?;
    if sps.separate_colour_plane {
        r.u("colour_plane_id", 2)?;
    }
    let mut poc_lsb = 0;
    let mut st_rps = ShortTermRps::default();
    let mut st_rps_bits = 0;
    let mut long_term = Vec::new();
    let mut lt_bits = 0;
    let mut temporal_mvp = false;
    if !h.is_idr() {
        poc_lsb = r.u("slice_pic_order_cnt_lsb", sps.log2_max_poc_lsb as u32)?;
        let n = sps.st_rps.len();
        if !r.f("short_term_ref_pic_set_sps_flag")? {
            let start = r.position();
            st_rps = ShortTermRps::read(r, n, n, &sps.st_rps, sps.max_dec_pic_buffering as u32)?;
            st_rps_bits = (r.position() - start) as u32;
        } else {
            if n == 0 {
                return Err(Error::Invalid("SPS RPS chosen but the SPS has none"));
            }
            let idx = if n > 1 {
                r.u("short_term_ref_pic_set_idx", ceil_log2(n as u32))? as usize
            } else {
                0
            };
            st_rps = *sps
                .st_rps
                .get(idx)
                .ok_or(Error::OutOfRange("short_term_ref_pic_set_idx"))?;
        }
        if sps.long_term_refs_present {
            let start = r.position();
            let nsps = sps.lt_ref_pics.len() as u32;
            let num_lt_sps = if nsps > 0 {
                r.ue_max("num_long_term_sps", nsps)?
            } else {
                0
            };
            let num_lt_pics = r.ue_max("num_long_term_pics", 16)?;
            if (num_lt_sps + num_lt_pics) as usize + st_rps.num_delta_pocs() > 16 {
                return Err(Error::Invalid("too many reference pictures"));
            }
            let mut cycle = 0u32;
            for i in 0..num_lt_sps + num_lt_pics {
                let mut lt = LongTerm::default();
                if i < num_lt_sps {
                    let idx = if nsps > 1 {
                        r.u("lt_idx_sps", ceil_log2(nsps))?
                    } else {
                        0
                    };
                    let &(lsb, used) = sps
                        .lt_ref_pics
                        .get(idx as usize)
                        .ok_or(Error::OutOfRange("lt_idx_sps"))?;
                    lt.poc_lsb = lsb;
                    lt.used_by_curr_pic = used;
                } else {
                    lt.poc_lsb = r.u("poc_lsb_lt", sps.log2_max_poc_lsb as u32)?;
                    lt.used_by_curr_pic = r.f("used_by_curr_pic_lt_flag")?;
                }
                lt.msb_present = r.f("delta_poc_msb_present_flag")?;
                // 7.4.7.1: at most 2^(32 - log2_max_pic_order_cnt_lsb_minus4 - 4).
                let d = if lt.msb_present {
                    r.ue_max(
                        "delta_poc_msb_cycle_lt",
                        1 << (32 - sps.log2_max_poc_lsb as u32),
                    )?
                } else {
                    0
                };
                // (7-52): accumulated within each of the two groups.
                cycle = if i == 0 || i == num_lt_sps {
                    d
                } else {
                    cycle
                        .checked_add(d)
                        .ok_or(Error::OutOfRange("delta_poc_msb_cycle_lt"))?
                };
                lt.delta_poc_msb_cycle = cycle;
                long_term.push(lt);
            }
            lt_bits = (r.position() - start) as u32;
        }
        if sps.temporal_mvp {
            temporal_mvp = r.f("slice_temporal_mvp_enabled_flag")?;
        }
    }
    let (mut sao_luma, mut sao_chroma) = (false, false);
    if sps.sao {
        sao_luma = r.f("slice_sao_luma_flag")?;
        sao_chroma = r.f("slice_sao_chroma_flag")?;
    }
    let mut s = SliceHeader {
        nal: h,
        first_slice_segment_in_pic: first,
        no_output_of_prior_pics,
        pps_id,
        dependent: false,
        segment_address,
        slice_type,
        pic_output,
        poc_lsb,
        st_rps,
        st_rps_bits,
        long_term,
        lt_bits,
        temporal_mvp,
        sao_luma,
        sao_chroma,
        num_ref_idx_l0_active: 0,
        num_ref_idx_l1_active: 0,
        list_entry_l0: None,
        list_entry_l1: None,
        mvd_l1_zero: false,
        cabac_init: false,
        collocated_from_l0: true,
        collocated_ref_idx: 0,
        pred_weight_table: None,
        max_num_merge_cand: 0,
        qp_delta: 0,
        cb_qp_offset: 0,
        cr_qp_offset: 0,
        deblocking_disabled: pps.deblocking_disabled,
        beta_offset_div2: pps.beta_offset_div2,
        tc_offset_div2: pps.tc_offset_div2,
        loop_filter_across_slices: pps.loop_filter_across_slices,
        entry_point_offsets: Vec::new(),
        data_offset: 0,
        nal_size: 0,
    };
    if slice_type != SliceType::I {
        let b = slice_type == SliceType::B;
        s.num_ref_idx_l0_active = pps.num_ref_idx_l0_default_active;
        s.num_ref_idx_l1_active = if b {
            pps.num_ref_idx_l1_default_active
        } else {
            0
        };
        if r.f("num_ref_idx_active_override_flag")? {
            s.num_ref_idx_l0_active = r.ue_max("num_ref_idx_l0_active_minus1", 14)? as u8 + 1;
            if b {
                s.num_ref_idx_l1_active = r.ue_max("num_ref_idx_l1_active_minus1", 14)? as u8 + 1;
            }
        }
        let total = s.num_pic_total_curr();
        if total == 0 {
            return Err(Error::Invalid("a P or B slice without reference pictures"));
        }
        if pps.lists_modification_present && total > 1 {
            let bits = ceil_log2(total as u32);
            let entries = |r: &mut Reader, name: &'static str, n: u8| -> Result<[u8; 16], Error> {
                let mut e = [0u8; 16];
                for x in e.iter_mut().take(n as usize) {
                    *x = r.u(name, bits)? as u8;
                    if *x as usize >= total {
                        return Err(Error::OutOfRange(name));
                    }
                }
                Ok(e)
            };
            if r.f("ref_pic_list_modification_flag_l0")? {
                s.list_entry_l0 = Some(entries(r, "list_entry_l0", s.num_ref_idx_l0_active)?);
            }
            if b && r.f("ref_pic_list_modification_flag_l1")? {
                s.list_entry_l1 = Some(entries(r, "list_entry_l1", s.num_ref_idx_l1_active)?);
            }
        }
        if b {
            s.mvd_l1_zero = r.f("mvd_l1_zero_flag")?;
        }
        if pps.cabac_init_present {
            s.cabac_init = r.f("cabac_init_flag")?;
        }
        if s.temporal_mvp {
            if b {
                s.collocated_from_l0 = r.f("collocated_from_l0_flag")?;
            }
            let n = if s.collocated_from_l0 {
                s.num_ref_idx_l0_active
            } else {
                s.num_ref_idx_l1_active
            };
            if n > 1 {
                s.collocated_ref_idx = r.ue_max("collocated_ref_idx", n as u32 - 1)? as u8;
            }
        }
        if (pps.weighted_pred && !b) || (pps.weighted_bipred && b) {
            s.pred_weight_table = Some(pred_weight_table(r, &s, b)?);
        }
        s.max_num_merge_cand = 5 - r.ue_max("five_minus_max_num_merge_cand", 4)? as u8;
    }
    let qp_bd_offset = 6 * (sps.bit_depth_luma as i32 - 8);
    let qp = pps.init_qp + r.se_n("slice_qp_delta")?;
    if qp < -qp_bd_offset || qp > 51 {
        return Err(Error::OutOfRange("slice_qp_delta"));
    }
    s.qp_delta = (qp - pps.init_qp) as i8;
    if pps.slice_chroma_qp_offsets_present {
        s.cb_qp_offset = r.se_range("slice_cb_qp_offset", -12, 12)? as i8;
        s.cr_qp_offset = r.se_range("slice_cr_qp_offset", -12, 12)? as i8;
    }
    let override_flag =
        pps.deblocking_override_enabled && r.f("deblocking_filter_override_flag")?;
    if override_flag {
        s.deblocking_disabled = r.f("slice_deblocking_filter_disabled_flag")?;
        if !s.deblocking_disabled {
            s.beta_offset_div2 = r.se_range("slice_beta_offset_div2", -6, 6)? as i8;
            s.tc_offset_div2 = r.se_range("slice_tc_offset_div2", -6, 6)? as i8;
        }
    }
    if pps.loop_filter_across_slices && (s.sao_luma || s.sao_chroma || !s.deblocking_disabled) {
        s.loop_filter_across_slices = r.f("slice_loop_filter_across_slices_enabled_flag")?;
    }
    Ok(s)
}

/// `pred_weight_table()` (7.3.6.3), 4:2:0, without high-precision offsets.
fn pred_weight_table(r: &mut Reader, s: &SliceHeader, b: bool) -> Result<PredWeightTable, Error> {
    let mut t = PredWeightTable {
        luma_log2_denom: r.ue_max("luma_log2_weight_denom", 7)? as u8,
        ..Default::default()
    };
    let chroma = t.luma_log2_denom as i32 + r.se_n("delta_chroma_log2_weight_denom")?;
    if !(0..=7).contains(&chroma) {
        return Err(Error::OutOfRange("delta_chroma_log2_weight_denom"));
    }
    t.chroma_log2_denom = chroma as u8;
    let lists: &[(u8, bool)] = if b {
        &[
            (s.num_ref_idx_l0_active, false),
            (s.num_ref_idx_l1_active, true),
        ]
    } else {
        &[(s.num_ref_idx_l0_active, false)]
    };
    for &(n, l1) in lists {
        let (lf, cf, dl, lo, dc, dco) = if l1 {
            (
                "luma_weight_l1_flag",
                "chroma_weight_l1_flag",
                "delta_luma_weight_l1",
                "luma_offset_l1",
                "delta_chroma_weight_l1",
                "chroma_offset_l1", // ffmpeg's name for delta_chroma_offset_l1
            )
        } else {
            (
                "luma_weight_l0_flag",
                "chroma_weight_l0_flag",
                "delta_luma_weight_l0",
                "luma_offset_l0",
                "delta_chroma_weight_l0",
                "chroma_offset_l0", // ffmpeg's name for delta_chroma_offset_l0
            )
        };
        let n = n as usize;
        let mut luma_flags = [false; 16];
        let mut chroma_flags = [false; 16];
        // A reference picture always has another POC than the current one in a single-layer
        // stream without screen content coding: every flag is present.
        for f in luma_flags.iter_mut().take(n) {
            *f = r.f(lf)?;
        }
        for f in chroma_flags.iter_mut().take(n) {
            *f = r.f(cf)?;
        }
        let w = if l1 { &mut t.l1 } else { &mut t.l0 };
        let half = 1i32 << 7; // wpOffsetHalfRangeC
        for i in 0..n {
            if luma_flags[i] {
                w.delta_luma_weight[i] = r.se_range(dl, -128, 127)? as i8;
                w.luma_offset[i] = r.se_range(lo, -128, 127)? as i8;
            }
            if chroma_flags[i] {
                for j in 0..2 {
                    let dw = r.se_range(dc, -128, 127)?;
                    let doff = r.se_range(dco, -4 * half, 4 * half - 1)?;
                    w.delta_chroma_weight[i][j] = dw as i8;
                    // (7-56)
                    let weight = (1 << t.chroma_log2_denom) + dw;
                    let off = (half - ((half * weight) >> t.chroma_log2_denom)) + doff;
                    w.chroma_offset[i][j] = off.clamp(-half, half - 1) as i16;
                }
            }
        }
    }
    Ok(t)
}

/// `Ceil(Log2(n))` for n >= 1.
pub fn ceil_log2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        32 - (n - 1).leading_zeros()
    }
}
