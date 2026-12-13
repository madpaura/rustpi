//! # vibe-mp4 — reading MP4 files (ISO base media file format)
//!
//! A pure library (`no_std` + `alloc`, no syscalls, no globals), original code following
//! ISO/IEC 14496-12 (the box structure), 14496-14 (MP4, `esds`) and 14496-15 (`avcC`, `hvcC`):
//!
//! * [`open`] finds the movie box (`moov`, at the start or the end of the file) through a
//!   [`Source`] and reads it into a [`Movie`]: its tracks, each with its codec setup and its
//!   samples expanded from the sample tables (`stts`, `ctts`, `stsc`, `stsz`/`stz2`,
//!   `stco`/`co64`, `stss`) into [`Sample`]s — file offset, size, decode and presentation
//!   time, key frame — with the edit list (`elst`) applied, so presentation starts at 0.
//! * [`avc`]: H.264 setup (`avcC`: profile, level, NAL length size, SPS and PPS) and the
//!   conversion of a sample's length-prefixed NAL units to an Annex B byte stream (start codes),
//!   what hardware decoders take.
//! * [`hevc`]: H.265 setup (`hvcC` of `hvc1`/`hev1`: profile, level, chroma format, bit
//!   depths, NAL length size, VPS, SPS and PPS); samples convert like H.264's.
//! * [`aac`]: AAC setup (`esds` → AudioSpecificConfig: object type, sample rate, channels).
//!
//! Not read: fragmented files (`moof`: [`Error::Fragmented`]), encrypted tracks, more than
//! one sample description per track. Everything is bounded ([`Limits`]): a damaged or hostile
//! file gives an [`Error`], never a panic or an allocation sized by the file.

#![no_std]

extern crate alloc;

pub mod aac;
pub mod avc;
mod boxes;
pub mod hevc;
mod tables;

#[cfg(test)]
mod tests;

use alloc::vec::Vec;

pub use boxes::FourCc;

/// Why a file could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The source failed to read (I/O).
    Io,
    /// No movie box.
    NoMovie,
    /// A box or field is cut short or inconsistent.
    Malformed(&'static str),
    /// A limit of [`Limits`] was reached.
    TooLarge(&'static str),
    /// Fragmented MP4 (`moof`), not supported.
    Fragmented,
}

/// Where the bytes come from: a file, or memory.
pub trait Source {
    /// Total length in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fills `buf` from byte `offset` (all of it, or an error).
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error>;
}

impl Source for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let start = usize::try_from(offset).map_err(|_| Error::Io)?;
        let end = start.checked_add(buf.len()).ok_or(Error::Io)?;
        buf.copy_from_slice(self.get(start..end).ok_or(Error::Io)?);
        Ok(())
    }
}

/// Bounds on what a file may make the reader allocate.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The movie box, read whole.
    pub max_moov: u64,
    pub max_tracks: usize,
    /// Samples of one track (24 bytes each once expanded).
    pub max_samples: usize,
    /// Top-level boxes looked at before giving up on finding the movie box.
    pub max_top_boxes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_moov: 64 << 20,
            max_tracks: 16,
            // 24 hours at 60 frames per second.
            max_samples: 5_184_000,
            max_top_boxes: 4096,
        }
    }
}

/// A movie: its tracks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Movie {
    /// Movie time units per second.
    pub timescale: u32,
    /// In movie time units.
    pub duration: u64,
    pub tracks: Vec<Track>,
}

/// What a track carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    Avc(avc::AvcConfig),
    Hevc(hevc::HevcConfig),
    Aac(aac::AacConfig),
    /// Something else (the sample entry's type, e.g. `av01`, `Opus`, `encv`), or a track
    /// that is neither video nor sound (`text`, `tmcd`...).
    Other(FourCc),
}

/// One track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: u32,
    /// `vide`, `soun`...
    pub handler: FourCc,
    /// Media time units per second (sample times are in these).
    pub timescale: u32,
    /// In media time units.
    pub duration: u64,
    /// Video: the display size from the track header (pixels; 0 if absent), else 0.
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    /// In decode order.
    pub samples: Vec<Sample>,
}

/// One sample (a video frame, or a run of audio frames).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Byte offset in the file.
    pub offset: u64,
    pub size: u32,
    /// Decode time (media units).
    pub dts: u64,
    /// Presentation time (media units), the edit list applied: the first frame shown is at 0.
    /// Negative for samples the edit list cuts off at the start (decode them, do not show).
    pub pts: i64,
    /// A random access point (key frame).
    pub sync: bool,
}

impl Track {
    /// `ticks` (media units) in microseconds.
    pub fn to_us(&self, ticks: i64) -> i64 {
        if self.timescale == 0 {
            return 0;
        }
        (ticks as i128 * 1_000_000 / self.timescale as i128) as i64
    }

    /// The last key frame at or before presentation time `us` (the sample to start decoding
    /// from to show `us`), by index; `None` without samples.
    pub fn seek_index(&self, us: i64) -> Option<usize> {
        let mut keys = self.samples.iter().enumerate().filter(|(_, s)| s.sync);
        let first = keys.next()?.0;
        Some(
            self.samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.sync && self.to_us(s.pts) <= us)
                .map(|(i, _)| i)
                .next_back()
                .unwrap_or(first),
        )
    }
}

impl Movie {
    /// The first track of each kind this library decodes, if any.
    pub fn video(&self) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|t| matches!(t.codec, Codec::Avc(_) | Codec::Hevc(_)))
    }

    pub fn audio(&self) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|t| matches!(t.codec, Codec::Aac(_)))
    }

    /// Duration in microseconds.
    pub fn duration_us(&self) -> u64 {
        if self.timescale == 0 {
            return 0;
        }
        (self.duration as u128 * 1_000_000 / self.timescale as u128) as u64
    }
}

/// Reads the movie of `src`: walks the top-level boxes to the movie box, reads it whole and
/// parses it.
pub fn open<S: Source>(src: &mut S, limits: &Limits) -> Result<Movie, Error> {
    let len = src.len();
    let mut at = 0u64;
    for _ in 0..limits.max_top_boxes {
        if at + 8 > len {
            break;
        }
        let mut h = [0u8; 16];
        let n = (len - at).min(16) as usize;
        src.read_at(at, &mut h[..n])?;
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let kind = FourCc([h[4], h[5], h[6], h[7]]);
        let (size, header) = match size32 {
            0 => (len - at, 8),
            1 if n == 16 => (
                u64::from_be_bytes(h[8..16].try_into().unwrap_or([0; 8])),
                16,
            ),
            1 => return Err(Error::Malformed("box size")),
            s => (s, 8),
        };
        if size < header || at.checked_add(size).is_none_or(|e| e > len) {
            return Err(Error::Malformed("top-level box size"));
        }
        match &kind.0 {
            b"moov" => {
                let body = size - header;
                if body > limits.max_moov {
                    return Err(Error::TooLarge("movie box"));
                }
                let mut moov = alloc::vec![0u8; body as usize];
                src.read_at(at + header, &mut moov)?;
                return parse_moov(&moov, limits);
            }
            b"moof" => return Err(Error::Fragmented),
            _ => {}
        }
        at += size;
    }
    Err(Error::NoMovie)
}

/// Parses the body of a movie box.
pub fn parse_moov(moov: &[u8], limits: &Limits) -> Result<Movie, Error> {
    tables::movie(moov, limits)
}
