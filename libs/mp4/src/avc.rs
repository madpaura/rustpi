//! H.264 in MP4: the decoder configuration (`avcC`, ISO/IEC 14496-15 §5.3.3) and the conversion
//! of samples (NAL units each preceded by its length) to an Annex B byte stream (each preceded
//! by a start code), the form hardware decoders take.

use alloc::vec::Vec;

use crate::Error;
use crate::boxes::Cursor;

/// `00 00 00 01`.
pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// An `avcC` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvcConfig {
    pub profile: u8,
    pub compatibility: u8,
    pub level: u8,
    /// Bytes of the length before each NAL unit in a sample (1, 2 or 4).
    pub nal_length_size: u8,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    /// Coded size from the sample entry (pixels).
    pub width: u16,
    pub height: u16,
}

impl AvcConfig {
    pub fn parse(avcc: &[u8]) -> Result<AvcConfig, Error> {
        let mut c = Cursor::new(avcc, "avcC");
        if c.u8()? != 1 {
            return Err(Error::Malformed("avcC version"));
        }
        let profile = c.u8()?;
        let compatibility = c.u8()?;
        let level = c.u8()?;
        let nal_length_size = (c.u8()? & 3) + 1;
        if nal_length_size == 3 {
            return Err(Error::Malformed("NAL length size"));
        }
        let mut sps = Vec::new();
        for _ in 0..(c.u8()? & 0x1f) {
            let n = c.u16()? as usize;
            sps.push(c.take(n)?.to_vec());
        }
        let mut pps = Vec::new();
        for _ in 0..c.u8()? {
            let n = c.u16()? as usize;
            pps.push(c.take(n)?.to_vec());
        }
        if sps.is_empty() || pps.is_empty() {
            return Err(Error::Malformed("avcC without SPS or PPS"));
        }
        Ok(AvcConfig {
            profile,
            compatibility,
            level,
            nal_length_size,
            sps,
            pps,
            width: 0,
            height: 0,
        })
    }

    /// The parameter sets as an Annex B stream (to send before the first frame and after a
    /// seek).
    pub fn annexb_header(&self, out: &mut Vec<u8>) {
        for p in self.sps.iter().chain(self.pps.iter()) {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(p);
        }
    }

    /// Appends `sample` (length-prefixed NAL units) to `out` as an Annex B stream.
    pub fn to_annexb(&self, sample: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        to_annexb(sample, self.nal_length_size, out)
    }

    /// A name for logs: "High 4.1", "Main 3.0"...
    pub fn profile_name(&self) -> &'static str {
        match self.profile {
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4",
            _ => "unknown profile",
        }
    }
}

/// Converts length-prefixed NAL units (`len_size` bytes of big-endian length each) to start
/// codes, appending to `out`.
pub fn to_annexb(sample: &[u8], len_size: u8, out: &mut Vec<u8>) -> Result<(), Error> {
    let n = len_size as usize;
    if !matches!(n, 1 | 2 | 4) {
        return Err(Error::Malformed("NAL length size"));
    }
    let mut at = 0usize;
    while at < sample.len() {
        let l = sample
            .get(at..at + n)
            .ok_or(Error::Malformed("NAL length"))?
            .iter()
            .fold(0usize, |a, &b| a << 8 | b as usize);
        at += n;
        let nal = sample
            .get(at..at.checked_add(l).ok_or(Error::Malformed("NAL length"))?)
            .ok_or(Error::Malformed("NAL unit runs past the sample"))?;
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(nal);
        at += l;
    }
    Ok(())
}
