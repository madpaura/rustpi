//! The decoded picture buffer: reference marking by the RPS (H.265 8.3.2), reference picture
//! lists (8.3.4) and output order by "bumping" (C.5.2.2). Pictures live in numbered slots
//! (the picture buffers of whoever decodes them); this decides which slot a picture goes
//! to, which slots it references, and when a slot's picture is output and freed.

use alloc::vec::Vec;

use crate::Error;
use crate::slice::{SliceHeader, SliceType};
use crate::sps::Sps;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Marking {
    Unused,
    ShortTerm,
    LongTerm,
}

#[derive(Clone, Copy, Debug)]
struct Pic {
    poc: i32,
    marking: Marking,
    needed_for_output: bool,
    /// Pictures decoded since this one entered while it waits for output
    /// (`PicLatencyCount`).
    latency: u32,
}

/// A reference picture of the current picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ref {
    pub slot: usize,
    pub poc: i32,
    pub long_term: bool,
}

/// What decoding a picture needs: its slot, its references and lists, the pictures to output
/// before it (in order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub slot: usize,
    pub poc: i32,
    /// Every picture still marked as a reference (the decoder's reference table); the lists
    /// below index into it.
    pub refs: Vec<Ref>,
    pub list0: Vec<u8>,
    pub list1: Vec<u8>,
    /// Slots to output before this picture is decoded, in output order (their buffers are
    /// free again once output, unless still referenced).
    pub output: Vec<usize>,
}

pub struct Dpb {
    slots: Vec<Option<Pic>>,
}

impl Dpb {
    /// A DPB of `slots` picture buffers (at least `sps_max_dec_pic_buffering` + 1: the current
    /// picture is decoded into a free one).
    pub fn new(slots: usize) -> Dpb {
        Dpb {
            slots: alloc::vec![None; slots],
        }
    }

    /// Starts picture `poc` (its first slice segment header `sh`). `no_rasl_output`: an IRAP
    /// that starts a new coded video sequence. Returns the slot to decode into and the
    /// references; the lists are for this first slice (call [`Dpb::lists`] for later ones).
    pub fn begin(
        &mut self,
        sh: &SliceHeader,
        sps: &Sps,
        poc: i32,
        no_rasl_output: bool,
    ) -> Result<Picture, Error> {
        let mut output = Vec::new();
        let irap = sh.nal.is_irap();
        if irap && no_rasl_output {
            // C.5.2.2: a new sequence: output what waits (unless told not to), drop all.
            if !sh.no_output_of_prior_pics {
                self.bump_all(&mut output);
            }
            self.slots.iter_mut().for_each(|s| *s = None);
        }
        // 8.3.2: mark by the RPS.
        let max_lsb = 1i32 << sps.log2_max_poc_lsb;
        let mut keep = alloc::vec![Marking::Unused; self.slots.len()];
        if !sh.nal.is_idr() {
            let rps = &sh.st_rps;
            let s0 = &rps.delta_poc_s0[..rps.num_negative as usize];
            let s1 = &rps.delta_poc_s1[..rps.num_positive as usize];
            for &d in s0.iter().chain(s1) {
                self.mark(
                    poc.saturating_add(d),
                    false,
                    max_lsb,
                    Marking::ShortTerm,
                    &mut keep,
                );
            }
            for lt in &sh.long_term {
                let full = lt_poc(poc, lt, max_lsb);
                self.mark(full, !lt.msb_present, max_lsb, Marking::LongTerm, &mut keep);
            }
        }
        for (s, k) in self.slots.iter_mut().zip(&keep) {
            if let Some(p) = s {
                p.marking = *k;
            }
        }
        self.free_unused();
        // C.5.2.2: bump while too many wait or the DPB is full.
        while self.must_bump(sps) {
            if !self.bump_one(&mut output) {
                break;
            }
        }
        let slot = self
            .slots
            .iter()
            .position(|s| s.is_none())
            .ok_or(Error::Invalid("the decoded picture buffer is full"))?;
        let refs: Vec<Ref> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let p = s.as_ref()?;
                (p.marking != Marking::Unused).then_some(Ref {
                    slot: i,
                    poc: p.poc,
                    long_term: p.marking == Marking::LongTerm,
                })
            })
            .collect();
        // The current picture: decoded next, output later.
        for p in self.slots.iter_mut().flatten() {
            if p.needed_for_output {
                p.latency += 1;
            }
        }
        self.slots[slot] = Some(Pic {
            poc,
            marking: Marking::ShortTerm,
            needed_for_output: sh.pic_output && !(sh.nal.is_rasl() && no_rasl_output),
            latency: 0,
        });
        let mut pic = Picture {
            slot,
            poc,
            refs,
            list0: Vec::new(),
            list1: Vec::new(),
            output,
        };
        let (l0, l1) = self.lists(&pic, sh, sps.log2_max_poc_lsb)?;
        pic.list0 = l0;
        pic.list1 = l1;
        Ok(pic)
    }

    /// The reference picture lists of slice `sh` of picture `pic` (8.3.4), as indices into
    /// `pic.refs`.
    pub fn lists(
        &self,
        pic: &Picture,
        sh: &SliceHeader,
        log2_max_poc_lsb: u8,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let poc = pic.poc;
        let max_lsb = 1i32 << log2_max_poc_lsb;
        if sh.slice_type == SliceType::I {
            return Ok((Vec::new(), Vec::new()));
        }
        let find = |want: i32, long: bool| -> Result<u8, Error> {
            pic.refs
                .iter()
                .position(|r| r.poc == want && r.long_term == long)
                .map(|i| i as u8)
                .ok_or(Error::Missing("a reference picture"))
        };
        let rps = &sh.st_rps;
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut lt = Vec::new();
        for i in 0..rps.num_negative as usize {
            if rps.used_s0[i] {
                before.push(find(poc.saturating_add(rps.delta_poc_s0[i]), false)?);
            }
        }
        for i in 0..rps.num_positive as usize {
            if rps.used_s1[i] {
                after.push(find(poc.saturating_add(rps.delta_poc_s1[i]), false)?);
            }
        }
        for l in &sh.long_term {
            if l.used_by_curr_pic {
                let full = lt_poc(poc, l, max_lsb);
                let idx = pic
                    .refs
                    .iter()
                    .position(|r| {
                        r.long_term
                            && if l.msb_present {
                                r.poc == full
                            } else {
                                r.poc & (max_lsb - 1) == full
                            }
                    })
                    .ok_or(Error::Missing("a long-term reference picture"))?;
                lt.push(idx as u8);
            }
        }
        let total = before.len() + after.len() + lt.len();
        if total == 0 {
            return Err(Error::Missing("reference pictures"));
        }
        let build = |first: &[u8], second: &[u8], n: u8, entries: Option<[u8; 16]>| {
            let len = (n as usize).max(total);
            let mut temp = Vec::with_capacity(len);
            while temp.len() < len {
                for &x in first.iter().chain(second).chain(&lt) {
                    if temp.len() < len {
                        temp.push(x);
                    }
                }
            }
            (0..n as usize)
                .map(|i| match entries {
                    Some(e) => temp[e[i] as usize],
                    None => temp[i],
                })
                .collect::<Vec<u8>>()
        };
        let l0 = build(&before, &after, sh.num_ref_idx_l0_active, sh.list_entry_l0);
        let l1 = if sh.slice_type == SliceType::B {
            build(&after, &before, sh.num_ref_idx_l1_active, sh.list_entry_l1)
        } else {
            Vec::new()
        };
        Ok((l0, l1))
    }

    /// The end of the stream: every picture still waiting, in output order.
    pub fn flush(&mut self) -> Vec<usize> {
        let mut out = Vec::new();
        self.bump_all(&mut out);
        self.slots.iter_mut().for_each(|s| *s = None);
        out
    }

    /// Frees the slots of pictures neither referenced nor waiting for output.
    fn free_unused(&mut self) {
        for s in self.slots.iter_mut() {
            if s.is_some_and(|p| p.marking == Marking::Unused && !p.needed_for_output) {
                *s = None;
            }
        }
    }

    fn mark(&self, poc: i32, lsb_only: bool, max_lsb: i32, as_: Marking, keep: &mut [Marking]) {
        for (i, s) in self.slots.iter().enumerate() {
            if let Some(p) = s {
                let hit = if lsb_only {
                    p.poc & (max_lsb - 1) == poc
                } else {
                    p.poc == poc
                };
                if hit && p.marking != Marking::Unused {
                    keep[i] = as_;
                }
            }
        }
    }

    fn must_bump(&self, sps: &Sps) -> bool {
        let waiting = self
            .slots
            .iter()
            .flatten()
            .filter(|p| p.needed_for_output)
            .count();
        let used = self.slots.iter().flatten().count();
        waiting > sps.max_num_reorder as usize
            || sps.max_latency_pictures().is_some_and(|l| {
                self.slots
                    .iter()
                    .flatten()
                    .any(|p| p.needed_for_output && p.latency >= l)
            })
            || used >= sps.max_dec_pic_buffering as usize
    }

    /// Outputs the waiting picture with the smallest POC; false if none waits.
    fn bump_one(&mut self, out: &mut Vec<usize>) -> bool {
        let Some((i, _)) = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.filter(|p| p.needed_for_output).map(|p| (i, p.poc)))
            .min_by_key(|&(_, poc)| poc)
        else {
            return false;
        };
        out.push(i);
        if let Some(p) = &mut self.slots[i] {
            p.needed_for_output = false;
        }
        self.free_unused();
        true
    }

    fn bump_all(&mut self, out: &mut Vec<usize>) {
        while self.bump_one(out) {}
    }

    /// After the current picture is decoded: bump while the reorder or latency limit says
    /// so (C.5.2.3). Returns the slots to output now.
    pub fn end(&mut self, sps: &Sps) -> Vec<usize> {
        let mut out = Vec::new();
        loop {
            let waiting = self
                .slots
                .iter()
                .flatten()
                .filter(|p| p.needed_for_output)
                .count();
            let late = sps.max_latency_pictures().is_some_and(|l| {
                self.slots
                    .iter()
                    .flatten()
                    .any(|p| p.needed_for_output && p.latency >= l)
            });
            if (waiting > sps.max_num_reorder as usize || late) && self.bump_one(&mut out) {
                continue;
            }
            break;
        }
        out
    }
}

/// A long-term reference's POC (8-5): the full POC when its MSB is signalled, else its LSB
/// bits (matched against the LSB of the pictures' POCs).
fn lt_poc(poc: i32, lt: &crate::slice::LongTerm, max_lsb: i32) -> i32 {
    if lt.msb_present {
        // In i64: a damaged stream's cycle can be large; such a POC matches no picture.
        let full = poc as i64
            - lt.delta_poc_msb_cycle as i64 * max_lsb as i64
            - (poc & (max_lsb - 1)) as i64
            + lt.poc_lsb as i64;
        full.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    } else {
        lt.poc_lsb as i32
    }
}
