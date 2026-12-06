//! AAC in MP4: the elementary stream descriptor (`esds`, ISO/IEC 14496-1 §7.2.6) and the
//! AudioSpecificConfig it carries (14496-3 §1.6.2.1): object type, sample rate, channels.

use alloc::vec::Vec;

use crate::Error;
use crate::boxes::Cursor;

/// The standard sample rates by index (`samplingFrequencyIndex`).
pub const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// MPEG-4 audio object types.
pub const AOT_AAC_MAIN: u8 = 1;
pub const AOT_AAC_LC: u8 = 2;
/// HE-AAC (spectral band replication) and HE-AAC v2 (parametric stereo).
pub const AOT_SBR: u8 = 5;
pub const AOT_PS: u8 = 29;

/// An AAC stream's setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// The object type (2: AAC-LC; 5/29 with an LC core: HE-AAC, playable as AAC-LC at half
    /// the rate).
    pub object_type: u8,
    /// The core coder's object type (HE-AAC: the one under SBR).
    pub core_object_type: u8,
    pub sample_rate: u32,
    /// The core coder's rate (HE-AAC: half the output rate).
    pub core_sample_rate: u32,
    /// Channel configuration (1 mono, 2 stereo, ... 7: 7.1; 0: in the stream).
    pub channels: u8,
    /// The AudioSpecificConfig bytes.
    pub asc: Vec<u8>,
}

/// Reads an expandable descriptor length (up to four 7-bit groups).
fn desc_len(c: &mut Cursor<'_>) -> Result<usize, Error> {
    let mut n = 0usize;
    for _ in 0..4 {
        let b = c.u8()?;
        n = n << 7 | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            return Ok(n);
        }
    }
    Err(Error::Malformed("descriptor length"))
}

impl AacConfig {
    /// From an `esds` body; `None` for an MPEG-4 audio stream that is not AAC (MP3 in MP4...).
    pub fn from_esds(esds: &[u8]) -> Result<Option<AacConfig>, Error> {
        let mut c = Cursor::new(esds, "esds");
        c.full()?;
        // ES_Descriptor.
        if c.u8()? != 0x03 {
            return Err(Error::Malformed("ES descriptor"));
        }
        let n = desc_len(&mut c)?;
        let mut es = Cursor::new(c.take(n.min(c.remaining()))?, "ES descriptor");
        es.skip(2)?;
        let flags = es.u8()?;
        if flags & 0x80 != 0 {
            es.skip(2)?;
        }
        if flags & 0x40 != 0 {
            let l = es.u8()? as usize;
            es.skip(l)?;
        }
        if flags & 0x20 != 0 {
            es.skip(2)?;
        }
        // DecoderConfigDescriptor.
        if es.u8()? != 0x04 {
            return Err(Error::Malformed("decoder config descriptor"));
        }
        let n = desc_len(&mut es)?;
        let mut dc = Cursor::new(es.take(n.min(es.remaining()))?, "decoder config");
        let object = dc.u8()?;
        // 0x40: MPEG-4 audio; 0x66..0x68: MPEG-2 AAC profiles.
        if !matches!(object, 0x40 | 0x66..=0x68) {
            return Ok(None);
        }
        dc.skip(12)?;
        if dc.u8()? != 0x05 {
            return Err(Error::Malformed("no decoder specific info"));
        }
        let n = desc_len(&mut dc)?;
        let asc = dc.take(n)?;
        Self::from_asc(asc).map(Some)
    }

    /// From an AudioSpecificConfig.
    pub fn from_asc(asc: &[u8]) -> Result<AacConfig, Error> {
        let mut r = Bits::new(asc);
        let object_type = object_type_of(&mut r)?;
        let core_rate = rate(&mut r)?;
        let channels = r.bits(4)? as u8;
        let mut sample_rate = core_rate;
        let mut core_object_type = object_type;
        if matches!(object_type, AOT_SBR | AOT_PS) {
            sample_rate = rate(&mut r)?;
            core_object_type = object_type_of(&mut r)?;
        }
        if !matches!(core_object_type, AOT_AAC_MAIN | AOT_AAC_LC | 3 | 4) && core_object_type != 0 {
            return Err(Error::Malformed("not an AAC object type"));
        }
        Ok(AacConfig {
            object_type,
            core_object_type,
            sample_rate,
            core_sample_rate: core_rate,
            channels,
            asc: asc.to_vec(),
        })
    }
}

fn object_type_of(r: &mut Bits<'_>) -> Result<u8, Error> {
    let t = r.bits(5)? as u8;
    Ok(if t == 31 { 32 + r.bits(6)? as u8 } else { t })
}

fn rate(r: &mut Bits<'_>) -> Result<u32, Error> {
    let i = r.bits(4)? as usize;
    if i == 15 {
        return r.bits(24);
    }
    SAMPLE_RATES
        .get(i)
        .copied()
        .ok_or(Error::Malformed("sample rate index"))
}

/// A most-significant-first bit reader.
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(b: &'a [u8]) -> Self {
        Bits { b, pos: 0 }
    }

    fn bits(&mut self, n: u32) -> Result<u32, Error> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self
                .b
                .get(self.pos / 8)
                .ok_or(Error::Malformed("AudioSpecificConfig"))?;
            v = v << 1 | ((byte >> (7 - self.pos % 8)) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }
}
