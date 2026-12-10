//! An H.264 reader for exactly the syntax [`crate::synth`] writes, written from the standard and
//! not from the generator (nothing of `synth` is used here): it checks every syntax element
//! against the subset (anything else is an error naming it) and reconstructs the pictures.
//! The host tests compare its pictures with the generator's model; the simulated decoder
//! decodes with it.

use alloc::vec;
use alloc::vec::Vec;

use crate::annexb;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The RBSP ended inside a syntax element.
    Eof,
    /// A syntax element with a value outside the subset (its name, the value).
    Value(&'static str, u32),
    /// Bits left after the trailing bits, or no stop bit.
    Trailing,
    /// A slice before its parameter sets.
    NoParams,
    /// A P slice without a reference picture.
    NoReference,
    /// The forbidden bit, or a NAL type outside the subset.
    Nal(u8),
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32, ReadError> {
        let b = *self.d.get(self.pos / 8).ok_or(ReadError::Eof)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(v as u32)
    }

    fn u(&mut self, n: u32) -> Result<u32, ReadError> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Ok(v)
    }

    fn ue(&mut self) -> Result<u32, ReadError> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(ReadError::Value("exp-golomb length", zeros));
            }
        }
        Ok(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }

    fn se(&mut self) -> Result<i32, ReadError> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }

    fn expect(&mut self, n: u32, want: u32, name: &'static str) -> Result<(), ReadError> {
        let v = self.u(n)?;
        if v != want {
            return Err(ReadError::Value(name, v));
        }
        Ok(())
    }

    fn expect_ue(&mut self, want: u32, name: &'static str) -> Result<(), ReadError> {
        let v = self.ue()?;
        if v != want {
            return Err(ReadError::Value(name, v));
        }
        Ok(())
    }

    fn aligned(&self) -> bool {
        self.pos.is_multiple_of(8)
    }

    /// `rbsp_trailing_bits()` and nothing after them.
    fn trailing(&mut self) -> Result<(), ReadError> {
        if self.bit()? != 1 {
            return Err(ReadError::Trailing);
        }
        while !self.aligned() {
            if self.bit()? != 0 {
                return Err(ReadError::Trailing);
            }
        }
        if self.pos / 8 != self.d.len() {
            return Err(ReadError::Trailing);
        }
        Ok(())
    }

    /// `more_rbsp_data()`: anything but the trailing bits left.
    fn more_data(&self) -> bool {
        let Some(last) = self.d.iter().rposition(|&b| b != 0) else {
            return false;
        };
        let stop = last * 8 + 7 - self.d[last].trailing_zeros() as usize;
        self.pos < stop
    }
}

/// A sequence as the subset has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sps {
    pub mb_w: u32,
    pub mb_h: u32,
    /// Pixels.
    pub crop_right: u32,
    pub crop_bottom: u32,
    pub max_refs: u32,
    pub log2_max_frame_num: u32,
}

impl Sps {
    pub fn width(&self) -> u32 {
        self.mb_w * 16 - self.crop_right
    }
    pub fn height(&self) -> u32 {
        self.mb_h * 16 - self.crop_bottom
    }
}

/// A picture: coded-size planes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planes {
    pub w: u32,
    pub h: u32,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Planes {
    fn new(w: u32, h: u32) -> Planes {
        let n = (w * h) as usize;
        Planes {
            w,
            h,
            y: vec![0; n],
            cb: vec![0; n / 4],
            cr: vec![0; n / 4],
        }
    }
}

/// What one NAL unit was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unit {
    Sps(Sps),
    Pps,
    /// A picture (decoded into [`Reader::picture`]).
    Picture {
        idr: bool,
    },
    /// The 00 00 01 FF tail the parser appends, or zero padding: not a NAL unit of the stream.
    Filler,
}

fn parse_sps(r: &mut Bits<'_>) -> Result<Sps, ReadError> {
    r.expect(8, 66, "profile_idc")?;
    r.expect(8, 0xC0, "constraint flags")?;
    let level = r.u(8)?;
    if ![10, 11, 21, 22, 31, 32, 40].contains(&level) {
        return Err(ReadError::Value("level_idc", level));
    }
    r.expect_ue(0, "seq_parameter_set_id")?;
    let l = r.ue()?;
    if l > 12 {
        return Err(ReadError::Value("log2_max_frame_num_minus4", l));
    }
    r.expect_ue(2, "pic_order_cnt_type")?;
    let refs = r.ue()?;
    if refs != 1 {
        return Err(ReadError::Value("max_num_ref_frames", refs));
    }
    r.expect(1, 0, "gaps_in_frame_num_value_allowed_flag")?;
    let mb_w = r.ue()? + 1;
    let mb_h = r.ue()? + 1;
    if mb_w > 256 || mb_h > 256 {
        return Err(ReadError::Value(
            "picture size in macroblocks",
            mb_w.max(mb_h),
        ));
    }
    r.expect(1, 1, "frame_mbs_only_flag")?;
    r.expect(1, 1, "direct_8x8_inference_flag")?;
    let (mut right, mut bottom) = (0, 0);
    if r.u(1)? == 1 {
        r.expect_ue(0, "frame_crop_left_offset")?;
        right = r.ue()? * 2;
        r.expect_ue(0, "frame_crop_top_offset")?;
        bottom = r.ue()? * 2;
        if right >= 16 || bottom >= 16 {
            return Err(ReadError::Value("frame crop", right.max(bottom)));
        }
    }
    r.expect(1, 1, "vui_parameters_present_flag")?;
    for name in [
        "aspect_ratio_info_present_flag",
        "overscan_info_present_flag",
        "video_signal_type_present_flag",
        "chroma_loc_info_present_flag",
        "timing_info_present_flag",
        "nal_hrd_parameters_present_flag",
        "vcl_hrd_parameters_present_flag",
        "pic_struct_present_flag",
    ] {
        r.expect(1, 0, name)?;
    }
    r.expect(1, 1, "bitstream_restriction_flag")?;
    r.expect(1, 1, "motion_vectors_over_pic_boundaries_flag")?;
    r.expect_ue(0, "max_bytes_per_pic_denom")?;
    r.expect_ue(0, "max_bits_per_mb_denom")?;
    r.expect_ue(16, "log2_max_mv_length_horizontal")?;
    r.expect_ue(16, "log2_max_mv_length_vertical")?;
    r.expect_ue(0, "max_num_reorder_frames")?;
    r.expect_ue(1, "max_dec_frame_buffering")?;
    r.trailing()?;
    Ok(Sps {
        mb_w,
        mb_h,
        crop_right: right,
        crop_bottom: bottom,
        max_refs: refs,
        log2_max_frame_num: l + 4,
    })
}

fn parse_pps(r: &mut Bits<'_>) -> Result<(), ReadError> {
    r.expect_ue(0, "pic_parameter_set_id")?;
    r.expect_ue(0, "seq_parameter_set_id")?;
    r.expect(1, 0, "entropy_coding_mode_flag")?;
    r.expect(1, 0, "bottom_field_pic_order_in_frame_present_flag")?;
    r.expect_ue(0, "num_slice_groups_minus1")?;
    r.expect_ue(0, "num_ref_idx_l0_default_active_minus1")?;
    r.expect_ue(0, "num_ref_idx_l1_default_active_minus1")?;
    r.expect(1, 0, "weighted_pred_flag")?;
    r.expect(2, 0, "weighted_bipred_idc")?;
    for name in [
        "pic_init_qp_minus26",
        "pic_init_qs_minus26",
        "chroma_qp_index_offset",
    ] {
        let v = r.se()?;
        if v != 0 {
            return Err(ReadError::Value(name, v as u32));
        }
    }
    r.expect(1, 1, "deblocking_filter_control_present_flag")?;
    r.expect(1, 0, "constrained_intra_pred_flag")?;
    r.expect(1, 0, "redundant_pic_cnt_present_flag")?;
    r.trailing()
}

/// Decodes a stream NAL unit by NAL unit.
#[derive(Default)]
pub struct Reader {
    sps: Option<Sps>,
    pps: bool,
    /// The last picture: the reference of the next P picture, and what was decoded last.
    picture: Option<Planes>,
    frame_num: Option<u32>,
    last_idr_id: Option<u32>,
}

impl Reader {
    pub fn new() -> Reader {
        Reader::default()
    }

    pub fn sps(&self) -> Option<Sps> {
        self.sps
    }

    /// The last picture decoded.
    pub fn picture(&self) -> Option<&Planes> {
        self.picture.as_ref()
    }

    /// One NAL unit (header byte and escaped payload, as [`annexb::units`] gives it).
    pub fn nal(&mut self, nal: &[u8]) -> Result<Unit, ReadError> {
        let Some(&h) = nal.first() else {
            return Ok(Unit::Filler);
        };
        if h == 0xFF {
            return Ok(Unit::Filler);
        }
        if h & 0x80 != 0 {
            return Err(ReadError::Nal(h));
        }
        let rbsp = annexb::unescape(&nal[1..]);
        let mut r = Bits { d: &rbsp, pos: 0 };
        let (ref_idc, kind) = (h >> 5, h & 0x1F);
        match kind {
            7 if ref_idc == 3 => {
                let s = parse_sps(&mut r)?;
                self.sps = Some(s);
                self.pps = false;
                self.picture = None;
                Ok(Unit::Sps(s))
            }
            8 if ref_idc == 3 => {
                parse_pps(&mut r)?;
                self.pps = true;
                Ok(Unit::Pps)
            }
            5 if ref_idc == 3 => self.slice(&mut r, true),
            1 if ref_idc == 2 => self.slice(&mut r, false),
            // End of sequence, end of stream: nothing to decode.
            10 | 11 if ref_idc == 0 => Ok(Unit::Filler),
            _ => Err(ReadError::Nal(h)),
        }
    }

    fn pcm(r: &mut Bits<'_>, p: &mut Planes, mx: u32, my: u32) -> Result<(), ReadError> {
        while !r.aligned() {
            if r.bit()? != 0 {
                return Err(ReadError::Value("pcm_alignment_zero_bit", 1));
            }
        }
        let at = r.pos / 8;
        let mb = r.d.get(at..at + 384).ok_or(ReadError::Eof)?;
        r.pos += 384 * 8;
        for y in 0..16 {
            let row = ((my * 16 + y) * p.w + mx * 16) as usize;
            p.y[row..row + 16].copy_from_slice(&mb[(y * 16) as usize..(y * 16 + 16) as usize]);
        }
        for y in 0..8 {
            let row = ((my * 8 + y) * (p.w / 2) + mx * 8) as usize;
            let cb = 256 + (y * 8) as usize;
            let cr = 320 + (y * 8) as usize;
            p.cb[row..row + 8].copy_from_slice(&mb[cb..cb + 8]);
            p.cr[row..row + 8].copy_from_slice(&mb[cr..cr + 8]);
        }
        Ok(())
    }

    fn slice(&mut self, r: &mut Bits<'_>, idr: bool) -> Result<Unit, ReadError> {
        let s = self.sps.ok_or(ReadError::NoParams)?;
        if !self.pps {
            return Err(ReadError::NoParams);
        }
        r.expect_ue(0, "first_mb_in_slice")?;
        r.expect_ue(if idr { 7 } else { 5 }, "slice_type")?;
        r.expect_ue(0, "pic_parameter_set_id")?;
        let frame_num = r.u(s.log2_max_frame_num)?;
        let max = 1 << s.log2_max_frame_num;
        let want = match (idr, self.frame_num) {
            (true, _) => 0,
            (false, Some(prev)) => (prev + 1) % max,
            (false, None) => return Err(ReadError::NoReference),
        };
        if frame_num != want {
            return Err(ReadError::Value("frame_num", frame_num));
        }
        if idr {
            let id = r.ue()?;
            if self.last_idr_id == Some(id) {
                return Err(ReadError::Value(
                    "idr_pic_id (same as the previous IDR)",
                    id,
                ));
            }
            self.last_idr_id = Some(id);
        } else {
            r.expect(1, 0, "num_ref_idx_active_override_flag")?;
            r.expect(1, 0, "ref_pic_list_modification_flag_l0")?;
        }
        if idr {
            r.expect(1, 0, "no_output_of_prior_pics_flag")?;
            r.expect(1, 0, "long_term_reference_flag")?;
        } else {
            r.expect(1, 0, "adaptive_ref_pic_marking_mode_flag")?;
        }
        let qp = r.se()?;
        if qp != 0 {
            return Err(ReadError::Value("slice_qp_delta", qp as u32));
        }
        // Off, or on with zero offsets (the generator's two forms; with QP 26 and I_PCM's QP 0 the
        // filter changes nothing in these pictures: see the generator's docs).
        match r.ue()? {
            1 => {}
            0 => {
                for name in ["slice_alpha_c0_offset_div2", "slice_beta_offset_div2"] {
                    let v = r.se()?;
                    if v != 0 {
                        return Err(ReadError::Value(name, v as u32));
                    }
                }
            }
            v => return Err(ReadError::Value("disable_deblocking_filter_idc", v)),
        }
        let (w, h) = (s.mb_w * 16, s.mb_h * 16);
        // P_Skip with every vector zero: the reference copied; I_PCM replaces.
        let mut p = if idr {
            Planes::new(w, h)
        } else {
            self.picture.clone().ok_or(ReadError::NoReference)?
        };
        let total = s.mb_w * s.mb_h;
        let mut addr = 0;
        let mut written = vec![false; total as usize];
        loop {
            if !idr {
                let run = r.ue()?;
                if addr + run > total {
                    return Err(ReadError::Value("mb_skip_run", run));
                }
                addr += run;
                if run > 0 && !r.more_data() {
                    break;
                }
            }
            if addr >= total {
                return Err(ReadError::Value("macroblock past the picture", addr));
            }
            r.expect_ue(if idr { 25 } else { 30 }, "mb_type")?;
            Self::pcm(r, &mut p, addr % s.mb_w, addr / s.mb_w)?;
            written[addr as usize] = true;
            addr += 1;
            if !r.more_data() {
                break;
            }
        }
        r.trailing()?;
        if idr && written.iter().any(|w| !w) {
            return Err(ReadError::Value("IDR macroblocks coded", addr));
        }
        if addr != total {
            return Err(ReadError::Value("macroblocks in the slice", addr));
        }
        self.frame_num = Some(frame_num);
        self.picture = Some(p);
        Ok(Unit::Picture { idr })
    }
}

/// Every picture of a whole stream, in order.
pub fn decode(stream: &[u8]) -> Result<(Sps, Vec<Planes>), ReadError> {
    let mut rd = Reader::new();
    let mut out = Vec::new();
    for u in annexb::units(stream) {
        if let Unit::Picture { .. } = rd.nal(u.bytes)? {
            out.push(rd.picture().expect("decoded").clone());
        }
    }
    Ok((rd.sps.ok_or(ReadError::NoParams)?, out))
}
