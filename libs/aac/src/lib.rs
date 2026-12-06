//! # vibe-aac — an AAC-LC decoder (ISO/IEC 14496-3)
//!
//! Decodes the raw frames an MP4 file holds (one `raw_data_block` per sample, no ADTS headers)
//! into 16-bit PCM, 1024 frames each. Pure: no syscalls, no allocation after [`Decoder::new`]
//! but the output vector's growth.
//!
//! Covered: single, paired and low-frequency channel elements; long, start, stop and
//! eight-short windows with sine and KBD shapes; section data, scale factors, pulses, the 11
//! spectral codebooks with escapes; mid/side and intensity stereo; perceptual noise
//! substitution; temporal noise shaping. Fill and data elements are skipped — HE-AAC's SBR and
//! parametric stereo live there, so HE-AAC plays as its AAC-LC core (half the sample rate, the
//! high band missing). Not covered (an error): coupling channel elements, program config
//! elements, AAC Main's prediction, gain control (AAC SSR), LTP. More than two channels are
//! mixed down to stereo (the centre and surrounds at -3 dB).
//!
//! Built from the standard's description; the fixed data ([`tables`]) is the standard's.
//! Checked against ffmpeg's decoder on files its encoder made (`tests/ffmpeg.rs`).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod bits;
mod huffman;
mod imdct;
mod math;
mod tables;
#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use bits::Bits;
use huffman::Book;
use imdct::Imdct;

/// Samples per channel in a frame.
pub const FRAME: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The frame ended early.
    Truncated,
    /// Something the standard does not allow.
    Malformed(&'static str),
    /// A tool this decoder does not have.
    Unsupported(&'static str),
}

const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

const ONLY_LONG: u8 = 0;
const LONG_START: u8 = 1;
const EIGHT_SHORT: u8 = 2;
const LONG_STOP: u8 = 3;

const ZERO_HCB: u8 = 0;
const NOISE_HCB: u8 = 13;
const INTENSITY_HCB2: u8 = 14;
const INTENSITY_HCB: u8 = 15;

/// Largest quantized value (escape) plus the largest pulse.
const MAX_QUANT: usize = 8191 + 15;
/// Bands a window has at most (51 at 32 kHz, long).
const MAX_SFB: usize = 64;
/// Most slots (channels) a frame may hold.
const MAX_SLOTS: usize = 8;

#[derive(Clone, Copy, Default)]
struct IcsInfo {
    seq: u8,
    shape: u8,
    max_sfb: usize,
    groups: usize,
    group_len: [u8; 8],
}

impl IcsInfo {
    fn short(&self) -> bool {
        self.seq == EIGHT_SHORT
    }
}

#[derive(Clone, Copy)]
struct TnsFilter {
    length: u8,
    order: u8,
    backward: bool,
    /// Reflection coefficients.
    parcor: [f32; 12],
}

const NO_FILTER: TnsFilter = TnsFilter {
    length: 0,
    order: 0,
    backward: false,
    parcor: [0.0; 12],
};

/// One channel's decoded spectrum in the current frame.
struct Channel {
    info: IcsInfo,
    band_type: [[u8; MAX_SFB]; 8],
    /// Per group and band: the scale factor, intensity position or noise energy.
    sf: [[i32; MAX_SFB]; 8],
    quant: [i32; FRAME],
    coef: [f32; FRAME],
    tns: bool,
    /// Filters per window (long: up to 3; short: 1).
    tns_filters: [[TnsFilter; 3]; 8],
    tns_count: [u8; 8],
}

impl Channel {
    fn new() -> Box<Channel> {
        Box::new(Channel {
            info: IcsInfo::default(),
            band_type: [[0; MAX_SFB]; 8],
            sf: [[0; MAX_SFB]; 8],
            quant: [0; FRAME],
            coef: [0.0; FRAME],
            tns: false,
            tns_filters: [[NO_FILTER; 3]; 8],
            tns_count: [0; 8],
        })
    }
}

/// What a channel slot carries from one frame to the next.
struct Slot {
    overlap: [f32; FRAME],
    prev_shape: u8,
    pcm: [f32; FRAME],
}

/// How often each coding tool was met (for tests: which paths a stream exercised).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    pub frames: u64,
    pub short_windows: u64,
    pub start_stop: u64,
    pub kbd: u64,
    pub ms_bands: u64,
    pub intensity_bands: u64,
    pub noise_bands: u64,
    pub tns_filters: u64,
    pub pulses: u64,
    pub escapes: u64,
}

/// An AAC-LC decoder for one stream.
pub struct Decoder {
    /// Tool counts so far.
    pub tools: Tools,
    rate_index: usize,
    channel_config: u8,
    sf_book: Book,
    books: Vec<Book>,
    pow43: Vec<f32>,
    /// 2^((sf - 100) / 4) for sf 0..=255.
    gain: Vec<f32>,
    /// Rising window halves: [sine, KBD].
    win_long: [Vec<f32>; 2],
    win_short: [Vec<f32>; 2],
    imdct_long: Imdct,
    imdct_short: Imdct,
    ch: [Box<Channel>; 2],
    slots: Vec<Box<Slot>>,
    z: Vec<f32>,
    s: Vec<f32>,
    seed: u32,
}

/// The rising half of the sine window of `n` samples.
fn sine_window(n: usize) -> Vec<f32> {
    (0..n / 2)
        .map(|i| math::sin(math::PI / n as f64 * (i as f64 + 0.5)) as f32)
        .collect()
}

/// The rising half of the Kaiser-Bessel-derived window of `n` samples.
fn kbd_window(n: usize, alpha: f64) -> Vec<f32> {
    let half = n / 2;
    let q = n as f64 / 4.0;
    let kernel: Vec<f64> = (0..=half)
        .map(|j| {
            let t = (j as f64 - q) / q;
            math::bessel_i0(math::PI * alpha * math::sqrt(1.0 - t * t))
        })
        .collect();
    let total: f64 = kernel.iter().sum();
    let mut acc = 0.0;
    (0..half)
        .map(|j| {
            acc += kernel[j];
            math::sqrt(acc / total) as f32
        })
        .collect()
}

impl Decoder {
    /// A decoder for the AAC-LC core at `sample_rate` Hz with channel configuration
    /// `channel_config` (1 mono, 2 stereo, 3..=7 multichannel, 0: as the frames say).
    pub fn new(sample_rate: u32, channel_config: u8) -> Decoder {
        let mut rate_index = 0;
        for (i, &r) in RATES.iter().enumerate() {
            if r.abs_diff(sample_rate) < RATES[rate_index].abs_diff(sample_rate) {
                rate_index = i;
            }
        }
        let sf_book = Book::new(tables::SF_CODES.iter().copied(), &tables::SF_BITS);
        let books = tables::SPECTRAL
            .iter()
            .map(|(codes, bits)| Book::new(codes.iter().map(|&c| c as u32), bits))
            .collect();
        let pow43 = (0..=MAX_QUANT)
            .map(|q| {
                let q = q as f64;
                (q * math::cbrt(q)) as f32
            })
            .collect();
        let gain = (0..256)
            .map(|sf| math::exp2_quarter(sf - 100) as f32)
            .collect();
        Decoder {
            tools: Tools::default(),
            rate_index,
            channel_config,
            sf_book,
            books,
            pow43,
            gain,
            win_long: [sine_window(2048), kbd_window(2048, 4.0)],
            win_short: [sine_window(256), kbd_window(256, 6.0)],
            imdct_long: Imdct::new(2048),
            imdct_short: Imdct::new(256),
            ch: [Channel::new(), Channel::new()],
            slots: Vec::new(),
            z: vec![0.0; 2 * FRAME],
            s: vec![0.0; 256],
            seed: 0x1f2e_3d4c,
        }
    }

    /// Output channels: 1 for mono streams, else 2.
    pub fn channels(&self) -> usize {
        if self.channel_config == 1 { 1 } else { 2 }
    }

    /// The output sample rate.
    pub fn sample_rate(&self) -> u32 {
        RATES[self.rate_index]
    }

    /// Forgets the overlap between frames (after a seek).
    pub fn reset(&mut self) {
        self.slots.clear();
    }

    fn swb(&self, short: bool) -> &'static [u16] {
        if short {
            tables::SWB_SHORT[self.rate_index]
        } else {
            tables::SWB_LONG[self.rate_index]
        }
    }

    fn num_swb(&self, short: bool) -> usize {
        if short {
            tables::NUM_SWB_128[self.rate_index] as usize
        } else {
            tables::NUM_SWB_1024[self.rate_index] as usize
        }
    }

    /// Decodes one frame and appends its PCM (interleaved, [`Decoder::channels`] channels,
    /// [`FRAME`] frames) to `out`.
    pub fn decode(&mut self, frame: &[u8], out: &mut Vec<i16>) -> Result<usize, Error> {
        let mut b = Bits::new(frame);
        let mut slot = 0;
        loop {
            if b.left() < 3 {
                break;
            }
            match b.read(3)? {
                // Single channel, low-frequency effects.
                0 | 3 => {
                    b.read(4)?;
                    self.ics(&mut b, 0, None)?;
                    self.tns_apply(0);
                    self.synth(0, slot)?;
                    slot += 1;
                }
                1 => {
                    self.cpe(&mut b, slot)?;
                    slot += 2;
                }
                2 => return Err(Error::Unsupported("coupling channel element")),
                4 => {
                    b.read(4)?;
                    let align = b.bit()?;
                    let mut count = b.read(8)? as usize;
                    if count == 255 {
                        count += b.read(8)? as usize;
                    }
                    if align {
                        b.align();
                    }
                    b.skip(count * 8)?;
                }
                5 => return Err(Error::Unsupported("program config element")),
                6 => {
                    let mut count = b.read(4)? as usize;
                    if count == 15 {
                        count += b.read(8)? as usize;
                        count -= 1;
                    }
                    b.skip(count * 8)?;
                }
                _ => break,
            }
            if slot > MAX_SLOTS {
                return Err(Error::Malformed("too many channels"));
            }
        }
        if slot == 0 {
            return Err(Error::Malformed("a frame without channels"));
        }
        self.mix(slot, out);
        self.tools.frames += 1;
        Ok(FRAME)
    }

    /// Interleaves (or mixes down) the slots into `out`.
    fn mix(&self, used: usize, out: &mut Vec<i16>) {
        let to16 = |v: f32| {
            let r = if v >= 0.0 { v + 0.5 } else { v - 0.5 };
            r.clamp(-32768.0, 32767.0) as i16
        };
        let pcm = |i: usize| &self.slots[i].pcm;
        if self.channels() == 1 {
            out.extend(pcm(0).iter().map(|&v| to16(v)));
            return;
        }
        out.reserve(2 * FRAME);
        match used {
            1 => {
                for &v in pcm(0).iter() {
                    out.push(to16(v));
                    out.push(to16(v));
                }
            }
            2 => {
                for (&l, &r) in pcm(0).iter().zip(pcm(1).iter()) {
                    out.push(to16(l));
                    out.push(to16(r));
                }
            }
            _ => {
                // Centre, front left/right, then surrounds (one centre or a pair).
                const K: f32 = core::f32::consts::FRAC_1_SQRT_2;
                let (c, l, r) = (pcm(0), pcm(1), pcm(2));
                let (sl, sr) = match used {
                    3 => (None, None),
                    4 => (Some(pcm(3)), Some(pcm(3))),
                    _ => (Some(pcm(3)), Some(pcm(4))),
                };
                let norm = 1.0 / (1.0 + K + if sl.is_some() { K } else { 0.0 });
                for i in 0..FRAME {
                    let mut lv = l[i] + K * c[i];
                    let mut rv = r[i] + K * c[i];
                    if let (Some(a), Some(b)) = (sl, sr) {
                        lv += K * a[i];
                        rv += K * b[i];
                    }
                    out.push(to16(lv * norm));
                    out.push(to16(rv * norm));
                }
            }
        }
    }

    fn ics_info(&self, b: &mut Bits<'_>) -> Result<IcsInfo, Error> {
        if b.bit()? {
            return Err(Error::Malformed("reserved bit set"));
        }
        let seq = b.read(2)? as u8;
        let shape = b.read(1)? as u8;
        let mut info = IcsInfo {
            seq,
            shape,
            ..IcsInfo::default()
        };
        if seq == EIGHT_SHORT {
            info.max_sfb = b.read(4)? as usize;
            let grouping = b.read(7)?;
            info.groups = 1;
            info.group_len[0] = 1;
            for w in 1..8 {
                if grouping & (1 << (6 - (w - 1))) != 0 {
                    info.group_len[info.groups - 1] += 1;
                } else {
                    info.group_len[info.groups] = 1;
                    info.groups += 1;
                }
            }
        } else {
            info.max_sfb = b.read(6)? as usize;
            info.groups = 1;
            info.group_len[0] = 1;
            if b.bit()? {
                return Err(Error::Unsupported("prediction (AAC Main)"));
            }
        }
        if info.max_sfb > self.num_swb(info.short()) {
            return Err(Error::Malformed("max_sfb beyond the bands"));
        }
        Ok(info)
    }

    /// One individual channel stream into `self.ch[c]`: decoded and dequantized, before
    /// stereo processing and TNS.
    fn ics(&mut self, b: &mut Bits<'_>, c: usize, common: Option<IcsInfo>) -> Result<(), Error> {
        let global_gain = b.read(8)? as i32;
        let info = match common {
            Some(i) => i,
            None => self.ics_info(b)?,
        };
        let short = info.short();
        let swb = self.swb(short);
        let num_swb = self.num_swb(short);
        let ch = &mut self.ch[c];
        ch.info = info;
        let t = &mut self.tools;
        match info.seq {
            EIGHT_SHORT => t.short_windows += 1,
            LONG_START | LONG_STOP => t.start_stop += 1,
            _ => {}
        }
        t.kbd += info.shape as u64;
        // Section data.
        let (sect_bits, esc) = if short { (3, 7) } else { (5, 31) };
        for bands in ch.band_type.iter_mut().take(info.groups) {
            let mut k = 0;
            while k < info.max_sfb {
                let cb = b.read(4)? as u8;
                if cb == 12 {
                    return Err(Error::Malformed("reserved codebook"));
                }
                let mut len = 0;
                loop {
                    let inc = b.read(sect_bits)? as usize;
                    len += inc;
                    if inc != esc {
                        break;
                    }
                }
                if k + len > info.max_sfb {
                    return Err(Error::Malformed("section beyond max_sfb"));
                }
                bands[k..k + len].fill(cb);
                k += len;
            }
        }
        // Scale factors, intensity positions, noise energies: each a running offset.
        let (mut sf, mut is_pos, mut noise) = (global_gain, 0i32, global_gain - 90);
        let mut noise_first = true;
        for g in 0..info.groups {
            for sfb in 0..info.max_sfb {
                ch.sf[g][sfb] = match ch.band_type[g][sfb] {
                    ZERO_HCB => 0,
                    INTENSITY_HCB | INTENSITY_HCB2 => {
                        self.tools.intensity_bands += 1;
                        is_pos += self.sf_book.decode(b)? as i32 - 60;
                        is_pos
                    }
                    NOISE_HCB => {
                        self.tools.noise_bands += 1;
                        if noise_first {
                            noise_first = false;
                            noise += b.read(9)? as i32 - 256;
                        } else {
                            noise += self.sf_book.decode(b)? as i32 - 60;
                        }
                        noise
                    }
                    _ => {
                        sf += self.sf_book.decode(b)? as i32 - 60;
                        if !(0..=255).contains(&sf) {
                            return Err(Error::Malformed("scale factor out of range"));
                        }
                        sf
                    }
                };
            }
        }
        // Pulses (long windows): added to quantized values below.
        let mut pulses = [(0usize, 0i32); 4];
        let mut n_pulses = 0;
        if b.bit()? {
            if short {
                return Err(Error::Malformed("pulses in short windows"));
            }
            n_pulses = b.read(2)? as usize + 1;
            self.tools.pulses += n_pulses as u64;
            let start = b.read(6)? as usize;
            if start >= num_swb {
                return Err(Error::Malformed("pulse band"));
            }
            let mut pos = swb[start] as usize;
            for p in pulses.iter_mut().take(n_pulses) {
                let off = b.read(5)? as usize;
                // The first offset counts from the band, the others from the previous pulse.
                pos += off;
                if pos >= FRAME {
                    return Err(Error::Malformed("pulse position"));
                }
                *p = (pos, b.read(4)? as i32);
            }
        }
        // Temporal noise shaping.
        ch.tns = b.bit()?;
        if ch.tns {
            let windows = if short { 8 } else { 1 };
            let max_order = if short { 7 } else { 12 };
            for w in 0..windows {
                let n = b.read(if short { 1 } else { 2 })? as usize;
                ch.tns_count[w] = n as u8;
                if n == 0 {
                    continue;
                }
                let res = b.read(1)? + 3;
                for slot in ch.tns_filters[w].iter_mut().take(n) {
                    let length = b.read(if short { 4 } else { 6 })? as u8;
                    let order = b.read(if short { 3 } else { 5 })? as u8;
                    let mut filt = TnsFilter {
                        length,
                        order,
                        ..NO_FILTER
                    };
                    if order as usize > max_order {
                        return Err(Error::Malformed("TNS order"));
                    }
                    if order > 0 {
                        filt.backward = b.bit()?;
                        let compress = b.read(1)?;
                        let width = res - compress;
                        // Inverse quantization: sin(q / ((2^(res-1) +- 1/2) / (pi/2))).
                        let half = (1u32 << (res - 1)) as f64;
                        let (iq_pos, iq_neg) = (
                            (half - 0.5) / (math::PI / 2.0),
                            (half + 0.5) / (math::PI / 2.0),
                        );
                        for p in filt.parcor.iter_mut().take(order as usize) {
                            let raw = b.read(width)? as i32;
                            let q = (raw << (32 - width)) >> (32 - width);
                            let v = if q >= 0 {
                                q as f64 / iq_pos
                            } else {
                                q as f64 / iq_neg
                            };
                            *p = math::sin(v) as f32;
                        }
                    }
                    *slot = filt;
                    self.tools.tns_filters += (order > 0) as u64;
                }
            }
        }
        if b.bit()? {
            return Err(Error::Unsupported("gain control (AAC SSR)"));
        }
        // Spectral data.
        ch.quant.fill(0);
        let mut win0 = 0;
        for g in 0..info.groups {
            let glen = info.group_len[g] as usize;
            for sfb in 0..info.max_sfb {
                let cb = ch.band_type[g][sfb];
                if cb == ZERO_HCB || cb >= NOISE_HCB {
                    continue;
                }
                let (lo, hi) = (swb[sfb] as usize, swb[sfb + 1] as usize);
                for w in 0..glen {
                    let base = (win0 + w) * 128 * short as usize;
                    self.tools.escapes += spectral(
                        &self.books[cb as usize - 1],
                        cb,
                        b,
                        &mut ch.quant[base + lo..base + hi],
                    )? as u64;
                }
            }
            win0 += glen;
        }
        for &(pos, amp) in &pulses[..n_pulses] {
            let q = &mut ch.quant[pos];
            *q += if *q > 0 { amp } else { -amp };
        }
        // Dequantization and noise.
        ch.coef.fill(0.0);
        let mut win0 = 0;
        for g in 0..info.groups {
            let glen = info.group_len[g] as usize;
            for sfb in 0..info.max_sfb {
                let cb = ch.band_type[g][sfb];
                let (lo, hi) = (swb[sfb] as usize, swb[sfb + 1] as usize);
                for w in 0..glen {
                    let base = (win0 + w) * 128 * short as usize;
                    let band = base + lo..base + hi;
                    if (1..=11).contains(&cb) {
                        let gain = self.gain[ch.sf[g][sfb] as usize];
                        for (c, &q) in ch.coef[band.clone()].iter_mut().zip(&ch.quant[band]) {
                            let m = self.pow43[(q.unsigned_abs() as usize).min(MAX_QUANT)] * gain;
                            *c = if q < 0 { -m } else { m };
                        }
                    } else if cb == NOISE_HCB {
                        let mut energy = 0.0f64;
                        for c in ch.coef[band.clone()].iter_mut() {
                            self.seed = self
                                .seed
                                .wrapping_mul(1_664_525)
                                .wrapping_add(1_013_904_223);
                            let v = self.seed as i32 as f32;
                            *c = v;
                            energy += (v as f64) * (v as f64);
                        }
                        let nrg = ch.sf[g][sfb].clamp(-100, 155);
                        let scale = (math::exp2_quarter(nrg) / math::sqrt(energy.max(1.0))) as f32;
                        for c in ch.coef[band].iter_mut() {
                            *c *= scale;
                        }
                    }
                }
            }
            win0 += glen;
        }
        Ok(())
    }

    /// A channel pair element into slots `slot` and `slot + 1`.
    fn cpe(&mut self, b: &mut Bits<'_>, slot: usize) -> Result<(), Error> {
        b.read(4)?;
        let common = b.bit()?;
        let mut ms_present = 0;
        let mut ms_used = [[false; MAX_SFB]; 8];
        let info = if common {
            let info = self.ics_info(b)?;
            ms_present = b.read(2)?;
            match ms_present {
                1 => {
                    for g in ms_used.iter_mut().take(info.groups) {
                        for used in g.iter_mut().take(info.max_sfb) {
                            *used = b.bit()?;
                        }
                    }
                }
                2 => {
                    for g in ms_used.iter_mut() {
                        g.fill(true);
                    }
                }
                3 => return Err(Error::Malformed("reserved M/S mode")),
                _ => {}
            }
            Some(info)
        } else {
            None
        };
        self.ics(b, 0, info)?;
        self.ics(b, 1, info)?;
        if common {
            if ms_present != 0 {
                let info = self.ch[0].info;
                self.tools.ms_bands += ms_used[..info.groups]
                    .iter()
                    .map(|g| g[..info.max_sfb].iter().filter(|&&u| u).count() as u64)
                    .sum::<u64>();
            }
            self.stereo(ms_present, &ms_used);
        } else if self.intensity_in(1) {
            return Err(Error::Malformed("intensity stereo without a common window"));
        }
        self.tns_apply(0);
        self.tns_apply(1);
        self.synth(0, slot)?;
        self.synth(1, slot + 1)
    }

    /// Channel `c` codes intensity bands in this frame (only this frame's bands: the table
    /// keeps older frames' beyond them).
    fn intensity_in(&self, c: usize) -> bool {
        let i = self.ch[c].info;
        self.ch[c].band_type[..i.groups]
            .iter()
            .any(|g| g[..i.max_sfb].iter().any(|&t| t >= INTENSITY_HCB2))
    }

    /// Mid/side, then intensity stereo (both channels share their window layout).
    fn stereo(&mut self, ms_present: u32, ms_used: &[[bool; MAX_SFB]; 8]) {
        let info = self.ch[0].info;
        let swb = self.swb(info.short());
        let short = info.short() as usize;
        let [l, r] = &mut self.ch;
        let mut win0 = 0;
        for g in 0..info.groups {
            let glen = info.group_len[g] as usize;
            for sfb in 0..info.max_sfb {
                let (lo, hi) = (swb[sfb] as usize, swb[sfb + 1] as usize);
                let (tl, tr) = (l.band_type[g][sfb], r.band_type[g][sfb]);
                let ms = ms_present != 0 && ms_used[g][sfb];
                for w in 0..glen {
                    let base = (win0 + w) * 128 * short;
                    let band = base + lo..base + hi;
                    if tr == INTENSITY_HCB || tr == INTENSITY_HCB2 {
                        let mut c = if tr == INTENSITY_HCB { 1.0 } else { -1.0 };
                        if ms {
                            c = -c;
                        }
                        let scale = c * math::exp2_quarter(-r.sf[g][sfb].clamp(-155, 100)) as f32;
                        for (rc, &lc) in r.coef[band.clone()].iter_mut().zip(&l.coef[band]) {
                            *rc = lc * scale;
                        }
                    } else if ms && tl < NOISE_HCB && tr < NOISE_HCB {
                        for (a, b) in l.coef[band.clone()].iter_mut().zip(r.coef[band].iter_mut()) {
                            let (m, s) = (*a, *b);
                            *a = m + s;
                            *b = m - s;
                        }
                    }
                }
            }
            win0 += glen;
        }
    }

    /// Temporal noise shaping on channel `c`'s spectrum.
    fn tns_apply(&mut self, c: usize) {
        if !self.ch[c].tns {
            return;
        }
        let info = self.ch[c].info;
        let short = info.short();
        let swb = self.swb(short);
        let num_swb = self.num_swb(short);
        let max_bands = if short {
            tables::TNS_MAX_BANDS_128[self.rate_index]
        } else {
            tables::TNS_MAX_BANDS_1024[self.rate_index]
        } as usize;
        let limit = max_bands.min(info.max_sfb);
        let windows = if short { 8 } else { 1 };
        let ch = &mut self.ch[c];
        for w in 0..windows {
            let spec = &mut ch.coef[w * 128 * short as usize..];
            let mut bottom = num_swb;
            for &filt in ch.tns_filters[w].iter().take(ch.tns_count[w] as usize) {
                let top = bottom;
                bottom = top.saturating_sub(filt.length as usize);
                let order = filt.order as usize;
                if order == 0 {
                    continue;
                }
                // Reflection coefficients to the all-pole filter's (the Levinson step).
                let mut lpc = [0.0f32; 12];
                for i in 0..order {
                    let r = filt.parcor[i];
                    for j in 0..i.div_ceil(2) {
                        let (fwd, back) = (lpc[j], lpc[i - 1 - j]);
                        lpc[j] = fwd + r * back;
                        lpc[i - 1 - j] = back + r * fwd;
                    }
                    lpc[i] = r;
                }
                let start = swb[bottom.min(limit)] as usize;
                let end = swb[top.min(limit)] as usize;
                if end <= start {
                    continue;
                }
                let size = end - start;
                for m in 0..size {
                    let at = if filt.backward {
                        end - 1 - m
                    } else {
                        start + m
                    };
                    let mut v = spec[at];
                    for i in 1..=m.min(order) {
                        let prev = if filt.backward { at + i } else { at - i };
                        v -= spec[prev] * lpc[i - 1];
                    }
                    spec[at] = v;
                }
            }
        }
    }

    /// Channel `c`'s spectrum to time samples in slot `slot`: inverse MDCT, windows,
    /// overlap-add.
    fn synth(&mut self, c: usize, slot: usize) -> Result<(), Error> {
        if slot >= MAX_SLOTS {
            return Err(Error::Malformed("too many channels"));
        }
        while self.slots.len() <= slot {
            self.slots.push(Box::new(Slot {
                overlap: [0.0; FRAME],
                prev_shape: 0,
                pcm: [0.0; FRAME],
            }));
        }
        let info = self.ch[c].info;
        let shape = info.shape as usize;
        let prev = self.slots[slot].prev_shape as usize;
        let (wl, ws) = (&self.win_long, &self.win_short);
        let z = &mut self.z;
        if info.seq == EIGHT_SHORT {
            z.fill(0.0);
            for w in 0..8 {
                self.imdct_short
                    .run(&self.ch[c].coef[w * 128..w * 128 + 128], &mut self.s);
                let rise = &ws[if w == 0 { prev } else { shape }];
                let fall = &ws[shape];
                let at = 448 + 128 * w;
                for n in 0..128 {
                    z[at + n] += self.s[n] * rise[n];
                    z[at + 128 + n] += self.s[128 + n] * fall[127 - n];
                }
            }
        } else {
            self.imdct_long.run(&self.ch[c].coef, z);
            for n in 0..FRAME {
                z[n] *= match info.seq {
                    LONG_STOP if n < 448 => 0.0,
                    LONG_STOP if n < 576 => ws[prev][n - 448],
                    LONG_STOP => 1.0,
                    _ => wl[prev][n],
                };
            }
            for n in FRAME..2 * FRAME {
                z[n] *= match info.seq {
                    LONG_START if n < 1472 => 1.0,
                    LONG_START if n < 1600 => ws[shape][127 - (n - 1472)],
                    LONG_START => 0.0,
                    _ => wl[shape][2 * FRAME - 1 - n],
                };
            }
        }
        let s = &mut self.slots[slot];
        for n in 0..FRAME {
            s.pcm[n] = z[n] + s.overlap[n];
        }
        s.overlap.copy_from_slice(&z[FRAME..]);
        s.prev_shape = info.shape;
        let _ = ONLY_LONG;
        Ok(())
    }
}

/// The quantized values of one band (`out`, a multiple of 4 long) in codebook `cb`; returns
/// how many escapes it held.
fn spectral(book: &Book, cb: u8, b: &mut Bits<'_>, out: &mut [i32]) -> Result<usize, Error> {
    let mut escapes = 0;
    let signed = matches!(cb, 1 | 2 | 5 | 6);
    let (dim, modulo, offset) = match cb {
        1 | 2 => (4, 3, 1),
        3 | 4 => (4, 3, 0),
        5 | 6 => (2, 9, 4),
        7 | 8 => (2, 8, 0),
        9 | 10 => (2, 13, 0),
        _ => (2, 17, 0),
    };
    for chunk in out.chunks_mut(dim) {
        let mut idx = book.decode(b)? as i32;
        for k in (0..dim).rev() {
            chunk[k] = idx % modulo - offset;
            idx /= modulo;
        }
        if !signed {
            for v in chunk.iter_mut() {
                if *v != 0 && b.bit()? {
                    *v = -*v;
                }
            }
        }
        if cb == 11 {
            for v in chunk.iter_mut() {
                if v.unsigned_abs() == 16 {
                    let mut n = 4;
                    while b.bit()? {
                        n += 1;
                        if n > 12 {
                            return Err(Error::Malformed("escape too long"));
                        }
                    }
                    let e = (1 << n) + b.read(n)? as i32;
                    escapes += 1;
                    *v = if *v < 0 { -e } else { e };
                }
            }
        }
    }
    Ok(escapes)
}
