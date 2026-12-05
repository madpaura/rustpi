//! ChaCha20 (Bernstein; RFC 8439 section 2.3–2.4), in both state layouts:
//!
//! * [`ChaCha20`] — the IETF layout of RFC 8439: 32-bit block counter (word 12), 96-bit
//!   nonce (words 13–15). Used by the RFC 8439 AEAD and TLS.
//! * [`ChaCha20Legacy`] — Bernstein's original layout: 64-bit counter (words 12–13), 64-bit
//!   nonce (words 14–15). Used by OpenSSH's `chacha20-poly1305@openssh.com`, which encrypts
//!   the packet length with one key at counter 0 and the payload with another at counter 1,
//!   the nonce being the packet sequence number.
//!
//! The core is 20 rounds (10 column + diagonal double rounds) of add-rotate-xor on 32-bit
//! words: no tables, no data-dependent branches, constant time by construction. Streaming:
//! keystream bytes left over from a partial block are used by the next call. The counter
//! never wraps: a call that would need a block past the last counter value fails with
//! [`Error::KeystreamExhausted`] and changes nothing. On aarch64 with NEON, runs of four or more
//! whole blocks are computed four at a time (one 32-bit state word per lane of sixteen vectors:
//! the same add-rotate-xor, still constant time); the result is the same keystream.

use crate::error::{Error, Result};
use crate::zeroize::Zeroize;

const SIGMA: [u32; 4] = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]; // "expand 32-byte k"

#[inline(always)]
fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

/// The ChaCha20 block function: 20 rounds, then the input added back. Returns 64 bytes.
pub(crate) fn block(input: &[u32; 16], out: &mut [u8; 64]) {
    let mut x = *input;
    for _ in 0..10 {
        quarter_round(&mut x, 0, 4, 8, 12);
        quarter_round(&mut x, 1, 5, 9, 13);
        quarter_round(&mut x, 2, 6, 10, 14);
        quarter_round(&mut x, 3, 7, 11, 15);
        quarter_round(&mut x, 0, 5, 10, 15);
        quarter_round(&mut x, 1, 6, 11, 12);
        quarter_round(&mut x, 2, 7, 8, 13);
        quarter_round(&mut x, 3, 4, 9, 14);
    }
    for (i, o) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        o.copy_from_slice(&x[i].wrapping_add(input[i]).to_le_bytes());
    }
    x.zeroize();
}

fn key_words(key: &[u8; 32], state: &mut [u32; 16]) {
    state[..4].copy_from_slice(&SIGMA);
    for (i, c) in key.as_chunks::<4>().0.iter().enumerate() {
        state[4 + i] = u32::from_le_bytes(*c);
    }
}

/// Keystream engine shared by both layouts. `wide` selects the 64-bit counter.
struct Core {
    state: [u32; 16],
    ks: [u8; 64],
    /// Bytes of `ks` already used (64 = none left).
    used: usize,
    /// Blocks that can still be generated, counting the one at `state`'s counter (up to
    /// 2^64 for the 64-bit counter, hence `u128`). At 0 the counter is not advanced again.
    blocks_left: u128,
    wide: bool,
}

impl Core {
    fn counter(&self) -> u64 {
        if self.wide {
            self.state[12] as u64 | (self.state[13] as u64) << 32
        } else {
            self.state[12] as u64
        }
    }

    fn set_counter(&mut self, c: u64) {
        self.state[12] = c as u32;
        if self.wide {
            self.state[13] = (c >> 32) as u32;
        }
    }

    fn next_block(&mut self, out: &mut [u8; 64]) {
        debug_assert!(self.blocks_left > 0);
        block(&self.state, out);
        self.blocks_left -= 1;
        if self.blocks_left > 0 {
            let c = self.counter().wrapping_add(1);
            self.set_counter(c);
        }
    }

    /// XORs keystream into whole 64-byte blocks four at a time with NEON while the counter
    /// advances by four and stays in range (`blocks_left > 4`: the last ones keep the scalar
    /// path's exact counter handling). Returns how many blocks it did.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    fn neon_blocks(&mut self, blocks: &mut [[u8; 64]]) -> usize {
        let mut done = 0;
        let mut ks4 = [0u8; 256];
        while blocks.len() - done >= 4 && self.blocks_left > 4 {
            // SAFETY: this build has NEON (`cfg(target_feature = "neon")`).
            unsafe { neon::blocks4(&self.state, self.wide, &mut ks4) };
            self.blocks_left -= 4;
            let c = self.counter().wrapping_add(4);
            self.set_counter(c);
            for (b, k) in blocks[done..done + 4]
                .iter_mut()
                .zip(ks4.as_chunks::<64>().0)
            {
                for (d, k) in b.iter_mut().zip(k) {
                    *d ^= k;
                }
            }
            done += 4;
        }
        ks4.zeroize();
        done
    }

    fn available(&self) -> u128 {
        (64 - self.used) as u128 + self.blocks_left * 64
    }

    fn apply(&mut self, data: &mut [u8]) -> Result<()> {
        self.apply_with(data, cfg!(all(target_arch = "aarch64", target_feature = "neon")))
    }

    /// [`Core::apply`], with or without the four-block NEON path.
    fn apply_with(&mut self, mut data: &mut [u8], neon: bool) -> Result<()> {
        if data.len() as u128 > self.available() {
            return Err(Error::KeystreamExhausted);
        }
        if self.used < 64 {
            let n = (64 - self.used).min(data.len());
            for (d, k) in data[..n].iter_mut().zip(&self.ks[self.used..]) {
                *d ^= k;
            }
            self.used += n;
            data = &mut data[n..];
        }
        let mut ks = [0u8; 64];
        let (blocks, rest) = data.as_chunks_mut::<64>();
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        let done = if neon { self.neon_blocks(blocks) } else { 0 };
        #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
        let done = {
            let _ = neon;
            0
        };
        for b in &mut blocks[done..] {
            self.next_block(&mut ks);
            for (d, k) in b.iter_mut().zip(&ks) {
                *d ^= k;
            }
        }
        ks.zeroize();
        if !rest.is_empty() {
            let mut ks = [0u8; 64];
            self.next_block(&mut ks);
            self.ks = ks;
            ks.zeroize();
            for (d, k) in rest.iter_mut().zip(&self.ks) {
                *d ^= k;
            }
            self.used = rest.len();
        }
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.state.zeroize();
        self.ks.zeroize();
    }
}

/// ChaCha20 with the RFC 8439 layout (32-bit counter, 96-bit nonce).
pub struct ChaCha20(Core);

impl ChaCha20 {
    pub const KEY_LEN: usize = 32;
    pub const NONCE_LEN: usize = 12;

    /// Starts the keystream at block `counter` (RFC 8439 encryption starts at 1; the AEAD
    /// uses block 0 for the Poly1305 key).
    pub fn new(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> Self {
        let mut state = [0u32; 16];
        key_words(key, &mut state);
        state[12] = counter;
        for (i, c) in nonce.as_chunks::<4>().0.iter().enumerate() {
            state[13 + i] = u32::from_le_bytes(*c);
        }
        ChaCha20(Core {
            state,
            ks: [0; 64],
            used: 64,
            blocks_left: (1u128 << 32) - counter as u128,
            wide: false,
        })
    }

    /// XORs the next `data.len()` keystream bytes into `data` (encrypts or decrypts).
    pub fn apply_keystream(&mut self, data: &mut [u8]) -> Result<()> {
        self.0.apply(data)
    }

    /// [`ChaCha20::apply_keystream`] with the NEON path on or off (benchmarks).
    #[doc(hidden)]
    pub fn apply_keystream_with(&mut self, data: &mut [u8], neon: bool) -> Result<()> {
        self.0.apply_with(data, neon)
    }
}

/// ChaCha20 with Bernstein's original layout (64-bit counter, 64-bit nonce).
pub struct ChaCha20Legacy(Core);

impl ChaCha20Legacy {
    pub const KEY_LEN: usize = 32;
    pub const NONCE_LEN: usize = 8;

    pub fn new(key: &[u8; 32], nonce: &[u8; 8], counter: u64) -> Self {
        let mut state = [0u32; 16];
        key_words(key, &mut state);
        state[12] = counter as u32;
        state[13] = (counter >> 32) as u32;
        state[14] = u32::from_le_bytes(nonce[..4].try_into().unwrap());
        state[15] = u32::from_le_bytes(nonce[4..].try_into().unwrap());
        ChaCha20Legacy(Core {
            state,
            ks: [0; 64],
            used: 64,
            blocks_left: (1u128 << 64) - counter as u128,
            wide: true,
        })
    }

    pub fn apply_keystream(&mut self, data: &mut [u8]) -> Result<()> {
        self.0.apply(data)
    }
}

/// Four consecutive ChaCha20 blocks with NEON.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use core::arch::aarch64::*;

    use crate::zeroize::Zeroize;

    #[inline]
    #[target_feature(enable = "neon")]
    fn rotl<const L: i32, const R: i32>(x: uint32x4_t) -> uint32x4_t {
        vsriq_n_u32::<R>(vshlq_n_u32::<L>(x), x)
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn qr(x: &mut [uint32x4_t; 16], a: usize, b: usize, c: usize, d: usize) {
        x[a] = vaddq_u32(x[a], x[b]);
        x[d] = vreinterpretq_u32_u16(vrev32q_u16(vreinterpretq_u16_u32(veorq_u32(x[d], x[a]))));
        x[c] = vaddq_u32(x[c], x[d]);
        x[b] = rotl::<12, 20>(veorq_u32(x[b], x[c]));
        x[a] = vaddq_u32(x[a], x[b]);
        x[d] = rotl::<8, 24>(veorq_u32(x[d], x[a]));
        x[c] = vaddq_u32(x[c], x[d]);
        x[b] = rotl::<7, 25>(veorq_u32(x[b], x[c]));
    }

    /// The blocks at counters c, c+1, c+2, c+3 of `input` (word 12, carrying into word 13 for
    /// the 64-bit counter when `wide`), as 256 keystream bytes.
    #[target_feature(enable = "neon")]
    pub(super) fn blocks4(input: &[u32; 16], wide: bool, out: &mut [u8; 256]) {
        let mut x = [vdupq_n_u32(0); 16];
        for (v, &w) in x.iter_mut().zip(input) {
            *v = vdupq_n_u32(w);
        }
        let lanes: [u32; 4] = [0, 1, 2, 3];
        // SAFETY: four u32 readable at `lanes`.
        x[12] = vaddq_u32(x[12], unsafe { vld1q_u32(lanes.as_ptr()) });
        if wide {
            // Lanes whose low word wrapped carry into the high word (all-ones mask = -1).
            let carry = vcltq_u32(x[12], vdupq_n_u32(input[12]));
            x[13] = vsubq_u32(x[13], carry);
        }
        let start = x;
        for _ in 0..10 {
            qr(&mut x, 0, 4, 8, 12);
            qr(&mut x, 1, 5, 9, 13);
            qr(&mut x, 2, 6, 10, 14);
            qr(&mut x, 3, 7, 11, 15);
            qr(&mut x, 0, 5, 10, 15);
            qr(&mut x, 1, 6, 11, 12);
            qr(&mut x, 2, 7, 8, 13);
            qr(&mut x, 3, 4, 9, 14);
        }
        let mut words = [[0u32; 4]; 16];
        for (i, w) in words.iter_mut().enumerate() {
            // SAFETY: four u32 writable at `w`.
            unsafe { vst1q_u32(w.as_mut_ptr(), vaddq_u32(x[i], start[i])) };
        }
        for (j, block) in out.as_chunks_mut::<64>().0.iter_mut().enumerate() {
            for (i, o) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *o = words[i][j].to_le_bytes();
            }
        }
        for w in words.iter_mut() {
            w.zeroize();
        }
    }
}

/// Compares the NEON keystream with the scalar one for both layouts, random keys, nonces,
/// counters (wrapping the 64-bit counter's low word too) and lengths. Test builds only (the
/// userspace suite runs it on the target).
#[cfg(any(test, feature = "testing"))]
pub fn neon_check(rounds: u32) -> core::result::Result<(), &'static str> {
    let mut seed = 0x9e37_79b9u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for r in 0..rounds {
        let mut key = [0u8; 32];
        key.iter_mut().for_each(|b| *b = rnd() as u8);
        let len = (rnd() % 1500) as usize;
        let mut a = [0u8; 1500];
        a.iter_mut().for_each(|b| *b = rnd() as u8);
        let mut b = a;
        if r % 2 == 0 {
            let mut nonce = [0u8; 12];
            nonce.iter_mut().for_each(|b| *b = rnd() as u8);
            let ctr = rnd() >> 4;
            let mut s = ChaCha20::new(&key, &nonce, ctr);
            let mut v = ChaCha20::new(&key, &nonce, ctr);
            // Two calls each, so a partial block carries over.
            let cut = len / 3;
            s.0.apply_with(&mut a[..cut], false).map_err(|_| "scalar")?;
            s.0.apply_with(&mut a[cut..len], false).map_err(|_| "scalar")?;
            v.0.apply_with(&mut b[..cut], true).map_err(|_| "neon")?;
            v.0.apply_with(&mut b[cut..len], true).map_err(|_| "neon")?;
        } else {
            let mut nonce = [0u8; 8];
            nonce.iter_mut().for_each(|b| *b = rnd() as u8);
            // Near the low word's wrap now and then: the carry into the high word.
            let ctr = if r % 4 == 1 {
                0x0000_0001_ffff_fffc
            } else {
                (rnd() as u64) << 8
            };
            let mut s = ChaCha20Legacy::new(&key, &nonce, ctr);
            let mut v = ChaCha20Legacy::new(&key, &nonce, ctr);
            s.0.apply_with(&mut a[..len], false).map_err(|_| "scalar")?;
            v.0.apply_with(&mut b[..len], true).map_err(|_| "neon")?;
        }
        if a[..len] != b[..len] {
            return Err("ChaCha20: NEON keystream differs from the scalar one");
        }
    }
    Ok(())
}

/// Writes raw keystream (key, all-zero 96-bit nonce, blocks from `first_block`) into `out`,
/// which must fit in the remaining counter space. For the CSPRNG, whose keys are used once.
pub(crate) fn keystream_zero_nonce(key: &[u8; 32], first_block: u32, out: &mut [u8]) {
    debug_assert!(out.len() as u128 <= ((1u128 << 32) - first_block as u128) * 64);
    let mut state = [0u32; 16];
    key_words(key, &mut state);
    let mut ks = [0u8; 64];
    for (i, chunk) in out.chunks_mut(64).enumerate() {
        state[12] = first_block.wrapping_add(i as u32);
        block(&state, &mut ks);
        chunk.copy_from_slice(&ks[..chunk.len()]);
    }
    ks.zeroize();
    state.zeroize();
}
