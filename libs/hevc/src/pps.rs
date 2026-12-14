//! The picture parameter set (H.265 7.3.2.3, semantics 7.4.3.3).

use alloc::vec::Vec;

use crate::Error;
use crate::bits::Reader;
use crate::nal::Header;
use crate::scaling::ScalingList;
use crate::sps::Sps;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pps {
    pub id: u8,
    pub sps_id: u8,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u8,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default_active: u8,
    pub num_ref_idx_l1_default_active: u8,
    pub init_qp: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u8,
    pub cb_qp_offset: i8,
    pub cr_qp_offset: i8,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync: bool,
    /// Tile column widths and row heights in CTBs (one each without tiles).
    pub column_widths: Vec<u32>,
    pub row_heights: Vec<u32>,
    pub loop_filter_across_tiles: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub scaling_list: Option<ScalingList>,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level: u8,
    pub slice_segment_header_extension_present: bool,
}

impl Pps {
    /// Parses a PPS NAL unit (header included) against the SPSs seen so far (indexed by id).
    pub fn parse(
        nal: &[u8],
        spss: &[Option<Sps>],
        trace: Option<crate::bits::Trace>,
    ) -> Result<Pps, Error> {
        let mut r = Reader::with_trace(nal, trace);
        Header::read(&mut r)?;
        let r = &mut r;
        let id = r.ue_max("pps_pic_parameter_set_id", 63)? as u8;
        let sps_id = r.ue_max("pps_seq_parameter_set_id", 15)? as u8;
        let sps = spss
            .get(sps_id as usize)
            .and_then(|s| s.as_ref())
            .ok_or(Error::Missing("the PPS's SPS"))?;
        let dependent_slice_segments_enabled = r.f("dependent_slice_segments_enabled_flag")?;
        let output_flag_present = r.f("output_flag_present_flag")?;
        let num_extra_slice_header_bits = r.u("num_extra_slice_header_bits", 3)? as u8;
        let sign_data_hiding = r.f("sign_data_hiding_enabled_flag")?;
        let cabac_init_present = r.f("cabac_init_present_flag")?;
        let l0 = r.ue_max("num_ref_idx_l0_default_active_minus1", 14)? as u8 + 1;
        let l1 = r.ue_max("num_ref_idx_l1_default_active_minus1", 14)? as u8 + 1;
        let qp_bd_offset = 6 * (sps.bit_depth_luma as i32 - 8);
        let init_qp = 26 + r.se_range("init_qp_minus26", -(26 + qp_bd_offset), 25)?;
        let constrained_intra_pred = r.f("constrained_intra_pred_flag")?;
        let transform_skip = r.f("transform_skip_enabled_flag")?;
        let cu_qp_delta_enabled = r.f("cu_qp_delta_enabled_flag")?;
        let diff_cu_qp_delta_depth = if cu_qp_delta_enabled {
            r.ue_max(
                "diff_cu_qp_delta_depth",
                (sps.log2_ctb_size - sps.log2_min_cb_size) as u32,
            )? as u8
        } else {
            0
        };
        let cb_qp_offset = r.se_range("pps_cb_qp_offset", -12, 12)? as i8;
        let cr_qp_offset = r.se_range("pps_cr_qp_offset", -12, 12)? as i8;
        let slice_chroma_qp_offsets_present = r.f("pps_slice_chroma_qp_offsets_present_flag")?;
        let weighted_pred = r.f("weighted_pred_flag")?;
        let weighted_bipred = r.f("weighted_bipred_flag")?;
        let transquant_bypass = r.f("transquant_bypass_enabled_flag")?;
        let tiles_enabled = r.f("tiles_enabled_flag")?;
        let entropy_coding_sync = r.f("entropy_coding_sync_enabled_flag")?;
        let (wc, hc) = (sps.width_in_ctbs(), sps.height_in_ctbs());
        let mut column_widths = alloc::vec![wc];
        let mut row_heights = alloc::vec![hc];
        let mut loop_filter_across_tiles = true;
        if tiles_enabled {
            let cols = r.ue_max("num_tile_columns_minus1", wc - 1)? + 1;
            let rows = r.ue_max("num_tile_rows_minus1", hc - 1)? + 1;
            if cols == 1 && rows == 1 {
                return Err(Error::Invalid("tiles enabled with a single tile"));
            }
            column_widths.clear();
            row_heights.clear();
            if r.f("uniform_spacing_flag")? {
                // (6-3), (6-4).
                for i in 0..cols {
                    column_widths.push((i + 1) * wc / cols - i * wc / cols);
                }
                for j in 0..rows {
                    row_heights.push((j + 1) * hc / rows - j * hc / rows);
                }
            } else {
                let mut left = wc;
                for _ in 0..cols - 1 {
                    let w = r.ue_n("column_width_minus1")? + 1;
                    if w >= left {
                        return Err(Error::Invalid("tile columns wider than the picture"));
                    }
                    column_widths.push(w);
                    left -= w;
                }
                column_widths.push(left);
                let mut left = hc;
                for _ in 0..rows - 1 {
                    let h = r.ue_n("row_height_minus1")? + 1;
                    if h >= left {
                        return Err(Error::Invalid("tile rows taller than the picture"));
                    }
                    row_heights.push(h);
                    left -= h;
                }
                row_heights.push(left);
            }
            loop_filter_across_tiles = r.f("loop_filter_across_tiles_enabled_flag")?;
        }
        let loop_filter_across_slices = r.f("pps_loop_filter_across_slices_enabled_flag")?;
        let (mut deblocking_override_enabled, mut deblocking_disabled) = (false, false);
        let (mut beta_offset_div2, mut tc_offset_div2) = (0, 0);
        if r.f("deblocking_filter_control_present_flag")? {
            deblocking_override_enabled = r.f("deblocking_filter_override_enabled_flag")?;
            deblocking_disabled = r.f("pps_deblocking_filter_disabled_flag")?;
            if !deblocking_disabled {
                beta_offset_div2 = r.se_range("pps_beta_offset_div2", -6, 6)? as i8;
                tc_offset_div2 = r.se_range("pps_tc_offset_div2", -6, 6)? as i8;
            }
        }
        let scaling_list = if r.f("pps_scaling_list_data_present_flag")? {
            if !sps.scaling_list_enabled {
                return Err(Error::Invalid(
                    "PPS scaling list without scaling lists enabled",
                ));
            }
            Some(ScalingList::read(r)?)
        } else {
            None
        };
        let lists_modification_present = r.f("lists_modification_present_flag")?;
        let log2_parallel_merge_level = r.ue_max(
            "log2_parallel_merge_level_minus2",
            sps.log2_ctb_size as u32 - 2,
        )? as u8
            + 2;
        let slice_segment_header_extension_present =
            r.f("slice_segment_header_extension_present_flag")?;
        if r.f("pps_extension_present_flag")? {
            let range = r.f("pps_range_extension_flag")?;
            let multilayer = r.f("pps_multilayer_extension_flag")?;
            let ext3d = r.f("pps_3d_extension_flag")?;
            let scc = r.f("pps_scc_extension_flag")?;
            r.u("pps_extension_4bits", 4)?;
            if range || multilayer || ext3d || scc {
                return Err(Error::Unsupported("PPS extensions"));
            }
        }
        Ok(Pps {
            id,
            sps_id,
            dependent_slice_segments_enabled,
            output_flag_present,
            num_extra_slice_header_bits,
            sign_data_hiding,
            cabac_init_present,
            num_ref_idx_l0_default_active: l0,
            num_ref_idx_l1_default_active: l1,
            init_qp,
            constrained_intra_pred,
            transform_skip,
            cu_qp_delta_enabled,
            diff_cu_qp_delta_depth,
            cb_qp_offset,
            cr_qp_offset,
            slice_chroma_qp_offsets_present,
            weighted_pred,
            weighted_bipred,
            transquant_bypass,
            tiles_enabled,
            entropy_coding_sync,
            column_widths,
            row_heights,
            loop_filter_across_tiles,
            loop_filter_across_slices,
            deblocking_override_enabled,
            deblocking_disabled,
            beta_offset_div2,
            tc_offset_div2,
            scaling_list,
            lists_modification_present,
            log2_parallel_merge_level,
            slice_segment_header_extension_present,
        })
    }

    /// The scaling lists a picture using this PPS (and `sps`) decodes with, if enabled.
    pub fn effective_scaling_list(&self, sps: &Sps) -> Option<ScalingList> {
        if !sps.scaling_list_enabled {
            return None;
        }
        Some(self.scaling_list.or(sps.scaling_list).unwrap_or_default())
    }
}
