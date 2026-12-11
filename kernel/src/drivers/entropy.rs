//! Kernel entropy source: virtio-rng, the Raspberry Pi's `bcm2835_rng` or the Banana Pi M5's
//! `meson_rng`, whichever the machine has (the first to register).

use crate::sync::Once;

pub trait EntropySource: Send + Sync {
    /// Fills `out` with random bytes from the host; returns how many were written (sleeps).
    fn fill(&self, out: &mut [u8]) -> usize;
}

static SOURCE: Once<&'static dyn EntropySource> = Once::new();

pub fn register(s: &'static dyn EntropySource) {
    let _ = SOURCE.set(s);
}

pub fn available() -> bool {
    SOURCE.get().is_some()
}

/// Fills `out` with random bytes. Returns the number of bytes written (0 without a source).
pub fn fill(out: &mut [u8]) -> usize {
    match SOURCE.get() {
        Some(s) => s.fill(out),
        None => 0,
    }
}
