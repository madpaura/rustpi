//! A server's own identity: its signing key ([`SigningKey`]) and a self-signed X.509 v3
//! certificate for it ([`self_signed`]), as a device serving TLS on a LAN has (no CA: the
//! client is shown the certificate's fingerprint to check).
//!
//! The certificate holds what clients require of a server's leaf: version 3, a random serial
//! number, a subject and issuer common name, a validity from a day before `now` with no
//! expiry date (RFC 5280 4.1.2.5's `99991231235959Z`), keyUsage digitalSignature, extKeyUsage
//! serverAuth, basicConstraints cA=FALSE, and a subjectAltName for the host name.

use alloc::vec::Vec;

use vibe_crypto::rand::CryptoRng;
use vibe_crypto::{ed25519, p256};

use crate::x509::scheme;

/// A key a server signs its CertificateVerify with. P-256 is what Windows clients take;
/// Ed25519 suits OpenSSL-based ones.
pub enum SigningKey {
    Ed25519(ed25519::SigningKey),
    EcdsaP256(p256::SigningKey),
}

impl SigningKey {
    /// The TLS 1.3 signature scheme it signs with.
    pub fn scheme(&self) -> u16 {
        match self {
            SigningKey::Ed25519(_) => scheme::ED25519,
            SigningKey::EcdsaP256(_) => scheme::ECDSA_SECP256R1_SHA256,
        }
    }

    /// Signs `msg` (the CertificateVerify content, or a certificate's to-be-signed part).
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self {
            SigningKey::Ed25519(k) => k.sign(msg).to_bytes().to_vec(),
            // ECDSA with SHA-256, DER (TLS's and X.509's form).
            SigningKey::EcdsaP256(k) => {
                let (sig, n) = k.sign(msg);
                sig[..n].to_vec()
            }
        }
    }

    /// The signature algorithm identifier (DER) of a certificate it signs.
    fn sig_algorithm(&self) -> Vec<u8> {
        match self {
            // id-Ed25519 1.3.101.112, no parameters (RFC 8410).
            SigningKey::Ed25519(_) => seq(&[0x06, 0x03, 0x2b, 0x65, 0x70]),
            // ecdsa-with-SHA256 1.2.840.10045.4.3.2, no parameters (RFC 5758).
            SigningKey::EcdsaP256(_) => {
                seq(&[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])
            }
        }
    }

    /// SubjectPublicKeyInfo (DER).
    fn spki(&self) -> Vec<u8> {
        let (alg, key): (Vec<u8>, Vec<u8>) = match self {
            SigningKey::Ed25519(k) => (
                seq(&[0x06, 0x03, 0x2b, 0x65, 0x70]),
                k.verifying_key().as_bytes().to_vec(),
            ),
            // id-ecPublicKey 1.2.840.10045.2.1 with prime256v1 1.2.840.10045.3.1.7; the
            // uncompressed point (RFC 5480).
            SigningKey::EcdsaP256(k) => (
                seq(&[
                    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
                    0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
                ]),
                k.public_key().to_vec(),
            ),
        };
        let mut v = alg;
        v.extend(bit_string(&key));
        seq(&v)
    }
}

// ---- DER ----------------------------------------------------------------------------------

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 4);
    v.push(tag);
    let n = body.len();
    if n < 0x80 {
        v.push(n as u8);
    } else if n < 0x100 {
        v.extend_from_slice(&[0x81, n as u8]);
    } else {
        v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
    }
    v.extend_from_slice(body);
    v
}

fn seq(body: &[u8]) -> Vec<u8> {
    tlv(0x30, body)
}

fn bit_string(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(b.len() + 1);
    v.push(0);
    v.extend_from_slice(b);
    tlv(0x03, &v)
}

fn octets(b: &[u8]) -> Vec<u8> {
    tlv(0x04, b)
}

/// A Name holding one common name.
fn name(cn: &str) -> Vec<u8> {
    // id-at-commonName 2.5.4.3, UTF8String.
    let mut atv = alloc::vec![0x06, 0x03, 0x55, 0x04, 0x03];
    atv.extend(tlv(0x0c, cn.as_bytes()));
    seq(&tlv(0x31, &seq(&atv)))
}

/// Civil date of a Unix day number (proleptic Gregorian), Howard Hinnant's algorithm.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// UTCTime (before 2050) or GeneralizedTime of a Unix time.
fn time(unix: u64) -> Vec<u8> {
    let (y, m, d) = civil((unix / 86_400) as i64);
    let s = unix % 86_400;
    let (hh, mm, ss) = (s / 3600, s / 60 % 60, s % 60);
    let mut t = alloc::format!("{:02}{:02}{:02}{:02}{:02}Z", m, d, hh, mm, ss);
    if (1950..2050).contains(&y) {
        t.insert_str(0, &alloc::format!("{:02}", y % 100));
        tlv(0x17, t.as_bytes())
    } else {
        t.insert_str(0, &alloc::format!("{:04}", y));
        tlv(0x18, t.as_bytes())
    }
}

/// An extension: id, critical, value (DER of the extension's own structure).
fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut v = tlv(0x06, oid);
    if critical {
        v.extend_from_slice(&[0x01, 0x01, 0xff]);
    }
    v.extend(octets(value));
    seq(&v)
}

/// A self-signed certificate (DER) for `key`, common name and DNS name `host`, valid from a
/// day before `now_unix`.
pub fn self_signed(key: &SigningKey, host: &str, now_unix: u64, rng: &mut dyn CryptoRng) -> Vec<u8> {
    let mut serial = [0u8; 16];
    rng.fill_bytes(&mut serial);
    serial[0] &= 0x7f; // positive
    serial[0] |= 0x40; // and no leading zero byte needed
    let mut tbs = Vec::new();
    tbs.extend(tlv(0xa0, &tlv(0x02, &[2])));
    tbs.extend(tlv(0x02, &serial));
    tbs.extend(key.sig_algorithm());
    tbs.extend(name(host));
    let mut validity = time(now_unix.saturating_sub(86_400));
    validity.extend(tlv(0x18, b"99991231235959Z"));
    tbs.extend(seq(&validity));
    tbs.extend(name(host));
    tbs.extend(key.spki());
    let mut exts = Vec::new();
    // basicConstraints (2.5.29.19): cA FALSE (an empty sequence).
    exts.extend(extension(&[0x55, 0x1d, 0x13], true, &seq(&[])));
    // keyUsage (2.5.29.15): digitalSignature (bit 0).
    exts.extend(extension(&[0x55, 0x1d, 0x0f], true, &[0x03, 0x02, 0x07, 0x80]));
    // extKeyUsage (2.5.29.37): id-kp-serverAuth 1.3.6.1.5.5.7.3.1.
    exts.extend(extension(
        &[0x55, 0x1d, 0x25],
        false,
        &seq(&[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]),
    ));
    // subjectAltName (2.5.29.17): dNSName [2].
    exts.extend(extension(&[0x55, 0x1d, 0x11], false, &seq(&tlv(0x82, host.as_bytes()))));
    tbs.extend(tlv(0xa3, &seq(&exts)));
    let tbs = seq(&tbs);
    let sig = key.sign(&tbs);
    let mut cert = tbs;
    cert.extend(key.sig_algorithm());
    cert.extend(bit_string(&sig));
    seq(&cert)
}
