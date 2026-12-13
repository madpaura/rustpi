//! `vui_parameters()` and `hrd_parameters()` (H.265 E.2): read to get past them; the few
//! values a player uses are kept.

use crate::Error;
use crate::bits::Reader;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Vui {
    /// `(num_units_in_tick, time_scale)` when present: the frame rate is
    /// `time_scale / num_units_in_tick` (for progressive frames).
    pub timing: Option<(u32, u32)>,
    pub full_range: bool,
    /// `matrix_coefficients` when given (1: BT.709, 5/6: BT.601).
    pub matrix: Option<u8>,
}

impl Vui {
    pub fn read(r: &mut Reader, max_sub_layers_minus1: u32) -> Result<Vui, Error> {
        let mut v = Vui::default();
        if r.f("aspect_ratio_info_present_flag")? && r.u("aspect_ratio_idc", 8)? == 255 {
            r.u("sar_width", 16)?;
            r.u("sar_height", 16)?;
        }
        if r.f("overscan_info_present_flag")? {
            r.f("overscan_appropriate_flag")?;
        }
        if r.f("video_signal_type_present_flag")? {
            r.u("video_format", 3)?;
            v.full_range = r.f("video_full_range_flag")?;
            if r.f("colour_description_present_flag")? {
                r.u("colour_primaries", 8)?;
                r.u("transfer_characteristics", 8)?;
                v.matrix = Some(r.u("matrix_coefficients", 8)? as u8);
            }
        }
        if r.f("chroma_loc_info_present_flag")? {
            r.ue_max("chroma_sample_loc_type_top_field", 5)?;
            r.ue_max("chroma_sample_loc_type_bottom_field", 5)?;
        }
        r.f("neutral_chroma_indication_flag")?;
        r.f("field_seq_flag")?;
        r.f("frame_field_info_present_flag")?;
        if r.f("default_display_window_flag")? {
            r.ue_n("def_disp_win_left_offset")?;
            r.ue_n("def_disp_win_right_offset")?;
            r.ue_n("def_disp_win_top_offset")?;
            r.ue_n("def_disp_win_bottom_offset")?;
        }
        if r.f("vui_timing_info_present_flag")? {
            let units = r.u("vui_num_units_in_tick", 32)?;
            let scale = r.u("vui_time_scale", 32)?;
            if units > 0 && scale > 0 {
                v.timing = Some((units, scale));
            }
            if r.f("vui_poc_proportional_to_timing_flag")? {
                r.ue_n("vui_num_ticks_poc_diff_one_minus1")?;
            }
            if r.f("vui_hrd_parameters_present_flag")? {
                hrd(r, true, max_sub_layers_minus1)?;
            }
        }
        if r.f("bitstream_restriction_flag")? {
            r.f("tiles_fixed_structure_flag")?;
            r.f("motion_vectors_over_pic_boundaries_flag")?;
            r.f("restricted_ref_pic_lists_flag")?;
            r.ue_max("min_spatial_segmentation_idc", 4095)?;
            r.ue_max("max_bytes_per_pic_denom", 16)?;
            r.ue_max("max_bits_per_min_cu_denom", 16)?;
            r.ue_max("log2_max_mv_length_horizontal", 16)?;
            r.ue_max("log2_max_mv_length_vertical", 15)?;
        }
        Ok(v)
    }
}

/// `hrd_parameters()` (E.2.2), read and dropped.
pub fn hrd(r: &mut Reader, common: bool, max_sub_layers_minus1: u32) -> Result<(), Error> {
    let (mut nal, mut vcl, mut sub_pic) = (false, false, false);
    if common {
        nal = r.f("nal_hrd_parameters_present_flag")?;
        vcl = r.f("vcl_hrd_parameters_present_flag")?;
        if nal || vcl {
            sub_pic = r.f("sub_pic_hrd_params_present_flag")?;
            if sub_pic {
                r.u("tick_divisor_minus2", 8)?;
                r.u("du_cpb_removal_delay_increment_length_minus1", 5)?;
                r.f("sub_pic_cpb_params_in_pic_timing_sei_flag")?;
                r.u("dpb_output_delay_du_length_minus1", 5)?;
            }
            r.u("bit_rate_scale", 4)?;
            r.u("cpb_size_scale", 4)?;
            if sub_pic {
                r.u("cpb_size_du_scale", 4)?;
            }
            r.u("initial_cpb_removal_delay_length_minus1", 5)?;
            r.u("au_cpb_removal_delay_length_minus1", 5)?;
            r.u("dpb_output_delay_length_minus1", 5)?;
        }
    }
    for _ in 0..=max_sub_layers_minus1 {
        let general = r.f("fixed_pic_rate_general_flag")?;
        let within = if general {
            true
        } else {
            r.f("fixed_pic_rate_within_cvs_flag")?
        };
        let low_delay = if within {
            r.ue_max("elemental_duration_in_tc_minus1", 2047)?;
            false
        } else {
            r.f("low_delay_hrd_flag")?
        };
        let cpb_cnt = if low_delay {
            0
        } else {
            r.ue_max("cpb_cnt_minus1", 31)?
        };
        for present in [nal, vcl] {
            if present {
                for _ in 0..=cpb_cnt {
                    r.ue_n("bit_rate_value_minus1")?;
                    r.ue_n("cpb_size_value_minus1")?;
                    if sub_pic {
                        r.ue_n("cpb_size_du_value_minus1")?;
                        r.ue_n("bit_rate_du_value_minus1")?;
                    }
                    r.f("cbr_flag")?;
                }
            }
        }
    }
    Ok(())
}
