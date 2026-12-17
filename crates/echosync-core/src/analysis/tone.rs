//! Checks a recorded test tone without a reference file: per 5 ms window,
//! a least-squares fit of a sine at the tone's frequency gives amplitude,
//! phase and the residual (everything that is not the tone).

use super::{merge_events, Glitch, GlitchKind};
use crate::wav::Wav;

#[derive(Debug, Clone, PartialEq)]
pub struct ToneReport {
    /// Seconds analysed per channel (the steady part of the tone).
    pub analysed_s: f64,
    /// Median amplitude (peak) of the tone.
    pub amplitude: f64,
    /// Median and worst window SNR (tone vs residual), in dB.
    pub snr_median_db: f64,
    pub snr_min_db: f64,
    /// Largest phase step between windows beyond the steady drift, radians.
    pub max_phase_step: f64,
    pub glitches: Vec<Glitch>,
}

/// Solves a 3×3 system by Cramer's rule.
fn solve3(m: [[f64; 3]; 3], v: [f64; 3]) -> Option<[f64; 3]> {
    let det = |m: &[[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(&m);
    if d.abs() < 1e-12 {
        return None;
    }
    let mut out = [0.0; 3];
    for (c, o) in out.iter_mut().enumerate() {
        let mut mc = m;
        for r in 0..3 {
            mc[r][c] = v[r];
        }
        *o = det(&mc) / d;
    }
    Some(out)
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[s.len() / 2]
}

/// Analyses every channel of `wav` as a tone at `freq` Hz. The first 0.5 s
/// after the tone starts and its last 0.25 s are skipped (start-up, fade).
pub fn analyze_tone(wav: &Wav, freq: f64) -> Result<ToneReport, String> {
    let sr = wav.sample_rate as f64;
    let w = (wav.sample_rate / 200) as usize; // 5 ms
    let mut events = Vec::new();
    let (mut amps, mut snrs, mut steps, mut analysed) = (Vec::new(), Vec::new(), Vec::new(), 0.0);
    for c in 0..wav.channels {
        let x = wav.channel(c);
        let Some(first) = x.iter().position(|s| s.abs() > 1e-3) else {
            continue;
        };
        let last = x.iter().rposition(|s| s.abs() > 1e-3).unwrap();
        let (start, end) = (
            first + (sr * 0.5) as usize,
            last.saturating_sub((sr * 0.25) as usize),
        );
        if end <= start + 4 * w {
            continue;
        }
        let n = (end - start) / w;
        analysed = (n * w) as f64 / sr;
        let (mut amp, mut ph, mut res) = (Vec::new(), Vec::new(), Vec::new());
        for k in 0..n {
            let i0 = start + k * w;
            let mut m = [[0.0; 3]; 3];
            let mut v = [0.0; 3];
            let basis = |i: usize| {
                let a = std::f64::consts::TAU * freq * i as f64 / sr;
                [a.sin(), a.cos(), 1.0]
            };
            for (i, &xi) in x.iter().enumerate().skip(i0).take(w) {
                let b = basis(i);
                for r in 0..3 {
                    for cc in 0..3 {
                        m[r][cc] += b[r] * b[cc];
                    }
                    v[r] += b[r] * xi as f64;
                }
            }
            let [a, b, o] = solve3(m, v).ok_or("degenerate fit")?;
            let err: f64 = (i0..i0 + w)
                .map(|i| {
                    let bs = basis(i);
                    (x[i] as f64 - (a * bs[0] + b * bs[1] + o)).powi(2)
                })
                .sum::<f64>()
                / w as f64;
            amp.push(a.hypot(b));
            ph.push(b.atan2(a));
            res.push(err.sqrt());
        }
        let ma = median(&amp);
        let mut dph: Vec<f64> = ph
            .windows(2)
            .map(|p| {
                let d = p[1] - p[0];
                d - std::f64::consts::TAU * (d / std::f64::consts::TAU).round()
            })
            .collect();
        let md = median(&dph);
        dph.iter_mut().for_each(|d| *d -= md);
        dph.push(0.0);
        let snr: Vec<f64> = amp
            .iter()
            .zip(&res)
            .map(|(a, r)| 20.0 * (a / 2f64.sqrt() / r.max(1e-12)).log10())
            .collect();
        let ms = median(&snr);
        for k in 0..n {
            let rel = amp[k] / ma.max(1e-12);
            let kind = if rel < 0.5 {
                Some(GlitchKind::Dropout)
            } else if dph[k].abs() > 0.05 {
                Some(GlitchKind::TimingJump)
            } else if snr[k] < ms - 12.0 || (rel - 1.0).abs() > 0.05 {
                Some(GlitchKind::Distortion)
            } else {
                None
            };
            if let Some(kind) = kind {
                events.push(Glitch {
                    time_s: (start + k * w) as f64 / sr,
                    duration_s: w as f64 / sr,
                    channel: Some(c),
                    kind,
                    level_db: snr[k] - ms,
                });
            }
        }
        amps.push(ma);
        snrs.extend(snr);
        steps.extend(dph.iter().map(|d| d.abs()));
    }
    if amps.is_empty() {
        return Err("no tone found (need at least 1 s of signal)".into());
    }
    Ok(ToneReport {
        analysed_s: analysed,
        amplitude: median(&amps),
        snr_median_db: median(&snrs),
        snr_min_db: snrs.iter().copied().fold(f64::INFINITY, f64::min),
        max_phase_step: steps.iter().copied().fold(0.0, f64::max),
        glitches: merge_events(events, wav.channels),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: f64, glitch_at: Option<f64>) -> Wav {
        let sr = 48_000u32;
        let n = (seconds * sr as f64) as usize;
        let mut samples = Vec::with_capacity(2 * n);
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let mut v = 0.25 * (std::f64::consts::TAU * 440.0 * t).sin();
            if glitch_at.is_some_and(|g| (t - g).abs() < 0.002) {
                v = 0.0; // a 4 ms dropout
            }
            samples.extend([v as f32, v as f32]);
        }
        Wav {
            sample_rate: sr,
            channels: 2,
            samples,
        }
    }

    #[test]
    fn clean_tone_has_no_glitches() {
        let r = analyze_tone(&tone(3.0, None), 440.0).unwrap();
        assert!(r.glitches.is_empty(), "{:?}", r.glitches);
        assert!((r.amplitude - 0.25).abs() < 1e-3);
        assert!(r.snr_median_db > 100.0);
    }

    #[test]
    fn dropout_is_found_once_on_both_channels() {
        let r = analyze_tone(&tone(3.0, Some(1.5)), 440.0).unwrap();
        assert_eq!(r.glitches.len(), 1, "{:?}", r.glitches);
        let g = &r.glitches[0];
        assert!((g.time_s - 1.5).abs() < 0.01, "{g:?}");
        assert_eq!(g.channel, None);
    }
}
