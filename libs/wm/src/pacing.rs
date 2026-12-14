//! Frame pacing for displays whose presents complete at a vertical sync
//! (`vibe_abi::display::FLAG_VSYNC`): "late latching".
//!
//! On such a display a frame rendered right after a vertical sync waits a whole period before
//! it is shown, so whatever it shows (the pointer above all) is 17 to 33 ms old on screen. The
//! host instead starts a due frame at `next vsync - budget`, where the budget is what a frame
//! has recently cost (render start to the present returning) times a safety factor, plus a
//! fixed margin. The pure arithmetic lives here, in nanoseconds of the monotonic clock, so it
//! is host-tested; the compositor feeds it presents and completions and asks it when to start.
//!
//! * **Phase**: the last flip completion seen is the anchor (completions happen in the
//!   vertical-sync interrupt, seen a little later by the host: the anchor follows the earliest
//!   observations and lets later ones pull it only slowly). From an anchor younger than
//!   [`STALE_NS`] the next syncs are extrapolated; with an older one (or none) frames start at
//!   once, as without pacing, and their completion is the new anchor.
//! * **Period**: starts at the display's reported rate and follows the completions it sees
//!   (within [`PERIOD_RANGE_PPM`] of the reported rate; an interval more than 0.5 % off, a
//!   completion the host saw late, is not followed).
//! * **Budget**: a decaying maximum of the measured cost (it jumps to a costlier frame at once
//!   and decays by 1/32 per frame), or for a frame with more damage known before it renders,
//!   that damage at a decaying maximum of the cost per pixel seen (frames of at least
//!   [`RATE_MIN_PIXELS`]), whichever is more, times [`COST_FACTOR_16`]/16, plus [`MARGIN_NS`]
//!   and a miss boost. A budget of a period or more means "start at once" (heavy frames: as without
//!   pacing). Frames the host knows to be heavy beforehand (an animation, a large damage) are
//!   started at once and left out of the budget, so the light frames after them are latched
//!   again at once; only the unforeseen costly ones raise it.
//! * **Misses**: a flip that completes more than half a period after the sync it was aimed at
//!   missed a vertical sync: the boost grows by a period / [`MISS_BOOST_DIV`] at once (up to a
//!   period) and decays by 1/32 per frame.
//! * A completion far *earlier* than any vertical sync could give means the display does not
//!   pace by vertical sync after all (its driver gave up on the interrupt): pacing turns itself
//!   off for good.

/// An anchor older than this is not extrapolated from (ns).
pub const STALE_NS: u64 = 500_000_000;
/// Fixed part of the budget (ns): the host's wake-up and the time between the present returning
/// and the interrupt that latches it.
pub const MARGIN_NS: u64 = 1_500_000;
/// Safety factor on the decaying maximum of the cost, in sixteenths.
pub const COST_FACTOR_16: u64 = 20;
/// A missed vertical sync adds `period / MISS_BOOST_DIV` to the budget.
pub const MISS_BOOST_DIV: u64 = 8;
/// How far the followed period may move from the reported one (parts per million).
pub const PERIOD_RANGE_PPM: u64 = 20_000;
/// Frames with at least this much damage teach the cost per pixel (smaller ones are mostly
/// fixed costs).
pub const RATE_MIN_PIXELS: u64 = 16_384;
/// A frame found to have less than this left before its sync, beyond its cost, waits for the
/// next sync instead (ns).
const SLACK_NS: u64 = 300_000;

/// When to start a frame that is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// Render now.
    Now,
    /// Hold it until this instant (ns), then render.
    At(u64),
}

/// What a completion told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// At the vertical sync it was aimed at.
    OnTime,
    /// One or more vertical syncs later than aimed at.
    Missed,
    /// Nothing to compare with (the phase was not known when it was presented).
    Unknown,
    /// Far earlier than a vertical sync could give: pacing is now off.
    Early,
}

/// The pacing state of one display.
#[derive(Clone, Copy, Debug)]
pub struct Pacer {
    nominal: u64,
    period: u64,
    anchor: Option<u64>,
    cost_max: u64,
    /// Decaying maximum of the cost per 1024 damaged pixels (ns).
    rate_max: u64,
    boost: u64,
    expect: Option<u64>,
    /// The frame in flight was a light one (its cost and a miss of it count for the budget).
    light: bool,
    misses: u64,
    off: bool,
}

impl Pacer {
    /// A pacer for a display refreshing at `refresh_mhz` millihertz (0: 60 Hz).
    pub fn new(refresh_mhz: u32) -> Pacer {
        let period = if refresh_mhz == 0 {
            16_666_667
        } else {
            1_000_000_000_000 / refresh_mhz as u64
        };
        Pacer {
            nominal: period,
            period,
            anchor: None,
            cost_max: 0,
            rate_max: 0,
            boost: 0,
            expect: None,
            light: true,
            misses: 0,
            off: false,
        }
    }

    /// The vertical-sync period followed (ns).
    pub fn period_ns(&self) -> u64 {
        self.period
    }

    /// How long before a vertical sync a frame with no damage known in advance starts (ns).
    pub fn budget_ns(&self) -> u64 {
        self.budget_for(0)
    }

    /// How long before a vertical sync a frame with `pixels` of damage known before it renders
    /// starts (ns).
    pub fn budget_for(&self, pixels: u64) -> u64 {
        let cost = self
            .cost_max
            .max(pixels.saturating_mul(self.rate_max) / 1024);
        cost.saturating_mul(COST_FACTOR_16) / 16 + MARGIN_NS + self.boost
    }

    /// The decaying maximum of the measured cost (ns).
    pub fn cost_ns(&self) -> u64 {
        self.cost_max
    }

    /// Missed vertical syncs counted so far.
    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// Pacing turned itself off (completions do not come at vertical syncs).
    pub fn is_off(&self) -> bool {
        self.off
    }

    /// The first vertical sync after `now`, extrapolated from a recent anchor.
    pub fn next_vsync(&self, now: u64) -> Option<u64> {
        let a = self.anchor?;
        if now < a {
            return Some(a);
        }
        if now - a >= STALE_NS {
            return None;
        }
        Some(a + ((now - a) / self.period + 1) * self.period)
    }

    /// When to start the frame that is due at `now`, with `pixels` of damage known so far.
    pub fn start(&self, now: u64, pixels: u64) -> Start {
        let b = self.budget_for(pixels);
        if self.off || b >= self.period {
            return Start::Now;
        }
        let Some(v) = self.next_vsync(now) else {
            return Start::Now;
        };
        if now < v - b {
            return Start::At(v - b);
        }
        // Past the start (a timer a little late, input just in): render if the frame can still
        // make this sync, else aim at the next one.
        let need = (b / 2).max(b.saturating_sub(MARGIN_NS + self.boost) + SLACK_NS);
        if v - now >= need {
            Start::Now
        } else {
            Start::At(v + self.period - b)
        }
    }

    /// A frame started at `start` with `pixels` of damage was presented, `present()` returning
    /// at `end` (ns). `light`: it was paced by the budget (or could have been). A heavy one (the
    /// host knew beforehand: an animation, a large damage; started at once) leaves the budget
    /// alone, so the light frames after it are latched again at once.
    pub fn presented(&mut self, start: u64, end: u64, pixels: u64, light: bool) {
        self.light = light;
        if light {
            let cost = end.saturating_sub(start);
            self.cost_max = cost.max(self.cost_max - (self.cost_max >> 5));
            self.boost -= self.boost >> 5;
            if pixels >= RATE_MIN_PIXELS {
                let rate = cost.saturating_mul(1024) / pixels;
                self.rate_max = rate.max(self.rate_max - (self.rate_max >> 5));
            }
        }
        // The sync it was started for: the first after its start (a frame started at once
        // after a completion aims at the next one). Ending past it means a later one shows it.
        self.expect = self.next_vsync(start);
    }

    /// The present in flight completed; the host saw it at `t` (ns).
    pub fn completed(&mut self, t: u64) -> Completion {
        let p = self.period;
        let outcome = match self.expect.take() {
            Some(e) if t > e + p / 2 => {
                self.misses += 1;
                if self.light {
                    self.boost = (self.boost + p / MISS_BOOST_DIV).min(p);
                }
                Completion::Missed
            }
            Some(e) if t + p / 4 < e => {
                self.off = true;
                Completion::Early
            }
            Some(_) => Completion::OnTime,
            None => Completion::Unknown,
        };
        self.anchor = Some(match self.anchor {
            Some(a) if t >= a && t - a < 2 * STALE_NS => {
                let dt = t - a;
                let n = (dt + p / 2) / p;
                match dt.checked_div(n) {
                    // Two completions within half a period: not vertical syncs; keep the phase.
                    None => a,
                    Some(sample) => {
                        // A completion seen late (the host was busy) says little about the
                        // period: only intervals within 0.5 % of it move it.
                        if sample.abs_diff(p) <= p / 200 {
                            let range = self.nominal * PERIOD_RANGE_PPM / 1_000_000;
                            let moved = if sample >= p {
                                p + (sample - p) / 16
                            } else {
                                p - (p - sample) / 16
                            };
                            self.period = moved.clamp(self.nominal - range, self.nominal + range);
                        }
                        let pred = a + n * p;
                        if t <= pred {
                            t
                        } else if t - pred < p / 4 {
                            pred + (t - pred) / 4
                        } else {
                            t
                        }
                    }
                }
            }
            _ => t,
        });
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u64 = 16_700_000; // 59.880 Hz

    fn pacer() -> Pacer {
        Pacer::new(59_880)
    }

    #[test]
    fn period_from_rate() {
        assert_eq!(Pacer::new(60_000).period_ns(), 16_666_666);
        assert_eq!(Pacer::new(0).period_ns(), 16_666_667);
        assert_eq!(pacer().period_ns(), 16_700_066);
    }

    #[test]
    fn no_phase_renders_at_once() {
        let p = pacer();
        assert_eq!(p.next_vsync(1_000_000_000), None);
        assert_eq!(p.start(1_000_000_000, 0), Start::Now);
    }

    #[test]
    fn extrapolates_from_a_recent_anchor() {
        let mut p = pacer();
        let per = p.period_ns();
        assert_eq!(p.completed(1_000_000_000), Completion::Unknown);
        assert_eq!(p.next_vsync(1_000_000_000), Some(1_000_000_000 + per));
        assert_eq!(
            p.next_vsync(1_000_000_000 + 3 * per + 5),
            Some(1_000_000_000 + 4 * per)
        );
        // A frame due early in the period waits for the sync minus the budget.
        let b = p.budget_ns();
        assert_eq!(b, MARGIN_NS);
        assert_eq!(
            p.start(1_002_000_000, 0),
            Start::At(1_000_000_000 + per - b)
        );
        // Old anchor: no extrapolation, render at once.
        assert_eq!(p.next_vsync(1_000_000_000 + STALE_NS), None);
        assert_eq!(p.start(1_000_000_000 + STALE_NS + 1, 0), Start::Now);
    }

    #[test]
    fn start_inside_the_budget() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        let per = p.period_ns();
        let v = 1_000_000_000 + per;
        let b = p.budget_ns();
        // At the start instant, and a little after it (timer slack): now.
        assert_eq!(p.start(v - b, 0), Start::Now);
        assert_eq!(p.start(v - b / 2, 0), Start::Now);
        // Too close to the sync: the next one.
        assert_eq!(p.start(v - b / 4, 0), Start::At(v + per - b));
    }

    #[test]
    fn budget_follows_the_cost() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        p.presented(1_000_000_000, 1_002_000_000, 0, true);
        assert_eq!(p.cost_ns(), 2_000_000);
        assert_eq!(p.budget_ns(), 2_500_000 + MARGIN_NS);
        // A costlier frame raises it at once; cheaper ones let it decay.
        p.presented(0, 8_000_000, 0, true);
        assert_eq!(p.cost_ns(), 8_000_000);
        p.presented(0, 1_000_000, 0, true);
        assert_eq!(p.cost_ns(), 8_000_000 - 250_000);
        for _ in 0..200 {
            p.presented(0, 1_000_000, 0, true);
        }
        assert_eq!(p.cost_ns(), 1_000_000);
    }

    #[test]
    fn heavy_frames_render_at_once() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        p.presented(0, 14_000_000, 0, true);
        assert!(p.budget_ns() >= p.period_ns());
        assert_eq!(p.start(1_001_000_000, 0), Start::Now);
    }

    #[test]
    fn steady_frames_are_on_time() {
        let mut p = pacer();
        let mut vs = 1_000_000_000u64;
        p.completed(vs + 30_000);
        for _ in 0..100 {
            let next = vs + P;
            let Start::At(s) = p.start(vs + 200_000, 0) else {
                panic!("not held")
            };
            // Aimed at the next sync (the phase seen 30..40 us late), a budget before it.
            assert!(
                s < next && (next - s).abs_diff(p.budget_ns()) < 100_000,
                "{s} {next}"
            );
            p.presented(s, s + 900_000, 0, true);
            vs = next;
            assert_eq!(p.completed(vs + 40_000), Completion::OnTime);
        }
        assert_eq!(p.misses(), 0);
        // The period followed the completions (the reported rate was right here).
        assert!(p.period_ns().abs_diff(P) < 2_000, "{}", p.period_ns());
    }

    #[test]
    fn follows_a_period_other_than_reported() {
        // Reported 60.000 Hz, really 59.880 Hz.
        let mut p = Pacer::new(60_000);
        let mut t = 1_000_000_000u64;
        p.completed(t);
        for _ in 0..200 {
            t += P;
            p.completed(t);
        }
        assert!(p.period_ns().abs_diff(P) < 1_000, "{}", p.period_ns());
        assert_eq!(p.next_vsync(t + 1), Some(t + p.period_ns()));
    }

    #[test]
    fn a_miss_widens_the_budget() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        let per = p.period_ns();
        let v = 1_000_000_000 + per;
        let b0 = p.budget_ns();
        p.presented(v - b0, v - 100_000, 0, true);
        // Completed a period late.
        assert_eq!(p.completed(v + per + 20_000), Completion::Missed);
        assert_eq!(p.misses(), 1);
        let b1 = p.budget_ns();
        assert!(b1 >= b0 + per / MISS_BOOST_DIV, "{b0} {b1}");
        // Never more than a period of boost: then frames start at once.
        for _ in 0..20 {
            let v = p.next_vsync(p.anchor.unwrap() + 1).unwrap();
            p.presented(v - 2, v - 1, 0, true);
            assert_eq!(p.completed(v + per + 10_000), Completion::Missed);
        }
        assert!(p.budget_ns() >= p.period_ns());
        assert_eq!(p.start(p.anchor.unwrap() + 1_000_000, 0), Start::Now);
    }

    #[test]
    fn a_frame_ending_past_its_sync_missed_it() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        let v = 1_000_000_000 + p.period_ns();
        let b = p.budget_ns();
        // Started for `v`, cost more than the budget: shown a period later, a miss.
        p.presented(v - b, v + 3_000_000, 0, true);
        assert_eq!(p.completed(v + p.period_ns() + 30_000), Completion::Missed);
        // The cost is in the budget at once.
        assert!(p.budget_ns() > 3_000_000 + b);
    }

    #[test]
    fn larger_damage_gets_a_larger_budget() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        // Unknown cost per pixel: the cost so far only.
        assert_eq!(p.budget_for(200_000), p.budget_ns());
        // 64K pixels cost 2 ms; small frames cost 100 us.
        p.presented(0, 2_000_000, 65_536, true);
        for _ in 0..200 {
            p.presented(0, 100_000, 2_000, true);
        }
        assert_eq!(p.cost_ns(), 100_000);
        let small = p.budget_ns();
        assert_eq!(small, 125_000 + MARGIN_NS);
        // The rate is kept (only frames large enough teach it or let it decay).
        assert!(
            p.budget_for(65_536) > small + 400_000,
            "{}",
            p.budget_for(65_536)
        );
        let v = p.next_vsync(1_000_000_001).unwrap();
        let Start::At(t) = p.start(1_000_000_001, 65_536) else {
            panic!()
        };
        assert_eq!(v - t, p.budget_for(65_536));
    }

    #[test]
    fn heavy_frames_leave_the_budget_alone() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        let per = p.period_ns();
        let b = p.budget_ns();
        // Started at once after a completion, 30 ms of work: two syncs late, counted, but the
        // budget of the light frames stays.
        p.presented(1_000_100_000, 1_030_100_000, 0, false);
        assert_eq!(
            p.completed(1_000_000_000 + 2 * per + 20_000),
            Completion::Missed
        );
        assert_eq!(p.misses(), 1);
        assert_eq!(p.budget_ns(), b);
        assert!(matches!(
            p.start(1_000_000_000 + 2 * per + 100_000, 0),
            Start::At(_)
        ));
    }

    #[test]
    fn early_completion_turns_pacing_off() {
        let mut p = pacer();
        p.completed(1_000_000_000);
        p.presented(1_001_000_000, 1_002_000_000, 0, true);
        assert_eq!(p.completed(1_002_100_000), Completion::Early);
        assert!(p.is_off());
        assert_eq!(p.start(1_003_000_000, 0), Start::Now);
    }

    #[test]
    fn late_observations_pull_the_phase_slowly() {
        let mut p = pacer();
        let per = p.period_ns();
        p.completed(1_000_000_000);
        // Seen 400 us late once: the anchor moves a quarter of that.
        p.completed(1_000_000_000 + per + 400_000);
        let a = p.anchor.unwrap();
        assert!(
            a > 1_000_000_000 + per && a <= 1_000_000_000 + per + 100_100,
            "{a}"
        );
        // Seen earlier than predicted: taken at once.
        let early = a + p.period_ns() - 50_000;
        p.completed(early);
        assert_eq!(p.anchor, Some(early));
    }
}
