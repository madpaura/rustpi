//! Ring-mode descriptor bookkeeping (fact sheet A.7): contiguous descriptors, the last one
//! marked end-of-ring, one buffer per frame.
//!
//! The rings work on any [`DescMem`]: on the board, uncached memory the DMA reads; in the tests,
//! a vector a simulated DMA walks. Ownership is the OWN bit alone: a descriptor belongs to the
//! CPU while it reads 0. The CPU writes every other word first, then [`DescMem::barrier`], then
//! DES0 with OWN, so the DMA never sees OWN with stale words (A.14, "OWN set before the other
//! words are written").

use crate::desc::{self, OWN, Rx};

/// Descriptor memory: word `word` (0..4) of descriptor `idx`.
pub trait DescMem {
    fn read(&mut self, idx: usize, word: usize) -> u32;
    fn write(&mut self, idx: usize, word: usize, v: u32);
    /// Orders every earlier write before every later one (a store barrier on hardware).
    fn barrier(&mut self) {}
}

/// The transmit ring: `head` is the next descriptor to fill, `tail` the oldest one handed to the
/// DMA and not yet reclaimed; `used` of them are in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxRing {
    size: usize,
    head: usize,
    tail: usize,
    used: usize,
}

impl TxRing {
    /// A ring of `size` descriptors (at least 2).
    pub fn new(size: usize) -> TxRing {
        TxRing {
            size: size.max(2),
            head: 0,
            tail: 0,
            used: 0,
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Descriptors handed to the DMA and not reclaimed.
    pub fn in_flight(&self) -> usize {
        self.used
    }

    /// The descriptor the next frame goes in, if one is free.
    pub fn next(&self) -> Option<usize> {
        (self.used < self.size).then_some(self.head)
    }

    /// Writes every descriptor CPU-owned and empty, the last one marked end-of-ring.
    pub fn init(&mut self, m: &mut dyn DescMem) {
        for i in 0..self.size {
            m.write(i, 0, 0);
            let end = if i + 1 == self.size { desc::TX_TER } else { 0 };
            m.write(i, 1, end);
            m.write(i, 2, 0);
            m.write(i, 3, 0);
        }
        m.barrier();
        *self = TxRing::new(self.size);
    }

    /// Hands the frame of `len` bytes at bus address `buf` to the DMA in the next descriptor;
    /// returns that descriptor, or `None` when the ring is full.
    pub fn post(&mut self, m: &mut dyn DescMem, buf: u32, len: usize, ic: bool) -> Option<usize> {
        let i = self.next()?;
        m.write(i, 1, desc::tx_control(len, i + 1 == self.size, ic));
        m.write(i, 2, buf);
        m.write(i, 3, 0);
        m.barrier();
        m.write(i, 0, OWN);
        self.head = (i + 1) % self.size;
        self.used += 1;
        Some(i)
    }

    /// Reclaims the descriptors the DMA finished, oldest first, passing each one's index and
    /// TDES0 to `done`; returns how many.
    pub fn reclaim(&mut self, m: &mut dyn DescMem, done: &mut dyn FnMut(usize, u32)) -> usize {
        let mut n = 0;
        while self.used > 0 {
            let s = m.read(self.tail, 0);
            if s & OWN != 0 {
                break;
            }
            done(self.tail, s);
            self.tail = (self.tail + 1) % self.size;
            self.used -= 1;
            n += 1;
        }
        n
    }

    /// Index of the oldest descriptor in flight (for dumps).
    pub fn tail(&self) -> usize {
        self.tail
    }
}

/// The receive ring: every descriptor is the DMA's except the ones between [`RxRing::peek`] and
/// [`RxRing::give_back`]; `next` is where the DMA writes the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxRing {
    size: usize,
    next: usize,
    buf: usize,
}

impl RxRing {
    /// A ring of `size` descriptors (at least 2) with buffers of `buf` bytes (at most 2047).
    pub fn new(size: usize, buf: usize) -> RxRing {
        RxRing {
            size: size.max(2),
            next: 0,
            buf: buf.min(desc::MAX_BUF),
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn buf_size(&self) -> usize {
        self.buf
    }

    /// The descriptor the DMA fills next.
    pub fn next(&self) -> usize {
        self.next
    }

    /// Gives every descriptor to the DMA with buffer `addr(i)`.
    pub fn init(&mut self, m: &mut dyn DescMem, addr: &dyn Fn(usize) -> u32) {
        self.next = 0;
        for i in 0..self.size {
            m.write(i, 1, desc::rx_control(self.buf, i + 1 == self.size));
            m.write(i, 2, addr(i));
            m.write(i, 3, 0);
        }
        m.barrier();
        for i in 0..self.size {
            m.write(i, 0, OWN);
        }
    }

    /// The next descriptor, if the DMA handed it back: its index and what it holds. Call
    /// [`RxRing::give_back`] once done with its buffer.
    pub fn peek(&mut self, m: &mut dyn DescMem) -> Option<(usize, Rx)> {
        let s = m.read(self.next, 0);
        if s & OWN != 0 {
            return None;
        }
        Some((self.next, desc::rx_classify(s, self.buf)))
    }

    /// RDES0 of the descriptor [`RxRing::peek`] returned (for dumps).
    pub fn status(&self, m: &mut dyn DescMem) -> u32 {
        m.read(self.next, 0)
    }

    /// Returns the peeked descriptor (with buffer `addr`) to the DMA and moves on.
    pub fn give_back(&mut self, m: &mut dyn DescMem, addr: u32) {
        let i = self.next;
        m.write(i, 1, desc::rx_control(self.buf, i + 1 == self.size));
        m.write(i, 2, addr);
        m.barrier();
        m.write(i, 0, OWN);
        self.next = (i + 1) % self.size;
    }
}
