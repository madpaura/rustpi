//! The inverse MDCT (ISO/IEC 14496-3 4.6.11.3.1) through a DCT-IV of half the size, computed with
//! a complex FFT of a quarter of the size:
//!
//! * DCT-IV, `u[m] = sum_k X[k] cos(pi/M (m + 1/2)(k + 1/2))`, `M = N/2`: pair the inputs as
//!   `t[j] = X[2j] + i X[M-1-2j]`, multiply by `e^(-i pi j / M)`, take an `M/2`-point FFT, multiply
//!   by `e^(-i pi (p + 1/4) / M)`; then `u[2p]` is the real part and `u[M-1-2p]` minus the
//!   imaginary part.
//! * IMDCT, `y[n] = 2/N sum_k X[k] cos(2 pi/N (n + n0)(k + 1/2))`, `n0 = (N/2 + 1)/2`: `y` is `u`
//!   unfolded with the DCT-IV's symmetries (`u[2M-1-m] = -u[m]`, `u[m+2M] = -u[m]`).

use alloc::vec::Vec;

use crate::math;

pub(crate) struct Imdct {
    /// DCT-IV size (`N/2`: 1024 or 128).
    m: usize,
    /// FFT twiddles `e^(-2 pi i k / (M/2))`, `k < M/4`.
    fft_tw: Vec<(f32, f32)>,
    /// Pre- and post-twiddles, `j < M/2`.
    pre: Vec<(f32, f32)>,
    post: Vec<(f32, f32)>,
    /// Bit-reversal permutation of `M/2` points.
    rev: Vec<u16>,
    buf: Vec<(f32, f32)>,
    u: Vec<f32>,
}

impl Imdct {
    /// For windows of `n` samples (2048 or 256).
    pub fn new(n: usize) -> Imdct {
        let m = n / 2;
        let h = m / 2;
        let tw = |a: f64| {
            let (s, c) = math::sin_cos(a);
            (c as f32, s as f32)
        };
        let fft_tw = (0..h / 2)
            .map(|k| tw(-2.0 * math::PI * k as f64 / h as f64))
            .collect();
        let pre = (0..h)
            .map(|j| tw(-math::PI * j as f64 / m as f64))
            .collect();
        let post = (0..h)
            .map(|p| tw(-math::PI * (p as f64 + 0.25) / m as f64))
            .collect();
        let bits = h.trailing_zeros();
        let rev = (0..h)
            .map(|i| ((i as u32).reverse_bits() >> (32 - bits)) as u16)
            .collect();
        Imdct {
            m,
            fft_tw,
            pre,
            post,
            rev,
            buf: alloc::vec![(0.0, 0.0); h],
            u: alloc::vec![0.0; m],
        }
    }

    fn fft(&mut self) {
        let n = self.buf.len();
        for i in 0..n {
            let j = self.rev[i] as usize;
            if i < j {
                self.buf.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = self.fft_tw[k * step];
                    let (ar, ai) = self.buf[start + k];
                    let (br, bi) = self.buf[start + k + len / 2];
                    let (tr, ti) = (br * wr - bi * wi, br * wi + bi * wr);
                    self.buf[start + k] = (ar + tr, ai + ti);
                    self.buf[start + k + len / 2] = (ar - tr, ai - ti);
                }
            }
            len *= 2;
        }
    }

    /// `out` (N samples) = the IMDCT of `x` (N/2 coefficients), with the standard's `2/N`.
    pub fn run(&mut self, x: &[f32], out: &mut [f32]) {
        let m = self.m;
        let h = m / 2;
        for j in 0..h {
            let (a, b) = (x[2 * j], x[m - 1 - 2 * j]);
            let (c, s) = self.pre[j];
            self.buf[j] = (a * c - b * s, a * s + b * c);
        }
        self.fft();
        let scale = 1.0 / m as f32;
        for p in 0..h {
            let (zr, zi) = self.buf[p];
            let (c, s) = self.post[p];
            let (wr, wi) = (zr * c - zi * s, zr * s + zi * c);
            self.u[2 * p] = wr * scale;
            self.u[m - 1 - 2 * p] = -wi * scale;
        }
        let (u, half) = (&self.u, m / 2);
        out[..half].copy_from_slice(&u[half..2 * half]);
        for n in half..3 * half {
            out[n] = -u[3 * half - 1 - n];
        }
        for n in 3 * half..2 * m {
            out[n] = -u[n - 3 * half];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standard's formula, directly.
    fn direct(x: &[f32]) -> Vec<f32> {
        let n = x.len() * 2;
        let n0 = (n as f64 / 2.0 + 1.0) / 2.0;
        (0..n)
            .map(|i| {
                let mut s = 0.0f64;
                for (k, &v) in x.iter().enumerate() {
                    s += v as f64
                        * math::cos(2.0 * math::PI / n as f64 * (i as f64 + n0) * (k as f64 + 0.5));
                }
                (2.0 / n as f64 * s) as f32
            })
            .collect()
    }

    #[test]
    fn matches_the_formula() {
        for n in [256usize, 2048] {
            let mut seed = 12345u32;
            let x: Vec<f32> = (0..n / 2)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 8) as f32 / (1 << 24) as f32 * 2000.0 - 1000.0
                })
                .collect();
            let want = direct(&x);
            let mut got = alloc::vec![0.0; n];
            Imdct::new(n).run(&x, &mut got);
            let peak = want.iter().fold(0.0f32, |a, v| a.max(v.abs()));
            for (i, (a, b)) in got.iter().zip(&want).enumerate() {
                assert!((a - b).abs() <= peak * 2e-5, "n {n} sample {i}: {a} vs {b}");
            }
        }
    }
}
