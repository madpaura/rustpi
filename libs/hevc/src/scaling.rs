//! Scaling lists: `scaling_list_data()` (H.265 7.3.4, semantics 7.4.5) and the default lists
//! (Tables 7-5 and 7-6). Kept as signalled: each list's coefficients in up-right diagonal
//! scan order, plus the DC values of the 16x16 and 32x32 lists.

use crate::Error;
use crate::bits::Reader;

/// Table 7-6: the default 8x8 (and larger) lists, up-right diagonal order. Intra
/// (`matrixId` 0..2) then inter (3..5).
pub const DEFAULT_INTRA: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20,
    21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
    29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];
pub const DEFAULT_INTER: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20,
    20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
    28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

/// All lists of a picture. `lists[size_id][matrix_id]`: `size_id` 0 (4x4, 16 coefficients
/// used), 1 (8x8), 2 (16x16), 3 (32x32, `matrix_id` 0 and 3 only); `dc[size_id - 2]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalingList {
    pub lists: [[[u8; 64]; 6]; 4],
    pub dc: [[u8; 6]; 2],
}

impl Default for ScalingList {
    /// The default lists (Table 7-5: flat 16 for 4x4; Table 7-6 for the rest, DC 16).
    fn default() -> Self {
        let mut s = ScalingList {
            lists: [[[16; 64]; 6]; 4],
            dc: [[16; 6]; 2],
        };
        for lists in &mut s.lists[1..] {
            for (m, l) in lists.iter_mut().enumerate() {
                *l = if m < 3 { DEFAULT_INTRA } else { DEFAULT_INTER };
            }
        }
        s
    }
}

impl ScalingList {
    /// Reads `scaling_list_data()` (4:2:0: the 32x32 lists are `matrixId` 0 and 3).
    pub fn read(r: &mut Reader) -> Result<ScalingList, Error> {
        let mut s = ScalingList::default();
        for size_id in 0..4usize {
            let step = if size_id == 3 { 3 } else { 1 };
            let mut m = 0usize;
            while m < 6 {
                if !r.f("scaling_list_pred_mode_flag")? {
                    let delta =
                        r.ue_max("scaling_list_pred_matrix_id_delta", (m / step) as u32)? as usize;
                    if delta == 0 {
                        let def = if size_id == 0 {
                            [16; 64]
                        } else if m < 3 {
                            DEFAULT_INTRA
                        } else {
                            DEFAULT_INTER
                        };
                        s.lists[size_id][m] = def;
                        if size_id >= 2 {
                            s.dc[size_id - 2][m] = 16;
                        }
                    } else {
                        let rf = m - delta * step;
                        s.lists[size_id][m] = s.lists[size_id][rf];
                        if size_id >= 2 {
                            s.dc[size_id - 2][m] = s.dc[size_id - 2][rf];
                        }
                    }
                } else {
                    let n = if size_id == 0 { 16 } else { 64 };
                    let mut next: i32 = 8;
                    if size_id > 1 {
                        let dc = r.se_range("scaling_list_dc_coef_minus8", -7, 247)?;
                        next = dc + 8;
                        s.dc[size_id - 2][m] = next as u8;
                    }
                    for c in &mut s.lists[size_id][m][..n] {
                        let d = r.se_range("scaling_list_delta_coeff", -128, 127)?;
                        next = (next + d + 256) % 256;
                        if next == 0 {
                            return Err(Error::Invalid("scaling list coefficient 0"));
                        }
                        *c = next as u8;
                    }
                }
                m += step;
            }
        }
        // 4:2:0: the 32x32 chroma lists are not signalled (7.4.5: copied from 16x16 for
        // ChromaArrayType 3 only); keep them as the luma ones for completeness.
        for m in [1, 2, 4, 5] {
            s.lists[3][m] = s.lists[2][m];
            s.dc[1][m] = s.dc[0][m];
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_default_by_prediction() {
        // Every list: scaling_list_pred_mode_flag 0, delta 0 ("1"): 2 bits each, 20 lists.
        let data = [0b0101_0101u8; 5];
        let mut r = Reader::new(&data);
        let s = ScalingList::read(&mut r).unwrap();
        assert_eq!(s, ScalingList::default());
        assert_eq!(r.position(), 40);
    }
}
