//! NAL units (H.265 7.3.1): splitting byte streams and samples, the two-byte header.

use crate::Error;
use crate::bits::Reader;

/// NAL unit types (H.265 Table 7-1) this crate deals with.
pub mod kind {
    pub const TRAIL_N: u8 = 0;
    pub const TRAIL_R: u8 = 1;
    pub const TSA_N: u8 = 2;
    pub const RASL_R: u8 = 9;
    pub const RSV_VCL_N14: u8 = 14;
    pub const BLA_W_LP: u8 = 16;
    pub const BLA_W_RADL: u8 = 17;
    pub const BLA_N_LP: u8 = 18;
    pub const IDR_W_RADL: u8 = 19;
    pub const IDR_N_LP: u8 = 20;
    pub const CRA_NUT: u8 = 21;
    pub const RSV_IRAP_23: u8 = 23;
    pub const VPS: u8 = 32;
    pub const SPS: u8 = 33;
    pub const PPS: u8 = 34;
    pub const AUD: u8 = 35;
    pub const EOS: u8 = 36;
    pub const EOB: u8 = 37;
    pub const FD: u8 = 38;
    pub const PREFIX_SEI: u8 = 39;
    pub const SUFFIX_SEI: u8 = 40;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub layer_id: u8,
    pub temporal_id: u8,
}

impl Header {
    /// Reads the header (`r` at the start of the NAL unit).
    pub fn read(r: &mut Reader) -> Result<Header, Error> {
        if r.f("forbidden_zero_bit")? {
            return Err(Error::Invalid("forbidden_zero_bit set"));
        }
        let kind = r.u("nal_unit_type", 6)? as u8;
        let layer_id = r.u("nuh_layer_id", 6)? as u8;
        let tid = r.u("nuh_temporal_id_plus1", 3)? as u8;
        if tid == 0 {
            return Err(Error::Invalid("nuh_temporal_id_plus1 is 0"));
        }
        Ok(Header {
            kind,
            layer_id,
            temporal_id: tid - 1,
        })
    }

    /// A VCL NAL unit: a slice segment.
    pub fn is_vcl(&self) -> bool {
        self.kind < 32
    }

    /// IRAP: IDR, CRA or BLA (H.265 3.73).
    pub fn is_irap(&self) -> bool {
        (kind::BLA_W_LP..=kind::RSV_IRAP_23).contains(&self.kind)
    }

    pub fn is_idr(&self) -> bool {
        self.kind == kind::IDR_W_RADL || self.kind == kind::IDR_N_LP
    }

    pub fn is_bla(&self) -> bool {
        (kind::BLA_W_LP..=kind::BLA_N_LP).contains(&self.kind)
    }

    pub fn is_cra(&self) -> bool {
        self.kind == kind::CRA_NUT
    }

    /// RASL (skipped leading picture).
    pub fn is_rasl(&self) -> bool {
        self.kind == 8 || self.kind == kind::RASL_R
    }

    /// A sub-layer non-reference picture (H.265 3.132): even types below 15.
    pub fn is_sub_layer_non_ref(&self) -> bool {
        self.kind <= kind::RSV_VCL_N14 && self.kind.is_multiple_of(2)
    }
}

/// The NAL units of an Annex B byte stream: what lies between start codes (`00 00 01`,
/// with or without a leading zero byte), trailing zero bytes dropped.
pub fn annex_b(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        // Skip to the first start code.
        let start = find_start(data)?;
        data = &data[start..];
        let end = find_start_code_pos(data).unwrap_or(data.len());
        let mut unit = &data[..end];
        data = &data[end..];
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        Some(unit)
    })
}

/// Index just after the first start code.
fn find_start(data: &[u8]) -> Option<usize> {
    let p = find_start_code_pos(data)?;
    Some(p + 3)
}

/// Index of the first `00 00 01`.
fn find_start_code_pos(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|w| w == [0, 0, 1])
}

/// The NAL units of an MP4 sample (`hvcC` length size 1, 2 or 4 bytes); a length that runs
/// past the sample ends the list.
pub fn length_prefixed(mut data: &[u8], size: usize) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        if data.len() < size || !(1..=4).contains(&size) {
            return None;
        }
        let n = data[..size]
            .iter()
            .fold(0usize, |a, &b| a << 8 | b as usize);
        let unit = data.get(size..size + n)?;
        data = &data[size + n..];
        Some(unit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_splits_on_both_start_code_lengths() {
        let s = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 7, 0, 0];
        let v: alloc::vec::Vec<&[u8]> = annex_b(&s).collect();
        assert_eq!(v, [&[0x40u8, 1][..], &[0x42, 1, 7][..]]);
    }

    #[test]
    fn length_prefixed_units() {
        let s = [0, 0, 0, 2, 0x40, 1, 0, 0, 0, 1, 9];
        let v: alloc::vec::Vec<&[u8]> = length_prefixed(&s, 4).collect();
        assert_eq!(v, [&[0x40u8, 1][..], &[9][..]]);
    }

    #[test]
    fn header_fields() {
        let mut r = Reader::new(&[0x40, 0x01]);
        let h = Header::read(&mut r).unwrap();
        assert_eq!((h.kind, h.layer_id, h.temporal_id), (kind::VPS, 0, 0));
    }
}
