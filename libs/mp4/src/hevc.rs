//! H.265 in MP4: the decoder configuration (`hvcC`, ISO/IEC 14496-15 §8.3.3,
//! `HEVCDecoderConfigurationRecord`) of `hvc1`/`hev1` sample entries. Samples are
//! length-prefixed NAL units as for H.264 ([`crate::avc::to_annexb`] converts them).

use alloc::vec::Vec;

use crate::Error;
use crate::avc::START_CODE;
use crate::boxes::Cursor;

/// An `hvcC` record (the parameter sets it carries; SEI and other arrays are skipped).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HevcConfig {
    /// `general_profile_idc`: 1 Main, 2 Main 10, 3 Main Still Picture, 4 range extensions.
    pub profile: u8,
    pub tier: bool,
    /// `general_level_idc`: 30 times the level (93 = 3.1, 123 = 4.1, 153 = 5.1).
    pub level: u8,
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    /// Bytes of the length before each NAL unit in a sample (1, 2 or 4).
    pub nal_length_size: u8,
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    /// `hev1`: parameter sets may also come inside samples (`hvc1`: only here).
    pub in_band: bool,
    /// Coded size from the sample entry (pixels).
    pub width: u16,
    pub height: u16,
}

const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;

impl HevcConfig {
    pub fn parse(hvcc: &[u8]) -> Result<HevcConfig, Error> {
        let mut c = Cursor::new(hvcc, "hvcC");
        if c.u8()? != 1 {
            return Err(Error::Malformed("hvcC version"));
        }
        let ptl = c.u8()?;
        c.skip(4 + 6)?; // compatibility flags, constraint indicator flags
        let level = c.u8()?;
        c.skip(2 + 1)?; // min_spatial_segmentation_idc, parallelismType
        let chroma_format = c.u8()? & 3;
        let bit_depth_luma = (c.u8()? & 7) + 8;
        let bit_depth_chroma = (c.u8()? & 7) + 8;
        c.skip(2)?; // avgFrameRate
        let nal_length_size = (c.u8()? & 3) + 1;
        if nal_length_size == 3 {
            return Err(Error::Malformed("NAL length size"));
        }
        let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..c.u8()? {
            let kind = c.u8()? & 0x3f;
            for _ in 0..c.u16()? {
                let n = c.u16()? as usize;
                let nal = c.take(n)?;
                if nal.len() < 2 {
                    return Err(Error::Malformed("hvcC NAL unit"));
                }
                match kind {
                    VPS => vps.push(nal.to_vec()),
                    SPS => sps.push(nal.to_vec()),
                    PPS => pps.push(nal.to_vec()),
                    _ => {}
                }
            }
        }
        Ok(HevcConfig {
            profile: ptl & 0x1f,
            tier: ptl & 0x20 != 0,
            level,
            chroma_format,
            bit_depth_luma,
            bit_depth_chroma,
            nal_length_size,
            vps,
            sps,
            pps,
            in_band: false,
            width: 0,
            height: 0,
        })
    }

    /// The parameter sets as an Annex B stream (VPS, SPS, PPS: to send before the first frame
    /// and after a seek).
    pub fn annexb_header(&self, out: &mut Vec<u8>) {
        for p in self.vps.iter().chain(&self.sps).chain(&self.pps) {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(p);
        }
    }

    /// Appends `sample` (length-prefixed NAL units) to `out` as an Annex B stream.
    pub fn to_annexb(&self, sample: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        crate::avc::to_annexb(sample, self.nal_length_size, out)
    }

    /// A name for logs: "Main", "Main 10"...
    pub fn profile_name(&self) -> &'static str {
        match self.profile {
            1 => "Main",
            2 => "Main 10",
            3 => "Main Still Picture",
            4 => "Range extensions",
            _ => "unknown profile",
        }
    }
}
