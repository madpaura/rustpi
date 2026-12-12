//! SHA-1 (FIPS 180-4). Only for the ONVIF WS-Security password digest cameras require: never
//! as a security primitive of our own (vibe-crypto leaves it out on purpose).

pub fn digest(parts: &[&[u8]]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let total: u64 = parts.iter().map(|p| p.len() as u64).sum();
    let mut block = [0u8; 64];
    let mut n = 0;
    let feed = |b: u8, h: &mut [u32; 5], block: &mut [u8; 64], n: &mut usize| {
        block[*n] = b;
        *n += 1;
        if *n == 64 {
            compress(h, block);
            *n = 0;
        }
    };
    for p in parts {
        for &b in *p {
            feed(b, &mut h, &mut block, &mut n);
        }
    }
    feed(0x80, &mut h, &mut block, &mut n);
    while n != 56 {
        feed(0, &mut h, &mut block, &mut n);
    }
    for b in total.wrapping_mul(8).to_be_bytes() {
        feed(b, &mut h, &mut block, &mut n);
    }
    let mut out = [0u8; 20];
    for (o, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *o = v.to_be_bytes();
    }
    out
}

fn compress(h: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 80];
    for (x, c) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *x = u32::from_be_bytes(*c);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *h;
    for (i, wi) in w.iter().enumerate() {
        let (f, k) = match i / 20 {
            0 => ((b & c) | (!b & d), 0x5A827999),
            1 => (b ^ c ^ d, 0x6ED9EBA1),
            2 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
            _ => (b ^ c ^ d, 0xCA62C1D6),
        };
        let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = t;
    }
    for (x, v) in h.iter_mut().zip([a, b, c, d, e]) {
        *x = x.wrapping_add(v);
    }
}
