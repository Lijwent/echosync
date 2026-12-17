//! A deterministic stereo test clip that exercises what a pure tone cannot:
//! transients, silence, different left and right content, and a broadband
//! spectrum that makes alignment unambiguous.

use std::f64::consts::TAU;

/// Interleaved stereo clip of `seconds` (at least 2 s), peak 0.5:
/// - 0.25 s of silence at each end
/// - left: a melody of 0.2 s notes with six harmonics; right: two-note
///   chords of 0.4 s with three harmonics
/// - a kick (centre) and a snare (right-heavy) alternating every 0.25 s,
///   and a hi-hat (left-heavy) on the off-beats
/// - a 0.4 s silence gap in the middle, and 0.5 s at 70 % with the left
///   channel only.
pub fn test_signal(sample_rate: u32, seconds: f64) -> Vec<f32> {
    let seconds = seconds.max(2.0);
    let sr = sample_rate as f64;
    let n = (seconds * sr) as usize;
    let mut left = vec![0.0f64; n];
    let mut right = vec![0.0f64; n];
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    // A minor pentatonic, two octaves.
    let scale = [
        220.0, 261.63, 293.66, 329.63, 392.0, 440.0, 523.25, 587.33, 659.25, 783.99,
    ];
    let start = 0.25;
    let end = seconds - 0.25;

    let note = |buf: &mut [f64], t0: f64, dur: f64, freq: f64, harmonics: usize, gain: f64| {
        let i0 = (t0 * sr) as usize;
        let len = (dur * sr) as usize;
        for i in 0..len.min(n.saturating_sub(i0)) {
            let t = i as f64 / sr;
            let env = (t / 0.005).min(1.0) * (-t * 6.0).exp() * ((dur - t) / 0.01).clamp(0.0, 1.0);
            let mut v = 0.0;
            for h in 1..=harmonics {
                v += (TAU * freq * h as f64 * t).sin() / h as f64;
            }
            buf[i0 + i] += gain * env * v;
        }
    };
    let mut t = start;
    while t < end {
        let f = scale[(next() % scale.len() as u64) as usize];
        note(&mut left, t, 0.2, f, 6, 0.25);
        t += 0.2;
    }
    let mut t = start;
    while t < end {
        let a = scale[(next() % 5) as usize] / 2.0;
        let b = a * 1.5;
        note(&mut right, t, 0.4, a, 3, 0.2);
        note(&mut right, t, 0.4, b, 3, 0.15);
        t += 0.4;
    }
    // Drums.
    let mut beat = 0;
    let mut hist = [0.0f64; 2];
    let mut t = start;
    while t < end {
        let i0 = (t * sr) as usize;
        for i in 0..(0.2 * sr) as usize {
            if i0 + i >= n {
                break;
            }
            let dt = i as f64 / sr;
            // Low-passed noise (zero at Nyquist, -6 dB at a quarter of the
            // rate): real recordings have little energy near Nyquist, and no
            // practical resampler keeps it, which would read as distortion.
            let white = (next() >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            let noise = (white + 2.0 * hist[0] + hist[1]) / 2.0;
            hist = [white, hist[0]];
            if beat % 2 == 0 {
                // Kick: falling sine.
                let f = 40.0 + 60.0 * (-dt * 30.0).exp();
                let v = 0.5 * (TAU * f * dt).sin() * (-dt * 20.0).exp();
                left[i0 + i] += v;
                right[i0 + i] += v;
            } else {
                // Snare: noise plus body, mostly right.
                let v = (0.25 * noise + 0.2 * (TAU * 180.0 * dt).sin()) * (-dt * 30.0).exp();
                left[i0 + i] += 0.4 * v;
                right[i0 + i] += v;
            }
            // Hi-hat on the off-beat, mostly left.
            let ht = dt - 0.125;
            if ht >= 0.0 {
                let v = 0.15 * noise * (-ht * 120.0).exp();
                left[i0 + i] += v;
                right[i0 + i] += 0.3 * v;
            }
        }
        beat += 1;
        t += 0.25;
    }
    // Silence at the ends and a gap in the middle; a left-only stretch.
    let fade = |buf: &mut [f64], from: f64, to: f64| {
        let (a, b) = ((from * sr) as usize, ((to * sr) as usize).min(n));
        buf[a.min(n)..b].iter_mut().for_each(|v| *v = 0.0);
    };
    for buf in [&mut left, &mut right] {
        fade(buf, 0.0, start);
        fade(buf, end, seconds);
        fade(buf, seconds / 2.0 - 0.2, seconds / 2.0 + 0.2);
    }
    fade(&mut right, seconds * 0.7, seconds * 0.7 + 0.5);

    let peak = left
        .iter()
        .chain(&right)
        .fold(0.0f64, |m, v| m.max(v.abs()))
        .max(1e-9);
    let g = 0.5 / peak;
    left.iter()
        .zip(&right)
        .flat_map(|(l, r)| [(l * g) as f32, (r * g) as f32])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_has_the_promised_shape() {
        let sr = 48_000;
        let x = test_signal(sr, 4.0);
        assert_eq!(x.len(), 4 * 48_000 * 2);
        let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.5).abs() < 1e-3);
        let rms = |ch: usize, from: f64, to: f64| {
            let (a, b) = ((from * 48_000.0) as usize, (to * 48_000.0) as usize);
            let s: f64 = (a..b).map(|i| (x[2 * i + ch] as f64).powi(2)).sum();
            (s / (b - a) as f64).sqrt()
        };
        assert_eq!(rms(0, 0.0, 0.24), 0.0);
        assert_eq!(rms(1, 1.85, 2.15), 0.0); // the gap
        assert_eq!(rms(1, 2.85, 3.25), 0.0); // left only
        assert!(rms(0, 2.85, 3.25) > 0.01);
        assert!(rms(0, 0.5, 1.5) > 0.01 && rms(1, 0.5, 1.5) > 0.01);
        assert_eq!(x, test_signal(sr, 4.0), "deterministic");
    }
}
