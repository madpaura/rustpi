//! Ring bookkeeping (4.9) as pure state machines over indices and a cycle bit.
//!
//! Both rings are one segment of `len` TRBs at a physical base address the kernel owns (a
//! segment must not cross a 64 KiB boundary, 4.9.2 / 6.5, hence at most 4096 TRBs). The kernel
//! zeroes the memory first, so every slot starts with cycle 0 and the initial cycle state is 1.
//!
//! **Producer** (command ring 4.9.3, transfer rings 4.9.2): the last slot holds a Link TRB back
//! to slot 0 with Toggle Cycle, so `len - 1` slots carry work. One of those is always left
//! empty so that "full" and "empty" differ, so at most `len - 2` TRBs are outstanding. The
//! controller's progress comes back in events (the address of the TRB that completed), which
//! the kernel converts with [`Producer::index_of`] and reports with [`Producer::retire`].
//!
//! Publication order (4.11.1, 4.9.2.2): the controller executes a TRB as soon as it sees the
//! cycle bit it expects. [`Producer::push`] therefore writes the TD's TRBs after the first (and
//! any Link TRB it crosses) with the valid cycle bit, and the first TRB last: until then the
//! controller stops at the first slot, whose stale cycle bit is the previous lap's. The kernel's
//! write function must store dwords 0..2 before dword 3 (which holds the cycle bit), and put a
//! write barrier before the final call (`publish == true`) and between it and the doorbell.
//!
//! **Consumer** (event ring 4.9.4): an entry belongs to software while its cycle bit equals the
//! consumer cycle state; after the last entry the state flips.

use super::trb::{Trb, flag, ty};

/// Size of one TRB in bytes.
pub const TRB_BYTES: u64 = 16;

/// Largest single-segment ring: 64 KiB / 16.
pub const MAX_TRBS: u16 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    /// Not enough free slots for the TD now; retry after completions retire some.
    Full,
    /// The TD can never fit (more TRBs than the ring holds) or is empty.
    TooLong,
}

/// Producer side of a command or transfer ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Producer {
    len: u16,
    enqueue: u16,
    dequeue: u16,
    cycle: bool,
}

impl Producer {
    /// A ring of `len` TRBs (3..=4096) in zeroed memory, producer cycle state 1. `None` for
    /// other sizes.
    pub fn new(len: u16) -> Option<Self> {
        if !(3..=MAX_TRBS).contains(&len) {
            return None;
        }
        Some(Producer {
            len,
            enqueue: 0,
            dequeue: 0,
            cycle: true,
        })
    }

    /// Ring size in TRBs.
    pub fn size(&self) -> u16 {
        self.len
    }

    /// Slot of the Link TRB.
    pub fn link_index(&self) -> u16 {
        self.len - 1
    }

    /// Slots that carry work.
    fn usable(&self) -> u16 {
        self.len - 1
    }

    /// The most TRBs that can be outstanding at once.
    pub fn capacity(&self) -> u16 {
        self.len - 2
    }

    /// TRBs that can be pushed now.
    pub fn free(&self) -> u16 {
        let u = self.usable();
        (self.dequeue + u - self.enqueue - 1) % u
    }

    /// No TRB is outstanding.
    pub fn is_empty(&self) -> bool {
        self.enqueue == self.dequeue
    }

    /// Next slot to be written.
    pub fn enqueue_index(&self) -> u16 {
        self.enqueue
    }

    /// Oldest slot the controller has not finished (as far as events told us).
    pub fn dequeue_index(&self) -> u16 {
        self.dequeue
    }

    /// Producer cycle state: the cycle bit of the next TRB written.
    pub fn cycle(&self) -> bool {
        self.cycle
    }

    pub fn address_of(base: u64, index: u16) -> u64 {
        base + u64::from(index) * TRB_BYTES
    }

    /// Slot of the TRB at physical address `addr` (from an event), or `None` if the address is
    /// not one of this ring's work slots (outside it, misaligned, or the Link TRB).
    pub fn index_of(&self, base: u64, addr: u64) -> Option<u16> {
        let off = addr.checked_sub(base)?;
        if off % TRB_BYTES != 0 {
            return None;
        }
        let i = off / TRB_BYTES;
        if i >= u64::from(self.usable()) {
            return None;
        }
        Some(i as u16)
    }

    /// Writes the TRBs of `td` (one TD, or a group such as a control transfer's three stages,
    /// that the controller must not start until all of it is there) starting at the enqueue
    /// slot. `write(index, trb, publish)` stores one TRB; calls come in ring order except that
    /// the first TRB of `td` is written last, with `publish == true`. Link TRBs crossed inherit
    /// the chain bit of the TRB before them (4.11.5.1). The caller's cycle bits are replaced.
    /// Returns the slot of the last TRB of `td` (the one whose completion event retires it).
    pub fn push<F: FnMut(u16, Trb, bool)>(
        &mut self,
        base: u64,
        td: &[Trb],
        mut write: F,
    ) -> Result<u16, RingError> {
        if td.is_empty() || td.len() > usize::from(self.capacity()) {
            return Err(RingError::TooLong);
        }
        if td.len() > usize::from(self.free()) {
            return Err(RingError::Full);
        }
        let first_index = self.enqueue;
        let first = td[0].with_cycle(self.cycle);
        let mut idx = self.enqueue;
        let mut cycle = self.cycle;
        let mut last = idx;
        for (k, t) in td.iter().enumerate() {
            let t = t.with_cycle(cycle);
            if k > 0 {
                write(idx, t, false);
            }
            last = idx;
            idx += 1;
            if idx == self.link_index() {
                let chain = if t.chain() { flag::CH } else { 0 };
                let link = Trb::link(base, true, 0, chain).with_cycle(cycle);
                write(idx, link, false);
                idx = 0;
                cycle = !cycle;
            }
        }
        write(first_index, first, true);
        self.enqueue = idx;
        self.cycle = cycle;
        Ok(last)
    }

    /// The controller finished the TRB at slot `index` (and so everything before it): its slot
    /// and those before become free. Returns `false` (and changes nothing) if `index` is not an
    /// outstanding slot.
    pub fn retire(&mut self, index: u16) -> bool {
        let u = self.usable();
        if index >= u {
            return false;
        }
        let outstanding = (self.enqueue + u - self.dequeue) % u;
        let pos = (index + u - self.dequeue) % u;
        if pos >= outstanding {
            return false;
        }
        self.dequeue = (index + 1) % u;
        true
    }

    /// Where to point the endpoint after a halt or stop so the controller skips everything
    /// queued (Set TR Dequeue Pointer): the enqueue slot's address and the producer cycle state.
    /// Once that command completes, call [`Self::discard_all`].
    pub fn skip_target(&self, base: u64) -> (u64, bool) {
        (Self::address_of(base, self.enqueue), self.cycle)
    }

    /// Forgets every outstanding TRB (after Set TR Dequeue Pointer to [`Self::skip_target`], or
    /// a command ring abort).
    pub fn discard_all(&mut self) {
        self.dequeue = self.enqueue;
    }

    /// Whether a TRB read back from the ring is a Link TRB (for consumers of a ring written by
    /// someone else; the producer never needs it).
    pub fn is_link(t: &Trb) -> bool {
        t.trb_type() == ty::LINK
    }
}

/// Consumer side of the event ring (one ERST segment).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventRing {
    len: u16,
    dequeue: u16,
    cycle: bool,
}

impl EventRing {
    /// A segment of `len` TRBs (16..=4096, 6.5) in zeroed memory, consumer cycle state 1.
    pub fn new(len: u16) -> Option<Self> {
        if !(16..=MAX_TRBS).contains(&len) {
            return None;
        }
        Some(EventRing {
            len,
            dequeue: 0,
            cycle: true,
        })
    }

    /// Ring size in TRBs.
    pub fn size(&self) -> u16 {
        self.len
    }

    /// Slot of the next event to look at.
    pub fn dequeue_index(&self) -> u16 {
        self.dequeue
    }

    pub fn cycle(&self) -> bool {
        self.cycle
    }

    /// Whether the TRB read at [`Self::dequeue_index`] is a new event (its cycle bit is the
    /// consumer cycle state).
    pub fn is_ready(&self, t: &Trb) -> bool {
        t.cycle() == self.cycle
    }

    /// Consumes the event at the dequeue slot.
    pub fn advance(&mut self) {
        self.dequeue += 1;
        if self.dequeue == self.len {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }
    }

    /// The ERDP value to write after a batch of events: the dequeue slot's address, segment 0,
    /// Event Handler Busy cleared.
    pub fn erdp(&self, base: u64) -> u64 {
        super::regs::erdp(base + u64::from(self.dequeue) * TRB_BYTES, 0)
    }
}
