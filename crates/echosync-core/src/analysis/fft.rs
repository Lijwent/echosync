//! Small radix-2 FFT and FFT-based cross-correlation, for offline analysis.

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Complex {
    pub re: f64,
    pub im: f64,
}

impl Complex {
    fn mul(self, o: Complex) -> Complex {
        Complex {
            re: self.re * o.re - self.im * o.im,
            im: self.re * o.im + self.im * o.re,
        }
    }

    pub fn norm_sqr(self) -> f64 {
        self.re * self.re + self.im * self.im
    }
}

/// In-place FFT; `buf.len()` must be a power of two. The inverse is not
/// scaled.
pub(crate) fn fft(buf: &mut [Complex], inverse: bool) {
    let n = buf.len();
    assert!(n.is_power_of_two(), "FFT length {n} is not a power of two");
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2;
    while len <= n {
        let ang = sign * std::f64::consts::TAU / len as f64;
        let w_len = Complex {
            re: ang.cos(),
            im: ang.sin(),
        };
        for start in (0..n).step_by(len) {
            let mut w = Complex { re: 1.0, im: 0.0 };
            for k in 0..len / 2 {
                let a = buf[start + k];
                let b = buf[start + k + len / 2].mul(w);
                buf[start + k] = Complex {
                    re: a.re + b.re,
                    im: a.im + b.im,
                };
                buf[start + k + len / 2] = Complex {
                    re: a.re - b.re,
                    im: a.im - b.im,
                };
                w = w.mul(w_len);
            }
        }
        len <<= 1;
    }
}

/// `r[k] = Σ_i a[i]·b[i+k]` for `k` in `0..=b.len()-a.len()`.
pub(crate) fn xcorr(a: &[f64], b: &[f64]) -> Vec<f64> {
    if a.is_empty() || b.len() < a.len() {
        return Vec::new();
    }
    // No wrap-around for the lags returned once n ≥ b.len().
    let n = b.len().next_power_of_two();
    let load = |x: &[f64]| {
        let mut v = vec![Complex::default(); n];
        for (d, s) in v.iter_mut().zip(x) {
            d.re = *s;
        }
        fft(&mut v, false);
        v
    };
    let fa = load(a);
    let mut fb = load(b);
    for (x, y) in fb.iter_mut().zip(&fa) {
        *x = x.mul(Complex {
            re: y.re,
            im: -y.im,
        });
    }
    fft(&mut fb, true);
    fb[..=b.len() - a.len()]
        .iter()
        .map(|c| c.re / n as f64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xcorr_matches_direct_sum() {
        let a: Vec<f64> = (0..37).map(|i| ((i * 7) % 11) as f64 - 5.0).collect();
        let b: Vec<f64> = (0..100).map(|i| ((i * 13) % 17) as f64 - 8.0).collect();
        let r = xcorr(&a, &b);
        assert_eq!(r.len(), 64);
        for (k, v) in r.iter().enumerate() {
            let direct: f64 = a.iter().enumerate().map(|(i, x)| x * b[i + k]).sum();
            assert!((v - direct).abs() < 1e-6, "lag {k}: {v} vs {direct}");
        }
    }

    #[test]
    fn fft_of_a_sine_peaks_at_its_bin() {
        let mut v: Vec<Complex> = (0..64)
            .map(|i| Complex {
                re: (std::f64::consts::TAU * 5.0 * i as f64 / 64.0).sin(),
                im: 0.0,
            })
            .collect();
        fft(&mut v, false);
        let peak = (0..32)
            .max_by(|&x, &y| v[x].norm_sqr().total_cmp(&v[y].norm_sqr()))
            .unwrap();
        assert_eq!(peak, 5);
    }
}
