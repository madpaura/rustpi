//! Who holds each output picture. After SRC_CHANGE is answered every picture is the
//! firmware's; FRAMES_READY hands one to the host (ready, in output order), the client takes it,
//! gives it back, and it waits to be recycled through AV_SCRATCH_7/8 until one of them is free.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::protocol::Frame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    Firmware,
    /// Decoded, not taken yet.
    Ready,
    Client,
    /// Given back, not yet returned to the firmware.
    Recycle,
}

/// A decoded picture waiting to be taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub frame: Frame,
    pub timestamp: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookError {
    /// The firmware reported a picture index it does not hold.
    NotFirmwares(u8, Option<Owner>),
    /// The client released a picture it does not hold.
    NotClients(u8),
}

#[derive(Default)]
pub struct Book {
    owners: Vec<Owner>,
    ready: VecDeque<Ready>,
    recycle: VecDeque<u8>,
}

impl Book {
    pub fn new() -> Book {
        Book::default()
    }

    /// `n` pictures, all the firmware's. Pictures already out (ready, the client's, waiting to
    /// be recycled) keep their state when the count stays the same (a resume).
    pub fn configure(&mut self, n: usize) {
        if self.owners.len() != n {
            self.owners.clear();
            self.owners.resize(n, Owner::Firmware);
            self.ready.clear();
            self.recycle.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.owners.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    pub fn owner(&self, index: u8) -> Option<Owner> {
        self.owners.get(index as usize).copied()
    }

    /// The firmware reports `frame` decoded.
    pub fn decoded(&mut self, frame: Frame, timestamp: Option<u64>) -> Result<(), BookError> {
        let o = self.owners.get_mut(frame.index as usize);
        match o {
            Some(o @ Owner::Firmware) => {
                *o = Owner::Ready;
                self.ready.push_back(Ready { frame, timestamp });
                Ok(())
            }
            o => Err(BookError::NotFirmwares(frame.index, o.map(|o| *o))),
        }
    }

    pub fn ready(&self) -> usize {
        self.ready.len()
    }

    /// The next picture in output order, now the client's.
    pub fn take(&mut self) -> Option<Ready> {
        let r = self.ready.pop_front()?;
        self.owners[r.frame.index as usize] = Owner::Client;
        Some(r)
    }

    pub fn release(&mut self, index: u8) -> Result<(), BookError> {
        match self.owners.get_mut(index as usize) {
            Some(o @ Owner::Client) => {
                *o = Owner::Recycle;
                self.recycle.push_back(index);
                Ok(())
            }
            _ => Err(BookError::NotClients(index)),
        }
    }

    /// The next picture to return to the firmware.
    pub fn to_recycle(&self) -> Option<u8> {
        self.recycle.front().copied()
    }

    /// [`Self::to_recycle`]'s picture was written to AV_SCRATCH_7/8.
    pub fn recycled(&mut self) {
        if let Some(i) = self.recycle.pop_front() {
            self.owners[i as usize] = Owner::Firmware;
        }
    }

    /// Pictures in each state: firmware, ready, client, waiting to be recycled.
    pub fn counts(&self) -> [usize; 4] {
        let mut c = [0; 4];
        for o in &self.owners {
            c[*o as usize] += 1;
        }
        c
    }
}
