//! G.711 (ITU-T): A-law and µ-law samples to 16-bit linear PCM, as cameras send sound over
//! RTP (payload types 8 and 0, 8 kHz mono).

/// One A-law byte.
pub fn alaw(a: u8) -> i16 {
    let a = a ^ 0x55;
    let t = ((a & 0x0f) as i32) << 4;
    let t = match (a & 0x70) >> 4 {
        0 => t + 8,
        1 => t + 0x108,
        seg => (t + 0x108) << (seg - 1),
    };
    (if a & 0x80 != 0 { t } else { -t }) as i16
}

/// One µ-law byte.
pub fn ulaw(u: u8) -> i16 {
    let u = !u;
    let t = ((((u & 0x0f) as i32) << 3) + 0x84) << ((u & 0x70) >> 4);
    (if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 }) as i16
}
