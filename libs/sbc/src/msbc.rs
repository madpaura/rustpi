//! Wideband speech as a headset sends it (HFP): mSBC frames, each after a two-byte
//! synchronization header, in a byte stream cut anywhere. [`Reader`] finds the frames, decodes
//! them to 16 kHz mono and puts silence where frames were lost, so time stays right.

use crate::{Config, Decoder, SYNC_MSBC};

/// Samples a frame gives (7.5 ms).
pub const SAMPLES: usize = 120;
/// Header, frame, and the byte that fills it up to a packet.
const FRAME: usize = 57;
const UNIT: usize = 2 + FRAME;
/// The header's second byte, by sequence number.
const SEQ: [u8; 4] = [0x08, 0x38, 0xc8, 0xf8];

pub struct Reader {
    dec: Decoder,
    buf: [u8; UNIT],
    len: usize,
    next: Option<usize>,
    /// Frames decoded, and frames missing or damaged (silence instead).
    pub good: u32,
    pub lost: u32,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub fn new() -> Self {
        Self {
            dec: Decoder::new(),
            buf: [0; UNIT],
            len: 0,
            next: None,
            good: 0,
            lost: 0,
        }
    }

    /// Takes bytes of the stream; `out` gets the speech, a frame at a time.
    pub fn push(&mut self, data: &[u8], mut out: impl FnMut(&[i16; SAMPLES])) {
        for &b in data {
            self.buf[self.len] = b;
            self.len += 1;
            // Anything that cannot be a header is dropped byte by byte.
            while self.len > 0 && !self.starts_well() {
                self.buf.copy_within(1..self.len, 0);
                self.len -= 1;
            }
            if self.len == UNIT {
                self.frame(&mut out);
            }
        }
    }

    fn starts_well(&self) -> bool {
        let b = &self.buf[..self.len];
        b[0] == 0x01
            && b.get(1).is_none_or(|s| SEQ.contains(s))
            && b.get(2).is_none_or(|&s| s == SYNC_MSBC)
    }

    fn frame(&mut self, out: &mut impl FnMut(&[i16; SAMPLES])) {
        let seq = SEQ.iter().position(|&s| s == self.buf[1]).unwrap_or(0);
        let mut pcm = [0i16; SAMPLES];
        match self.dec.decode(&self.buf[2..], &mut pcm) {
            Ok((c, _)) if c == Config::MSBC => {
                // The sequence number tells how many frames (up to 3) are missing.
                let gap = self.next.map_or(0, |n| (seq + 4 - n) % 4);
                for _ in 0..gap {
                    self.lost += 1;
                    out(&[0; SAMPLES]);
                }
                self.next = Some((seq + 1) % 4);
                self.good += 1;
                out(&pcm);
                self.len = 0;
            }
            // Damaged, or not a header after all: look further. The gap in the numbers will
            // tell that a frame is missing.
            _ => {
                self.buf.copy_within(1..UNIT, 0);
                self.len = UNIT - 1;
                while self.len > 0 && !self.starts_well() {
                    self.buf.copy_within(1..self.len, 0);
                    self.len -= 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;
    use crate::{Encoder, MAX_FRAME};

    /// A 440 Hz tone as a headset would send it, and its frames.
    fn stream(frames: usize) -> Vec<[u8; 60]> {
        let mut e = Encoder::new(Config::MSBC).unwrap();
        (0..frames)
            .map(|f| {
                let pcm: Vec<i16> = (0..SAMPLES)
                    .map(|i| {
                        let t = (f * SAMPLES + i) as f32 / 16000.0;
                        ((t * 440.0 * std::f32::consts::TAU).sin() * 9000.0) as i16
                    })
                    .collect();
                let mut o = [0u8; MAX_FRAME];
                assert_eq!(e.encode(&pcm, &mut o), FRAME);
                let mut u = [0u8; 60];
                (u[0], u[1]) = (0x01, SEQ[f % 4]);
                u[2..59].copy_from_slice(&o[..FRAME]);
                u
            })
            .collect()
    }

    fn read(bytes: &[u8], piece: usize) -> (Vec<i16>, Reader) {
        let (mut r, mut pcm) = (Reader::new(), Vec::new());
        for c in bytes.chunks(piece) {
            r.push(c, |s| pcm.extend_from_slice(s));
        }
        (pcm, r)
    }

    #[test]
    fn a_stream_cut_anywhere() {
        let all = stream(40).concat();
        let (whole, r) = read(&all, 60);
        assert_eq!((whole.len(), r.good, r.lost), (40 * SAMPLES, 40, 0));
        // The tone comes out as loud as it went in.
        let peak = whole[1000..]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!((8000..10000).contains(&peak), "{peak}");
        for piece in [1, 7, 24, 48, 240] {
            assert!(read(&all, piece).0 == whole);
        }
        // Joined in the middle of a frame.
        assert_eq!(read(&all[31..], 60).1.good, 39);
    }

    #[test]
    fn lost_and_damaged_frames_become_silence() {
        let mut f = stream(40);
        f[20][30] ^= 0x55; // damaged: the checksum covers only the scale factors...
        f[20][5] ^= 0x55; // ...so this is the byte that counts
        f.remove(10);
        let (pcm, r) = read(&f.concat(), 60);
        assert_eq!((pcm.len(), r.good, r.lost), (40 * SAMPLES, 38, 2));
        assert!(pcm[10 * SAMPLES..11 * SAMPLES].iter().all(|&s| s == 0));
    }

    #[test]
    fn noise_is_not_speech() {
        let mut s = 1u32;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s >> 24) as u8
            })
            .collect();
        assert!(read(&noise, 60).1.good < 3);
    }
}
