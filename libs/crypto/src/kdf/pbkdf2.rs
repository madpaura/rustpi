//! PBKDF2 with HMAC-SHA-256 (RFC 8018 section 5.2): a password to a key (or a stored check
//! value), slowed by `iterations`. For checking a user's password against a stored hash.

use crate::hash::Sha256;
use crate::mac::Hmac;
use crate::zeroize::Zeroize;

/// Fills `out` with PBKDF2-HMAC-SHA-256(`password`, `salt`, `iterations`).
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    // The keyed state once (two compressions saved per iteration: half the work).
    let keyed = Hmac::<Sha256>::new(password);
    for (i, chunk) in out.chunks_mut(32).enumerate() {
        let block = i as u32 + 1;
        let mut m = keyed.clone();
        m.update(salt);
        m.update(&block.to_be_bytes());
        let mut u: [u8; 32] = m.finalize().as_bytes().try_into().expect("32 bytes");
        let mut t = u;
        for _ in 1..iterations.max(1) {
            let mut m = keyed.clone();
            m.update(&u);
            let next = m.finalize();
            u.copy_from_slice(next.as_bytes());
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= b;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
        u.zeroize();
        t.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> [u8; 32] {
        let mut b = [0u8; 32];
        for (i, c) in s.as_bytes().chunks(2).enumerate() {
            b[i] = u8::from_str_radix(core::str::from_utf8(c).unwrap(), 16).unwrap();
        }
        b
    }

    #[test]
    fn known_answers() {
        // The usual PBKDF2-HMAC-SHA256 vectors ("password", "salt").
        for (n, want) in [
            (1, "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"),
            (2, "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"),
            (4096, "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"),
        ] {
            let mut out = [0u8; 32];
            pbkdf2_sha256(b"password", b"salt", n, &mut out);
            assert_eq!(out, hex(want), "{n} iterations");
        }
    }
}
