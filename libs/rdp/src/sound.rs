//! The audio output channel, `rdpsnd` (MS-RDPEA): uncompressed 16-bit PCM to the client.
//!
//! [`Sound`] is the server's side. It starts: Server Audio Formats and Version (the PCM
//! formats of [`OFFERED`]) -> the client's formats (the ones it plays, and whether it plays
//! at all: `TSSNDCAPS_ALIVE`) -> Quality Mode (ignored) -> Training -> Training Confirm:
//! [`Sound::is_ready`]. Then each block of samples is a Wave2 PDU (client version 8 and up)
//! or a Wave Info PDU followed by a Wave PDU. The client's Wave Confirms are not needed: the
//! sender paces itself by its own clock. A stream whose format the client does not play is
//! converted ([`Convert`]) to the nearest one it does.
//!
//! Messages in and out are whole channel messages ([`crate::Session`] reassembles and cuts
//! them).

use alloc::vec::Vec;

use crate::wire::{Bad, Put, Reader, Res};

/// The channel's name.
pub const NAME: &str = "rdpsnd";

const SNDC_WAVE: u8 = 0x02;
const SNDC_WAVECONFIRM: u8 = 0x05;
const SNDC_TRAINING: u8 = 0x06;
const SNDC_FORMATS: u8 = 0x07;
const SNDC_QUALITYMODE: u8 = 0x0c;
const SNDC_WAVE2: u8 = 0x0d;
const WAVE_FORMAT_PCM: u16 = 1;
/// Client flag: it plays sound.
const TSSNDCAPS_ALIVE: u32 = 1;
/// Our protocol version: 8 has Wave2.
const VERSION: u16 = 8;
/// Formats a client may list (more are not read).
const MAX_FORMATS: usize = 64;
/// Sample bytes in one wave PDU (its body size is 16 bits).
pub const MAX_WAVE: usize = 32 * 1024;

/// The formats offered, all 16-bit PCM: (rate, channels).
pub const OFFERED: [(u32, u16); 6] = [
    (48000, 2),
    (44100, 2),
    (48000, 1),
    (44100, 1),
    (32000, 2),
    (22050, 2),
];

/// A 16-bit PCM format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// Our formats sent: waiting for the client's.
    Formats,
    /// Training sent: waiting for its confirm.
    Training,
    Ready,
    /// The client plays no PCM (or said it is not alive).
    Mute,
}

pub struct Sound {
    state: State,
    /// The client's list (what `wFormatNo` indexes); `None` for formats that are not 16-bit
    /// PCM.
    formats: Vec<Option<Format>>,
    version: u16,
    block: u8,
}

fn pdu(t: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + body.len());
    v.push(t);
    v.push(0);
    v.u16(body.len() as u16);
    v.extend_from_slice(body);
    v
}

fn audio_format(v: &mut Vec<u8>, f: Format) {
    let align = f.channels * 2;
    v.u16(WAVE_FORMAT_PCM);
    v.u16(f.channels);
    v.u32(f.rate);
    v.u32(f.rate * align as u32);
    v.u16(align);
    v.u16(16);
    v.u16(0);
}

impl Default for Sound {
    fn default() -> Self {
        Self::new()
    }
}

impl Sound {
    pub fn new() -> Sound {
        Sound {
            state: State::Idle,
            formats: Vec::new(),
            version: 0,
            block: 0,
        }
    }

    /// The first message: our formats and version.
    pub fn start(&mut self) -> Vec<u8> {
        self.state = State::Formats;
        let mut b = Vec::new();
        b.u32(0); // dwFlags
        b.u32(0); // dwVolume
        b.u32(0); // dwPitch
        b.u16(0); // wDGramPort: no UDP
        b.u16(OFFERED.len() as u16);
        b.push(0); // cLastBlockConfirmed
        b.u16(VERSION);
        b.push(0);
        for (rate, channels) in OFFERED {
            audio_format(&mut b, Format { rate, channels });
        }
        pdu(SNDC_FORMATS, &b)
    }

    /// Ready for samples: the client plays some of our formats and confirmed training.
    pub fn is_ready(&self) -> bool {
        self.state == State::Ready
    }

    /// The client said it plays none of our formats (or no sound at all).
    pub fn is_mute(&self) -> bool {
        self.state == State::Mute
    }

    /// A message from the client; returns the messages to send back.
    pub fn message(&mut self, m: &[u8], now_ms: u32) -> Res<Vec<Vec<u8>>> {
        let mut r = Reader::new(m);
        let t = r.u8()?;
        r.skip(1)?;
        let size = r.u16()? as usize;
        let body = r.take(size.min(r.left()))?;
        let mut out = Vec::new();
        match t {
            SNDC_FORMATS if self.state == State::Formats => {
                self.client_formats(body)?;
                if self.formats.iter().any(Option::is_some) && self.state != State::Mute {
                    let mut b = Vec::new();
                    b.u16(now_ms as u16);
                    b.u16(0); // wPackSize: no data
                    out.push(pdu(SNDC_TRAINING, &b));
                    self.state = State::Training;
                } else {
                    self.state = State::Mute;
                }
            }
            SNDC_TRAINING if self.state == State::Training => self.state = State::Ready,
            SNDC_QUALITYMODE | SNDC_WAVECONFIRM | SNDC_FORMATS | SNDC_TRAINING => {}
            _ => {}
        }
        Ok(out)
    }

    fn client_formats(&mut self, body: &[u8]) -> Res<()> {
        let mut r = Reader::new(body);
        let flags = r.u32()?;
        r.skip(4 + 4 + 2)?; // volume, pitch, UDP port
        let n = r.u16()? as usize;
        r.skip(1)?; // cLastBlockConfirmed
        self.version = r.u16()?;
        r.skip(1)?;
        if flags & TSSNDCAPS_ALIVE == 0 {
            self.state = State::Mute;
        }
        self.formats.clear();
        for _ in 0..n.min(MAX_FORMATS) {
            let tag = r.u16()?;
            let channels = r.u16()?;
            let rate = r.u32()?;
            r.skip(4 + 2)?; // nAvgBytesPerSec, nBlockAlign
            let bits = r.u16()?;
            let extra = r.u16()? as usize;
            r.skip(extra)?;
            let pcm = tag == WAVE_FORMAT_PCM
                && bits == 16
                && (1..=2).contains(&channels)
                && (8000..=192_000).contains(&rate);
            self.formats.push(pcm.then_some(Format { rate, channels }));
        }
        Ok(())
    }

    /// The client's format to send a `rate` x `channels` stream in: its number and the
    /// format. The same if the client plays it; else the same rate with other channels, else
    /// the highest rate in stereo, else anything.
    pub fn choose(&self, rate: u32, channels: u16) -> Option<(u16, Format)> {
        let list = || {
            self.formats
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.map(|f| (i as u16, f)))
        };
        let score = |f: &Format| {
            (
                f.rate == rate && f.channels == channels,
                f.rate == rate,
                f.channels == 2,
                f.rate,
            )
        };
        list().max_by_key(|(_, f)| score(f))
    }

    /// Messages carrying `pcm` (little-endian samples in the client's format number
    /// `format`, at most [`MAX_WAVE`] bytes): one Wave2, or a Wave Info and a Wave for older
    /// clients. `now_ms` is our clock in milliseconds.
    pub fn wave(&mut self, format: u16, pcm: &[u8], now_ms: u32) -> Res<Vec<Vec<u8>>> {
        if !self.is_ready() {
            return Err(Bad("sound not ready"));
        }
        if pcm.len() < 4 || pcm.len() > MAX_WAVE {
            return Err(Bad("wave size"));
        }
        self.block = self.block.wrapping_add(1);
        if self.version >= 8 {
            let mut b = Vec::with_capacity(12 + pcm.len());
            b.u16(now_ms as u16);
            b.u16(format);
            b.push(self.block);
            b.extend_from_slice(&[0; 3]);
            b.u32(now_ms);
            b.extend_from_slice(pcm);
            return Ok(alloc::vec![pdu(SNDC_WAVE2, &b)]);
        }
        // Wave Info: its body holds the first 4 sample bytes; its size counts all of them
        // (the client reads `size - 8` bytes of samples). The Wave PDU: 4 padding bytes in
        // place of those, then the rest.
        let mut info = Vec::with_capacity(16);
        info.push(SNDC_WAVE);
        info.push(0);
        info.u16((8 + pcm.len()) as u16);
        info.u16(now_ms as u16);
        info.u16(format);
        info.push(self.block);
        info.extend_from_slice(&[0; 3]);
        info.extend_from_slice(&pcm[..4]);
        let mut wave = Vec::with_capacity(pcm.len());
        wave.extend_from_slice(&[0; 4]);
        wave.extend_from_slice(&pcm[4..]);
        Ok(alloc::vec![info, wave])
    }
}

/// Converts 16-bit interleaved samples between rates (linear interpolation, carried across
/// blocks) and channel counts (mono doubled, stereo averaged), to little-endian bytes.
pub struct Convert {
    from: Format,
    to: Format,
    /// 32.32 fixed point: input frames per output frame.
    step: u64,
    /// Position of the next output frame, from the previous block's last frame (frame 0).
    pos: u64,
    /// The previous block's last frame.
    last: Option<(i32, i32)>,
}

impl Convert {
    pub fn new(from: Format, to: Format) -> Convert {
        Convert {
            from,
            to,
            step: ((from.rate as u64) << 32) / to.rate as u64,
            pos: 0,
            last: None,
        }
    }

    fn frame(&self, s: &[i16], i: usize) -> (i32, i32) {
        frame(self.from.channels, s, i)
    }

    fn put(&self, out: &mut Vec<u8>, (l, r): (i32, i32)) {
        if self.to.channels == 1 {
            out.extend_from_slice(&(((l + r) / 2) as i16).to_le_bytes());
        } else {
            out.extend_from_slice(&(l as i16).to_le_bytes());
            out.extend_from_slice(&(r as i16).to_le_bytes());
        }
    }

    /// Appends `input` converted.
    pub fn push(&mut self, input: &[i16], out: &mut Vec<u8>) {
        let n = input.len() / self.from.channels as usize;
        if n == 0 {
            return;
        }
        if self.from.rate == self.to.rate {
            for i in 0..n {
                let f = self.frame(input, i);
                self.put(out, f);
            }
            return;
        }
        // Frame k of [last, input...]: 0 is the previous block's last (or the first again).
        let last = self.last.unwrap_or_else(|| self.frame(input, 0));
        let ch = self.from.channels;
        let at = |k: usize| if k == 0 { last } else { frame(ch, input, k - 1) };
        loop {
            let k = (self.pos >> 32) as usize;
            if k + 1 > n {
                break;
            }
            let (a, b) = (at(k), at(k + 1));
            let frac = (self.pos & 0xffff_ffff) as i64;
            let mix = |x: i32, y: i32| (x as i64 + (((y - x) as i64 * frac) >> 32)) as i32;
            self.put(out, (mix(a.0, b.0), mix(a.1, b.1)));
            self.pos += self.step;
        }
        self.pos -= (n as u64) << 32;
        self.last = Some(self.frame(input, n - 1));
    }

    /// Forgets the previous block (a seek: the next samples do not follow on).
    pub fn reset(&mut self) {
        self.pos = 0;
        self.last = None;
    }
}

/// Frame `i` of interleaved samples with `channels` channels, as (left, right).
fn frame(channels: u16, s: &[i16], i: usize) -> (i32, i32) {
    if channels == 1 {
        (s[i] as i32, s[i] as i32)
    } else {
        (s[2 * i] as i32, s[2 * i + 1] as i32)
    }
}
