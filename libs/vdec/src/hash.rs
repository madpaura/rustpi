//! The picture hash the board test compares: 64-bit FNV-1a over the visible picture, luma rows
//! top to bottom (`width` bytes each), then NV12 chroma rows (`ceil(height / 2)` rows of
//! `2 * ceil(width / 2)` bytes, Cb and Cr interleaved). Padding (stride, coded size beyond the
//! crop) is never hashed. Not cryptographic: it finds a wrong picture, the byte comparison then
//! finds where.

const OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01B3;

#[derive(Clone, Copy, Debug)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Fnv {
        Fnv::new()
    }
}

impl Fnv {
    pub const fn new() -> Fnv {
        Fnv(OFFSET)
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
        self.0 = h;
    }

    pub const fn finish(&self) -> u64 {
        self.0
    }
}

/// The hash of a whole buffer (tests, the clips' expected values).
pub fn of(bytes: &[u8]) -> u64 {
    let mut h = Fnv::new();
    h.write(bytes);
    h.finish()
}
