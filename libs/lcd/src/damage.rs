//! The screen areas still to send to the panel: up to [`MAX_RECTS`] rectangles. A new area
//! that overlaps or touches one already there is merged into it; when the list is full, the
//! two whose union adds the least area are merged. Every rectangle costs a window (three
//! commands, a few dozen bytes on the bus), so a few is right; sending some pixels twice or
//! unchanged is cheaper than many small windows.

use crate::Rect;

pub const MAX_RECTS: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Damage {
    rects: [Rect; MAX_RECTS],
    len: usize,
}

impl Damage {
    pub const fn new() -> Self {
        Self {
            rects: [Rect::new(0, 0, 0, 0); MAX_RECTS],
            len: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len]
    }

    /// Adds `r` (ignored when empty).
    pub fn add(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        let mut r = r;
        // Absorb everything `r` touches, again after each growth.
        let mut i = 0;
        while i < self.len {
            if self.rects[i].touches(&r) {
                r = r.union(&self.rects[i]);
                self.remove(i);
                i = 0;
            } else {
                i += 1;
            }
        }
        if self.len == MAX_RECTS {
            self.merge_cheapest(&mut r);
        }
        self.rects[self.len] = r;
        self.len += 1;
    }

    /// Takes the areas out, leaving the list empty.
    pub fn take(&mut self) -> Damage {
        core::mem::take(self)
    }

    fn remove(&mut self, i: usize) {
        self.rects.copy_within(i + 1..self.len, i);
        self.len -= 1;
    }

    /// Makes room for `r`: merges the pair (among the list and `r`) whose union grows least.
    fn merge_cheapest(&mut self, r: &mut Rect) {
        // The pixels a union adds (rectangles in the list never overlap: touching ones merged).
        let cost = |a: &Rect, b: &Rect| a.union(b).area().saturating_sub(a.area() + b.area());
        // Pairs with `r` first: merging into `r` needs no removal bookkeeping beyond one.
        let mut best: Option<(u64, usize, Option<usize>)> = None;
        for i in 0..self.len {
            let c = cost(&self.rects[i], r);
            if best.is_none_or(|(b, ..)| c < b) {
                best = Some((c, i, None));
            }
            for j in i + 1..self.len {
                let c = cost(&self.rects[i], &self.rects[j]);
                if best.is_none_or(|(b, ..)| c < b) {
                    best = Some((c, i, Some(j)));
                }
            }
        }
        match best {
            Some((_, i, None)) => {
                *r = r.union(&self.rects[i]);
                self.remove(i);
            }
            Some((_, i, Some(j))) => {
                self.rects[i] = self.rects[i].union(&self.rects[j]);
                self.remove(j);
            }
            None => {}
        }
    }
}
