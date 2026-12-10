//! The firmware's command/status protocol (B.3 "The firmware protocol"): after a mailbox
//! interrupt, AV_SCRATCH_0's low byte says what the firmware wants.

/// AV_SCRATCH_0 bits 7:0.
pub const SRC_CHANGE: u8 = 1;
pub const FRAMES_READY: u8 = 2;
pub const FATAL_ERROR: u8 = 6;
pub const BAD_WIDTH: u8 = 7;
pub const BAD_HEIGHT: u8 = 8;
/// Acknowledged by writing 0, otherwise ignored (as Linux).
pub const CMD_9: u8 = 9;
/// Most pictures one FRAMES_READY may report: their status words are AV_SCRATCH_1..8 (beyond,
/// they would overlap the registers of other meanings).
pub const MAX_FRAMES: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Nothing (0).
    None,
    SrcChange,
    /// `n` pictures decoded (bits 15:8).
    FramesReady(u32),
    Fatal,
    BadWidth,
    BadHeight,
    Other(u8),
}

pub const fn command(scratch0: u32) -> Command {
    match scratch0 as u8 {
        0 => Command::None,
        SRC_CHANGE => Command::SrcChange,
        FRAMES_READY => Command::FramesReady((scratch0 >> 8) & 0xFF),
        FATAL_ERROR => Command::Fatal,
        BAD_WIDTH => Command::BadWidth,
        BAD_HEIGHT => Command::BadHeight,
        c => Command::Other(c),
    }
}

/// One decoded picture as FRAMES_READY reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Output picture index (into the ANC canvases).
    pub index: u8,
    /// 7:5: 5 top-bottom, 6 bottom-top (interlaced fields in one frame), else progressive.
    pub structure: u8,
    /// Decoded with errors (artefacts).
    pub error: bool,
    /// Low 32 bits of the stream offset of the picture's data.
    pub offset: u32,
}

/// Picture `i` of a FRAMES_READY: `status` = AV_SCRATCH_1 + 4i, `high` = AV_SCRATCH_A + 4 (i / 2).
pub const fn frame(status: u32, high: u32, i: u32) -> Frame {
    let hi = if i & 1 == 0 {
        (high & 0xFFFF) << 16
    } else {
        high & 0xFFFF_0000
    };
    Frame {
        index: (status & 0x1F) as u8,
        structure: ((status >> 5) & 7) as u8,
        error: status & 1 << 9 != 0,
        offset: hi | status >> 16,
    }
}

/// What AV_SCRATCH_7 / AV_SCRATCH_8 get to return picture `index` to the firmware.
pub const fn recycle_value(index: u8) -> u32 {
    index as u32 + 1
}
