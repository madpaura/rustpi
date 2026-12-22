//! SBC, the Bluetooth sub-band codec (A2DP specification, appendix B / section 12): the codec
//! every A2DP headset and speaker must take, and the wideband speech codec of the hands-free
//! profile (mSBC: [`Config::MSBC`]). Pure library, `f32`, no allocation, from the
//! specification.
//!
//! * [`Encoder`]: 16-bit PCM in (interleaved when stereo), frames out. The analysis filter
//!   bank, scale factors, joint stereo decided per sub-band, the bit allocation and the
//!   quantiser are the specification's.
//! * [`Decoder`]: frames in, 16-bit PCM out (the synthesis filter bank).
//! * [`Config`]: what a frame carries (a header) and its length.
//!
//! Every frame is checked against ffmpeg's decoder in the tests (`cargo test -p vibe-sbc --
//! --ignored`, needs `ffmpeg` with its SBC decoder).
#![no_std]
#![forbid(unsafe_code)]

mod bits;
pub mod msbc;
mod tables;

pub use bits::allocate;

/// Sampling frequencies (the header's 2-bit code is the index).
pub const RATES: [u32; 4] = [16_000, 32_000, 44_100, 48_000];

/// The frame header's sync word; mSBC's.
pub const SYNC: u8 = 0x9c;
pub const SYNC_MSBC: u8 = 0xad;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Mono = 0,
    DualChannel = 1,
    Stereo = 2,
    JointStereo = 3,
}

impl Mode {
    pub fn channels(self) -> usize {
        if self == Mode::Mono { 1 } else { 2 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    Loudness = 0,
    Snr = 1,
}

/// What a frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Index into [`RATES`].
    pub rate: u8,
    /// 4, 8, 12 or 16 (15 for mSBC).
    pub blocks: u8,
    pub mode: Mode,
    pub allocation: Allocation,
    /// 4 or 8.
    pub subbands: u8,
    /// 2..=250: the bits shared out over a block (per channel unless stereo/joint).
    pub bitpool: u8,
    /// An mSBC frame (fixed header, 15 blocks).
    pub msbc: bool,
}

impl Config {
    /// A2DP's "high quality" for 44.1 kHz stereo: joint stereo, 16 blocks, 8 sub-bands,
    /// loudness, bitpool 53 (328 kbit/s): what every sink takes.
    pub const HIGH_44100: Config = Config {
        rate: 2,
        blocks: 16,
        mode: Mode::JointStereo,
        allocation: Allocation::Loudness,
        subbands: 8,
        bitpool: 53,
        msbc: false,
    };
    /// HFP's wideband speech: 16 kHz mono, 15 blocks, 8 sub-bands, loudness, bitpool 26: 57
    /// bytes a frame, 7.5 ms.
    pub const MSBC: Config = Config {
        rate: 0,
        blocks: 15,
        mode: Mode::Mono,
        allocation: Allocation::Loudness,
        subbands: 8,
        bitpool: 26,
        msbc: true,
    };

    pub fn channels(&self) -> usize {
        self.mode.channels()
    }

    pub fn sample_rate(&self) -> u32 {
        RATES[self.rate as usize & 3]
    }

    /// PCM samples per channel in one frame.
    pub fn samples(&self) -> usize {
        self.blocks as usize * self.subbands as usize
    }

    /// Bytes in one frame (A2DP 12.9).
    pub fn frame_len(&self) -> usize {
        let (nb, ns, nch, bp) = (
            self.blocks as usize,
            self.subbands as usize,
            self.channels(),
            self.bitpool as usize,
        );
        let head = 4 + (4 * ns * nch).div_ceil(8);
        head + match self.mode {
            Mode::Mono | Mode::DualChannel => (nb * nch * bp).div_ceil(8),
            Mode::Stereo => (nb * bp).div_ceil(8),
            Mode::JointStereo => (ns + nb * bp).div_ceil(8),
        }
    }

    /// Bits per second at this configuration.
    pub fn bitrate(&self) -> u32 {
        (8 * self.frame_len() as u64 * self.sample_rate() as u64 / self.samples() as u64) as u32
    }

    /// Whether the values are ones a frame can carry.
    pub fn valid(&self) -> bool {
        let blocks_ok = if self.msbc {
            self.blocks == 15 && self.subbands == 8 && self.mode == Mode::Mono
        } else {
            matches!(self.blocks, 4 | 8 | 12 | 16)
        };
        let max_bp = match self.mode {
            Mode::Mono | Mode::DualChannel => 16 * self.subbands as u32,
            _ => 32 * self.subbands as u32,
        };
        blocks_ok
            && matches!(self.subbands, 4 | 8)
            && (2..=250).contains(&self.bitpool)
            && self.bitpool as u32 <= max_bp
    }

    /// The configuration in a frame's header (first 3 bytes); `None` if it is not a frame.
    pub fn from_header(h: &[u8]) -> Option<Config> {
        match *h.first()? {
            SYNC => {
                let b = *h.get(1)?;
                let c = Config {
                    rate: b >> 6,
                    blocks: 4 * (((b >> 4) & 3) + 1),
                    mode: [Mode::Mono, Mode::DualChannel, Mode::Stereo, Mode::JointStereo]
                        [(b >> 2) as usize & 3],
                    allocation: if b & 2 != 0 { Allocation::Snr } else { Allocation::Loudness },
                    subbands: if b & 1 != 0 { 8 } else { 4 },
                    bitpool: *h.get(2)?,
                    msbc: false,
                };
                c.valid().then_some(c)
            }
            SYNC_MSBC => Some(Config::MSBC),
            _ => None,
        }
    }

    /// The header's bytes 1 and 2 (after the sync word).
    fn header(&self) -> [u8; 2] {
        if self.msbc {
            return [0, 0];
        }
        let b = self.rate << 6
            | (self.blocks / 4 - 1) << 4
            | (self.mode as u8) << 2
            | (self.allocation as u8) << 1
            | (self.subbands == 8) as u8;
        [b, self.bitpool]
    }
}

/// CRC-8 of the header (bytes 1 and 2) and the bits after the CRC byte up to the end of the
/// scale factors: polynomial x^8 + x^4 + x^3 + x^2 + 1, initial value 0x0f.
fn crc8(header: [u8; 2], rest: &[u8], rest_bits: usize) -> u8 {
    let mut crc = 0x0fu8;
    let mut bit = |b: bool| {
        let top = crc & 0x80 != 0;
        crc <<= 1;
        if top != b {
            crc ^= 0x1d;
        }
    };
    for byte in header {
        for i in (0..8).rev() {
            bit(byte >> i & 1 != 0);
        }
    }
    for i in 0..rest_bits {
        bit(rest[i / 8] >> (7 - i % 8) & 1 != 0);
    }
    crc
}

/// The scale factor of sub-band samples whose largest magnitude is `max`: the smallest
/// `s` (0..=15) with `max < 2^(s + 1)`.
fn scale_factor(max: f32) -> u8 {
    let mut s = 0;
    while s < 15 && max >= (2u32 << s) as f32 {
        s += 1;
    }
    s
}

/// `cos` for the matrices (built once per coder): reduced to [-pi, pi], then Taylor.
fn cos(a: f64) -> f64 {
    let pi = core::f64::consts::PI;
    let mut x = a % (2.0 * pi);
    if x > pi {
        x -= 2.0 * pi;
    } else if x < -pi {
        x += 2.0 * pi;
    }
    let x2 = x * x;
    let (mut t, mut s) = (1.0, 1.0);
    for k in 1..24 {
        t *= -x2 / ((2 * k - 1) as f64 * (2 * k) as f64);
        s += t;
    }
    s
}

/// The encoder: one per stream (it keeps the filter bank's history).
pub struct Encoder {
    cfg: Config,
    /// Per channel, the last 10 x sub-bands input samples (newest first).
    x: [[f32; 80]; 2],
    /// Analysis matrix: `m[k][i] = cos((k + 0.5)(i - M/2) pi / M)`, i < 2M.
    m: [[f32; 16]; 8],
}

/// Most bytes a frame can take (8 sub-bands, 16 blocks, stereo, bitpool 250).
pub const MAX_FRAME: usize = 4 + 8 + (8usize + 16 * 250).div_ceil(8);

impl Encoder {
    /// `None` if the configuration is not valid.
    pub fn new(cfg: Config) -> Option<Self> {
        if !cfg.valid() {
            return None;
        }
        let mm = cfg.subbands as usize;
        let mut m = [[0f32; 16]; 8];
        for (k, row) in m.iter_mut().enumerate().take(mm) {
            for (i, v) in row.iter_mut().enumerate().take(2 * mm) {
                *v = cos((k as f64 + 0.5) * (i as f64 - mm as f64 / 2.0) * core::f64::consts::PI
                    / mm as f64) as f32;
            }
        }
        Some(Self {
            cfg,
            x: [[0.0; 80]; 2],
            m,
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// One block's sub-band samples for channel `ch` from `M` new PCM samples (in time order).
    fn analyse(&mut self, ch: usize, pcm: &[f32], out: &mut [f32]) {
        let mm = self.cfg.subbands as usize;
        let n = 10 * mm;
        let x = &mut self.x[ch];
        x.copy_within(0..n - mm, mm);
        // The newest sample first.
        for (i, s) in pcm.iter().take(mm).enumerate() {
            x[mm - 1 - i] = *s;
        }
        let c: &[f32] = if mm == 8 {
            &tables::PROTO_8
        } else {
            &tables::PROTO_4
        };
        let mut y = [0f32; 16];
        for (i, yi) in y.iter_mut().enumerate().take(2 * mm) {
            let mut acc = 0.0;
            for j in 0..5 {
                let k = i + j * 2 * mm;
                acc += c[k] * x[k];
            }
            *yi = acc;
        }
        for (k, o) in out.iter_mut().enumerate().take(mm) {
            let row = &self.m[k];
            let mut acc = 0.0;
            for i in 0..2 * mm {
                acc += row[i] * y[i];
            }
            *o = acc;
        }
    }

    /// Encodes one frame from `pcm` ([`Config::samples`] per channel, interleaved) into
    /// `out` (at least [`Config::frame_len`] bytes); returns the frame's length.
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> usize {
        let cfg = self.cfg;
        let (nb, mm, nch) = (cfg.blocks as usize, cfg.subbands as usize, cfg.channels());
        let len = cfg.frame_len();
        assert!(pcm.len() >= nb * mm * nch && out.len() >= len);
        // Sub-band samples [block][channel][band].
        let mut sb = [[[0f32; 8]; 2]; 16];
        let mut chan = [0f32; 8];
        for (b, blk) in sb.iter_mut().enumerate().take(nb) {
            for ch in 0..nch {
                for (i, v) in chan.iter_mut().enumerate().take(mm) {
                    *v = pcm[(b * mm + i) * nch + ch] as f32;
                }
                let mut o = [0f32; 8];
                self.analyse(ch, &chan, &mut o);
                blk[ch] = o;
            }
        }
        // Scale factors, then joint stereo where it pays (never the top band).
        let mut sf = [[0u8; 8]; 2];
        let peak = |sb: &[[[f32; 8]; 2]; 16], ch: usize, band: usize| {
            sb[..nb].iter().fold(0f32, |m, blk| m.max(blk[ch][band].abs()))
        };
        for (ch, row) in sf.iter_mut().enumerate().take(nch) {
            for (band, f) in row.iter_mut().enumerate().take(mm) {
                *f = scale_factor(peak(&sb, ch, band));
            }
        }
        let mut join = [false; 8];
        if cfg.mode == Mode::JointStereo {
            for band in 0..mm - 1 {
                let (mut pm, mut ps) = (0f32, 0f32);
                for blk in sb[..nb].iter() {
                    pm = pm.max(((blk[0][band] + blk[1][band]) / 2.0).abs());
                    ps = ps.max(((blk[0][band] - blk[1][band]) / 2.0).abs());
                }
                let (sm, ss) = (scale_factor(pm), scale_factor(ps));
                if (sm as u32 + ss as u32) < sf[0][band] as u32 + sf[1][band] as u32 {
                    join[band] = true;
                    sf[0][band] = sm;
                    sf[1][band] = ss;
                    for blk in sb[..nb].iter_mut() {
                        let (l, r) = (blk[0][band], blk[1][band]);
                        blk[0][band] = (l + r) / 2.0;
                        blk[1][band] = (l - r) / 2.0;
                    }
                }
            }
        }
        let alloc = bits::allocate(&cfg, &sf);

        // The frame: header, CRC placeholder, join bits, scale factors, samples.
        out[..len].fill(0);
        let header = cfg.header();
        out[0] = if cfg.msbc { SYNC_MSBC } else { SYNC };
        out[1] = header[0];
        out[2] = header[1];
        let mut w = bits::Writer::new(&mut out[4..len]);
        if cfg.mode == Mode::JointStereo {
            for j in join.iter().take(mm) {
                w.put(*j as u32, 1);
            }
        }
        for ch in sf.iter().take(nch) {
            for s in ch.iter().take(mm) {
                w.put(*s as u32, 4);
            }
        }
        let crc_bits = w.bits();
        for blk in sb[..nb].iter() {
            for ch in 0..nch {
                for band in 0..mm {
                    let nbits = alloc[ch][band];
                    if nbits == 0 {
                        continue;
                    }
                    let levels = ((1u32 << nbits) - 1) as f32;
                    let scale = (2u32 << sf[ch][band]) as f32;
                    let q = ((blk[ch][band] / scale + 1.0) * levels / 2.0) as i64;
                    w.put(q.clamp(0, levels as i64 - 1) as u32, nbits);
                }
            }
        }
        out[3] = crc8(header, &out[4..len], crc_bits);
        len
    }
}

/// Why a frame could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a frame header (or values no frame has).
    Header,
    /// Shorter than its header says.
    Truncated,
    /// The CRC does not match.
    Crc,
}

/// A sample rounded to the nearest 16-bit value (`core` has no `f32::round`).
pub fn to_i16(v: f32) -> i16 {
    let v = v.clamp(-32768.0, 32767.0);
    (if v >= 0.0 { v + 0.5 } else { v - 0.5 }) as i16
}

/// The decoder: one per stream (it keeps the synthesis filter bank's history).
pub struct Decoder {
    v: [[f32; 160]; 2],
    /// Synthesis matrix: `n[k][i] = cos((i + 0.5)(k + M/2) pi / M)`, k < 2M.
    n: [[f32; 8]; 16],
    m: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            v: [[0.0; 160]; 2],
            n: [[0.0; 8]; 16],
            m: 0,
        }
    }

    fn matrix(&mut self, mm: usize) {
        if self.m == mm {
            return;
        }
        self.m = mm;
        self.v = [[0.0; 160]; 2];
        for (k, row) in self.n.iter_mut().enumerate().take(2 * mm) {
            for (i, v) in row.iter_mut().enumerate().take(mm) {
                *v = cos((i as f64 + 0.5) * (k as f64 + mm as f64 / 2.0) * core::f64::consts::PI
                    / mm as f64) as f32;
            }
        }
    }

    /// One block of `M` sub-band samples of channel `ch` to `M` PCM samples.
    fn synthesise(&mut self, ch: usize, s: &[f32], out: &mut [f32]) {
        let mm = self.m;
        let v = &mut self.v[ch];
        v.copy_within(0..(20 - 2) * mm, 2 * mm);
        for k in 0..2 * mm {
            let row = &self.n[k];
            let mut acc = 0.0;
            for i in 0..mm {
                acc += row[i] * s[i];
            }
            v[k] = acc;
        }
        let d: &[f32] = if mm == 8 {
            &tables::PROTO_8
        } else {
            &tables::PROTO_4
        };
        let gain = -(mm as f32);
        for (j, o) in out.iter_mut().enumerate().take(mm) {
            let mut acc = 0.0;
            for i in 0..10 {
                // U from V: the first and last quarters of each 4M-sample group.
                let idx = j + mm * i;
                let u = if i % 2 == 0 {
                    v[(i / 2) * 4 * mm + j]
                } else {
                    v[(i / 2) * 4 * mm + 3 * mm + j]
                };
                acc += u * d[idx] * gain;
            }
            *o = acc;
        }
    }

    /// Decodes one frame from the start of `frame`: its configuration, the bytes it took, and
    /// the PCM (interleaved when stereo) in `pcm` (at least [`Config::samples`] x channels).
    pub fn decode(&mut self, frame: &[u8], pcm: &mut [i16]) -> Result<(Config, usize), Error> {
        let cfg = Config::from_header(frame).ok_or(Error::Header)?;
        let len = cfg.frame_len();
        let f = frame.get(..len).ok_or(Error::Truncated)?;
        let (nb, mm, nch) = (cfg.blocks as usize, cfg.subbands as usize, cfg.channels());
        assert!(pcm.len() >= nb * mm * nch);
        self.matrix(mm);
        let mut r = bits::Reader::new(&f[4..]);
        let mut join = [false; 8];
        if cfg.mode == Mode::JointStereo {
            for j in join.iter_mut().take(mm) {
                *j = r.get(1) != 0;
            }
        }
        let mut sf = [[0u8; 8]; 2];
        for ch in sf.iter_mut().take(nch) {
            for s in ch.iter_mut().take(mm) {
                *s = r.get(4) as u8;
            }
        }
        let header = if cfg.msbc { [0, 0] } else { [f[1], f[2]] };
        if crc8(header, &f[4..], r.bits()) != f[3] {
            return Err(Error::Crc);
        }
        let alloc = bits::allocate(&cfg, &sf);
        let mut sb = [[0f32; 8]; 2];
        let mut o = [0f32; 8];
        for b in 0..nb {
            for ch in 0..nch {
                for band in 0..mm {
                    let nbits = alloc[ch][band];
                    sb[ch][band] = if nbits == 0 {
                        0.0
                    } else {
                        let levels = ((1u32 << nbits) - 1) as f32;
                        let scale = (2u32 << sf[ch][band]) as f32;
                        let q = r.get(nbits) as f32;
                        scale * ((q * 2.0 + 1.0) / levels - 1.0)
                    };
                }
            }
            if cfg.mode == Mode::JointStereo {
                for band in 0..mm {
                    if join[band] {
                        let (m, s) = (sb[0][band], sb[1][band]);
                        sb[0][band] = m + s;
                        sb[1][band] = m - s;
                    }
                }
            }
            for ch in 0..nch {
                let s = sb[ch];
                self.synthesise(ch, &s, &mut o);
                for i in 0..mm {
                    pcm[(b * mm + i) * nch + ch] = to_i16(o[i]);
                }
            }
        }
        Ok((cfg, len))
    }
}

#[cfg(test)]
mod tests;
