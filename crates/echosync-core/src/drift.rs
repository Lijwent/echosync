//! Receiver-side timing: network jitter estimation, clock-drift control and
//! the fine resampler that applies the correction.
//!
//! The sender's and receiver's sound cards run on independent clocks that
//! differ by tens of ppm. Playout is paced by the receiver's device, so the
//! receive buffer slowly fills or drains. [`DriftController`] watches the
//! buffer level and returns a playback ratio within ±`max_ppm` of 1.0.
//! [`Resampler`] then stretches or compresses the audio by that ratio,
//! which is far below audible pitch change (2000 ppm ≈ 3.5 cents).

use crate::Sample;
use std::time::Duration;

/// Interarrival jitter estimate (RFC 3550 §6.4.1) and the buffer target derived from it.
#[derive(Debug, Clone)]
pub struct JitterEstimator {
    sample_rate: f64,
    /// Smoothed jitter in seconds.
    jitter: f64,
    /// Peak jitter seen recently; decays slowly so the target shrinks slowly.
    peak: f64,
    last: Option<(Duration, u64)>,
    /// Lowest recent transit time (arrival − media time, arbitrary offset):
    /// the delay of a packet that was not held up anywhere.
    baseline: Option<f64>,
    /// Peak of how late packets arrived relative to `baseline`: held for
    /// `delay_hold`, then decaying with [`Self::DELAY_DECAY_S`].
    /// Unlike the smoothed jitter, it catches rare spikes, which are what
    /// make packets miss their playout time.
    delay_peak: f64,
    /// Media time since `delay_peak` was last raised, in seconds.
    delay_peak_age: f64,
    /// See [`Self::set_delay_hold`], in seconds.
    delay_hold: f64,
}

impl JitterEstimator {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate as f64,
            jitter: 0.0,
            peak: 0.0,
            last: None,
            baseline: None,
            delay_peak: 0.0,
            delay_peak_age: 0.0,
            delay_hold: Self::DEFAULT_DELAY_HOLD.as_secs_f64(),
        }
    }

    /// After a spike the buffer keeps covering it for a minute, then shrinks
    /// back over the next few: spikes that recur every minute or so stay
    /// covered, and a one-off costs latency only for a while.
    pub const DEFAULT_DELAY_HOLD: Duration = Duration::from_secs(60);
    const DELAY_DECAY_S: f64 = 60.0;

    /// How long a spike stays covered. Longer where latency matters less.
    pub fn set_delay_hold(&mut self, hold: Duration) {
        self.delay_hold = hold.as_secs_f64();
    }
    /// How fast the baseline may rise, to follow a sender clock slower than
    /// ours (1000 ppm, above any real clock skew).
    const BASELINE_CREEP: f64 = 1e-3;

    /// Records a packet: `arrival` on the receiver's clock, `timestamp` in
    /// samples from its header.
    pub fn on_packet(&mut self, arrival: Duration, timestamp: u64) {
        let transit = arrival.as_secs_f64() - timestamp as f64 / self.sample_rate;
        let Some((prev_arrival, prev_ts)) = self.last else {
            self.last = Some((arrival, timestamp));
            self.baseline = Some(transit);
            return;
        };
        let d_media = (timestamp as f64 - prev_ts as f64) / self.sample_rate;
        if d_media.abs() >= 1.0 {
            // Restarted stream: start over rather than poison the estimates.
            self.last = Some((arrival, timestamp));
            self.baseline = Some(transit);
            return;
        }
        // Media time moved forward: decay the estimates and let the baseline
        // creep up. A reordered packet (d_media <= 0) moves nothing forward,
        // but its lateness still counts: it is often the late one.
        let advance = d_media.max(0.0);
        if d_media > 0.0 {
            let d_arrival = arrival.as_secs_f64() - prev_arrival.as_secs_f64();
            let d = (d_arrival - d_media).abs();
            self.jitter += (d - self.jitter) / 16.0;
            // Grow at once, decay with a ~10 s time constant at 100 pkt/s.
            self.peak = self.jitter.max(self.peak * 0.999);
            self.last = Some((arrival, timestamp));
        }
        let baseline = self
            .baseline
            .map_or(transit, |b| transit.min(b + Self::BASELINE_CREEP * advance));
        self.baseline = Some(baseline);
        let late = transit - baseline;
        self.delay_peak_age += advance;
        if self.delay_peak_age > self.delay_hold {
            self.delay_peak *= (-advance / Self::DELAY_DECAY_S).exp();
        }
        // A spike of about the same size as the peak restarts the hold: it
        // shows the peak is still current, even if not exceeded.
        if late >= 0.75 * self.delay_peak {
            self.delay_peak = self.delay_peak.max(late);
            self.delay_peak_age = 0.0;
        }
    }

    pub fn jitter(&self) -> Duration {
        Duration::from_secs_f64(self.jitter)
    }

    /// Recent peak lateness of packets (see `delay_peak`).
    pub fn delay_peak(&self) -> Duration {
        Duration::from_secs_f64(self.delay_peak)
    }

    /// Buffer level to aim for: one frame plus the larger of 4× peak jitter
    /// and the recent peak lateness, clamped to `[min, max]`.
    pub fn target(&self, frame: Duration, min: Duration, max: Duration) -> Duration {
        let margin = (4.0 * self.peak).max(self.delay_peak);
        (frame + Duration::from_secs_f64(margin)).clamp(min, max)
    }
}

/// Holds the receive buffer at a target level by nudging the playback ratio.
///
/// A PI controller on a smoothed buffer level. The ratio is
/// output samples ÷ input samples: below 1.0 plays the stream slightly fast
/// (buffer too full), above 1.0 slightly slow.
#[derive(Debug, Clone)]
pub struct DriftController {
    target: f64,
    level: Option<f64>,
    integral: f64,
    max_correction: f64,
    ratio: f64,
}

impl DriftController {
    /// Proportional gain, per second of level error.
    const KP: f64 = 0.09;
    /// Integral gain, per second² of level error. With KP: natural period
    /// ~2 min / 2π ≈ 20 s, damping 0.9, settling in ~90 s. Drift is slow,
    /// and fast ratio changes would be audible as wow.
    const KI: f64 = 0.0025;

    pub fn new(target: Duration, max_ppm: u32) -> Self {
        Self {
            target: target.as_secs_f64(),
            level: None,
            integral: 0.0,
            max_correction: max_ppm as f64 * 1e-6,
            ratio: 1.0,
        }
    }

    pub fn set_target(&mut self, target: Duration) {
        self.target = target.as_secs_f64();
    }

    pub fn target(&self) -> Duration {
        Duration::from_secs_f64(self.target)
    }

    /// Feeds the current buffer level (`dt` since the last call); returns the new ratio.
    pub fn update(&mut self, level: Duration, dt: Duration) -> f64 {
        let dt = dt.as_secs_f64().min(0.1);
        // Smooth over ~1 s: measurement noise would otherwise reach the ratio.
        let alpha = (dt / 1.0).min(1.0);
        let level = match self.level {
            Some(l) => l + alpha * (level.as_secs_f64() - l),
            None => level.as_secs_f64(),
        };
        self.level = Some(level);
        let error = level - self.target;
        // Anti-windup: only integrate while the output is not saturated.
        let candidate = self.integral + Self::KI * error * dt;
        if candidate.abs() <= self.max_correction {
            self.integral = candidate;
        }
        let correction =
            (Self::KP * error + self.integral).clamp(-self.max_correction, self.max_correction);
        self.ratio = 1.0 - correction;
        self.ratio
    }

    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// The buffer ran empty: playback consumed faster than audio arrived.
    ///
    /// Whatever the integral believes, it must not keep playing fast. Without
    /// this the loop can lock into a cycle: the audio inserted to recover
    /// from each underrun looks like a sender running fast, the integral
    /// learns it, drains the buffer faster, and causes the next underrun.
    pub fn on_underrun(&mut self) {
        self.integral = self.integral.min(0.0);
    }

    /// Current correction in ppm (positive = playing fast).
    pub fn ppm(&self) -> f64 {
        (1.0 - self.ratio) * 1e6
    }

    /// Audio was added to the buffer outside the stream (a concealed frame
    /// inserted to stretch it): the smoothed level jumps with it instead of
    /// catching up over a second.
    pub fn add_level(&mut self, added: Duration) {
        if let Some(l) = &mut self.level {
            *l += added.as_secs_f64();
        }
    }

    /// Audio was dropped from the buffer outside the stream (a frame
    /// trimmed after a delay spike left it far over target). The excess was
    /// not drift either: the integral must not have learned from it.
    pub fn remove_level(&mut self, removed: Duration) {
        if let Some(l) = &mut self.level {
            *l = (*l - removed.as_secs_f64()).max(0.0);
        }
        self.integral = self.integral.min(0.0);
    }

    /// Smoothed buffer level.
    pub fn level(&self) -> Duration {
        Duration::from_secs_f64(self.level.unwrap_or(0.0).max(0.0))
    }
}

/// Streaming resampler for ratios very close to 1.0.
///
/// 6-point Lagrange interpolation between input frames: at the tiny ratios
/// drift needs (≤ 0.2 %), each output sample is a fractional-delay estimate
/// of the input. Error stays below −70 dB up to ~5 kHz; it rises toward
/// 20 kHz, where music has little energy. With `ratio == 1.0` and no
/// fractional offset, it passes samples through bit-exactly.
#[derive(Debug, Clone)]
pub struct Resampler {
    channels: usize,
    /// The last `TAPS - 1` input frames before the current block (interleaved).
    history: Vec<Sample>,
    /// Read position in input frames, relative to the first history frame.
    pos: f64,
    scratch: Vec<Sample>,
}

impl Resampler {
    /// Interpolation points: frames floor(x)-2 ..= floor(x)+3.
    const TAPS: usize = 6;

    pub fn new(channels: u16) -> Self {
        let channels = channels.max(1) as usize;
        Self {
            channels,
            history: vec![0.0; (Self::TAPS - 1) * channels],
            pos: 2.0,
            scratch: Vec::new(),
        }
    }

    /// Resamples `input` (interleaved) by `ratio` (output ÷ input), appending to `out`.
    /// Introduces a fixed delay of 3 frames.
    pub fn process(&mut self, input: &[Sample], ratio: f64, out: &mut Vec<Sample>) {
        let ch = self.channels;
        let step = 1.0 / ratio.clamp(0.5, 2.0);
        self.scratch.clear();
        self.scratch.extend_from_slice(&self.history);
        self.scratch.extend_from_slice(input);
        let frames = self.scratch.len() / ch;
        while self.pos + 3.0 < frames as f64 {
            let i = self.pos.floor() as usize;
            let t = self.pos - i as f64;
            if t == 0.0 {
                out.extend_from_slice(&self.scratch[i * ch..(i + 1) * ch]);
            } else {
                // Lagrange weights for points at offsets -2..=3 from frame i.
                let mut w = [0f32; Self::TAPS];
                for (k, wk) in w.iter_mut().enumerate() {
                    let xk = k as f64 - 2.0;
                    let mut prod = 1.0;
                    for j in 0..Self::TAPS {
                        if j != k {
                            let xj = j as f64 - 2.0;
                            prod *= (t - xj) / (xk - xj);
                        }
                    }
                    *wk = prod as f32;
                }
                let base = (i - 2) * ch;
                for c in 0..ch {
                    let mut acc = 0.0;
                    for (k, wk) in w.iter().enumerate() {
                        acc += wk * self.scratch[base + k * ch + c];
                    }
                    out.push(acc);
                }
            }
            self.pos += step;
        }
        // Keep the last TAPS-1 frames; rebase the position onto them.
        let keep_from = frames.saturating_sub(Self::TAPS - 1);
        self.history.clear();
        self.history
            .extend_from_slice(&self.scratch[keep_from * ch..frames * ch]);
        self.pos -= keep_from as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(n: usize, freq: f32, phase0: usize) -> Vec<f32> {
        (phase0..phase0 + n)
            .flat_map(|i| {
                // f64 phase: an f32 phase loses precision over a second.
                let v = ((i as f64 * std::f64::consts::TAU * freq as f64 / 48_000.0).sin() * 0.5)
                    as f32;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn resampler_ratio_one_is_bit_exact_after_delay() {
        let mut r = Resampler::new(2);
        let input = sine(4800, 1000.0, 0);
        let mut out = Vec::new();
        for chunk in input.chunks(288) {
            r.process(chunk, 1.0, &mut out);
        }
        // Three frames of delay: zeros of the initial history come out first.
        assert_eq!(&out[..6], &[0.0; 6]);
        assert_eq!(&out[6..], &input[..out.len() - 6]);
    }

    #[test]
    fn resampler_output_length_follows_ratio() {
        let mut r = Resampler::new(2);
        let input = sine(48_000, 440.0, 0);
        let mut out = Vec::new();
        for chunk in input.chunks(960) {
            r.process(chunk, 1.002, &mut out);
        }
        let expected = 48_000.0 * 1.002;
        let got = (out.len() / 2) as f64;
        assert!(
            (got - expected).abs() < 4.0,
            "{got} frames, expected {expected}"
        );
    }

    #[test]
    fn resampler_keeps_a_tone_clean() {
        let mut r = Resampler::new(2);
        let ratio = 0.999;
        let input = sine(48_000, 5000.0, 0);
        let mut out = Vec::new();
        for chunk in input.chunks(960) {
            r.process(chunk, ratio, &mut out);
        }
        // Expected: the same tone at freq / ratio, delayed by ~1 frame.
        let f = 5000.0 / ratio;
        let w = std::f64::consts::TAU * f / 48_000.0;
        let seg: Vec<f64> = out
            .iter()
            .step_by(2)
            .skip(1000)
            .take(20_000)
            .map(|&v| v as f64)
            .collect();
        let n = seg.len() as f64;
        let c: f64 = seg
            .iter()
            .enumerate()
            .map(|(i, v)| v * (w * i as f64).cos())
            .sum::<f64>()
            * 2.0
            / n;
        let s: f64 = seg
            .iter()
            .enumerate()
            .map(|(i, v)| v * (w * i as f64).sin())
            .sum::<f64>()
            * 2.0
            / n;
        let noise: f64 = seg
            .iter()
            .enumerate()
            .map(|(i, v)| (v - c * (w * i as f64).cos() - s * (w * i as f64).sin()).powi(2))
            .sum::<f64>()
            / n;
        let snr = 10.0 * (((c * c + s * s) / 2.0) / noise).log10();
        assert!(snr > 70.0, "SNR {snr:.1} dB");
    }

    /// Simulates a sender clock that is `skew_ppm` fast, a receiver that
    /// drains 1 ms per tick, and checks that the loop settles.
    fn simulate(skew_ppm: f64, seconds: usize) -> DriftController {
        let target = Duration::from_millis(40);
        let mut ctl = DriftController::new(target, 2000);
        let mut level = 0.040f64;
        let dt = Duration::from_millis(1);
        for _ in 0..seconds * 1000 {
            // In: 1 ms of sender audio (fast clock = more audio).
            level += 0.001 * (1.0 + skew_ppm * 1e-6);
            // Out: the device consumes 1 ms of output, i.e. 1 ms / ratio of input.
            level -= 0.001 / ctl.ratio();
            ctl.update(Duration::from_secs_f64(level.max(0.0)), dt);
        }
        ctl
    }

    #[test]
    fn drift_controller_tracks_a_fast_sender() {
        let ctl = simulate(300.0, 300);
        assert!(
            (ctl.ppm() - 300.0).abs() < 15.0,
            "correction {:.1} ppm",
            ctl.ppm()
        );
        let err = ctl.level().as_secs_f64() - 0.040;
        assert!(err.abs() < 0.002, "level off by {:.1} ms", err * 1e3);
    }

    #[test]
    fn drift_controller_tracks_a_slow_sender() {
        let ctl = simulate(-150.0, 300);
        assert!(
            (ctl.ppm() + 150.0).abs() < 15.0,
            "correction {:.1} ppm",
            ctl.ppm()
        );
    }

    #[test]
    fn rare_delay_spike_raises_the_target_for_minutes() {
        let frame = Duration::from_millis(10);
        let (min, max) = (Duration::from_millis(20), Duration::from_millis(200));
        let mut est = JitterEstimator::new(48_000);
        // 10 ms packets, 1 ms of noise, one packet 35 ms late at t = 10 s,
        // and a sender clock 300 ppm slow (transit time grows).
        let target_at = |est: &mut JitterEstimator, from: u64, to: u64| {
            for k in from..to {
                let noise = (k * 7919 % 11) as f64 * 1e-4;
                let spike = if k == 1000 { 0.035 } else { 0.0 };
                let t = k as f64 * 0.010 * (1.0 + 300e-6) + noise + spike;
                est.on_packet(Duration::from_secs_f64(t), k * 480);
            }
            est.target(frame, min, max)
        };
        assert!(target_at(&mut est, 0, 1000) <= Duration::from_millis(22));
        let after_spike = target_at(&mut est, 1000, 1001);
        assert!(after_spike >= Duration::from_millis(44), "{after_spike:?}");
        // Still covered a minute later...
        let minute = target_at(&mut est, 1001, 6900);
        assert!(minute >= Duration::from_millis(44), "{minute:?}");
        // ...and back down after ten.
        let later = target_at(&mut est, 7000, 61_000);
        assert!(later <= Duration::from_millis(22), "{later:?}");
    }

    /// A 500 ms hole, then another one five minutes later: the second is
    /// still covered with a 10-minute hold, not with the default one.
    #[test]
    fn a_longer_hold_covers_rarer_spikes() {
        let target_after = |hold: Duration| {
            let mut est = JitterEstimator::new(48_000);
            est.set_delay_hold(hold);
            for k in 0..31_000u64 {
                let late = if k == 1000 { 0.5 } else { 0.0 };
                let t = k as f64 * 0.010 + late;
                est.on_packet(Duration::from_secs_f64(t), k * 480);
            }
            est.target(
                Duration::from_millis(10),
                Duration::from_millis(350),
                Duration::from_millis(700),
            )
        };
        assert!(target_after(Duration::from_secs(600)) >= Duration::from_millis(500));
        assert_eq!(
            target_after(JitterEstimator::DEFAULT_DELAY_HOLD),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn drift_controller_saturates_at_max() {
        let mut ctl = DriftController::new(Duration::from_millis(40), 2000);
        for _ in 0..1000 {
            ctl.update(Duration::from_millis(400), Duration::from_millis(10));
        }
        assert!((ctl.ppm() - 2000.0).abs() < 1e-6);
    }

    #[test]
    fn jitter_estimate_grows_with_irregular_arrivals() {
        let frame = Duration::from_millis(10);
        let mut steady = JitterEstimator::new(48_000);
        let mut bursty = JitterEstimator::new(48_000);
        for k in 0..500u64 {
            let ts = k * 480;
            steady.on_packet(Duration::from_millis(10 * k), ts);
            // Wi‑Fi-like: packets arrive in pairs, every other one 8 ms late.
            let late = if k % 2 == 1 { 8 } else { 0 };
            bursty.on_packet(Duration::from_millis(10 * k + late), ts);
        }
        let (min, max) = (Duration::from_millis(20), Duration::from_millis(200));
        assert!(steady.jitter() < Duration::from_micros(10));
        assert_eq!(steady.target(frame, min, max), min);
        assert!(bursty.jitter() > Duration::from_millis(5));
        let t = bursty.target(frame, min, max);
        assert!(t > Duration::from_millis(30) && t < max, "target {t:?}");
    }
}
