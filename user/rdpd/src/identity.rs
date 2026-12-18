//! The server's TLS identity: a P-256 key (`/data/etc/rdp/key`, its 32-byte scalar) and a
//! self-signed certificate for it (`/data/etc/rdp/cert.der`), made on first start and kept,
//! so a client that trusted its fingerprint keeps trusting it. P-256: what Windows' Remote
//! Desktop takes; FreeRDP and Remmina too.

use alloc::vec::Vec;

use vibe_crypto::p256;
use vibe_crypto::rand::CryptoRng;
use vibe_rt::fs;
use vibe_rt::random::OsRng;

const DIR: &str = "/data/etc/rdp";
const KEY: &str = "/data/etc/rdp/key";
const CERT: &str = "/data/etc/rdp/cert.der";
/// The certificate's name.
const NAME: &str = "rustpi";

pub struct Identity {
    pub key: p256::SigningKey,
    pub cert: Vec<u8>,
}

/// SHA-256 of the certificate, as clients show it (`AA:BB:...`).
pub fn fingerprint(cert: &[u8]) -> alloc::string::String {
    use vibe_crypto::hash::{Hash, Sha256};
    let mut h = Sha256::new();
    h.update(cert);
    let d = h.finalize();
    let parts: Vec<alloc::string::String> = d.iter().map(|b| alloc::format!("{b:02X}")).collect();
    parts.join(":")
}

/// The saved identity, or a new one (saved).
pub fn load_or_create() -> Result<Identity, &'static str> {
    if let (Ok(k), Ok(cert)) = (fs::read(KEY), fs::read(CERT))
        && let Ok(k) = <[u8; 32]>::try_from(k.as_slice())
        && let Some(key) = p256::SigningKey::from_bytes(&k)
    {
        return Ok(Identity { key, cert });
    }
    if !vibe_rt::random::available() {
        return Err("no entropy source");
    }
    let mut rng = OsRng;
    let key = p256::SigningKey::generate(&mut rng);
    // Valid from now (or, without a clock, from 2026): it never expires.
    let now = vibe_rt::time::wall_clock_ns()
        .map(|ns| ns / 1_000_000_000)
        .unwrap_or(1_767_225_600);
    let tls_key = vibe_tls::SigningKey::EcdsaP256(
        p256::SigningKey::from_bytes(&key.to_bytes()).ok_or("key")?,
    );
    let cert = vibe_tls::self_signed(&tls_key, NAME, now, &mut rng as &mut dyn CryptoRng);
    let _ = fs::create_dir_all(DIR);
    fs::write(KEY, key.to_bytes()).map_err(|_| "cannot save the key")?;
    fs::write(CERT, &cert).map_err(|_| "cannot save the certificate")?;
    Ok(Identity { key, cert })
}
