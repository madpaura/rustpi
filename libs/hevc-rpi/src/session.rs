// SPDX-License-Identifier: GPL-2.0-or-later (see COPYING.md)

//! A decoding session: NAL units in (Annex B units or MP4 samples' units, without start codes),
//! one [`PictureJob`] out per picture, in decoding order. Parameter sets, POC, the decoded
//! picture buffer and the command lists are handled here; the caller owns the picture buffers
//! (one per DPB slot), puts each job's bitstream in a buffer, runs `HEVC_DECODE`, and shows
//! the slots the jobs say to output, in that order.

use alloc::vec::Vec;

use vibe_hevc::dpb::Dpb;
use vibe_hevc::nal::{Header, kind};
use vibe_hevc::poc::PocState;
use vibe_hevc::pps::Pps;
use vibe_hevc::slice::SliceHeader;
use vibe_hevc::sps::Sps;

use crate::{Built, RefPic, SliceIn, build};

/// DPB slots: 16 reference pictures at most, plus the one being decoded.
pub const SLOTS: usize = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Parse(vibe_hevc::Error),
    Build(crate::Error),
    /// A slice whose picture cannot be decoded (its references are missing).
    Reference,
}

/// The picture's format (what its buffer must be made for).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    /// The conformance window: left, right, top, bottom (luma samples).
    pub crop: (u32, u32, u32, u32),
    /// BT.709 colours (the stream's matrix; without one, HD sizes), else BT.601.
    pub bt709: bool,
    pub full_range: bool,
}

impl Format {
    /// Rows per SAND column the session's jobs use.
    pub fn col_height(&self) -> u32 {
        vibe_abi::hevc::align8(self.height) * 3 / 2
    }

    /// Bytes each picture buffer needs.
    pub fn picture_size(&self) -> u64 {
        vibe_abi::hevc::picture_size(self.width, self.height, self.col_height(), self.bit_depth)
    }
}

/// One picture to decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureJob {
    pub format: Format,
    /// The slots to output before decoding this picture, in order.
    pub output_before: Vec<usize>,
    /// The bytes for the bitstream buffer (from offset 0; the buffer needs
    /// `vibe_abi::hevc::BITSTREAM_PAD` more).
    pub bitstream: Vec<u8>,
    pub built: Built,
    /// The slot it is decoded into.
    pub slot: usize,
    /// The slots of the reference table the command list indexes.
    pub refs: [Option<usize>; 16],
    /// The collocated picture's slot.
    pub col: Option<usize>,
    pub poc: i32,
    /// The slots to output after decoding it, in order.
    pub output_after: Vec<usize>,
}

/// The picture being gathered.
struct Gathering {
    sps_id: usize,
    pps_id: usize,
    poc: i32,
    slot: usize,
    refs: Vec<vibe_hevc::dpb::Ref>,
    output_before: Vec<usize>,
    bitstream: Vec<u8>,
    slices: Vec<(SliceHeader, u32)>,
    first: vibe_hevc::dpb::Picture,
}

pub struct Session {
    spss: Vec<Option<Sps>>,
    ppss: Vec<Option<Pps>>,
    poc: PocState,
    dpb: Dpb,
    current: Option<Gathering>,
    /// The picture's last independent slice segment (dependent ones copy it).
    independent: Option<SliceHeader>,
    /// RASL pictures after an IRAP that started the sequence cannot be decoded: skipped.
    skip_rasl: bool,
    /// Pictures skipped (RASL, or slices without their parameter sets).
    pub skipped: u32,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Session {
        Session {
            spss: alloc::vec![None; 16],
            ppss: alloc::vec![None; 64],
            poc: PocState::default(),
            dpb: Dpb::new(SLOTS),
            current: None,
            independent: None,
            skip_rasl: false,
            skipped: 0,
        }
    }

    /// Feeds one NAL unit. Returns the previous picture's job when this unit ends it.
    pub fn push(&mut self, nal: &[u8]) -> Result<Option<PictureJob>, Error> {
        let mut r = vibe_hevc::bits::Reader::new(nal);
        let h = Header::read(&mut r).map_err(Error::Parse)?;
        if h.layer_id != 0 {
            return Ok(None);
        }
        match h.kind {
            kind::SPS | kind::PPS | kind::AUD | kind::EOS | kind::EOB | kind::PREFIX_SEI => {
                // These come before a picture's first slice: the previous picture is complete.
                let done = self.finish_picture()?;
                match h.kind {
                    kind::SPS => {
                        let s = Sps::parse(nal, None).map_err(Error::Parse)?;
                        let id = s.id as usize;
                        self.spss[id] = Some(s);
                    }
                    kind::PPS => {
                        let p = Pps::parse(nal, &self.spss, None).map_err(Error::Parse)?;
                        let id = p.id as usize;
                        self.ppss[id] = Some(p);
                    }
                    kind::EOS => self.poc.end_of_sequence(),
                    _ => {}
                }
                Ok(done)
            }
            k if k < 32 && h.is_vcl() && !(10..16).contains(&k) && k <= kind::RSV_IRAP_23 => {
                self.slice(nal, h)
            }
            _ => Ok(None),
        }
    }

    /// Ends the picture being gathered (when the caller knows it is complete: an MP4 sample is
    /// one whole picture) and returns its job; later units start the next picture.
    pub fn end_picture(&mut self) -> Result<Option<PictureJob>, Error> {
        self.finish_picture()
    }

    /// The end of the stream: the last picture's job (if one was being gathered) and the
    /// slots still to output, in order.
    pub fn finish(&mut self) -> Result<(Option<PictureJob>, Vec<usize>), Error> {
        let job = self.finish_picture()?;
        Ok((job, self.dpb.flush()))
    }

    fn slice(&mut self, nal: &[u8], h: Header) -> Result<Option<PictureJob>, Error> {
        // Peek at first_slice_segment_in_pic_flag: the bit after the 16-bit header.
        let first = nal.get(2).is_some_and(|b| b & 0x80 != 0);
        let mut done = None;
        if first {
            done = self.finish_picture()?;
            self.independent = None;
        } else if self.current.is_none() {
            // A slice of a picture skipped (or never started).
            return Ok(None);
        }
        let sh = match SliceHeader::parse(
            nal,
            &self.spss,
            &self.ppss,
            self.independent.as_ref(),
            None,
        ) {
            Ok(s) => s,
            Err(vibe_hevc::Error::Missing(_)) if first => {
                // No parameter sets yet (a stream joined in the middle): skip the picture.
                self.skipped += 1;
                return Ok(done);
            }
            Err(e) => return Err(Error::Parse(e)),
        };
        if first {
            let pps_id = sh.pps_id as usize;
            let sps_id = self.ppss[pps_id]
                .as_ref()
                .map(|p| p.sps_id as usize)
                .ok_or(Error::Reference)?;
            let sps = self.spss[sps_id].as_ref().ok_or(Error::Reference)?;
            if h.is_irap() {
                self.skip_rasl = self.poc.no_rasl_output(&h);
            }
            if h.is_rasl() && self.skip_rasl {
                self.skipped += 1;
                return Ok(done);
            }
            let no_rasl = h.is_irap() && self.poc.no_rasl_output(&h);
            let poc = self.poc.picture(&sh, sps.log2_max_poc_lsb);
            let pic = match self.dpb.begin(&sh, sps, poc, no_rasl) {
                Ok(p) => p,
                Err(vibe_hevc::Error::Missing(_)) => {
                    self.skipped += 1;
                    return Ok(done);
                }
                Err(e) => return Err(Error::Parse(e)),
            };
            self.current = Some(Gathering {
                sps_id,
                pps_id,
                poc,
                slot: pic.slot,
                refs: pic.refs.clone(),
                output_before: pic.output.clone(),
                bitstream: Vec::new(),
                slices: Vec::new(),
                first: pic,
            });
        }
        let Some(g) = self.current.as_mut() else {
            return Ok(done);
        };
        if sh.pps_id as usize != g.pps_id {
            return Err(Error::Build(crate::Error::Invalid(
                "slices of a picture with different PPSs",
            )));
        }
        let offset = g.bitstream.len() as u32;
        g.bitstream.extend_from_slice(nal);
        if !sh.dependent {
            self.independent = Some(sh.clone());
        }
        g.slices.push((sh, offset));
        Ok(done)
    }

    fn finish_picture(&mut self) -> Result<Option<PictureJob>, Error> {
        let Some(g) = self.current.take() else {
            return Ok(None);
        };
        let sps = self.spss[g.sps_id].as_ref().ok_or(Error::Reference)?;
        let pps = self.ppss[g.pps_id].as_ref().ok_or(Error::Reference)?;
        let mut lists = Vec::with_capacity(g.slices.len());
        for (sh, _) in &g.slices {
            let l = self
                .dpb
                .lists(&g.first, sh, sps.log2_max_poc_lsb)
                .map_err(|_| Error::Reference)?;
            lists.push(l);
        }
        let refs: Vec<RefPic> = g
            .refs
            .iter()
            .map(|r| RefPic {
                poc: r.poc,
                long_term: r.long_term,
            })
            .collect();
        let slices: Vec<SliceIn> = g
            .slices
            .iter()
            .zip(&lists)
            .map(|((sh, off), (l0, l1))| SliceIn {
                sh,
                offset: *off,
                list0: l0,
                list1: l1,
            })
            .collect();
        let built = build(sps, pps, g.poc, &refs, &slices).map_err(Error::Build)?;
        let mut ref_slots = [None; 16];
        for (s, r) in ref_slots.iter_mut().zip(&g.refs) {
            *s = Some(r.slot);
        }
        let col = built
            .col
            .and_then(|i| g.refs.get(i as usize))
            .map(|r| r.slot);
        let output_after = self.dpb.end(sps);
        let vui = sps.vui.unwrap_or_default();
        let format = Format {
            width: sps.width,
            height: sps.height,
            bit_depth: sps.bit_depth_luma as u32,
            crop: sps.crop,
            // The matrix the stream names; without one, BT.709 for HD sizes.
            bt709: match vui.matrix {
                Some(1) => true,
                Some(_) => false,
                None => sps.height >= 720,
            },
            full_range: vui.full_range,
        };
        Ok(Some(PictureJob {
            format,
            output_before: g.output_before,
            bitstream: g.bitstream,
            built,
            slot: g.slot,
            refs: ref_slots,
            col,
            poc: g.poc,
            output_after,
        }))
    }
}
