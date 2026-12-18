//! NIST P-256 for **secret** values: key generation and ECDSA signing with SHA-256, in
//! constant time. (Verification, on public values, is [`crate::ecdsa`]'s; this module shares
//! none of its variable-time arithmetic.)
//!
//! Construction:
//! * Field and scalar arithmetic: four 64-bit limbs, Montgomery multiplication (CIOS, the
//!   same algorithm as [`crate::bigint`]) whose final subtraction is a masked select, additions
//!   and subtractions with masked corrections: no branch and no memory index depends on a
//!   secret. Inversions are Fermat's (`x^(m-2)`): the exponent is public, so the sequence of
//!   squarings and multiplications is the same for every `x`.
//! * Points: homogeneous projective coordinates and the complete addition formula of Renes,
//!   Costello and Batina (EUROCRYPT 2016, Algorithm 4, `a = -3`), used for doubling too: no
//!   exceptional cases, so no branch on the point.
//! * `k·G`: a fixed 4-bit window from the top (64 windows: four doublings and one addition
//!   each, always), the window's multiple of `G` chosen by scanning the whole 16-entry table
//!   with masks ([`CtSelect`]).
//! * ECDSA (FIPS 186-5 6.4.1) with the nonce of RFC 6979 (HMAC-SHA-256, deterministic: no
//!   randomness needed to sign, and a broken generator cannot leak the key). Signatures are
//!   DER `SEQUENCE { INTEGER r, INTEGER s }`, as TLS and X.509 carry them.
//!
//! Secret intermediates are erased when a signature is done ([`Zeroize`]); what the compiler
//! leaves in registers or spilled stack slots is not reached.

use crate::bigint::{Modulus, limbs_from_be_hex};
use crate::ct::{Choice, CtSelect, eq_u64};
use crate::hash::{Hash, Sha256};
use crate::mac::Hmac;
use crate::rand::CryptoRng;
use crate::zeroize::Zeroize;

type Fe = [u64; 4];

const P: Fe = limbs_from_be_hex("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
const N: Fe = limbs_from_be_hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
const B: Fe = limbs_from_be_hex("5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b");
const GX: Fe = limbs_from_be_hex("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");
const GY: Fe = limbs_from_be_hex("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5");

#[inline(always)]
fn mac(a: u64, b: u64, c: u64, carry: u64) -> (u64, u64) {
    let t = a as u128 + (b as u128) * (c as u128) + carry as u128;
    (t as u64, (t >> 64) as u64)
}

#[inline(always)]
fn adc(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let t = a as u128 + b as u128 + carry as u128;
    (t as u64, (t >> 64) as u64)
}

#[inline(always)]
fn sbb(a: u64, b: u64, borrow: u64) -> (u64, u64) {
    let t = (a as u128).wrapping_sub(b as u128 + borrow as u128);
    (t as u64, (t >> 127) as u64)
}

fn add4(a: &Fe, b: &Fe) -> (Fe, u64) {
    let mut r = [0; 4];
    let mut c = 0;
    for i in 0..4 {
        (r[i], c) = adc(a[i], b[i], c);
    }
    (r, c)
}

fn sub4(a: &Fe, b: &Fe) -> (Fe, u64) {
    let mut r = [0; 4];
    let mut c = 0;
    for i in 0..4 {
        (r[i], c) = sbb(a[i], b[i], c);
    }
    (r, c)
}

fn choice(bit: u64) -> Choice {
    Choice::from_bit(bit as u8)
}

/// Arithmetic modulo `p` or `n`, in Montgomery form (`R = 2^256`).
struct Field {
    m: Fe,
    m0inv: u64,
    r2: Fe,
}

impl Field {
    fn new(m: &Fe) -> Field {
        // -m^-1 mod 2^64 by Newton's iteration; R^2 mod m with the (public, variable-time)
        // general code: both depend on the public modulus only.
        let mut inv: u64 = 1;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(inv)));
        }
        let g = Modulus::new(m).expect("odd modulus");
        let r2 = g.to_mont(&g.one_mont());
        Field {
            m: *m,
            m0inv: inv.wrapping_neg(),
            r2,
        }
    }

    /// `a + b mod m` for `a, b < m`.
    fn add(&self, a: &Fe, b: &Fe) -> Fe {
        let (s, carry) = add4(a, b);
        let (d, borrow) = sub4(&s, &self.m);
        // d when the sum overflowed or is not below m.
        Fe::ct_select(choice(carry | (borrow ^ 1)), &d, &s)
    }

    /// `a - b mod m` for `a, b < m`.
    fn sub(&self, a: &Fe, b: &Fe) -> Fe {
        let (d, borrow) = sub4(a, b);
        let fix = Fe::ct_select(choice(borrow), &self.m, &[0; 4]);
        add4(&d, &fix).0
    }

    /// Montgomery product `a·b·R^-1 mod m` (CIOS) for `a, b < m`.
    fn mul(&self, a: &Fe, b: &Fe) -> Fe {
        let m = &self.m;
        let mut t = [0u64; 4];
        let mut t4: u64 = 0;
        for &bi in b.iter() {
            let mut c = 0;
            for j in 0..4 {
                (t[j], c) = mac(t[j], a[j], bi, c);
            }
            let (s, t5) = adc(t4, c, 0);
            t4 = s;
            let q = t[0].wrapping_mul(self.m0inv);
            let (_, mut c) = mac(t[0], q, m[0], 0);
            for j in 1..4 {
                (t[j - 1], c) = mac(t[j], q, m[j], c);
            }
            let (s, carry) = adc(t4, c, 0);
            t[3] = s;
            t4 = t5 + carry;
        }
        // t + t4·2^256 < 2m: subtract m when t4 is set or t >= m.
        let (d, borrow) = sub4(&t, m);
        Fe::ct_select(choice(t4 | (borrow ^ 1)), &d, &t)
    }

    fn to_mont(&self, a: &Fe) -> Fe {
        self.mul(a, &self.r2)
    }

    fn out_of_mont(&self, a: &Fe) -> Fe {
        self.mul(a, &[1, 0, 0, 0])
    }

    fn one(&self) -> Fe {
        self.to_mont(&[1, 0, 0, 0])
    }

    /// `a^(m-2)` (the inverse of a non-zero `a`), Montgomery form in and out. The exponent
    /// is public: the same operations for every `a`.
    fn invert(&self, a: &Fe) -> Fe {
        let mut e = self.m;
        e[0] -= 2;
        let mut r = self.one();
        for i in (0..256).rev() {
            r = self.mul(&r, &r);
            if (e[i / 64] >> (i % 64)) & 1 == 1 {
                r = self.mul(&r, a);
            }
        }
        r
    }

    /// `a mod m` for any 256-bit `a` (`m > 2^255`, so at most one subtraction).
    fn reduce(&self, a: &Fe) -> Fe {
        let (d, borrow) = sub4(a, &self.m);
        Fe::ct_select(choice(borrow ^ 1), &d, a)
    }
}

/// A point in projective coordinates (Montgomery form); `Z = 0` is the identity.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
}

impl Point {
    fn select(c: Choice, a: &Point, b: &Point) -> Point {
        Point {
            x: Fe::ct_select(c, &a.x, &b.x),
            y: Fe::ct_select(c, &a.y, &b.y),
            z: Fe::ct_select(c, &a.z, &b.z),
        }
    }
}

struct Curve {
    fp: Field,
    fnm: Field,
    b: Fe,
}

impl Curve {
    fn new() -> Curve {
        let fp = Field::new(&P);
        let b = fp.to_mont(&B);
        Curve {
            fp,
            fnm: Field::new(&N),
            b,
        }
    }

    fn identity(&self) -> Point {
        Point {
            x: [0; 4],
            y: self.fp.one(),
            z: [0; 4],
        }
    }

    fn generator(&self) -> Point {
        Point {
            x: self.fp.to_mont(&GX),
            y: self.fp.to_mont(&GY),
            z: self.fp.one(),
        }
    }

    /// `P + Q`, Renes–Costello–Batina Algorithm 4 (complete for `a = -3`).
    fn add(&self, p: &Point, q: &Point) -> Point {
        let f = &self.fp;
        let mul = |a: &Fe, b: &Fe| f.mul(a, b);
        let add = |a: &Fe, b: &Fe| f.add(a, b);
        let sub = |a: &Fe, b: &Fe| f.sub(a, b);
        let triple = |a: &Fe| add(&add(a, a), a);
        let xx = mul(&p.x, &q.x);
        let yy = mul(&p.y, &q.y);
        let zz = mul(&p.z, &q.z);
        let xy = sub(&mul(&add(&p.x, &p.y), &add(&q.x, &q.y)), &add(&xx, &yy));
        let yz = sub(&mul(&add(&p.y, &p.z), &add(&q.y, &q.z)), &add(&yy, &zz));
        let xz = sub(&mul(&add(&p.x, &p.z), &add(&q.x, &q.z)), &add(&xx, &zz));
        let bzz3 = triple(&sub(&xz, &mul(&self.b, &zz)));
        let yy_m = sub(&yy, &bzz3);
        let yy_p = add(&yy, &bzz3);
        let zz3 = triple(&zz);
        let bxz3 = triple(&sub(&mul(&self.b, &xz), &add(&zz3, &xx)));
        let xx3_m_zz3 = sub(&triple(&xx), &zz3);
        Point {
            x: sub(&mul(&yy_p, &xy), &mul(&yz, &bxz3)),
            y: add(&mul(&yy_p, &yy_m), &mul(&xx3_m_zz3, &bxz3)),
            z: add(&mul(&yy_m, &yz), &mul(&xy, &xx3_m_zz3)),
        }
    }

    /// `k·G` for a secret scalar `k` (plain limbs), in constant time.
    fn mul_g(&self, k: &Fe) -> Point {
        let g = self.generator();
        let mut table = [self.identity(); 16];
        for i in 1..16 {
            table[i] = self.add(&table[i - 1], &g);
        }
        let mut acc = self.identity();
        for w in (0..64).rev() {
            for _ in 0..4 {
                acc = self.add(&acc, &acc);
            }
            let bits = (k[w / 16] >> ((w % 16) * 4)) & 0xf;
            let mut t = self.identity();
            for (i, e) in table.iter().enumerate() {
                t = Point::select(eq_u64(i as u64, bits), e, &t);
            }
            acc = self.add(&acc, &t);
        }
        acc
    }

    /// The affine coordinates (plain limbs) of a point that is not the identity.
    fn affine(&self, p: &Point) -> (Fe, Fe) {
        let zi = self.fp.invert(&p.z);
        let x = self.fp.out_of_mont(&self.fp.mul(&p.x, &zi));
        let y = self.fp.out_of_mont(&self.fp.mul(&p.y, &zi));
        (x, y)
    }
}

fn from_be(b: &[u8; 32]) -> Fe {
    let mut r = [0u64; 4];
    for (i, limb) in r.iter_mut().enumerate() {
        let s = 32 - 8 * (i + 1);
        *limb = u64::from_be_bytes(b[s..s + 8].try_into().expect("8 bytes"));
    }
    r
}

fn to_be(a: &Fe) -> [u8; 32] {
    let mut b = [0u8; 32];
    for (i, limb) in a.iter().enumerate() {
        let s = 32 - 8 * (i + 1);
        b[s..s + 8].copy_from_slice(&limb.to_be_bytes());
    }
    b
}

fn is_zero(a: &Fe) -> bool {
    (a[0] | a[1] | a[2] | a[3]) == 0
}

/// `1 <= a < n` (a public answer: used to reject candidates).
fn in_range(a: &Fe) -> bool {
    !is_zero(a) && sub4(a, &N).1 == 1
}

/// A P-256 private key.
pub struct SigningKey {
    d: [u8; 32],
    public: [u8; 65],
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        self.d.zeroize();
    }
}

impl SigningKey {
    /// A key from its 32-byte big-endian scalar; `None` unless `1 <= d < n`.
    pub fn from_bytes(d: &[u8; 32]) -> Option<SigningKey> {
        let mut s = from_be(d);
        if !in_range(&s) {
            s.zeroize();
            return None;
        }
        let c = Curve::new();
        let (x, y) = c.affine(&c.mul_g(&s));
        s.zeroize();
        let mut public = [0u8; 65];
        public[0] = 0x04;
        public[1..33].copy_from_slice(&to_be(&x));
        public[33..].copy_from_slice(&to_be(&y));
        Some(SigningKey { d: *d, public })
    }

    /// A new key from `rng` (candidates outside `[1, n)` are drawn again).
    pub fn generate(rng: &mut dyn CryptoRng) -> SigningKey {
        loop {
            let mut d = [0u8; 32];
            rng.fill_bytes(&mut d);
            let k = SigningKey::from_bytes(&d);
            d.zeroize();
            if let Some(k) = k {
                return k;
            }
        }
    }

    /// The private scalar (to store the key).
    pub fn to_bytes(&self) -> [u8; 32] {
        self.d
    }

    /// The public key: an uncompressed SEC 1 point `04 || X || Y`.
    pub fn public_key(&self) -> &[u8; 65] {
        &self.public
    }

    /// ECDSA with SHA-256 over `msg`: `(r, s)`, each 32 bytes big-endian.
    pub fn sign_raw(&self, msg: &[u8]) -> ([u8; 32], [u8; 32]) {
        let mut h = Sha256::new();
        h.update(msg);
        let digest = h.finalize();
        self.sign_digest(&digest)
    }

    /// ECDSA over a SHA-256 digest.
    pub fn sign_digest(&self, digest: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
        let c = Curve::new();
        let fnm = &c.fnm;
        let e = fnm.reduce(&from_be(digest));
        let mut d = from_be(&self.d);
        let mut nonce = Rfc6979::new(&self.d, &to_be(&e));
        loop {
            let mut k = nonce.next();
            let (x, _) = c.affine(&c.mul_g(&k));
            let r = fnm.reduce(&x);
            if is_zero(&r) {
                k.zeroize();
                continue;
            }
            // s = k^-1 (e + r·d) mod n, in the Montgomery domain.
            let km = fnm.to_mont(&k);
            let kinv = fnm.invert(&km);
            let rd = fnm.mul(&fnm.to_mont(&r), &fnm.to_mont(&d));
            let sum = fnm.add(&fnm.to_mont(&e), &rd);
            let s = fnm.out_of_mont(&fnm.mul(&kinv, &sum));
            k.zeroize();
            if is_zero(&s) {
                continue;
            }
            d.zeroize();
            return (to_be(&r), to_be(&s));
        }
    }

    /// ECDSA with SHA-256, DER `SEQUENCE { INTEGER r, INTEGER s }`: the buffer and the
    /// signature's length in it.
    pub fn sign(&self, msg: &[u8]) -> ([u8; MAX_DER], usize) {
        let (r, s) = self.sign_raw(msg);
        der_signature(&r, &s)
    }
}

/// The longest DER signature: two 33-byte integers with their headers, in a sequence.
pub const MAX_DER: usize = 2 + 2 * (2 + 33);

/// `SEQUENCE { INTEGER r, INTEGER s }` from two 32-byte big-endian values: the buffer and
/// the length used.
pub fn der_signature(r: &[u8; 32], s: &[u8; 32]) -> ([u8; MAX_DER], usize) {
    let mut out = [0u8; MAX_DER];
    let mut n = 2;
    for v in [r, s] {
        let mut i = 0;
        while i < 31 && v[i] == 0 {
            i += 1;
        }
        let pad = v[i] & 0x80 != 0;
        out[n] = 0x02;
        out[n + 1] = (32 - i + pad as usize) as u8;
        n += 2;
        if pad {
            out[n] = 0;
            n += 1;
        }
        out[n..n + 32 - i].copy_from_slice(&v[i..]);
        n += 32 - i;
    }
    out[0] = 0x30;
    out[1] = (n - 2) as u8;
    (out, n)
}

/// RFC 6979's deterministic nonces (section 3.2) with HMAC-SHA-256, for a 256-bit order:
/// `int2octets(x)` is the key's 32 bytes, `bits2octets(h)` the digest reduced mod `n`.
struct Rfc6979 {
    k: [u8; 32],
    v: [u8; 32],
    first: bool,
}

impl Rfc6979 {
    fn new(x: &[u8; 32], h: &[u8; 32]) -> Rfc6979 {
        let mut k = [0u8; 32];
        let mut v = [1u8; 32];
        for tag in [0u8, 1] {
            let mut m = Hmac::<Sha256>::new(&k);
            m.update(&v);
            m.update(&[tag]);
            m.update(x);
            m.update(h);
            k.copy_from_slice(m.finalize().as_bytes());
            let t = Hmac::<Sha256>::mac(&k, &v);
            v.copy_from_slice(t.as_bytes());
        }
        Rfc6979 { k, v, first: true }
    }

    /// The next candidate `k` in `[1, n)`.
    fn next(&mut self) -> Fe {
        loop {
            if !self.first {
                let mut m = Hmac::<Sha256>::new(&self.k);
                m.update(&self.v);
                m.update(&[0]);
                self.k.copy_from_slice(m.finalize().as_bytes());
                let t = Hmac::<Sha256>::mac(&self.k, &self.v);
                self.v.copy_from_slice(t.as_bytes());
            }
            self.first = false;
            let t = Hmac::<Sha256>::mac(&self.k, &self.v);
            self.v.copy_from_slice(t.as_bytes());
            let k = from_be(&self.v);
            if in_range(&k) {
                return k;
            }
        }
    }
}

impl Drop for Rfc6979 {
    fn drop(&mut self) {
        self.k.zeroize();
        self.v.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex32(s: &str) -> [u8; 32] {
        to_be(&limbs_from_be_hex::<4>(s))
    }

    /// RFC 6979 A.2.5: P-256, SHA-256.
    const X: &str = "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";

    #[test]
    fn public_key_of_the_rfc_key() {
        let k = SigningKey::from_bytes(&hex32(X)).unwrap();
        let p = k.public_key();
        assert_eq!(p[1..33], hex32("60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6"));
        assert_eq!(p[33..], hex32("7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"));
    }

    #[test]
    fn rfc6979_vectors() {
        let k = SigningKey::from_bytes(&hex32(X)).unwrap();
        for (msg, r, s) in [
            (
                &b"sample"[..],
                "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716",
                "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
            ),
            (
                &b"test"[..],
                "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367",
                "019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083",
            ),
        ] {
            let (gr, gs) = k.sign_raw(msg);
            assert_eq!((gr, gs), (hex32(r), hex32(s)), "{:?}", core::str::from_utf8(msg));
        }
    }

    #[test]
    fn signatures_verify() {
        let mut rng = crate::rand::Csprng::new(&[7; 32]);
        for i in 0..20u8 {
            let k = SigningKey::generate(&mut rng);
            let msg = [i; 37];
            let (sig, n) = k.sign(&msg);
            let sig = &sig[..n];
            let vk = crate::ecdsa::p256::VerifyingKey::from_sec1_bytes(k.public_key()).unwrap();
            let sig = crate::ecdsa::p256::Signature::from_der(sig).expect("DER signature");
            vk.verify_sha256_vartime(&msg, &sig).expect("verifies");
            let mut bad = msg;
            bad[0] ^= 1;
            assert!(vk.verify_sha256_vartime(&bad, &sig).is_err());
        }
        assert!(SigningKey::from_bytes(&[0; 32]).is_none());
        assert!(SigningKey::from_bytes(&to_be(&N)).is_none());
    }

    #[test]
    fn field_arithmetic_matches_the_general_code() {
        let f = Field::new(&P);
        let g = Modulus::new(&P).unwrap();
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..1000 {
            let mut v = [0u64; 4];
            let mut w = [0u64; 4];
            for i in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                v[i] = x;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                w[i] = x;
            }
            let (a, b) = (f.reduce(&v), f.reduce(&w));
            assert_eq!(f.mul(&a, &b), g.mul(&a, &b));
            assert_eq!(f.add(&a, &b), g.add(&a, &b));
            assert_eq!(f.sub(&a, &b), g.sub(&a, &b));
        }
    }
}
