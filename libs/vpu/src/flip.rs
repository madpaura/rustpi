//! Tear-free page flips on the adopted mode (A.8), as a state machine the driver feeds with
//! presents, vertical syncs and time.
//!
//! Clients draw into a shadow; two scanout buffers alternate on screen. A present copies its
//! damage, plus whatever the back buffer missed while the other one was shown (a buffer is two
//! frames old when it is drawn again), from the shadow into the back buffer ([`Flipper::begin`]),
//! then arms the flip ([`Flipper::arm`]). The next vertical sync writes the scanout's address
//! ([`Flipper::vsync`], the closure does the register writes) and the flip completes at the
//! sync after that, when the frame that may still have read the old buffer has ended
//! ([`Release::Following`]); with [`Release::InBlank`] it completes at once when the write was
//! seen to land in the vertical blanking. A present while a flip is in flight waits
//! (`begin` returns `None`): one flip per frame at most, the client paced by completions.
//!
//! Interrupt arriving outside the blanking (the line read at entry is in the picture): the
//! write is deferred to the next sync, at most [`MAX_SKIPS`] times (a write there would tear;
//! never writing would freeze). No interrupt at all: [`Flipper::overdue`] after [`LOST_NS`],
//! then [`Flipper::lost`] completes the flip by writing at once and every later present is
//! shown at once ([`Arm::Now`]): tearing, but a working screen.

/// Damage rectangles a buffer remembers before they are merged into their bounding box.
pub const MAX_DAMAGE: usize = 16;
/// A flip not completed this long after it was armed means the interrupt does not come.
pub const LOST_NS: u64 = 100_000_000;
/// Interrupts outside the blanking a flip waits through before it is written anyway.
pub const MAX_SKIPS: u8 = 2;
/// Flips after which the driver logs its vertical-sync statistics (once).
pub const REPORT_AFTER: u64 = 120;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    /// Whether `o` lies inside this rectangle.
    pub const fn contains(&self, o: &Rect) -> bool {
        o.x >= self.x && o.y >= self.y && o.right() <= self.right() && o.bottom() <= self.bottom()
    }

    /// The smallest rectangle holding both (an empty one is ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(
            x,
            y,
            self.right().max(o.right()) - x,
            self.bottom().max(o.bottom()) - y,
        )
    }
}

/// Damage a buffer lacks: up to [`MAX_DAMAGE`] rectangles, then their bounding box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damage {
    rects: [Rect; MAX_DAMAGE],
    n: usize,
}

impl Default for Damage {
    fn default() -> Self {
        Self::new()
    }
}

impl Damage {
    pub const fn new() -> Damage {
        Damage {
            rects: [Rect::new(0, 0, 0, 0); MAX_DAMAGE],
            n: 0,
        }
    }

    /// The whole `w x h` screen.
    pub fn full(w: u32, h: u32) -> Damage {
        let mut d = Damage::new();
        d.add(Rect::new(0, 0, w, h));
        d
    }

    pub fn add(&mut self, r: Rect) {
        if r.is_empty() || self.as_slice().iter().any(|o| o.contains(&r)) {
            return;
        }
        if self.n == MAX_DAMAGE {
            let all = self.rects.iter().fold(r, |a, b| a.union(b));
            self.rects[0] = all;
            self.n = 1;
        } else {
            self.rects[self.n] = r;
            self.n += 1;
        }
    }

    pub fn as_slice(&self) -> &[Rect] {
        &self.rects[..self.n]
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
}

/// What the OSD's canvas points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// U-Boot's framebuffer: nothing flipped yet.
    Firmware,
    /// Scanout buffer 0 or 1.
    Buf(usize),
}

/// When a written flip counts as complete (its old buffer free).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// At the vertical sync after the one that wrote it (A.8; the default).
    Following,
    /// At the one that wrote it, when it was entered in the blanking and the write was seen to
    /// end there too; else at the following one.
    InBlank,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Idle,
    /// Waiting for a vertical sync to write `buf`'s address. `since`: when it was armed (ns).
    Armed {
        buf: usize,
        seq: u64,
        since: u64,
        skips: u8,
    },
    /// Written at the last vertical sync; complete at the next.
    Latching {
        buf: usize,
        seq: u64,
        since: u64,
    },
}

/// How an armed present is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm {
    /// Enable the interrupt: the next vertical sync writes it.
    AtVsync,
    /// No working interrupt: write it now and complete the present.
    Now,
}

/// What one vertical-sync interrupt did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Vsync {
    /// The buffer whose address was written.
    pub wrote: Option<usize>,
    /// The present that completed.
    pub completed: Option<u64>,
    /// Keep the interrupt enabled (a flip is still in flight).
    pub irq_on: bool,
    /// Entered outside the blanking with a flip armed: the write waits for the next sync.
    pub skipped: bool,
    /// The flip had been armed for more than two frames.
    pub held: bool,
}

/// What giving up on the interrupt did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Lost {
    /// Write this buffer's address now.
    pub write: Option<usize>,
    /// The present that completed.
    pub completed: Option<u64>,
}

/// The flip state of one display.
#[derive(Clone, Copy, Debug)]
pub struct Flipper {
    width: u32,
    height: u32,
    shown: Shown,
    stage: Stage,
    /// Damage each buffer has not received (presented into the other one since).
    missed: [Damage; 2],
    release: Release,
    frame_ns: u64,
    degraded: bool,
}

impl Flipper {
    /// A `width x height` display showing U-Boot's buffer; both scanout buffers lack
    /// everything. `frame_ns`: one frame (for [`Vsync::held`]).
    pub fn new(width: u32, height: u32, release: Release, frame_ns: u64) -> Flipper {
        Flipper {
            width,
            height,
            shown: Shown::Firmware,
            stage: Stage::Idle,
            missed: [Damage::full(width, height), Damage::full(width, height)],
            release,
            frame_ns,
            degraded: false,
        }
    }

    pub fn shown(&self) -> Shown {
        self.shown
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn is_idle(&self) -> bool {
        self.stage == Stage::Idle
    }

    /// The interrupt was given up on: presents are shown at once.
    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// The sequence number of the flip in flight.
    pub fn pending_seq(&self) -> Option<u64> {
        match self.stage {
            Stage::Idle => None,
            Stage::Armed { seq, .. } | Stage::Latching { seq, .. } => Some(seq),
        }
    }

    /// Starts a present: the buffer to copy into and the damage it lacks besides the
    /// present's own (taken: the caller copies it). `None` while a flip is in flight (wait for
    /// it: its old buffer may still be scanned).
    pub fn begin(&mut self) -> Option<(usize, Damage)> {
        if self.stage != Stage::Idle {
            return None;
        }
        let back = match self.shown {
            Shown::Firmware => 0,
            Shown::Buf(b) => 1 - b,
        };
        Some((back, core::mem::take(&mut self.missed[back])))
    }

    /// `damage` was copied into `buf` (from [`begin`](Self::begin)): the other buffer now lacks
    /// it. Arms the flip as present `seq` at time `now` (ns).
    pub fn arm(&mut self, buf: usize, seq: u64, damage: &[Rect], now: u64) -> Arm {
        let buf = buf & 1;
        for r in damage {
            self.missed[1 - buf].add(*r);
        }
        if self.degraded {
            self.shown = Shown::Buf(buf);
            self.stage = Stage::Idle;
            return Arm::Now;
        }
        self.stage = Stage::Armed {
            buf,
            seq,
            since: now,
            skips: 0,
        };
        Arm::AtVsync
    }

    /// A vertical-sync interrupt at `now`, entered in the blanking or not. `write(buf)` writes
    /// the buffer's address to the hardware and returns whether the scan was still in the
    /// blanking afterwards.
    pub fn vsync(
        &mut self,
        now: u64,
        entry_in_blank: bool,
        write: impl FnOnce(usize) -> bool,
    ) -> Vsync {
        match self.stage {
            Stage::Idle => Vsync::default(),
            Stage::Armed {
                buf,
                seq,
                since,
                skips,
            } => {
                let held = now.saturating_sub(since) > 2 * self.frame_ns;
                if !entry_in_blank && skips < MAX_SKIPS {
                    self.stage = Stage::Armed {
                        buf,
                        seq,
                        since,
                        skips: skips + 1,
                    };
                    return Vsync {
                        irq_on: true,
                        skipped: true,
                        held,
                        ..Vsync::default()
                    };
                }
                let landed = write(buf);
                self.shown = Shown::Buf(buf);
                if self.release == Release::InBlank && entry_in_blank && landed {
                    self.stage = Stage::Idle;
                    Vsync {
                        wrote: Some(buf),
                        completed: Some(seq),
                        held,
                        ..Vsync::default()
                    }
                } else {
                    self.stage = Stage::Latching { buf, seq, since };
                    Vsync {
                        wrote: Some(buf),
                        irq_on: true,
                        held,
                        ..Vsync::default()
                    }
                }
            }
            Stage::Latching { seq, .. } => {
                self.stage = Stage::Idle;
                Vsync {
                    completed: Some(seq),
                    ..Vsync::default()
                }
            }
        }
    }

    /// The flip in flight has waited [`LOST_NS`] or more at `now`.
    pub fn overdue(&self, now: u64) -> bool {
        match self.stage {
            Stage::Idle => false,
            Stage::Armed { since, .. } | Stage::Latching { since, .. } => {
                now.saturating_sub(since) >= LOST_NS
            }
        }
    }

    /// Gives up on the interrupt: completes the flip in flight (writing it now if it was not
    /// written yet) and shows every later present at once.
    pub fn lost(&mut self) -> Lost {
        let out = match self.stage {
            Stage::Idle => Lost::default(),
            Stage::Armed { buf, seq, .. } => {
                self.shown = Shown::Buf(buf);
                Lost {
                    write: Some(buf),
                    completed: Some(seq),
                }
            }
            Stage::Latching { seq, .. } => Lost {
                write: None,
                completed: Some(seq),
            },
        };
        self.stage = Stage::Idle;
        self.degraded = true;
        out
    }

    /// Something else put `shown` on screen (the bench self-test): nothing in flight, and both
    /// buffers lack the whole screen.
    pub fn restart(&mut self, shown: Shown) {
        self.shown = shown;
        self.stage = Stage::Idle;
        self.missed = [
            Damage::full(self.width, self.height),
            Damage::full(self.width, self.height),
        ];
    }
}

/// Smallest and largest of a series of scan lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Lines {
    pub min: u32,
    pub max: u32,
    pub n: u64,
}

impl Lines {
    pub fn add(&mut self, line: u32) {
        if self.n == 0 {
            (self.min, self.max) = (line, line);
        } else {
            self.min = self.min.min(line);
            self.max = self.max.max(line);
        }
        self.n += 1;
    }
}

/// What the vertical-sync interrupts looked like, for the bench log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Stats {
    pub vsyncs: u64,
    pub flips: u64,
    /// Scan line at handler entry, and right after the scanout write.
    pub entry: Lines,
    pub after: Lines,
    /// Entered outside the blanking.
    pub late: u64,
    /// Writes deferred, flips armed for more than two frames.
    pub skipped: u64,
    pub held: u64,
    /// Time between interrupts with the interrupt enabled throughout (one frame each).
    pub intervals: u64,
    pub interval_sum_ns: u64,
    pub interval_min_ns: u64,
    pub interval_max_ns: u64,
    pub first_flip_ns: Option<u64>,
    pub last_flip_ns: u64,
    /// The previous interrupt's time, while the interrupt stayed enabled after it.
    chain: Option<u64>,
    pub reported: bool,
}

impl Stats {
    /// One interrupt at `now`: the line at entry, whether that was in the blanking, the line
    /// after a write (if one was made), and whether the interrupt stays enabled after it.
    pub fn vsync(
        &mut self,
        now: u64,
        entry_line: u32,
        entry_in_blank: bool,
        after: Option<u32>,
        keep_on: bool,
    ) {
        self.vsyncs += 1;
        self.entry.add(entry_line);
        if let Some(a) = after {
            self.after.add(a);
        }
        if !entry_in_blank {
            self.late += 1;
        }
        if let Some(prev) = self.chain {
            let d = now.saturating_sub(prev);
            if self.intervals == 0 {
                (self.interval_min_ns, self.interval_max_ns) = (d, d);
            } else {
                self.interval_min_ns = self.interval_min_ns.min(d);
                self.interval_max_ns = self.interval_max_ns.max(d);
            }
            self.intervals += 1;
            self.interval_sum_ns = self.interval_sum_ns.saturating_add(d);
        }
        self.chain = keep_on.then_some(now);
    }

    /// The interrupt was enabled anew (no interval across the time it was off).
    pub fn break_chain(&mut self) {
        self.chain = None;
    }

    /// A flip completed at `now`.
    pub fn flip(&mut self, now: u64) {
        self.flips += 1;
        self.first_flip_ns.get_or_insert(now);
        self.last_flip_ns = now;
    }

    /// Interrupts per 1000 s, from the measured intervals.
    pub fn vsync_mhz(&self) -> Option<u32> {
        (self.intervals > 0 && self.interval_sum_ns > 0).then(|| {
            (self.intervals as u128 * 1_000_000_000_000 / self.interval_sum_ns as u128) as u32
        })
    }

    /// Completed flips per 1000 s between the first and the last.
    pub fn flip_mhz(&self) -> Option<u32> {
        let first = self.first_flip_ns?;
        let span = self.last_flip_ns.saturating_sub(first);
        (self.flips >= 2 && span > 0)
            .then(|| ((self.flips - 1) as u128 * 1_000_000_000_000 / span as u128) as u32)
    }

    /// Time to log the statistics (once, after [`REPORT_AFTER`] flips).
    pub fn report_due(&self) -> bool {
        !self.reported && self.flips >= REPORT_AFTER
    }
}
