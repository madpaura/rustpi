//! What TLS and SSH spend their time on: record/packet protection and the handshake's public
//! key operations.

use alloc::string::String;
use alloc::vec;
use core::hint::black_box;

use vibe_crypto::aead::{Aes128Gcm, ChaCha20Poly1305, ChaCha20Poly1305OpenSsh};
use vibe_crypto::ed25519::SigningKey;
use vibe_crypto::x25519;

use crate::{Opts, Report, rate};

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    let min = o.min_time();
    // TLS records are up to 16 KiB; sshd's packets up to 32 KiB.
    let mut rec = vec![0x17u8; 16 << 10];
    let nonce = [3u8; 12];

    let c = ChaCha20Poly1305::new(&[1u8; 32]);
    let v = rate(min, || {
        black_box(c.encrypt_in_place_detached(&nonce, b"hdr", &mut rec).ok());
        rec.len() as u64
    });
    r.add("crypto", "ChaCha20-Poly1305 (TLS), 16 KiB", v / 1e6, "MB/s");

    let g = Aes128Gcm::new(&[2u8; 16]);
    let v = rate(min, || {
        black_box(g.encrypt_in_place_detached(&nonce, b"hdr", &mut rec).ok());
        rec.len() as u64
    });
    r.add("crypto", "AES-128-GCM (TLS), 16 KiB", v / 1e6, "MB/s");

    let s = ChaCha20Poly1305OpenSsh::new(&[4u8; 64]);
    let mut pkt = vec![0u8; 4 + (32 << 10)];
    pkt[..4].copy_from_slice(&((32u32 << 10).to_be_bytes()));
    let mut seq = 0u32;
    let v = rate(min, || {
        black_box(s.seal_in_place(seq, &mut pkt).ok());
        seq = seq.wrapping_add(1);
        (pkt.len() - 4) as u64
    });
    r.add(
        "crypto",
        "chacha20-poly1305@openssh (SSH), 32 KiB",
        v / 1e6,
        "MB/s",
    );
    if r.stop() {
        return Ok(());
    }

    let k = [9u8; 32];
    let mut u = x25519::BASEPOINT;
    let v = rate(min, || {
        u = x25519::x25519_unchecked(&k, black_box(&u));
        1
    });
    r.add("crypto", "X25519 (key exchange)", v, "ops/s");

    let key = SigningKey::from_seed(&[5u8; 32]);
    let msg = [0x61u8; 64];
    let v = rate(min, || {
        black_box(key.sign(black_box(&msg)));
        1
    });
    r.add("crypto", "Ed25519 sign (SSH host key)", v, "ops/s");
    let sig = key.sign(&msg);
    let vk = key.verifying_key();
    let v = rate(min, || {
        black_box(vk.verify_vartime(black_box(&msg), &sig).is_ok());
        1
    });
    r.add("crypto", "Ed25519 verify", v, "ops/s");
    Ok(())
}
