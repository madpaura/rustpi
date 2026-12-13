//! Short-term reference picture sets: `st_ref_pic_set()` (H.265 7.3.7, semantics 7.4.8),
//! explicit or predicted from an earlier set.

use crate::Error;
use crate::bits::Reader;

/// At most 16 pictures in a set (`sps_max_dec_pic_buffering_minus1` <= 15).
pub const MAX_PICS: usize = 16;

/// One short-term RPS: the POC deltas before the current picture (negative, closest first)
/// and after it (positive, closest first), each with "used by the current picture".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShortTermRps {
    pub num_negative: u8,
    pub num_positive: u8,
    pub delta_poc_s0: [i32; MAX_PICS],
    pub used_s0: [bool; MAX_PICS],
    pub delta_poc_s1: [i32; MAX_PICS],
    pub used_s1: [bool; MAX_PICS],
}

impl ShortTermRps {
    pub fn num_delta_pocs(&self) -> usize {
        self.num_negative as usize + self.num_positive as usize
    }

    /// Reads set number `idx` of `num_sets` (`num_sets` = `num_short_term_ref_pic_sets`; a set
    /// in a slice header has `idx == num_sets`); `sets` are the SPS's sets before it.
    pub fn read(
        r: &mut Reader,
        idx: usize,
        num_sets: usize,
        sets: &[ShortTermRps],
        max_dec_pic_buffering: u32,
    ) -> Result<ShortTermRps, Error> {
        let predict = idx != 0 && r.f("inter_ref_pic_set_prediction_flag")?;
        if predict {
            let delta_idx = if idx == num_sets {
                r.ue_max("delta_idx_minus1", idx as u32 - 1)? + 1
            } else {
                1
            };
            let sign = r.f("delta_rps_sign")?;
            let abs = r.ue_max("abs_delta_rps_minus1", 32767)? as i32 + 1;
            let delta_rps = if sign { -abs } else { abs };
            let ref_idx = idx - delta_idx as usize;
            let rf = sets
                .get(ref_idx)
                .ok_or(Error::Invalid("RPS predicted from a missing set"))?;
            let n = rf.num_delta_pocs();
            let mut used = [false; MAX_PICS + 1];
            let mut use_delta = [true; MAX_PICS + 1];
            for j in 0..=n {
                used[j] = r.f("used_by_curr_pic_flag")?;
                if !used[j] {
                    use_delta[j] = r.f("use_delta_flag")?;
                }
            }
            // (7-61), (7-62): the reference set's pictures moved by deltaRps, sorted.
            let mut s = ShortTermRps::default();
            let mut i = 0;
            for j in (0..rf.num_positive as usize).rev() {
                let d = rf.delta_poc_s1[j] + delta_rps;
                let k = rf.num_negative as usize + j;
                if d < 0 && use_delta[k] {
                    push(&mut s.delta_poc_s0, &mut s.used_s0, &mut i, d, used[k])?;
                }
            }
            if delta_rps < 0 && use_delta[n] {
                push(
                    &mut s.delta_poc_s0,
                    &mut s.used_s0,
                    &mut i,
                    delta_rps,
                    used[n],
                )?;
            }
            for j in 0..rf.num_negative as usize {
                let d = rf.delta_poc_s0[j] + delta_rps;
                if d < 0 && use_delta[j] {
                    push(&mut s.delta_poc_s0, &mut s.used_s0, &mut i, d, used[j])?;
                }
            }
            s.num_negative = i as u8;
            i = 0;
            for j in (0..rf.num_negative as usize).rev() {
                let d = rf.delta_poc_s0[j] + delta_rps;
                if d > 0 && use_delta[j] {
                    push(&mut s.delta_poc_s1, &mut s.used_s1, &mut i, d, used[j])?;
                }
            }
            if delta_rps > 0 && use_delta[n] {
                push(
                    &mut s.delta_poc_s1,
                    &mut s.used_s1,
                    &mut i,
                    delta_rps,
                    used[n],
                )?;
            }
            for j in 0..rf.num_positive as usize {
                let d = rf.delta_poc_s1[j] + delta_rps;
                let k = rf.num_negative as usize + j;
                if d > 0 && use_delta[k] {
                    push(&mut s.delta_poc_s1, &mut s.used_s1, &mut i, d, used[k])?;
                }
            }
            s.num_positive = i as u8;
            if s.num_delta_pocs() > MAX_PICS {
                return Err(Error::Invalid("RPS with too many pictures"));
            }
            Ok(s)
        } else {
            let mut s = ShortTermRps::default();
            let nn = r.ue_max("num_negative_pics", max_dec_pic_buffering.saturating_sub(1))?;
            let np = r.ue_max(
                "num_positive_pics",
                max_dec_pic_buffering.saturating_sub(1).saturating_sub(nn),
            )?;
            s.num_negative = nn as u8;
            s.num_positive = np as u8;
            let mut poc = 0i32;
            for i in 0..nn as usize {
                poc -= r.ue_max("delta_poc_s0_minus1", 32767)? as i32 + 1;
                s.delta_poc_s0[i] = poc;
                s.used_s0[i] = r.f("used_by_curr_pic_s0_flag")?;
            }
            poc = 0;
            for i in 0..np as usize {
                poc += r.ue_max("delta_poc_s1_minus1", 32767)? as i32 + 1;
                s.delta_poc_s1[i] = poc;
                s.used_s1[i] = r.f("used_by_curr_pic_s1_flag")?;
            }
            Ok(s)
        }
    }

    /// Pictures of this set the current picture uses (`NumPicTotalCurr` contribution).
    pub fn num_used(&self) -> usize {
        self.used_s0[..self.num_negative as usize]
            .iter()
            .chain(&self.used_s1[..self.num_positive as usize])
            .filter(|&&u| u)
            .count()
    }
}

fn push(
    d: &mut [i32; MAX_PICS],
    u: &mut [bool; MAX_PICS],
    i: &mut usize,
    v: i32,
    used: bool,
) -> Result<(), Error> {
    if *i >= MAX_PICS {
        return Err(Error::Invalid("RPS with too many pictures"));
    }
    d[*i] = v;
    u[*i] = used;
    *i += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicted_set_follows_7_61() {
        // Reference set: -1 (used), +2 (used). Predict with deltaRps = -1, all used:
        // -1-1 = -2, then deltaRps itself (-1), +2-1 = +1.
        let mut rf = ShortTermRps {
            num_negative: 1,
            num_positive: 1,
            ..Default::default()
        };
        rf.delta_poc_s0[0] = -1;
        rf.used_s0[0] = true;
        rf.delta_poc_s1[0] = 2;
        rf.used_s1[0] = true;
        // inter_ref_pic_set_prediction_flag=1, delta_rps_sign=1, abs_delta_rps_minus1=0 (ue "1"),
        // used_by_curr_pic_flag x3 = 1 -> bits: 1 1 1 1 1 1 then padding.
        let data = [0b1111_1100];
        let mut r = Reader::new(&data);
        let s = ShortTermRps::read(&mut r, 1, 2, &[rf], 16).unwrap();
        assert_eq!(s.num_negative, 2);
        assert_eq!(&s.delta_poc_s0[..2], &[-1, -2]);
        assert_eq!(s.num_positive, 1);
        assert_eq!(s.delta_poc_s1[0], 1);
    }
}
