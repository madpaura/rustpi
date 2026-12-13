//! Picture order count (H.265 8.3.1).

use crate::nal::Header;
use crate::slice::SliceHeader;

/// The state carried from picture to picture: `prevTid0Pic`'s POC, and whether the next IRAP
/// starts afresh (the first picture, or after an end of sequence).
#[derive(Clone, Copy, Debug, Default)]
pub struct PocState {
    prev_tid0_lsb: u32,
    prev_tid0_msb: i32,
    started: bool,
    after_eos: bool,
}

impl PocState {
    /// An end-of-sequence NAL unit: the next picture is handled as a fresh start.
    pub fn end_of_sequence(&mut self) {
        self.after_eos = true;
    }

    /// `NoRaslOutputFlag` for a picture with header `h`: IDR, BLA, or a CRA that starts the
    /// stream (or follows an end of sequence).
    pub fn no_rasl_output(&self, h: &Header) -> bool {
        h.is_idr() || h.is_bla() || (h.is_cra() && (!self.started || self.after_eos))
    }

    /// The POC of the picture whose first slice segment header is `sh` (with
    /// `log2_max_poc_lsb` bits of LSB), updating the state.
    pub fn picture(&mut self, sh: &SliceHeader, log2_max_poc_lsb: u8) -> i32 {
        let h = sh.nal;
        let max = 1i64 << log2_max_poc_lsb;
        let lsb = sh.poc_lsb as i64;
        let msb = if h.is_irap() && self.no_rasl_output(&h) {
            0
        } else {
            let (pl, pm) = (self.prev_tid0_lsb as i64, self.prev_tid0_msb as i64);
            if lsb < pl && pl - lsb >= max / 2 {
                pm + max
            } else if lsb > pl && lsb - pl > max / 2 {
                pm - max
            } else {
                pm
            }
        };
        let poc = (msb + lsb) as i32;
        // prevTid0Pic: TemporalId 0, not RASL, RADL or a sub-layer non-reference picture.
        let radl_rasl = (6..=9).contains(&h.kind);
        if h.temporal_id == 0 && !radl_rasl && !h.is_sub_layer_non_ref() {
            self.prev_tid0_lsb = sh.poc_lsb;
            self.prev_tid0_msb = msb as i32;
        }
        self.started = true;
        self.after_eos = false;
        poc
    }
}
