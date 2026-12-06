//! `f64` helpers for building tables (`core` has no `sin`/`sqrt`/... without `std`). Accurate
//! to about 1e-15 over the ranges used; only run when a decoder is made.

pub const PI: f64 = core::f64::consts::PI;

fn floor(x: f64) -> f64 {
    let t = x as i64 as f64;
    if t > x { t - 1.0 } else { t }
}

/// Sine and cosine: reduced to [-pi/4, pi/4], then Taylor series.
pub fn sin_cos(a: f64) -> (f64, f64) {
    // a = q * pi/2 + r, |r| <= pi/4.
    let q = floor(a / (PI / 2.0) + 0.5);
    let r = a - q * (PI / 2.0);
    let r2 = r * r;
    let mut s = r;
    let mut c = 1.0;
    let (mut ts, mut tc) = (r, 1.0);
    for k in 1..12 {
        let k = k as f64;
        ts *= -r2 / ((2.0 * k) * (2.0 * k + 1.0));
        tc *= -r2 / ((2.0 * k - 1.0) * (2.0 * k));
        s += ts;
        c += tc;
    }
    match (q as i64).rem_euclid(4) {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

pub fn sin(a: f64) -> f64 {
    sin_cos(a).0
}

#[cfg(test)]
pub fn cos(a: f64) -> f64 {
    sin_cos(a).1
}

pub fn sqrt(x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut y = f64::from_bits((x.to_bits() >> 1) + 0x1ff8_0000_0000_0000);
    for _ in 0..6 {
        y = 0.5 * (y + x / y);
    }
    y
}

pub fn cbrt(x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    // A guess from the exponent, then Newton.
    let mut y = f64::from_bits(x.to_bits() / 3 + 0x2a9f_7893_782d_a1ce);
    for _ in 0..8 {
        y -= (y * y * y - x) / (3.0 * y * y);
    }
    y
}

/// 2^n for an integer `n` (|n| < 1000).
pub fn exp2i(n: i32) -> f64 {
    f64::from_bits(((n + 1023) as u64) << 52)
}

/// 2^(n/4).
pub fn exp2_quarter(n: i32) -> f64 {
    let r = sqrt(sqrt(2.0));
    let frac = [1.0, r, r * r, r * r * r];
    exp2i(n.div_euclid(4)) * frac[n.rem_euclid(4) as usize]
}

/// The modified Bessel function of the first kind, order 0 (for the KBD window).
pub fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let h = x / 2.0;
    for k in 1..60 {
        term *= h / k as f64;
        sum += term * term;
        if term * term < sum * 1e-17 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_are_accurate() {
        for i in -400..400 {
            let a = i as f64 * 0.05;
            let (s, c) = sin_cos(a);
            assert!((s * s + c * c - 1.0).abs() < 1e-13, "{a}");
        }
        assert!((sin(PI / 6.0) - 0.5).abs() < 1e-14);
        assert!((cos(PI / 3.0) - 0.5).abs() < 1e-14);
        assert!((sqrt(2.0) * sqrt(2.0) - 2.0).abs() < 1e-14);
        for v in [1.0, 8.0, 27.0, 1000.0, 8191.0, 0.001] {
            let c = cbrt(v);
            assert!((c * c * c - v).abs() < v * 1e-13, "{v}");
        }
        assert_eq!(exp2i(10), 1024.0);
        assert!((exp2_quarter(-6) - 0.353_553_390_593_273_8).abs() < 1e-14);
        assert!((bessel_i0(1.0) - 1.266_065_877_752_008).abs() < 1e-13);
    }
}
