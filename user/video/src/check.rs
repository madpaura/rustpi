//! What the Amlogic S905X3 boards' H.264 decoder plays (`docs/bpi-m5-display-video.md`, "The
//! decoder on the board"): 8-bit 4:2:0 Baseline, Main and High profile streams from 257 to 1920
//! pixels wide and up to 1088 lines (the media pool holds one 1080p stream's pictures). The
//! firmware decodes nothing 256 pixels wide or less (measured; not understood yet). A refusal is
//! a sentence for the window's status line.

use alloc::format;
use alloc::string::String;

/// Widest and tallest picture played (1080p coded as 1088 lines).
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1088;
/// Pictures this wide or narrower are not decoded by the board's firmware.
pub const MIN_WIDTH_EXCLUSIVE: u32 = 256;

/// The H.264 profiles the firmware decodes (`profile_idc`): Constrained Baseline / Baseline,
/// Main, High. High is 8-bit 4:2:0 by definition; High 10, 4:2:2 and 4:4:4 are not.
pub fn profile_supported(profile: u8) -> bool {
    matches!(profile, 66 | 77 | 100)
}

/// Why the board's decoder cannot play a stream of `profile` (`avcC`'s `profile_idc`, named
/// `profile_name`) at `width` x `height`; `None` if it can.
pub fn refusal(profile: u8, profile_name: &str, width: u32, height: u32) -> Option<String> {
    if !profile_supported(profile) {
        return Some(format!(
            "This video is H.264 {profile_name}: the hardware decoder plays Baseline, Main and High (8-bit) only"
        ));
    }
    if width > MAX_WIDTH || height > MAX_HEIGHT {
        return Some(format!(
            "This video is {width}x{height}: the hardware decoder plays H.264 up to 1920x1080"
        ));
    }
    if width <= MIN_WIDTH_EXCLUSIVE {
        return Some(format!(
            "This video is {width}x{height}: the board's decoder does not decode pictures 256 pixels wide or less"
        ));
    }
    if height == 0 {
        return Some(String::from("This video has no picture size"));
    }
    None
}
