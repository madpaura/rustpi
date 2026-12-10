//! The decode check the board runs (`vdec=test`) and the host tests run against the simulated
//! decoder: a stream is fed through a [`Decoder`], every output picture's visible area is
//! compared with what it must be, and the outcome is a [`Report`].
//!
//! Sources: a generated stream ([`crate::synth`]: the expected pictures are its model, compared
//! byte for byte, so a mismatch has a position), the same stream cut short (a clean end or
//! error is required, never a hang; the pictures before the cut must still be right), and an
//! encoder's clip with the expected hashes of each output picture.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::annexb;
use crate::driver::{Decoder, Next};
use crate::hash::Fnv;
use crate::io::Io;
use crate::regs::Reg;
use crate::session::{Config, Error, Picture};
use crate::synth::{self, Model, Spec};

pub enum Source<'a> {
    Generated(Spec),
    /// The generated stream, ending `cut` bytes in (inside a picture's slice).
    Truncated(Spec, usize),
    /// An encoder's Annex B stream and the hash of each picture it decodes to, in output order.
    Clip {
        stream: &'a [u8],
        hashes: &'a [u64],
        width: u32,
        height: u32,
    },
}

/// Where the first wrong sample was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// Output picture (0-based).
    pub picture: u32,
    /// 0 luma, 1 chroma (NV12 bytes, `x` counts bytes); 2: only the hash differs.
    pub plane: u8,
    pub x: u32,
    pub y: u32,
    pub got: u8,
    pub want: u8,
    pub got_hash: u64,
    pub want_hash: u64,
}

/// Why a check gave up on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Decoder(Error),
    /// No progress for the check's deadline (a hang).
    Stalled {
        fed: u32,
        pictures: u32,
    },
    /// A picture of another size than the stream's.
    Size {
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub width: u32,
    pub height: u32,
    pub expected: u32,
    pub fed: u32,
    pub pictures: u32,
    pub matches: u32,
    pub flagged: u32,
    /// Pictures whose timestamp was not the one fed with them.
    pub wrong_stamps: u32,
    pub mismatch: Option<Mismatch>,
    pub stop: Option<Stop>,
    pub ended: bool,
    /// From the first feed to the last picture.
    pub us: u64,
    /// Of that, the CPU's comparison of the pictures.
    pub check_us: u64,
    /// Registers read when something went wrong.
    pub dump: Vec<(Reg, u32)>,
    /// For truncated streams: pictures compared (those before the cut).
    pub compared: u32,
    pub truncated: bool,
    pub stats: crate::session::Stats,
    /// About the first wrong picture.
    pub diag: Option<Diag>,
    /// Non-zero bytes in the workspace at the end (it starts zeroed).
    pub workspace_written: u32,
}

impl Report {
    /// Decoding time per picture: the whole time less the comparison's.
    pub fn us_per_picture(&self) -> u64 {
        self.us.saturating_sub(self.check_us) / self.pictures.max(1) as u64
    }

    /// Whether this source's requirements are met.
    pub fn pass(&self) -> bool {
        if self.truncated {
            // A clean ending (drained, or a decoder error it reported) and right pictures before the cut.
            let clean = self.ended || matches!(self.stop, Some(Stop::Decoder(_)));
            return clean && self.mismatch.is_none() && self.matches == self.compared;
        }
        self.stop.is_none()
            && self.ended
            && self.mismatch.is_none()
            && self.pictures == self.expected
            && self.matches == self.expected
            && self.wrong_stamps == 0
    }
}

/// What the pictures are compared with.
enum Expect<'a> {
    Model(Model),
    Hashes(&'a [u64]),
}

struct Run<'a> {
    expect: Expect<'a>,
    /// Pictures at or past this index are not compared (truncated streams).
    compare_below: u32,
    row: Vec<u8>,
    want: Vec<u8>,
    /// Clips: the packets whose timestamps came back.
    seen: Vec<bool>,
}

impl Run<'_> {
    fn check(&mut self, io: &mut dyn Io, p: &Picture, r: &mut Report) {
        let i = r.pictures;
        r.pictures += 1;
        if p.error {
            r.flagged += 1;
        }
        // Generated streams: output order is decoding order. Clips (B pictures): every packet's
        // timestamp once.
        let stamp_ok = match (&self.expect, p.timestamp) {
            (Expect::Model(_), t) => t == Some(i as u64),
            (Expect::Hashes(_), Some(t)) if (t as usize) < self.seen.len() => {
                !core::mem::replace(&mut self.seen[t as usize], true)
            }
            _ => false,
        };
        if !stamp_ok {
            r.wrong_stamps += 1;
        }
        if p.width != r.width || p.height != r.height {
            r.stop.get_or_insert(Stop::Size {
                width: p.width,
                height: p.height,
            });
            return;
        }
        let (w, h) = (p.width, p.height);
        let cbytes = synth::nv12_chroma_bytes(w);
        self.row.resize(cbytes.max(w as usize), 0);
        self.want.resize(cbytes.max(w as usize), 0);
        let compare = i < self.compare_below;
        if compare {
            r.compared += 1;
        }
        let mut hash = Fnv::new();
        let mut first: Option<Mismatch> = None;
        let hashes = match &self.expect {
            Expect::Hashes(h) => Some(*h),
            Expect::Model(_) => None,
        };
        let model = match &mut self.expect {
            Expect::Model(m) => {
                if !m.advance() {
                    // More pictures than the stream has.
                    r.mismatch.get_or_insert(Mismatch {
                        picture: i,
                        plane: 2,
                        x: 0,
                        y: 0,
                        got: 0,
                        want: 0,
                        got_hash: 0,
                        want_hash: 0,
                    });
                    return;
                }
                Some(&*m)
            }
            Expect::Hashes(_) => None,
        };
        for y in 0..h {
            let row = &mut self.row[..w as usize];
            io.mem_read(p.pa + p.luma_offset + y * p.pitch, row);
            hash.write(row);
            if let (Some(m), true, None) = (model, compare, first)
                && let Some(x) = row.iter().zip(m.luma_row(y)).position(|(a, b)| a != b)
            {
                first = Some(Mismatch {
                    picture: i,
                    plane: 0,
                    x: x as u32,
                    y,
                    got: row[x],
                    want: m.luma_row(y)[x],
                    got_hash: 0,
                    want_hash: 0,
                });
            }
        }
        for y in 0..h.div_ceil(2) {
            let row = &mut self.row[..cbytes];
            io.mem_read(p.pa + p.chroma_offset + y * p.pitch, row);
            hash.write(row);
            if let (Some(m), true, None) = (model, compare, first) {
                m.chroma_row(y, &mut self.want);
                if let Some(x) = row
                    .iter()
                    .zip(&self.want[..cbytes])
                    .position(|(a, b)| a != b)
                {
                    first = Some(Mismatch {
                        picture: i,
                        plane: 1,
                        x: x as u32,
                        y,
                        got: row[x],
                        want: self.want[x],
                        got_hash: 0,
                        want_hash: 0,
                    });
                }
            }
        }
        let got = hash.finish();
        let want = match (model, hashes) {
            (Some(m), _) => m.hash(),
            (None, Some(hs)) => hs.get(i as usize).copied().unwrap_or(0),
            _ => 0,
        };
        if !compare {
            return;
        }
        if got == want && first.is_none() {
            r.matches += 1;
        } else if r.mismatch.is_none() {
            let mut m = first.unwrap_or(Mismatch {
                picture: i,
                plane: 2,
                x: 0,
                y: 0,
                got: 0,
                want: 0,
                got_hash: 0,
                want_hash: 0,
            });
            m.got_hash = got;
            m.want_hash = want;
            r.mismatch = Some(m);
            r.diag = Some(self.diagnose(io, p, &m));
        }
    }
}

impl Run<'_> {
    /// More about the first wrong picture: the bytes around the difference, the leading rows
    /// that are right, the first bytes of a few rows, and the hash read again 20 ms later (a
    /// picture still being written when reported reads differently).
    fn diagnose(&mut self, io: &mut dyn Io, p: &Picture, m: &Mismatch) -> Diag {
        let mut d = Diag::default();
        let w = p.width as usize;
        let mut row = vec![0u8; w.max(16)];
        let x0 = (m.x as usize & !15).min(w.saturating_sub(16));
        let n = 16.min(w);
        if m.plane == 0 {
            io.mem_read(
                p.pa + p.luma_offset + m.y * p.pitch + x0 as u32,
                &mut row[..n],
            );
            d.got[..n].copy_from_slice(&row[..n]);
            if let Expect::Model(md) = &self.expect {
                d.want[..n].copy_from_slice(&md.luma_row(m.y)[x0..x0 + n]);
            }
            d.rows_ok = m.y;
        } else if m.plane == 1 {
            io.mem_read(
                p.pa + p.chroma_offset + m.y * p.pitch + x0 as u32,
                &mut row[..n],
            );
            d.got[..n].copy_from_slice(&row[..n]);
            if let Expect::Model(md) = &self.expect {
                md.chroma_row(m.y, &mut self.want);
                d.want[..n].copy_from_slice(&self.want[x0..x0 + n]);
            }
            d.rows_ok = p.height;
        }
        d.x0 = x0 as u32;
        let ys = [0, 1, p.height / 2, p.height - 1];
        for (k, &y) in ys.iter().enumerate() {
            io.mem_read(
                p.pa + p.luma_offset + y * p.pitch,
                &mut d.head[k][..8.min(w)],
            );
        }
        io.sleep_us(20_000);
        let mut h = Fnv::new();
        for y in 0..p.height {
            io.mem_read(p.pa + p.luma_offset + y * p.pitch, &mut row[..w]);
            h.write(&row[..w]);
        }
        let cb = synth::nv12_chroma_bytes(p.width);
        row.resize(cb.max(w), 0);
        for y in 0..p.height.div_ceil(2) {
            io.mem_read(p.pa + p.chroma_offset + y * p.pitch, &mut row[..cb]);
            h.write(&row[..cb]);
        }
        d.later = h.finish();
        d
    }
}

/// See [`Run::diagnose`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diag {
    pub rows_ok: u32,
    /// 16 bytes from `x0` on the mismatching row: read, and expected (generated streams).
    pub x0: u32,
    pub got: [u8; 16],
    pub want: [u8; 16],
    /// First 8 luma bytes of rows 0, 1, height / 2, height - 1.
    pub head: [[u8; 8]; 4],
    /// The picture's hash read again 20 ms after.
    pub later: u64,
}

/// How long a check may go without progress before it calls it a hang.
pub const STALL_US: u64 = 3_000_000;

/// Runs one source through a fresh session (opened and closed here).
pub fn run(io: &mut dyn Io, firmware: &[u8], cfg: Config, src: &Source<'_>) -> Report {
    let mut r = Report::default();
    // The packets: access units, with the timestamp of their picture.
    let (stream, cut, expect, compare_below) = match src {
        Source::Generated(spec) | Source::Truncated(spec, _) => {
            let s = match synth::stream(*spec) {
                Ok(s) => s,
                Err(_) => {
                    r.stop = Some(Stop::Size {
                        width: spec.width,
                        height: spec.height,
                    });
                    return r;
                }
            };
            r.width = spec.width;
            r.height = spec.height;
            r.expected = spec.pictures;
            let model = Model::new(*spec).expect("checked spec");
            match src {
                Source::Truncated(_, cut) => {
                    r.truncated = true;
                    // Pictures wholly before the cut are compared.
                    let aus = annexb::access_units(&s);
                    let whole = aus.iter().filter(|&&(_, e)| e <= *cut).count() as u32;
                    (Some(s), *cut, Expect::Model(model), whole)
                }
                _ => {
                    let n = s.len();
                    (Some(s), n, Expect::Model(model), u32::MAX)
                }
            }
        }
        Source::Clip {
            stream,
            hashes,
            width,
            height,
        } => {
            r.width = *width;
            r.height = *height;
            r.expected = hashes.len() as u32;
            (None, stream.len(), Expect::Hashes(hashes), u32::MAX)
        }
    };
    let bytes: &[u8] = match (&stream, src) {
        (Some(s), _) => &s[..cut.min(s.len())],
        (None, Source::Clip { stream, .. }) => stream,
        _ => &[],
    };
    let mut run = Run {
        expect,
        compare_below,
        row: vec![0; 64],
        want: vec![0; 64],
        seen: vec![false; annexb::access_units(bytes).len()],
    };
    let mut dec = match Decoder::open(io, firmware, cfg) {
        Ok(d) => d,
        Err(e) => {
            r.stop = Some(Stop::Decoder(e));
            return r;
        }
    };
    let aus = annexb::access_units(bytes);
    let t0 = io.now_us();
    let mut last_progress = t0;
    let mut next_au = 0;
    let mut drained = false;
    let result: Result<(), Stop> = (|| {
        loop {
            // Feed while it is taken at once.
            if next_au < aus.len() {
                let (b, e) = aus[next_au];
                if dec
                    .feed(io, &bytes[b..e], next_au as u64, 2_000)
                    .map_err(Stop::Decoder)?
                {
                    next_au += 1;
                    r.fed += 1;
                    last_progress = io.now_us();
                }
            } else if !drained && dec.drain(io, 2_000).map_err(Stop::Decoder)? {
                drained = true;
                last_progress = io.now_us();
            }
            // Take what is ready (waiting a little once everything is fed).
            let wait = if drained { 100_000 } else { 0 };
            loop {
                match dec.next(io, wait).map_err(Stop::Decoder)? {
                    Next::Picture(p) => {
                        let t = io.now_us();
                        run.check(io, &p, &mut r);
                        r.check_us += io.now_us() - t;
                        dec.release(io, p.index).map_err(Stop::Decoder)?;
                        last_progress = io.now_us();
                        if let Some(s) = r.stop {
                            return Err(s);
                        }
                    }
                    Next::End => {
                        r.ended = true;
                        return Ok(());
                    }
                    Next::Pending => break,
                }
            }
            if io.now_us() - last_progress > STALL_US {
                return Err(Stop::Stalled {
                    fed: r.fed,
                    pictures: r.pictures,
                });
            }
        }
    })();
    r.us = io.now_us() - t0;
    if let Err(s) = result {
        r.stop.get_or_insert(s);
    }
    if !r.pass() {
        dec.dump(io, &mut r.dump);
    }
    // Whether the firmware wrote its workspace where it was told (zeroed at the start).
    let ws = dec.session().workspace();
    let mut buf = vec![0u8; 4096];
    for off in (0..ws.size).step_by(4096) {
        io.mem_read(ws.pa + off, &mut buf);
        r.workspace_written += buf.iter().filter(|&&b| b != 0).count() as u32;
    }
    r.stats = dec.close(io);
    r
}

/// One line for a report (the kernel logs it; the tests print it).
pub fn summary(name: &str, r: &Report) -> String {
    use core::fmt::Write;
    let mut s = String::new();
    let _ = write!(
        s,
        "{} {}x{}: {} pictures of {} ({} fed), {} match, {} flagged, {} us/picture, {}",
        name,
        r.width,
        r.height,
        r.pictures,
        r.expected,
        r.fed,
        r.matches,
        r.flagged,
        r.us_per_picture(),
        if r.pass() { "ok" } else { "FAILED" }
    );
    if r.truncated {
        let _ = write!(s, " (truncated: {} compared)", r.compared);
    }
    if r.wrong_stamps > 0 {
        let _ = write!(s, ", {} wrong timestamps", r.wrong_stamps);
    }
    if let Some(st) = r.stop {
        let _ = write!(s, ", stopped: {:?}", st);
    }
    if let Some(m) = r.mismatch {
        let _ = write!(
            s,
            ", first difference: picture {} {} at ({}, {}): {:#04x} instead of {:#04x} (hash {:016x}, expected {:016x})",
            m.picture,
            ["luma", "chroma", "hash only"][m.plane as usize],
            m.x,
            m.y,
            m.got,
            m.want,
            m.got_hash,
            m.want_hash
        );
    }
    let _ = write!(s, "; workspace bytes written {}", r.workspace_written);
    if let Some(d) = r.diag {
        let _ = write!(
            s,
            "; {} rows right, at x {}: read {:02x?}, expected {:02x?}; first bytes of rows 0, 1, h/2, h-1: {:02x?}; hash 20 ms later {:016x}",
            d.rows_ok, d.x0, d.got, d.want, d.head, d.later
        );
    }
    s
}

/// A clip's hash file (`tests/data/*.fnv`): `WIDTHxHEIGHT COUNT`, then one hash per picture in
/// output order, 16 hexadecimal digits a line.
pub fn parse_hashes(text: &str) -> Option<(u32, u32, Vec<u64>)> {
    let mut lines = text.lines();
    let mut head = lines.next()?.split_whitespace();
    let (w, h) = head.next()?.split_once('x')?;
    let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
    let n: usize = head.next()?.parse().ok()?;
    let hs: Vec<u64> = lines
        .filter(|l| !l.trim().is_empty())
        .map(|l| u64::from_str_radix(l.trim(), 16).ok())
        .collect::<Option<_>>()?;
    (hs.len() == n && n > 0 && w > 0 && h > 0).then_some((w, h, hs))
}
