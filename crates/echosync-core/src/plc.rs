//! Packet loss concealment for uncompressed streams (raw f32 / PCM s16).
//!
//! Pitch-based waveform extension, in the spirit of ITU-T G.711 Appendix I:
//!
//! 1. On the first lost frame, find the signal's period: the lag with the
//!    highest normalized autocorrelation over the last 5 ms, searched
//!    between 100 Hz and 1200 Hz (multiples of a short period are allowed,
//!    which tracks non-integer periods better).
//! 2. Repeat the last period: the waveform continues smoothly instead of
//!    jumping, and the level stays the same.
//! 3. If the loss lasts more than 10 ms, fade to silence over the next 20 ms:
//!    repeating one period for long sounds buzzy.
//! 4. When audio resumes, crossfade from the continued waveform into the
//!    real frame over 1.5 ms, so there is no step at the seam.

use crate::Sample;

/// History kept for the pitch search, in frames (20 ms at 48 kHz).
const HISTORY: usize = 960;
/// Correlation window, in frames (5 ms).
const WINDOW: usize = 240;
/// Period search range, in frames: 1200 Hz .. 100 Hz at 48 kHz.
const MIN_PERIOD: usize = 40;
const MAX_PERIOD: usize = 480;
/// Full-level concealment, then a linear fade, in frames (10 ms, 20 ms).
const HOLD: usize = 480;
const FADE: usize = 960;
/// Crossfade back into real audio, in frames (1.5 ms).
const CROSSFADE: usize = 72;

#[derive(Debug, Clone)]
pub struct WaveformPlc {
    channels: usize,
    /// Last decoded audio, interleaved, at most HISTORY frames.
    history: Vec<Sample>,
    /// One period of audio being repeated during a loss (interleaved).
    template: Vec<Sample>,
    /// Frames concealed in the current loss run.
    lost: usize,
    /// Continuation of the concealment, crossfaded into the next real frame.
    tail: Vec<Sample>,
}

impl WaveformPlc {
    pub fn new(channels: u16) -> Self {
        Self {
            channels: channels.max(1) as usize,
            history: Vec::new(),
            template: Vec::new(),
            lost: 0,
            tail: Vec::new(),
        }
    }

    /// Call with every successfully decoded frame (may be modified: the
    /// start is crossfaded after a loss).
    pub fn on_decoded(&mut self, frame: &mut [Sample]) {
        let ch = self.channels;
        if !self.tail.is_empty() {
            let n = (self.tail.len() / ch).min(frame.len() / ch);
            for f in 0..n {
                let w = (f + 1) as f32 / (n + 1) as f32;
                for c in 0..ch {
                    let i = f * ch + c;
                    frame[i] = frame[i] * w + self.tail[i] * (1.0 - w);
                }
            }
            self.tail.clear();
        }
        self.lost = 0;
        self.history.extend_from_slice(frame);
        let excess = self.history.len().saturating_sub(HISTORY * ch);
        self.history.drain(..excess);
    }

    /// Appends `samples` interleaved samples of concealment to `out`.
    pub fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>) {
        let ch = self.channels;
        let frames = samples / ch;
        if self.lost == 0 {
            match self.find_period() {
                Some(p) => {
                    let end = self.history.len();
                    self.template = self.history[end - p * ch..end].to_vec();
                }
                None => self.template.clear(),
            }
        }
        if self.template.is_empty() {
            out.extend(std::iter::repeat_n(0.0, samples));
            self.lost += frames;
            return;
        }
        self.extend(frames, out);
        // Precompute the continuation for the crossfade into the next real frame.
        let mut tail = std::mem::take(&mut self.tail);
        tail.clear();
        let lost = self.lost;
        self.extend(CROSSFADE, &mut tail);
        self.lost = lost; // the continuation is not part of the loss run
        self.tail = tail;
    }

    /// Repeats the template from where the loss run left off, with gain.
    fn extend(&mut self, frames: usize, out: &mut Vec<Sample>) {
        let ch = self.channels;
        let period = self.template.len() / ch;
        for _ in 0..frames {
            let gain = if self.lost < HOLD {
                1.0
            } else {
                1.0 - ((self.lost - HOLD) as f32 / FADE as f32).min(1.0)
            };
            let f = self.lost % period;
            for c in 0..ch {
                out.push(self.template[f * ch + c] * gain);
            }
            self.lost += 1;
        }
    }

    /// Best period in frames, or `None` without enough history or signal.
    fn find_period(&self) -> Option<usize> {
        let ch = self.channels;
        let n = self.history.len() / ch;
        if n < WINDOW + MAX_PERIOD {
            return None;
        }
        // Mono mix of the history.
        let mono: Vec<f32> = self
            .history
            .chunks_exact(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32)
            .collect();
        let x = &mono[n - WINDOW..];
        let ex: f32 = x.iter().map(|v| v * v).sum();
        if ex < 1e-9 {
            return None; // silence: nothing worth repeating
        }
        let mut best = (MIN_PERIOD, f32::MIN);
        for p in MIN_PERIOD..=MAX_PERIOD {
            let y = &mono[n - WINDOW - p..n - p];
            let (mut xy, mut ey) = (0.0f32, 0.0f32);
            for (a, b) in x.iter().zip(y) {
                xy += a * b;
                ey += b * b;
            }
            let r = xy / (ex * ey).sqrt().max(1e-12);
            // Prefer the shortest lag among near-equal maxima.
            if r > best.1 + 1e-3 {
                best = (p, r);
            }
        }
        Some(best.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = 144; // 3 ms, as raw mode sends

    fn tone(start: usize, frames: usize, freq: f64) -> Vec<f32> {
        (start..start + frames)
            .flat_map(|i| {
                let v = ((i as f64 * std::f64::consts::TAU * freq / 48_000.0).sin() * 0.5) as f32;
                [v, v]
            })
            .collect()
    }

    fn snr_db(signal: &[f32], estimate: &[f32]) -> f64 {
        let s: f64 = signal.iter().map(|&v| (v as f64).powi(2)).sum();
        let e: f64 = signal
            .iter()
            .zip(estimate)
            .map(|(&a, &b)| ((a - b) as f64).powi(2))
            .sum();
        10.0 * (s / e.max(1e-20)).log10()
    }

    fn primed(freq: f64) -> (WaveformPlc, usize) {
        let mut plc = WaveformPlc::new(2);
        let mut t = 0;
        for _ in 0..10 {
            let mut f = tone(t, FRAME, freq);
            plc.on_decoded(&mut f);
            t += FRAME;
        }
        (plc, t)
    }

    #[test]
    fn continues_a_tone_through_a_lost_frame() {
        for freq in [110.0, 440.0, 1000.0] {
            let (mut plc, t) = primed(freq);
            let mut out = Vec::new();
            plc.conceal(FRAME * 2, &mut out);
            let truth = tone(t, FRAME, freq);
            let snr = snr_db(&truth, &out);
            // A faded repeat of the last frame scores around 0 dB here.
            assert!(snr > 20.0, "{freq} Hz: SNR {snr:.1} dB");
        }
    }

    #[test]
    fn recovery_has_no_step() {
        let (mut plc, t) = primed(440.0);
        let mut out = Vec::new();
        plc.conceal(FRAME * 2, &mut out);
        let mut next = tone(t + FRAME, FRAME, 440.0);
        plc.on_decoded(&mut next);
        let max_step = 0.5 * std::f32::consts::TAU * 440.0 / 48_000.0;
        let seam = (out[out.len() - 2] - next[0]).abs();
        assert!(seam < 2.0 * max_step, "step {seam} at the seam");
    }

    #[test]
    fn long_loss_fades_to_silence() {
        let (mut plc, _) = primed(440.0);
        let mut out = Vec::new();
        for _ in 0..12 {
            plc.conceal(FRAME * 2, &mut out); // 36 ms
        }
        let first_10ms = out[..960].iter().fold(0f32, |m, v| m.max(v.abs()));
        let last_3ms = out[out.len() - 288..]
            .iter()
            .fold(0f32, |m, v| m.max(v.abs()));
        assert!(first_10ms > 0.45, "held level {first_10ms}");
        assert_eq!(last_3ms, 0.0);
    }

    #[test]
    fn without_history_conceals_with_silence() {
        let mut plc = WaveformPlc::new(2);
        let mut out = Vec::new();
        plc.conceal(FRAME * 2, &mut out);
        assert_eq!(out, vec![0.0; FRAME * 2]);
    }
}
