//! Amlogic G12/SM1 hardware random number generator (Banana Pi BPI-M5), registered as the
//! kernel entropy source like virtio-rng and `bcm2835-rng`.
//!
//! The device is one 32-bit read-only register (`compatible = "amlogic,meson-rng"`, 0xFF63_0218
//! on the M5, under nested buses, hence [`Fdt::translate_reg`]): each read returns a word. There
//! is no status bit, no interrupt, no configuration, and nothing documents how fast it refills
//! or how much entropy a word holds. Its bus clock is gate `RNG0` (HHI_GCLK_MPEG0 bit 12,
//! [`meson_clk::RNG0`]): U-Boot leaves it on (it seeds `kaslr-seed` from this RNG), but that is
//! an inference, so [`init`] sets it and logs what it found.
//!
//! # Read strategy (why it is this conservative)
//!
//! Nobody can watch this generator from here (no emulator), so `fill` trusts nothing about it:
//!
//! * **Condensed 8:1.** Every 32 output bytes are the SHA-256 of [`SAMPLE_WORDS`] = 64 raw
//!   words (256 bytes). The CSPRNG gets full-entropy-looking bytes as long as the 64 words hold
//!   256 bits of min-entropy between them, i.e. 4 bits per 32-bit word. A seed is only 32 bytes
//!   once a minute, so the cost (64 register reads) is irrelevant.
//! * **Never the same reading twice.** Each `fill` reads and discards one word first (the
//!   register may still hold a word the previous call consumed), and a word equal to the one
//!   read just before it is taken as "not refilled yet": it is dropped, `fill` sleeps
//!   [`STALE_WAIT_US`] and reads again. Reads are also paced [`PACE_US`] apart, so a generator
//!   that refills slowly is sampled after it moved. At most [`MAX_STALE_WAITS`] such waits per
//!   call (about 0.1 s): a generator that stops changing makes `fill` give up.
//! * **Health check on every sample** ([`check_sample`], pure, self-tested): the 64 words must
//!   be pairwise distinct (catches constants and short cycles), every bit position must take
//!   both values (catches stuck or unconnected data lines, and counters), and the count of one
//!   bits must be within 8 standard deviations of half (catches gross bias). For a working
//!   generator a false alarm has a probability under 1e-6 per sample.
//! * **Fail closed.** Any failure ends `fill` early with the bytes already produced from good
//!   samples (usually 0). `random.rs` treats a short read as a failed (re)seed: no seed, no
//!   output. [`init`] also checks one sample before registering, so a dead generator (clock
//!   off, all zeros or all ones on the bus) is never registered at all.
//!
//! A clock that is off cannot be mistaken for randomness: the gate must read back set (else no
//! registration), and a generator without its clock returns a fixed value (the bus default or
//! the last word), which the stale wait and the health check refuse.
//!
//! What this cannot detect: a generator whose output is a deterministic but scrambled sequence
//! (e.g. an LFSR without a physical noise source). No black-box test can; the SHA-256 condensing
//! and the CSPRNG's mixing are the defence, and the generator is only one seed input.
//!
//! `fill` sleeps, so it may only be called from thread context (its only caller, `random.rs`,
//! seeds under a sleeping mutex). It returns 0 if called with IRQs masked or before the
//! scheduler runs.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use vibe_crypto::hash::{Hash, Sha256};
use vibe_crypto::zeroize::Zeroize;

use crate::drivers::entropy::{self, EntropySource};
use crate::drivers::meson_clk;
use crate::dtb::Fdt;
use crate::mm::mmio::MmioRegion;
use crate::{info, mm, warn};

const COMPATIBLE: &str = "amlogic,meson-rng";
/// Raw words condensed into one 32-byte output block.
pub const SAMPLE_WORDS: usize = 64;
/// Sleep between two reads.
pub const PACE_US: u64 = 20;
/// Sleep after reading a word equal to the previous one.
pub const STALE_WAIT_US: u64 = 1000;
/// Waits for a changed word allowed per `fill` call.
pub const MAX_STALE_WAITS: u32 = 100;
/// Allowed distance of the one-bit count from half of the sample's bits (8 sigma: the count
/// of 2048 fair bits has a standard deviation of sqrt(2048)/2 = 22.6).
const BIAS_BOUND: u32 = 181;

/// Why a sample was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defect {
    /// Fewer words than [`SAMPLE_WORDS`].
    TooShort,
    /// Two words are equal (a constant, a stuck register or a short cycle).
    Repeated,
    /// These bit positions never change across the sample (ones: stuck at 0 or 1).
    StuckBits(u32),
    /// The number of one bits is too far from half.
    Biased(u32),
    /// The register stopped changing (the stale-wait budget ran out).
    Stalled,
}

/// The health check every sample must pass before it is used. Pure, so the self-tests feed it
/// fixed inputs.
pub fn check_sample(words: &[u32]) -> Result<(), Defect> {
    if words.len() < SAMPLE_WORDS {
        return Err(Defect::TooShort);
    }
    for (i, a) in words.iter().enumerate() {
        if words[i + 1..].contains(a) {
            return Err(Defect::Repeated);
        }
    }
    let (any, all) = words
        .iter()
        .fold((0u32, u32::MAX), |(o, a), &w| (o | w, a & w));
    let stuck = !any | all;
    if stuck != 0 {
        return Err(Defect::StuckBits(stuck));
    }
    let ones: u32 = words.iter().map(|w| w.count_ones()).sum();
    let half = words.len() as u32 * 16;
    if ones.abs_diff(half) > BIAS_BOUND {
        return Err(Defect::Biased(ones));
    }
    Ok(())
}

/// What `fill` asks of the hardware between reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
    /// Between two reads ([`PACE_US`]).
    Pace,
    /// The word did not change ([`STALE_WAIT_US`]).
    Stale,
}

/// Collects `raw.len()` words, each different from the word read just before it. `pause`
/// returns false when the call's wait budget is spent; then this returns false.
fn collect(
    raw: &mut [u32],
    prev: &mut u32,
    read: &mut dyn FnMut() -> u32,
    pause: &mut dyn FnMut(Pause) -> bool,
) -> bool {
    let mut i = 0;
    while i < raw.len() {
        if !pause(Pause::Pace) {
            return false;
        }
        let w = read();
        if w == *prev {
            if !pause(Pause::Stale) {
                return false;
            }
            continue;
        }
        *prev = w;
        raw[i] = w;
        i += 1;
    }
    true
}

/// The body of `fill`, independent of the hardware: `read` returns the register's value,
/// `pause` sleeps (false: give up). Returns the number of bytes written, short on any failure,
/// and the failure.
fn fill_from(
    out: &mut [u8],
    read: &mut dyn FnMut() -> u32,
    pause: &mut dyn FnMut(Pause) -> bool,
) -> (usize, Option<Defect>) {
    let mut raw = [0u32; SAMPLE_WORDS];
    // Discarded: it may be the word the previous call ended with.
    let mut prev = read();
    let mut done = 0;
    let mut defect = None;
    while done < out.len() {
        let r = if collect(&mut raw, &mut prev, read, pause) {
            check_sample(&raw)
        } else {
            Err(Defect::Stalled)
        };
        if let Err(e) = r {
            defect = Some(e);
            break;
        }
        let mut h = Sha256::new();
        for w in &raw {
            h.update(&w.to_le_bytes());
        }
        let mut d = h.finalize();
        let n = (out.len() - done).min(d.len());
        out[done..done + n].copy_from_slice(&d[..n]);
        d.zeroize();
        done += n;
    }
    raw.zeroize();
    prev.zeroize();
    (done, defect)
}

struct MesonRng {
    reg: MmioRegion,
}

impl MesonRng {
    /// `fill_from` on the hardware: sleeps between reads, bounded by [`MAX_STALE_WAITS`].
    fn fill_hw(&self, out: &mut [u8]) -> (usize, Option<Defect>) {
        let mut stale = 0;
        let reg = self.reg;
        fill_from(out, &mut || reg.read32(0), &mut |p| {
            let us = match p {
                Pause::Pace => PACE_US,
                Pause::Stale => {
                    if stale >= MAX_STALE_WAITS {
                        return false;
                    }
                    stale += 1;
                    STALE_WAIT_US
                }
            };
            crate::sched::sleep(Duration::from_micros(us));
            true
        })
    }
}

/// Finds the generator in the device tree, turns its clock on, checks a first sample and
/// registers it as the entropy source. Returns whether it did. Call from thread context (the
/// `meson-rng` late-init stage). Silent on machines without the node.
pub fn init(fdt: &Fdt) -> bool {
    let Some(node) = fdt.find_available(COMPATIBLE).next() else {
        return false;
    };
    let Some((pa, len)) = fdt.translate_reg(&node).next() else {
        warn!("meson-rng: node without a translatable reg");
        return false;
    };
    if len < 4 {
        warn!("meson-rng: reg at {:#x} too small ({} bytes)", pa, len);
        return false;
    }
    let was_on = match meson_clk::enable(meson_clk::RNG0) {
        Ok(on) => on,
        Err(e) => {
            warn!("meson-rng: cannot enable its clock gate ({:?})", e);
            return false;
        }
    };
    if !was_on {
        // Nothing documents a settling time after ungating; the stale wait covers more, this
        // just avoids spending it.
        crate::sched::sleep(Duration::from_millis(1));
    }
    let Ok(reg) = mm::ioremap(pa as usize, 4) else {
        warn!("meson-rng: cannot map {:#x}", pa);
        return false;
    };
    let rng = MesonRng { reg };
    let mut probe = [0u8; 32];
    let (got, defect) = rng.fill_hw(&mut probe);
    probe.zeroize();
    if got != probe.len() {
        warn!(
            "meson-rng: generator at {:#x} failed its health check ({:?}; clock gate was {}): not used",
            pa,
            defect,
            if was_on { "on" } else { "off" }
        );
        return false;
    }
    let d: &'static MesonRng = alloc::boxed::Box::leak(alloc::boxed::Box::new(rng));
    entropy::register(d);
    info!(
        "meson-rng: entropy source ready at {:#x} (clock gate was {})",
        pa,
        if was_on { "on" } else { "off, enabled" }
    );
    true
}

impl EntropySource for MesonRng {
    fn fill(&self, out: &mut [u8]) -> usize {
        if !crate::sched::is_started() || !crate::arch::cpu::irqs_enabled() {
            return 0;
        }
        let (got, defect) = self.fill_hw(out);
        // Once: an unseeded CSPRNG retries on every request, and says nothing itself.
        if let Some(d) = defect
            && !WARNED.swap(true, Ordering::Relaxed)
        {
            warn!(
                "meson-rng: sample refused ({:?}); entropy request returned {} of {} bytes",
                d,
                got,
                out.len()
            );
        }
        got
    }
}

/// Whether a refused sample was already reported.
static WARNED: AtomicBool = AtomicBool::new(false);

// Self-tests: fixed inputs only (the generator itself exists on the M5 alone).

/// A fixed, well-mixed word sequence (xorshift64*, high halves) standing in for a good generator.
#[cfg(feature = "selftest")]
fn good_words(seed: u64) -> impl FnMut() -> u32 {
    let mut s = seed;
    move || {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
}

#[cfg(feature = "selftest")]
fn good_sample(seed: u64) -> [u32; SAMPLE_WORDS] {
    let mut g = good_words(seed);
    core::array::from_fn(|_| g())
}

/// A `pause` that never sleeps and allows `budget` stale waits.
#[cfg(feature = "selftest")]
fn budget(mut n: u32) -> impl FnMut(Pause) -> bool {
    move |p| match p {
        Pause::Pace => true,
        Pause::Stale if n > 0 => {
            n -= 1;
            true
        }
        Pause::Stale => false,
    }
}

crate::ktest!(
    fn meson_rng_check_accepts_good_samples() {
        for seed in [1, 0x9E37_79B9_7F4A_7C15, 0xDEAD_BEEF_0BAD_F00D] {
            assert_eq!(check_sample(&good_sample(seed)), Ok(()));
        }
    }
);

crate::ktest!(
    fn meson_rng_check_refuses_constants() {
        assert_eq!(check_sample(&[0; SAMPLE_WORDS]), Err(Defect::Repeated));
        assert_eq!(
            check_sample(&[u32::MAX; SAMPLE_WORDS]),
            Err(Defect::Repeated)
        );
        assert_eq!(
            check_sample(&[0xDEAD_BEEF; SAMPLE_WORDS]),
            Err(Defect::Repeated)
        );
        // A two-word cycle, and one repeat far apart.
        let alt: [u32; SAMPLE_WORDS] =
            core::array::from_fn(|i| if i % 2 == 0 { 0x1234_5678 } else { 0x9ABC_DEF0 });
        assert_eq!(check_sample(&alt), Err(Defect::Repeated));
        let mut s = good_sample(7);
        s[60] = s[3];
        assert_eq!(check_sample(&s), Err(Defect::Repeated));
        assert_eq!(
            check_sample(&good_sample(7)[..SAMPLE_WORDS - 1]),
            Err(Defect::TooShort)
        );
    }
);

crate::ktest!(
    fn meson_rng_check_refuses_stuck_bits_and_bias() {
        let mut s = good_sample(3);
        for w in &mut s {
            *w &= !(1 << 5);
        }
        assert_eq!(check_sample(&s), Err(Defect::StuckBits(1 << 5)));
        let mut s = good_sample(3);
        for w in &mut s {
            *w |= 0x8000_0000;
        }
        assert_eq!(check_sample(&s), Err(Defect::StuckBits(0x8000_0000)));
        // A counter: distinct words, high bits never move.
        let ctr: [u32; SAMPLE_WORDS] = core::array::from_fn(|i| 0x100 + i as u32);
        assert!(matches!(check_sample(&ctr), Err(Defect::StuckBits(_))));
        // Each bit one a quarter of the time: distinct, nothing stuck, but biased.
        let (a, b) = (good_sample(11), good_sample(12));
        let s: [u32; SAMPLE_WORDS] = core::array::from_fn(|i| a[i] & b[i]);
        assert!(matches!(check_sample(&s), Err(Defect::Biased(_))));
    }
);

crate::ktest!(
    fn meson_rng_fill_fails_closed_on_dead_generators() {
        let mut out = [0u8; 32];
        // All zeros (a gated clock reading as 0), all ones, the same word: nothing comes out and
        // the stale budget is what ends it.
        for v in [0u32, u32::MAX, 0x5A5A_5A5A] {
            let mut stale = 0;
            let mut pause = |p: Pause| {
                stale += (p == Pause::Stale) as u32;
                stale <= MAX_STALE_WAITS
            };
            assert_eq!(
                fill_from(&mut out, &mut || v, &mut pause),
                (0, Some(Defect::Stalled))
            );
            assert_eq!(stale, MAX_STALE_WAITS + 1);
        }
        // Alternating words get past the stale filter, not the health check.
        let mut t = false;
        let mut alt = || {
            t = !t;
            if t { 0x1111_2222 } else { 0x3333_4444 }
        };
        assert_eq!(
            fill_from(&mut out, &mut alt, &mut budget(MAX_STALE_WAITS)),
            (0, Some(Defect::Repeated))
        );
        // A counter is not random either.
        let mut c = 0u32;
        let mut ctr = || {
            c += 1;
            c
        };
        let r = fill_from(&mut out, &mut ctr, &mut budget(MAX_STALE_WAITS));
        assert!(matches!(r, (0, Some(Defect::StuckBits(_)))));
        assert_eq!(out, [0u8; 32]);
    }
);

crate::ktest!(
    fn meson_rng_fill_returns_short_when_the_generator_dies() {
        // Good for 1 + 64 words (the discarded first one and one sample), then stuck.
        let mut g = good_words(5);
        let mut n = 0;
        let mut last = 0;
        let mut dying = || {
            n += 1;
            if n <= 1 + SAMPLE_WORDS {
                last = g();
            }
            last
        };
        let mut out = [0u8; 100];
        assert_eq!(
            fill_from(&mut out, &mut dying, &mut budget(MAX_STALE_WAITS)),
            (32, Some(Defect::Stalled))
        );
        assert!(out[..32].iter().any(|&b| b != 0));
        assert_eq!(out[32..], [0u8; 68]);
    }
);

crate::ktest!(
    fn meson_rng_fill_condenses_good_words() {
        let mut a = [0u8; 100];
        assert_eq!(
            fill_from(&mut a, &mut good_words(9), &mut budget(0)),
            (100, None)
        );
        let mut b = [0u8; 100];
        assert_eq!(
            fill_from(&mut b, &mut good_words(10), &mut budget(0)),
            (100, None)
        );
        assert_ne!(a, b);
        assert_ne!(a[..32], a[32..64]);
        // The first output block is the SHA-256 of words 1..=64 (word 0 is discarded).
        let mut g = good_words(9);
        g();
        let mut h = Sha256::new();
        for _ in 0..SAMPLE_WORDS {
            h.update(&g().to_le_bytes());
        }
        assert_eq!(a[..32], h.finalize());
        // Repeated words are skipped, not used: each word read twice gives the same output.
        let mut g = good_words(9);
        let (mut k, mut w) = (0u32, 0u32);
        let mut twice = || {
            if k % 2 == 0 {
                w = g();
            }
            k += 1;
            w
        };
        let mut c = [0u8; 100];
        assert_eq!(
            fill_from(&mut c, &mut twice, &mut budget(1000)),
            (100, None)
        );
        assert_eq!(a, c);
    }
);
