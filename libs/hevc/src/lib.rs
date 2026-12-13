//! H.265 / HEVC bitstream parsing (ITU-T H.265, 08/2021): what a hardware decoder that is given
//! parsed headers needs (the Raspberry Pi 4's HEVC block is one: it decodes slice data, the
//! host parses everything above it).
//!
//! - [`nal`]: NAL units from Annex B byte streams or MP4 samples (length prefixed), their
//!   headers.
//! - [`sps`], [`pps`], [`slice`]: the parameter sets and the slice segment header, every
//!   syntax element read (VUI and HRD too, to reach what follows them), values checked
//!   against the ranges the standard allows.
//! - [`rps`]: short-term reference picture sets; [`scaling`]: scaling lists and their
//!   defaults; [`poc`] and [`dpb`]: picture order counts and the decoded picture buffer
//!   (which pictures are references, which are output, in what order).
//!
//! Main and Main 10 (4:2:0, 8 or 10 bits) are the target; range extensions, multilayer and
//! 3D extensions are refused where their syntax would change what follows.
//!
//! Pure: no allocation beyond the parameter sets and tables, no system calls. Each parser can
//! report the syntax elements it reads ([`bits::Trace`]); the tests compare that with ffmpeg's
//! `trace_headers` output for streams the host's x265 makes.

#![no_std]

extern crate alloc;

pub mod bits;
pub mod dpb;
pub mod nal;
pub mod poc;
pub mod pps;
pub mod ptl;
pub mod rps;
pub mod sand;
pub mod scaling;
pub mod slice;
pub mod sps;
pub mod vui;

/// Why a header could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The data ended inside a syntax structure.
    Truncated,
    /// A value outside the range H.265 allows (the element's name).
    OutOfRange(&'static str),
    /// Something else that cannot be (what).
    Invalid(&'static str),
    /// Valid, but not supported here (what).
    Unsupported(&'static str),
    /// A parameter set that was referred to but not seen.
    Missing(&'static str),
}
