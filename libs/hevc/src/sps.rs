//! The sequence parameter set (H.265 7.3.2.2, semantics 7.4.3.2).

use alloc::vec::Vec;

use crate::Error;
use crate::bits::Reader;
use crate::nal::Header;
use crate::ptl::ProfileTierLevel;
use crate::rps::ShortTermRps;
use crate::scaling::ScalingList;
use crate::vui::Vui;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sps {
    pub vps_id: u8,
    pub id: u8,
    pub max_sub_layers_minus1: u8,
    pub ptl: ProfileTierLevel,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    /// Conformance window, in luma samples (left, right, top, bottom).
    pub crop: (u32, u32, u32, u32),
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_max_poc_lsb: u8,
    /// For the highest sub-layer.
    pub max_dec_pic_buffering: u8,
    pub max_num_reorder: u8,
    pub max_latency_increase_plus1: u32,
    pub log2_min_cb_size: u8,
    pub log2_ctb_size: u8,
    pub log2_min_tb_size: u8,
    pub log2_max_tb_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub scaling_list_enabled: bool,
    /// The SPS's lists when it signals them (else the default ones apply, unless a PPS
    /// signals its own).
    pub scaling_list: Option<ScalingList>,
    pub amp: bool,
    pub sao: bool,
    pub pcm: Option<Pcm>,
    pub st_rps: Vec<ShortTermRps>,
    pub long_term_refs_present: bool,
    /// `(lt_ref_pic_poc_lsb_sps, used_by_curr_pic_lt_sps_flag)`.
    pub lt_ref_pics: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    pub vui: Option<Vui>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pcm {
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_min_size: u8,
    pub log2_max_size: u8,
    pub loop_filter_disabled: bool,
}

impl Sps {
    /// Parses an SPS NAL unit (header included).
    pub fn parse(nal: &[u8], trace: Option<crate::bits::Trace>) -> Result<Sps, Error> {
        let mut r = Reader::with_trace(nal, trace);
        Header::read(&mut r)?;
        Self::read(&mut r)
    }

    fn read(r: &mut Reader) -> Result<Sps, Error> {
        let vps_id = r.u("sps_video_parameter_set_id", 4)? as u8;
        let max_sub = r.u("sps_max_sub_layers_minus1", 3)?;
        if max_sub > 6 {
            return Err(Error::OutOfRange("sps_max_sub_layers_minus1"));
        }
        r.f("sps_temporal_id_nesting_flag")?;
        let ptl = ProfileTierLevel::read(r, true, max_sub)?;
        let id = r.ue_max("sps_seq_parameter_set_id", 15)? as u8;
        let chroma_format_idc = r.ue_max("chroma_format_idc", 3)? as u8;
        let separate_colour_plane = chroma_format_idc == 3 && r.f("separate_colour_plane_flag")?;
        let width = r.ue_n("pic_width_in_luma_samples")?;
        let height = r.ue_n("pic_height_in_luma_samples")?;
        if width == 0 || height == 0 || width > 16888 || height > 16888 {
            return Err(Error::OutOfRange("pic_width/height_in_luma_samples"));
        }
        let mut crop = (0, 0, 0, 0);
        if r.f("conformance_window_flag")? {
            // In chroma units: 4:2:0 doubles both ways, 4:2:2 horizontally.
            let (sx, sy) = match chroma_format_idc {
                1 => (2, 2),
                2 => (2, 1),
                _ => (1, 1),
            };
            crop = (
                r.ue_n("conf_win_left_offset")? * sx,
                r.ue_n("conf_win_right_offset")? * sx,
                r.ue_n("conf_win_top_offset")? * sy,
                r.ue_n("conf_win_bottom_offset")? * sy,
            );
            if crop.0 + crop.1 >= width || crop.2 + crop.3 >= height {
                return Err(Error::OutOfRange("conformance window"));
            }
        }
        let bit_depth_luma = r.ue_max("bit_depth_luma_minus8", 8)? as u8 + 8;
        let bit_depth_chroma = r.ue_max("bit_depth_chroma_minus8", 8)? as u8 + 8;
        let log2_max_poc_lsb = r.ue_max("log2_max_pic_order_cnt_lsb_minus4", 12)? as u8 + 4;
        let ordering = r.f("sps_sub_layer_ordering_info_present_flag")?;
        let (mut dpb, mut reorder, mut latency) = (0, 0, 0);
        for _ in (if ordering { 0 } else { max_sub })..=max_sub {
            dpb = r.ue_max("sps_max_dec_pic_buffering_minus1", 15)? + 1;
            reorder = r.ue_max("sps_max_num_reorder_pics", dpb - 1)?;
            latency = r.ue_n("sps_max_latency_increase_plus1")?;
        }
        let log2_min_cb_size = r.ue_max("log2_min_luma_coding_block_size_minus3", 3)? + 3;
        let log2_ctb_size =
            log2_min_cb_size + r.ue_max("log2_diff_max_min_luma_coding_block_size", 3)?;
        let log2_min_tb_size = r.ue_max("log2_min_luma_transform_block_size_minus2", 3)? + 2;
        let log2_max_tb_size =
            log2_min_tb_size + r.ue_max("log2_diff_max_min_luma_transform_block_size", 3)?;
        if !(4..=6).contains(&log2_ctb_size)
            || log2_min_tb_size >= log2_min_cb_size
            || log2_max_tb_size > log2_ctb_size.min(5)
        {
            return Err(Error::Invalid("coding/transform block sizes"));
        }
        if !width.is_multiple_of(1 << log2_min_cb_size)
            || !height.is_multiple_of(1 << log2_min_cb_size)
        {
            return Err(Error::Invalid(
                "picture size not a multiple of the minimum coding block",
            ));
        }
        let max_depth = log2_ctb_size - log2_min_tb_size;
        let max_transform_hierarchy_depth_inter =
            r.ue_max("max_transform_hierarchy_depth_inter", max_depth)? as u8;
        let max_transform_hierarchy_depth_intra =
            r.ue_max("max_transform_hierarchy_depth_intra", max_depth)? as u8;
        let scaling_list_enabled = r.f("scaling_list_enabled_flag")?;
        let mut scaling_list = None;
        if scaling_list_enabled && r.f("sps_scaling_list_data_present_flag")? {
            scaling_list = Some(ScalingList::read(r)?);
        }
        let amp = r.f("amp_enabled_flag")?;
        let sao = r.f("sample_adaptive_offset_enabled_flag")?;
        let mut pcm = None;
        if r.f("pcm_enabled_flag")? {
            let bl = r.u("pcm_sample_bit_depth_luma_minus1", 4)? as u8 + 1;
            let bc = r.u("pcm_sample_bit_depth_chroma_minus1", 4)? as u8 + 1;
            let min = r.ue_max("log2_min_pcm_luma_coding_block_size_minus3", 2)? as u8 + 3;
            let max = min + r.ue_max("log2_diff_max_min_pcm_luma_coding_block_size", 2)? as u8;
            let loop_filter_disabled = r.f("pcm_loop_filter_disabled_flag")?;
            if bl > bit_depth_luma || bc > bit_depth_chroma || max > 5 {
                return Err(Error::Invalid("PCM parameters"));
            }
            pcm = Some(Pcm {
                bit_depth_luma: bl,
                bit_depth_chroma: bc,
                log2_min_size: min,
                log2_max_size: max,
                loop_filter_disabled,
            });
        }
        let num_sets = r.ue_max("num_short_term_ref_pic_sets", 64)? as usize;
        let mut st_rps = Vec::with_capacity(num_sets);
        for i in 0..num_sets {
            let s = ShortTermRps::read(r, i, num_sets, &st_rps, dpb)?;
            st_rps.push(s);
        }
        let long_term_refs_present = r.f("long_term_ref_pics_present_flag")?;
        let mut lt_ref_pics = Vec::new();
        if long_term_refs_present {
            let n = r.ue_max("num_long_term_ref_pics_sps", 32)?;
            for _ in 0..n {
                let lsb = r.u("lt_ref_pic_poc_lsb_sps", log2_max_poc_lsb as u32)?;
                let used = r.f("used_by_curr_pic_lt_sps_flag")?;
                lt_ref_pics.push((lsb, used));
            }
        }
        let temporal_mvp = r.f("sps_temporal_mvp_enabled_flag")?;
        let strong_intra_smoothing = r.f("strong_intra_smoothing_enabled_flag")?;
        let vui = if r.f("vui_parameters_present_flag")? {
            Some(Vui::read(r, max_sub)?)
        } else {
            None
        };
        if r.f("sps_extension_present_flag")? {
            let range = r.f("sps_range_extension_flag")?;
            let multilayer = r.f("sps_multilayer_extension_flag")?;
            let ext3d = r.f("sps_3d_extension_flag")?;
            let scc = r.f("sps_scc_extension_flag")?;
            r.u("sps_extension_4bits", 4)?;
            if range {
                let mut any = false;
                for name in [
                    "transform_skip_rotation_enabled_flag",
                    "transform_skip_context_enabled_flag",
                    "implicit_rdpcm_enabled_flag",
                    "explicit_rdpcm_enabled_flag",
                    "extended_precision_processing_flag",
                    "intra_smoothing_disabled_flag",
                    "high_precision_offsets_enabled_flag",
                    "persistent_rice_adaptation_enabled_flag",
                    "cabac_bypass_alignment_enabled_flag",
                ] {
                    any |= r.f(name)?;
                }
                if any {
                    return Err(Error::Unsupported("range extension tools"));
                }
            }
            if multilayer || ext3d || scc {
                return Err(Error::Unsupported("SPS multilayer, 3D or SCC extension"));
            }
        }
        if chroma_format_idc != 1 || bit_depth_luma > 10 || bit_depth_chroma != bit_depth_luma {
            return Err(Error::Unsupported(
                "only 4:2:0 at 8 or 10 bits (Main, Main 10)",
            ));
        }
        Ok(Sps {
            vps_id,
            id,
            max_sub_layers_minus1: max_sub as u8,
            ptl,
            chroma_format_idc,
            separate_colour_plane,
            width,
            height,
            crop,
            bit_depth_luma,
            bit_depth_chroma,
            log2_max_poc_lsb,
            max_dec_pic_buffering: dpb as u8,
            max_num_reorder: reorder as u8,
            max_latency_increase_plus1: latency,
            log2_min_cb_size: log2_min_cb_size as u8,
            log2_ctb_size: log2_ctb_size as u8,
            log2_min_tb_size: log2_min_tb_size as u8,
            log2_max_tb_size: log2_max_tb_size as u8,
            max_transform_hierarchy_depth_inter,
            max_transform_hierarchy_depth_intra,
            scaling_list_enabled,
            scaling_list,
            amp,
            sao,
            pcm,
            st_rps,
            long_term_refs_present,
            lt_ref_pics,
            temporal_mvp,
            strong_intra_smoothing,
            vui,
        })
    }

    pub fn ctb_size(&self) -> u32 {
        1 << self.log2_ctb_size
    }

    /// Width and height in CTBs.
    pub fn width_in_ctbs(&self) -> u32 {
        self.width.div_ceil(self.ctb_size())
    }

    pub fn height_in_ctbs(&self) -> u32 {
        self.height.div_ceil(self.ctb_size())
    }

    /// `SpsMaxLatencyPictures` (7-9), if limited.
    pub fn max_latency_pictures(&self) -> Option<u32> {
        (self.max_latency_increase_plus1 != 0)
            .then(|| self.max_num_reorder as u32 + self.max_latency_increase_plus1 - 1)
    }

    /// The displayed size (the conformance window applied).
    pub fn display_size(&self) -> (u32, u32) {
        (
            self.width - self.crop.0 - self.crop.1,
            self.height - self.crop.2 - self.crop.3,
        )
    }
}
