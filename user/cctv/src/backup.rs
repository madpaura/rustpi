//! Backups of the camera list with its passwords, sealed with a passphrase: PBKDF2-HMAC-SHA256
//! (RFC 8018) turns the passphrase and a random salt into a key, ChaCha20-Poly1305 (RFC 8439)
//! encrypts and authenticates the contents. A wrong passphrase or a changed byte is refused;
//! nothing about the cameras is readable without the passphrase.
//!
//! ```text
//! "VCCTVBK1" | iterations (u32 BE) | salt (16) | nonce (12) | ciphertext | tag (16)
//! plaintext: config length (u32 BE) | config text | count (u16 BE) | count x (id u32 BE, length
//!            u16 BE, password bytes)
//! ```

use alloc::string::String;
use alloc::vec::Vec;

use vibe_crypto::aead::chacha20poly1305::ChaCha20Poly1305;
use vibe_crypto::hash::Sha256;
use vibe_crypto::mac::hmac::Hmac;

use crate::config::{self, Camera};

pub const MAGIC: &[u8; 8] = b"VCCTVBK1";
/// The work factor written into new backups (about a second on a Raspberry Pi 3).
pub const ITERATIONS: u32 = 100_000;
/// Backups asking for more work than this are refused (a file cannot make us spin forever).
const MAX_ITERATIONS: u32 = 10_000_000;
const HEADER: usize = 8 + 4 + 16 + 12;
/// Passwords are kept within the secret store's record size.
const SECRET_MAX: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a backup of this app.
    NotABackup,
    /// The passphrase is wrong, or the file was changed.
    Refused,
    /// Authentic but not readable (a newer format?).
    Malformed,
}

/// PBKDF2-HMAC-SHA256 with one 32-byte block.
pub fn pbkdf2_sha256(passphrase: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut first = Hmac::<Sha256>::new(passphrase);
    first.update(salt);
    first.update(&1u32.to_be_bytes());
    let mut u: [u8; 32] = first.finalize().into_bytes();
    let mut out = u;
    for _ in 1..iterations {
        u = Hmac::<Sha256>::mac(passphrase, &u).into_bytes();
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

/// The cameras and their passwords (`(id, password)`) sealed with `passphrase`; `salt` and
/// `nonce` must be fresh random bytes.
pub fn seal(cams: &[Camera], secrets: &[(u32, Vec<u8>)], passphrase: &[u8], salt: [u8; 16], nonce: [u8; 12], iterations: u32) -> Vec<u8> {
    let conf = config::write(cams);
    let mut plain = Vec::new();
    plain.extend_from_slice(&(conf.len() as u32).to_be_bytes());
    plain.extend_from_slice(conf.as_bytes());
    let secrets: Vec<&(u32, Vec<u8>)> = secrets.iter().filter(|(_, p)| p.len() <= SECRET_MAX).collect();
    plain.extend_from_slice(&(secrets.len() as u16).to_be_bytes());
    for (id, p) in secrets {
        plain.extend_from_slice(&id.to_be_bytes());
        plain.extend_from_slice(&(p.len() as u16).to_be_bytes());
        plain.extend_from_slice(p);
    }
    let mut key = pbkdf2_sha256(passphrase, &salt, iterations);
    let aead = ChaCha20Poly1305::new(&key);
    key.fill(0);
    let mut out = Vec::with_capacity(HEADER + plain.len() + 16);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&iterations.to_be_bytes());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    let header = out.clone();
    let tag = aead.encrypt_in_place_detached(&nonce, &header, &mut plain).map(|t| t.into_bytes());
    out.extend_from_slice(&plain);
    plain.fill(0);
    out.extend_from_slice(&tag.unwrap_or([0; 16]));
    out
}

/// What a backup holds.
pub struct Contents {
    pub cams: Vec<Camera>,
    /// `(id, password)`; wiped when dropped.
    pub secrets: Vec<(u32, Vec<u8>)>,
}

impl Drop for Contents {
    fn drop(&mut self) {
        for (_, p) in self.secrets.iter_mut() {
            p.fill(0);
        }
    }
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Opens a backup with `passphrase`.
pub fn open(file: &[u8], passphrase: &[u8]) -> Result<Contents, Error> {
    if file.len() < HEADER + 16 || &file[..8] != MAGIC {
        return Err(Error::NotABackup);
    }
    let iterations = be32(file, 8).ok_or(Error::NotABackup)?;
    if iterations == 0 || iterations > MAX_ITERATIONS {
        return Err(Error::NotABackup);
    }
    let salt = &file[12..28];
    let nonce: [u8; 12] = file[28..40].try_into().map_err(|_| Error::NotABackup)?;
    let (body, tag) = file[HEADER..].split_at(file.len() - HEADER - 16);
    let tag: [u8; 16] = tag.try_into().map_err(|_| Error::NotABackup)?;
    let mut key = pbkdf2_sha256(passphrase, salt, iterations);
    let aead = ChaCha20Poly1305::new(&key);
    key.fill(0);
    let mut plain = body.to_vec();
    if aead.decrypt_in_place_detached(&nonce, &file[..HEADER], &mut plain, &tag).is_err() {
        plain.fill(0);
        return Err(Error::Refused);
    }
    let r = read(&plain);
    plain.fill(0);
    r.ok_or(Error::Malformed)
}

fn read(p: &[u8]) -> Option<Contents> {
    let n = be32(p, 0)? as usize;
    let conf = core::str::from_utf8(p.get(4..4 + n)?).ok()?;
    let (cams, _) = config::parse(conf);
    let mut at = 4 + n;
    let count = be16(p, at)?;
    at += 2;
    let mut out = Contents { cams, secrets: Vec::new() };
    for _ in 0..count {
        let id = be32(p, at)?;
        let len = be16(p, at + 4)?;
        let pw = p.get(at + 6..at + 6 + len)?.to_vec();
        out.secrets.push((id, pw));
        at += 6 + len;
    }
    (at == p.len()).then_some(out)
}

/// The suggested file name.
pub fn file_name() -> String {
    String::from("cctv-backup.vcb")
}
