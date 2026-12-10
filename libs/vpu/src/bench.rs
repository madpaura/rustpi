//! The bench self-test's pictures (`vpu=test`): a flip every frame between the two scanout
//! buffers, each a solid colour of its own (a horizontal seam between them is a tear), with a
//! white bar that moves [`STEP`] pixels per frame (a repeated or skipped frame shows as a
//! stutter of the bar). Frame `f` is shown from buffer `f % 2`; drawing frame `f` changes only
//! the buffer's previous picture, frame `f - 2`: the old bar erased, the new one drawn.

/// Buffer 0 dark red, buffer 1 dark blue (not full brightness: the test flickers at 30 Hz).
pub const COLORS: [u32; 2] = [0xFF80_1818, 0xFF18_2880];
pub const BAR_COLOR: u32 = 0xFFFF_FFFF;
pub const BAR_WIDTH: u32 = 32;
pub const STEP: u32 = 8;
/// How long the test flips.
pub const DURATION_NS: u64 = 5_000_000_000;

/// A full-height column `x..x + w` in one colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
    pub x: u32,
    pub w: u32,
    pub color: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarTest {
    width: u32,
}

impl BarTest {
    pub const fn new(width: u32) -> BarTest {
        BarTest { width }
    }

    pub fn bar_width(&self) -> u32 {
        BAR_WIDTH.min(self.width)
    }

    /// Bar positions in one sweep from the left edge to the right.
    pub fn positions(&self) -> u32 {
        (self.width - self.bar_width()) / STEP + 1
    }

    pub fn bar_x(&self, frame: u64) -> u32 {
        (frame % self.positions() as u64) as u32 * STEP
    }

    pub const fn buffer(frame: u64) -> usize {
        (frame % 2) as usize
    }

    /// What turns buffer `frame % 2` into frame `frame`, in order: the whole screen in its
    /// colour for the first two frames (the buffer held something else), else the bar of
    /// frame `frame - 2` erased; then the bar of `frame`.
    pub fn fills(&self, frame: u64) -> [Fill; 2] {
        let color = COLORS[Self::buffer(frame)];
        let first = if frame < 2 {
            Fill {
                x: 0,
                w: self.width,
                color,
            }
        } else {
            Fill {
                x: self.bar_x(frame - 2),
                w: self.bar_width(),
                color,
            }
        };
        [
            first,
            Fill {
                x: self.bar_x(frame),
                w: self.bar_width(),
                color: BAR_COLOR,
            },
        ]
    }
}
