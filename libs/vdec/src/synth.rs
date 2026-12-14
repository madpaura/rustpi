//! H.264 test streams whose decoded pictures are known exactly by construction.
//!
//! A stream is Constrained Baseline (profile 66, the lowest level that holds the picture),
//! CAVLC, one slice per picture, with three kinds of picture:
//!
//! * **IDR**: every macroblock `I_PCM`: its samples are in the stream as raw bytes, so the
//!   decoded picture is those bytes;
//! * **skip**: a P picture whose macroblocks are all `P_Skip`: with one reference frame and every
//!   motion vector zero (all predictions are zero: see below) each macroblock is a copy of the
//!   same macroblock of the previous picture;
//! * **partial**: a P picture where some macroblocks are `I_PCM` (new samples) and the rest skipped.
//!
//! Why the decoded pictures are exact: the deblocking filter changes nothing (on, the default:
//! every edge it would filter has boundary strength 0 or an average QP of at most 13, where alpha
//! is 0; or off, [`Spec::without_deblocking`]), PCM samples are reconstructed without prediction
//! or transform (8.3.5), and a `P_Skip` macroblock's motion vector is its prediction (8.4.1.1),
//! which by induction is zero everywhere: neighbours are either skipped with a zero vector
//! (reference index 0, which makes the prediction zero outright) or intra (vector zero, so the
//! median of zeros), and the prediction of a picture's first macroblock is zero since its
//! neighbours are unavailable. With zero residual, a skipped macroblock is the reference's.
//!
//! The output order is the decoding order (`pic_order_cnt_type` 2, no B pictures), and the
//! sequence's VUI says so (`max_num_reorder_frames` 0, `max_dec_frame_buffering` 1), so a
//! decoder may output each picture as soon as it is decoded.
//!
//! Sample values stay in 16..=254 (never 0: an old constraint on PCM samples, and no start code
//! emulation inside the samples). Sizes need not be multiples of 16: the coded size is rounded up
//! to whole macroblocks and the sequence's frame cropping removes the excess on the right and at
//! the bottom; widths and heights are even (4:2:0 cropping is in units of 2).

use alloc::vec;
use alloc::vec::Vec;

use crate::bits::{BitWriter, nal};
use crate::hash::Fnv;

/// `profile_idc` (Baseline) and the highest `level_idc` used (4.0: up to 8192 macroblocks,
/// 1920x1088; smaller pictures get lower levels, [`Spec::level`]).
pub const PROFILE: u8 = 66;
pub const LEVEL: u8 = 40;
/// Levels and their largest frame in macroblocks (H.264 table A-1).
pub const LEVELS: &[(u8, u32)] = &[
    (10, 99),
    (11, 396),
    (21, 792),
    (22, 1620),
    (31, 3600),
    (32, 5120),
    (40, 8192),
];
/// `log2_max_frame_num_minus4` = 0.
pub const LOG2_MAX_FRAME_NUM: u32 = 4;
/// `mb_type` of `I_PCM` in an I slice and in a P slice (table 7-11, 7-13: I types follow the five P ones).
pub const MB_I_PCM: u32 = 25;
pub const MB_I_PCM_IN_P: u32 = 30;

/// What a stream holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// Visible size in pixels (even, 2..=4096 x 2..=2304).
    pub width: u32,
    pub height: u32,
    /// Pictures in the stream.
    pub pictures: u32,
    /// An IDR picture every `gop` pictures (the first one always).
    pub gop: u32,
    /// Varies the samples.
    pub seed: u32,
    /// The deblocking filter on (`disable_deblocking_filter_idc` 0, offsets 0; the default) or off.
    /// The pictures are the same: every edge it would filter has boundary strength 0 (skipped
    /// against skipped, same reference, zero vectors) or an average QP of at most 13 (I_PCM's QP 0
    /// against the slice's 26), where alpha is 0 and nothing is filtered (8.7.2.2, table 8-16).
    pub deblock: bool,
    /// Partial pictures (I_PCM macroblocks in P slices); without, those are skip pictures.
    pub partial: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecError {
    /// Width or height odd, zero or too large.
    Size,
    /// More macroblocks than level 4.0 allows (8192).
    TooLarge,
    /// No pictures, or `gop` 0.
    Count,
}

impl Spec {
    pub const fn new(width: u32, height: u32, pictures: u32, gop: u32, seed: u32) -> Spec {
        Spec {
            width,
            height,
            pictures,
            gop,
            seed,
            deblock: true,
            partial: true,
        }
    }

    /// The same stream with skip pictures in place of the partial ones.
    pub const fn without_partial(self) -> Spec {
        Spec {
            partial: false,
            ..self
        }
    }

    /// The same stream with the deblocking filter off in every slice (on the board the decoder
    /// then leaves the bottom four lines of every macroblock row but the last undefined:
    /// `docs/bpi-m5-display-video.md`, "The decoder on the board").
    pub const fn without_deblocking(self) -> Spec {
        Spec {
            deblock: false,
            ..self
        }
    }

    pub const fn mb_w(&self) -> u32 {
        self.width.div_ceil(16)
    }

    pub const fn mb_h(&self) -> u32 {
        self.height.div_ceil(16)
    }

    pub const fn crop_right(&self) -> u32 {
        self.mb_w() * 16 - self.width
    }

    pub const fn crop_bottom(&self) -> u32 {
        self.mb_h() * 16 - self.height
    }

    pub fn check(&self) -> Result<(), SpecError> {
        let ok = |v: u32, max| v >= 2 && v <= max && v.is_multiple_of(2);
        if !ok(self.width, 4096) || !ok(self.height, 2304) {
            return Err(SpecError::Size);
        }
        if self.mb_w() * self.mb_h() > 8192 {
            return Err(SpecError::TooLarge);
        }
        if self.pictures == 0 || self.gop == 0 {
            return Err(SpecError::Count);
        }
        Ok(())
    }

    /// `level_idc`: the lowest level whose largest frame holds the picture (table A-1), so the
    /// decoded picture buffer a decoder derives from it stays small.
    pub fn level(&self) -> u8 {
        let mbs = self.mb_w() * self.mb_h();
        LEVELS
            .iter()
            .find(|&&(_, max_fs)| mbs <= max_fs)
            .map_or(LEVEL, |&(l, _)| l)
    }

    /// Kind of picture `i`.
    pub fn kind(&self, i: u32) -> Kind {
        if i.is_multiple_of(self.gop) {
            Kind::Idr
        } else if i % 3 == 2 || !self.partial {
            Kind::Skip
        } else {
            Kind::Partial
        }
    }

    /// Bytes of the whole stream (headers, every picture; no padding).
    pub fn stream_len(&self) -> usize {
        let mut g = Generator::new(*self).expect("spec");
        (0..self.pictures).map(|_| g.next_unit().len()).sum()
    }
}

/// The kinds of picture (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Idr,
    Skip,
    Partial,
}

/// Whether macroblock (`mx`, `my`) of partial picture `i` is coded (I_PCM): one in five,
/// on diagonals that move with `i`.
pub fn coded(i: u32, mx: u32, my: u32) -> bool {
    (mx + 2 * my + i).is_multiple_of(5)
}

/// Sample at (`x`, `y`) of `plane` (0 luma, 1 Cb, 2 Cr; chroma coordinates for chroma) in the
/// macroblocks picture `pic` codes: a gradient that moves with the picture plus 4 bits of noise,
/// in 16..=254.
pub fn sample(seed: u32, pic: u32, plane: u32, x: u32, y: u32) -> u8 {
    let mut h = seed
        ^ pic.wrapping_mul(0x9E37_79B1)
        ^ plane.wrapping_mul(0x85EB_CA77)
        ^ x.wrapping_mul(0xC2B2_AE3D)
        ^ y.wrapping_mul(0x27D4_EB2F);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    let base = (x * 2 + y + pic * 16 + plane * 64) % 224;
    (16 + base + (h & 15)) as u8
}

/// Writes the stream's NAL units one access unit at a time.
pub struct Generator {
    spec: Spec,
    next: u32,
    idrs: u32,
    frame_num: u32,
}

impl Generator {
    pub fn new(spec: Spec) -> Result<Generator, SpecError> {
        spec.check()?;
        Ok(Generator {
            spec,
            next: 0,
            idrs: 0,
            frame_num: 0,
        })
    }

    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    /// Index of the picture [`Self::next_unit`] writes next.
    pub fn position(&self) -> u32 {
        self.next
    }

    pub fn done(&self) -> bool {
        self.next >= self.spec.pictures
    }

    /// The sequence parameter set's RBSP (7.3.2.1.1, with VUI E.1.1).
    pub fn sps(&self) -> Vec<u8> {
        let s = &self.spec;
        let mut w = BitWriter::new();
        w.u(8, PROFILE as u32);
        // constraint_set0 and set1 (Constrained Baseline), the rest 0.
        w.u(8, 0xC0);
        w.u(8, s.level() as u32);
        w.ue(0); // seq_parameter_set_id
        w.ue(LOG2_MAX_FRAME_NUM - 4);
        w.ue(2); // pic_order_cnt_type
        w.ue(1); // max_num_ref_frames
        w.bit(false); // gaps_in_frame_num_value_allowed_flag
        w.ue(s.mb_w() - 1);
        w.ue(s.mb_h() - 1);
        w.bit(true); // frame_mbs_only_flag
        w.bit(true); // direct_8x8_inference_flag
        let crop = s.crop_right() != 0 || s.crop_bottom() != 0;
        w.bit(crop);
        if crop {
            // In units of 2 (4:2:0, frames only).
            w.ue(0);
            w.ue(s.crop_right() / 2);
            w.ue(0);
            w.ue(s.crop_bottom() / 2);
        }
        w.bit(true); // vui_parameters_present_flag
        w.bit(false); // aspect_ratio_info_present_flag
        w.bit(false); // overscan_info_present_flag
        w.bit(false); // video_signal_type_present_flag
        w.bit(false); // chroma_loc_info_present_flag
        w.bit(false); // timing_info_present_flag
        w.bit(false); // nal_hrd_parameters_present_flag
        w.bit(false); // vcl_hrd_parameters_present_flag
        w.bit(false); // pic_struct_present_flag
        w.bit(true); // bitstream_restriction_flag
        w.bit(true); // motion_vectors_over_pic_boundaries_flag
        w.ue(0); // max_bytes_per_pic_denom
        w.ue(0); // max_bits_per_mb_denom
        w.ue(16); // log2_max_mv_length_horizontal
        w.ue(16); // log2_max_mv_length_vertical
        w.ue(0); // max_num_reorder_frames
        w.ue(1); // max_dec_frame_buffering
        w.trailing();
        w.finish()
    }

    /// The picture parameter set's RBSP (7.3.2.2).
    pub fn pps(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0); // pic_parameter_set_id
        w.ue(0); // seq_parameter_set_id
        w.bit(false); // entropy_coding_mode_flag (CAVLC)
        w.bit(false); // bottom_field_pic_order_in_frame_present_flag
        w.ue(0); // num_slice_groups_minus1
        w.ue(0); // num_ref_idx_l0_default_active_minus1
        w.ue(0); // num_ref_idx_l1_default_active_minus1
        w.bit(false); // weighted_pred_flag
        w.u(2, 0); // weighted_bipred_idc
        w.se(0); // pic_init_qp_minus26
        w.se(0); // pic_init_qs_minus26
        w.se(0); // chroma_qp_index_offset
        w.bit(true); // deblocking_filter_control_present_flag
        w.bit(false); // constrained_intra_pred_flag
        w.bit(false); // redundant_pic_cnt_present_flag
        w.trailing();
        w.finish()
    }

    fn pcm(&self, w: &mut BitWriter, pic: u32, mx: u32, my: u32) {
        w.align_zero(); // pcm_alignment_zero_bit
        let seed = self.spec.seed;
        let mut mb = [0u8; 384];
        for y in 0..16 {
            for x in 0..16 {
                mb[(y * 16 + x) as usize] = sample(seed, pic, 0, mx * 16 + x, my * 16 + y);
            }
        }
        for plane in 1..3 {
            let base = 256 + (plane as usize - 1) * 64;
            for y in 0..8 {
                for x in 0..8 {
                    mb[base + (y * 8 + x) as usize] =
                        sample(seed, pic, plane, mx * 8 + x, my * 8 + y);
                }
            }
        }
        w.bytes(&mb);
    }

    /// The slice RBSP of picture `i` (7.3.3, 7.3.4).
    fn slice(&self, i: u32, kind: Kind) -> Vec<u8> {
        let s = &self.spec;
        let mut w = BitWriter::new();
        w.ue(0); // first_mb_in_slice
        w.ue(if kind == Kind::Idr { 7 } else { 5 }); // slice_type: I or P, every slice alike
        w.ue(0); // pic_parameter_set_id
        w.u(LOG2_MAX_FRAME_NUM, self.frame_num);
        if kind == Kind::Idr {
            w.ue(self.idrs % 65536); // idr_pic_id: consecutive IDR pictures differ
        } else {
            w.bit(false); // num_ref_idx_active_override_flag
            w.bit(false); // ref_pic_list_modification_flag_l0
        }
        // dec_ref_pic_marking (nal_ref_idc != 0)
        if kind == Kind::Idr {
            w.bit(false); // no_output_of_prior_pics_flag
            w.bit(false); // long_term_reference_flag
        } else {
            w.bit(false); // adaptive_ref_pic_marking_mode_flag
        }
        w.se(0); // slice_qp_delta
        if s.deblock {
            w.ue(0); // disable_deblocking_filter_idc
            w.se(0); // slice_alpha_c0_offset_div2
            w.se(0); // slice_beta_offset_div2
        } else {
            w.ue(1);
        }
        let total = s.mb_w() * s.mb_h();
        match kind {
            Kind::Idr => {
                for a in 0..total {
                    w.ue(MB_I_PCM);
                    self.pcm(&mut w, i, a % s.mb_w(), a / s.mb_w());
                }
            }
            Kind::Skip => w.ue(total), // mb_skip_run: the whole picture
            Kind::Partial => {
                let mut run = 0;
                for a in 0..total {
                    let (mx, my) = (a % s.mb_w(), a / s.mb_w());
                    if coded(i, mx, my) {
                        w.ue(run);
                        run = 0;
                        w.ue(MB_I_PCM_IN_P);
                        self.pcm(&mut w, i, mx, my);
                    } else {
                        run += 1;
                    }
                }
                // A trailing run; none after a coded last macroblock (7.3.4: no more data).
                if run > 0 {
                    w.ue(run);
                }
            }
        }
        w.trailing();
        w.finish()
    }

    /// The next access unit in Annex B form (the first one starts with the SPS and PPS).
    /// Empty when the stream is complete.
    pub fn next_unit(&mut self) -> Vec<u8> {
        if self.done() {
            return Vec::new();
        }
        let i = self.next;
        let kind = self.spec.kind(i);
        let mut out = Vec::new();
        if i == 0 {
            nal(&mut out, 0x67, &self.sps()); // nal_ref_idc 3, type 7
            nal(&mut out, 0x68, &self.pps()); // type 8
        }
        if kind == Kind::Idr {
            self.frame_num = 0;
        }
        let rbsp = self.slice(i, kind);
        // IDR: nal_ref_idc 3, type 5; P: nal_ref_idc 2 (still a reference), type 1.
        nal(&mut out, if kind == Kind::Idr { 0x65 } else { 0x41 }, &rbsp);
        if kind == Kind::Idr {
            self.idrs += 1;
        }
        // Every picture is a reference picture: frame_num counts them (7.4.3).
        self.frame_num = (self.frame_num + 1) % (1 << LOG2_MAX_FRAME_NUM);
        self.next += 1;
        out
    }
}

/// The whole stream at once.
pub fn stream(spec: Spec) -> Result<Vec<u8>, SpecError> {
    let mut g = Generator::new(spec)?;
    let mut out = Vec::new();
    while !g.done() {
        out.extend_from_slice(&g.next_unit());
    }
    Ok(out)
}

/// The end-of-stream stream: a complete 16x16 sequence of one IDR picture (one I_PCM
/// macroblock), 417 bytes. H.264 on this decoder has no drain command; a following sequence
/// makes it finish and output what it holds (B.3 "End of stream"). It is ours, made here, not a
/// copy of anyone's.
pub fn eos_stream() -> Vec<u8> {
    stream(Spec::new(16, 16, 1, 1, 0x0E05)).expect("fixed spec")
}

/// The decoded picture a stream's picture must be, kept up to date picture by picture:
/// coded-size planes (whole macroblocks), the visible area cropped from them.
pub struct Model {
    spec: Spec,
    next: u32,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Model {
    pub fn new(spec: Spec) -> Result<Model, SpecError> {
        spec.check()?;
        let n = (spec.mb_w() * spec.mb_h() * 256) as usize;
        Ok(Model {
            spec,
            next: 0,
            y: vec![0; n],
            cb: vec![0; n / 4],
            cr: vec![0; n / 4],
        })
    }

    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    /// Index of the picture the planes hold (`None` before the first [`Self::advance`]).
    pub fn current(&self) -> Option<u32> {
        self.next.checked_sub(1)
    }

    fn mb(&mut self, pic: u32, mx: u32, my: u32) {
        let s = self.spec;
        let cw = s.mb_w() * 16;
        for y in 0..16 {
            for x in 0..16 {
                let (px, py) = (mx * 16 + x, my * 16 + y);
                self.y[(py * cw + px) as usize] = sample(s.seed, pic, 0, px, py);
            }
        }
        for y in 0..8 {
            for x in 0..8 {
                let (px, py) = (mx * 8 + x, my * 8 + y);
                let at = (py * cw / 2 + px) as usize;
                self.cb[at] = sample(s.seed, pic, 1, px, py);
                self.cr[at] = sample(s.seed, pic, 2, px, py);
            }
        }
    }

    /// Moves to the next picture. `false` past the end.
    pub fn advance(&mut self) -> bool {
        if self.next >= self.spec.pictures {
            return false;
        }
        let i = self.next;
        let s = self.spec;
        match s.kind(i) {
            Kind::Idr => {
                for my in 0..s.mb_h() {
                    for mx in 0..s.mb_w() {
                        self.mb(i, mx, my);
                    }
                }
            }
            Kind::Skip => {}
            Kind::Partial => {
                for my in 0..s.mb_h() {
                    for mx in 0..s.mb_w() {
                        if coded(i, mx, my) {
                            self.mb(i, mx, my);
                        }
                    }
                }
            }
        }
        self.next += 1;
        true
    }

    /// Luma sample (`x`, `y`) of the coded picture.
    pub fn luma(&self, x: u32, y: u32) -> u8 {
        self.y[(y * self.spec.mb_w() * 16 + x) as usize]
    }

    /// Chroma pair (Cb, Cr) at chroma (`x`, `y`).
    pub fn chroma(&self, x: u32, y: u32) -> (u8, u8) {
        let at = (y * self.spec.mb_w() * 8 + x) as usize;
        (self.cb[at], self.cr[at])
    }

    /// Row `y` of the visible luma.
    pub fn luma_row(&self, y: u32) -> &[u8] {
        let cw = (self.spec.mb_w() * 16) as usize;
        let at = y as usize * cw;
        &self.y[at..at + self.spec.width as usize]
    }

    /// Row `y` of the visible chroma, interleaved as NV12 (Cb, Cr, Cb, Cr...), into `out`
    /// (at least [`nv12_chroma_bytes`] long); returns the bytes written.
    pub fn chroma_row(&self, y: u32, out: &mut [u8]) -> usize {
        let n = nv12_chroma_bytes(self.spec.width);
        for (k, pair) in out[..n].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let (cb, cr) = self.chroma(k as u32, y);
            pair[0] = cb;
            pair[1] = cr;
        }
        n
    }

    /// The hash of the visible picture ([`crate::hash`]'s order).
    pub fn hash(&self) -> u64 {
        let mut h = Fnv::new();
        for y in 0..self.spec.height {
            h.write(self.luma_row(y));
        }
        let mut row = vec![0u8; nv12_chroma_bytes(self.spec.width)];
        for y in 0..self.spec.height.div_ceil(2) {
            let n = self.chroma_row(y, &mut row);
            h.write(&row[..n]);
        }
        h.finish()
    }
}

/// Bytes of one visible NV12 chroma row for a picture `width` pixels wide.
pub const fn nv12_chroma_bytes(width: u32) -> usize {
    (width.div_ceil(2) * 2) as usize
}
