//! Offline analysis of recorded audio, for end-to-end tests: compares what a
//! receiver played (`--output wav:FILE`) with what was sent, or checks a
//! recorded test tone on its own.
//!
//! [`compare`] lines the files up by cross-correlation on 1 s blocks, which
//! gives the latency, the drift (how the offset changes, in ppm) and timing
//! jumps. It then compares the aligned output with the reference in 10 ms
//! windows per channel: dropouts, distortion (concealment, wrong audio) and
//! noise where the reference is silent are glitches with timestamps. Quality
//! is reported as segmental SNR and a spectral distance, which stays
//! meaningful for a lossy codec; raw streams are also checked for
//! bit-exactness.

mod fft;
mod signal;
mod tone;

pub use signal::test_signal;
pub use tone::{analyze_tone, ToneReport};

use crate::wav::Wav;
use fft::{fft, xcorr, Complex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GlitchKind {
    /// The output is (nearly) silent where the reference is not.
    Dropout,
    /// The alignment jumps: audio skipped or repeated.
    TimingJump,
    /// Sound where the reference is silent (clicks, noise).
    NoiseInSilence,
    /// The output departs sharply from the reference.
    Distortion,
}

impl std::fmt::Display for GlitchKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GlitchKind::Dropout => "dropout",
            GlitchKind::TimingJump => "timing jump",
            GlitchKind::NoiseInSilence => "noise in silence",
            GlitchKind::Distortion => "distortion",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Glitch {
    /// Start, in seconds of the reference (or of the file, for a tone).
    pub time_s: f64,
    pub duration_s: f64,
    /// `None` when it affects every channel.
    pub channel: Option<u16>,
    pub kind: GlitchKind,
    /// How bad, in dB: error relative to the signal, or the jump size in ms
    /// for a timing jump.
    pub level_db: f64,
}

/// Merges overlapping or adjacent (within 10 ms) events, across channels too.
/// The most serious kind wins.
pub(crate) fn merge_events(mut events: Vec<Glitch>, channels: u16) -> Vec<Glitch> {
    events.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));
    let mut out: Vec<Glitch> = Vec::new();
    for e in events {
        if let Some(last) = out.last_mut() {
            let last_end = last.time_s + last.duration_s;
            if e.time_s <= last_end + 0.010 {
                last.duration_s = last_end.max(e.time_s + e.duration_s) - last.time_s;
                if last.channel != e.channel {
                    last.channel = None;
                }
                // Levels of different kinds are not comparable (a jump's is
                // in ms): keep the most serious kind's.
                if e.kind < last.kind {
                    last.kind = e.kind;
                    last.level_db = e.level_db;
                } else if e.kind == last.kind {
                    last.level_db = last.level_db.max(e.level_db);
                }
                continue;
            }
        }
        out.push(e);
    }
    if channels == 1 {
        out.iter_mut().for_each(|g| g.channel = None);
    }
    out
}

/// One point of the alignment: around `time_s` of the reference, the output
/// lags it by `offset_s`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignPoint {
    pub time_s: f64,
    pub offset_s: f64,
    /// Normalized correlation of the block, 0..1.
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelQuality {
    /// Windows where the reference is not silent.
    pub active_windows: usize,
    /// Segmental SNR over the active windows: median and 5th percentile.
    pub seg_snr_db: f64,
    pub seg_snr_p5_db: f64,
    /// Median log-spectral distance in third-octave bands, in dB: about 0
    /// for a transparent path, a few dB for audible coloration.
    pub spectral_distance_db: f64,
}

/// Exact sample comparison, possible when the output is the reference
/// shifted by a whole number of samples (raw streams without resampling).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExactMatch {
    pub compared_samples: u64,
    pub differing_samples: u64,
    pub max_abs_diff: f32,
}

impl ExactMatch {
    pub fn bit_exact(&self) -> bool {
        self.differing_samples == 0 && self.compared_samples > 0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    /// Output delay relative to the reference at its start, in seconds.
    pub latency_s: f64,
    /// Rate of the output relative to the reference: positive when the output
    /// runs slow (the offset grows), in ppm.
    pub drift_ppm: f64,
    /// Largest departure of the offset from a steady drift, in seconds: a
    /// drift controller still settling, or a varying playback rate.
    pub wander_s: f64,
    pub alignment: Vec<AlignPoint>,
    /// Seconds of the reference covered by the output, and missing at the
    /// start and the end (output started late or stopped early).
    pub compared_s: f64,
    pub missing_start_s: f64,
    pub missing_end_s: f64,
    pub exact: Option<ExactMatch>,
    /// Left and right are swapped (stereo only).
    pub channels_swapped: bool,
    pub channels: Vec<ChannelQuality>,
    pub glitches: Vec<Glitch>,
}

/// Silence threshold: windows quieter than this (RMS, dBFS) are "silent".
const SILENT_DB: f64 = -50.0;
/// Error relative to the signal beyond which a window is a glitch. Dropouts
/// and concealment come out near 0 dB; Opus's own noise in a quiet passage
/// reaches about −12 dB, so the margin is narrow below −10 dB.
const DISTORTION_DB: f64 = -6.0;
/// Output level in a silent stretch beyond which it is a glitch.
const NOISE_DB: f64 = -40.0;
/// Offset changes larger than this between blocks are timing jumps.
const JUMP_S: f64 = 0.001;

fn db(power: f64) -> f64 {
    10.0 * power.max(1e-20).log10()
}

fn percentile(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[((s.len() - 1) as f64 * p).round() as usize]
}

/// Where `block` matches best inside `hay`: (index, normalized score), with
/// sub-sample precision.
fn best_match(block: &[f64], hay: &[f64]) -> Option<(f64, f64)> {
    let r = xcorr(block, hay);
    if r.is_empty() {
        return None;
    }
    let eb: f64 = block.iter().map(|v| v * v).sum();
    let mut prefix = Vec::with_capacity(hay.len() + 1);
    prefix.push(0.0);
    for v in hay {
        prefix.push(prefix.last().unwrap() + v * v);
    }
    let b = block.len();
    let score = |k: usize| {
        let eh = prefix[k + b] - prefix[k];
        if eh <= 1e-12 || eb <= 1e-12 {
            0.0
        } else {
            r[k] / (eb * eh).sqrt()
        }
    };
    let (k, s) = (0..r.len())
        .map(|k| (k, score(k)))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    // The score finds the peak robustly, but its normalization shifts it
    // when the output's level changes across lags (a decaying kick). Near
    // the true match the raw correlation peaks exactly: refine on it.
    let k = (k.saturating_sub(3)..(k + 4).min(r.len()))
        .max_by(|&a, &b| r[a].total_cmp(&r[b]))
        .unwrap_or(k);
    let frac = if k > 0 && k + 1 < r.len() {
        let (l, m, h) = (r[k - 1], r[k], r[k + 1]);
        let den = l - 2.0 * m + h;
        if den.abs() > 1e-12 {
            (0.5 * (l - h) / den).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    };
    Some((k as f64 + frac, s))
}

/// A stretch of the reference with a steady alignment: `offset(i) = a + b·i`
/// samples, from reference sample `from` on.
///
/// `knots` follow what a line cannot, such as a drift controller still
/// settling: residual offsets `(position, δ)` on top of the line,
/// interpolated linearly and held constant past the first and last.
#[derive(Debug, Clone)]
struct Segment {
    from: usize,
    a: f64,
    b: f64,
    knots: Vec<(f64, f64)>,
}

impl Segment {
    fn residual(&self, i: f64) -> f64 {
        let k = &self.knots;
        match k.iter().position(|&(p, _)| p > i) {
            None => k.last().map_or(0.0, |x| x.1),
            Some(0) => k[0].1,
            Some(j) => {
                let ((p0, d0), (p1, d1)) = (k[j - 1], k[j]);
                d0 + (d1 - d0) * (i - p0) / (p1 - p0)
            }
        }
    }

    fn offset(&self, i: f64) -> f64 {
        self.a + self.b * i + self.residual(i)
    }
}

fn mono(w: &Wav) -> Vec<f64> {
    let ch = w.channels as usize;
    w.samples
        .chunks_exact(ch)
        .map(|f| f.iter().map(|&s| s as f64).sum::<f64>() / ch as f64)
        .collect()
}

/// Least-squares line through `(x, y)` points.
fn fit(points: &[(f64, f64)]) -> (f64, f64) {
    let n = points.len() as f64;
    if points.len() < 2 {
        return (points.first().map_or(0.0, |p| p.1), 0.0);
    }
    let (sx, sy) = points
        .iter()
        .fold((0.0, 0.0), |(a, b), p| (a + p.0, b + p.1));
    let (mx, my) = (sx / n, sy / n);
    let (mut sxx, mut sxy) = (0.0, 0.0);
    for p in points {
        sxx += (p.0 - mx).powi(2);
        sxy += (p.0 - mx) * (p.1 - my);
    }
    let b = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    (my - b * mx, b)
}

/// Lanczos (a = 8) interpolation weights for position `frac` in [0, 1).
fn lanczos_weights(frac: f64) -> [f64; 16] {
    let mut w = [0.0; 16];
    let mut sum = 0.0;
    for (j, wj) in w.iter_mut().enumerate() {
        let d = frac - (j as f64 - 7.0);
        *wj = if d.abs() < 1e-9 {
            1.0
        } else if d.abs() >= 8.0 {
            0.0
        } else {
            let pd = std::f64::consts::PI * d;
            8.0 * pd.sin() * (pd / 8.0).sin() / (pd * pd)
        };
        sum += *wj;
    }
    w.iter_mut().for_each(|v| *v /= sum);
    w
}

/// The output resampled along the alignment: sample `i` of each result is
/// the output at reference sample `i`, and `covered[i]` says whether the
/// output reaches there. Whole-sample offsets copy samples (`integer`);
/// anything else is interpolated.
fn resample_along<T: Copy + Into<f64>>(
    src: &[&[T]],
    segments: &[Segment],
    n: usize,
    integer: bool,
) -> (Vec<Vec<f64>>, Vec<bool>) {
    let len = src.first().map_or(0, |s| s.len());
    let mut out = vec![vec![0.0; n]; src.len()];
    let mut covered = vec![false; n];
    let mut si = 0;
    for i in 0..n {
        while si + 1 < segments.len() && segments[si + 1].from <= i {
            si += 1;
        }
        let x = i as f64 + segments[si].offset(i as f64);
        if integer {
            let x = x.round();
            if x >= 0.0 && (x as usize) < len {
                covered[i] = true;
                for (o, c) in out.iter_mut().zip(src) {
                    o[i] = c[x as usize].into();
                }
            }
        } else {
            let base = x.floor();
            let lo = base as isize - 7;
            if lo >= 0 && (lo + 16) as usize <= len {
                covered[i] = true;
                let w = lanczos_weights(x - base);
                for (o, c) in out.iter_mut().zip(src) {
                    let taps = &c[lo as usize..lo as usize + 16];
                    o[i] = taps.iter().zip(&w).map(|(s, w)| (*s).into() * w).sum();
                }
            }
        }
    }
    (out, covered)
}

/// Compares `out` (what was played) with `reference` (what was sent).
pub fn compare(reference: &Wav, out: &Wav) -> Result<Comparison, String> {
    if reference.sample_rate != out.sample_rate {
        return Err(format!(
            "sample rates differ: {} vs {} Hz",
            reference.sample_rate, out.sample_rate
        ));
    }
    if reference.channels != out.channels {
        return Err(format!(
            "channel counts differ: {} vs {}",
            reference.channels, out.channels
        ));
    }
    let sr = reference.sample_rate as usize;
    let chans = reference.channels;
    let rm = mono(reference);
    let om = mono(out);
    let block = sr.min(rm.len());
    if block < sr / 10 || om.len() < block {
        return Err("files too short to compare (need 0.1 s)".into());
    }
    let block_db =
        |p: usize| db(rm[p..p + block].iter().map(|v| v * v).sum::<f64>() / block as f64);

    // 1. Anchor: the loudest block of each eighth of the reference, each
    // searched over the whole output; the offset most of them agree on wins.
    // One block alone can match a similar passage elsewhere (repeated
    // drums, a few notes) when its own stretch of the output is damaged.
    let step = sr / 2;
    let mut starts: Vec<usize> = (0..=rm.len() - block).step_by(step).collect();
    if starts.last() != Some(&(rm.len() - block)) {
        starts.push(rm.len() - block);
    }
    let sections = 8.min(starts.len());
    let mut votes: Vec<(f64, f64)> = Vec::new(); // (offset, score)
    for chunk in starts.chunks(starts.len().div_ceil(sections)) {
        let p = *chunk
            .iter()
            .max_by(|&&a, &&b| block_db(a).total_cmp(&block_db(b)))
            .unwrap();
        if block_db(p) < SILENT_DB + 5.0 {
            continue;
        }
        if let Some((q, score)) = best_match(&rm[p..p + block], &om) {
            votes.push((q - p as f64, score));
        }
    }
    let agree = 0.002 * sr as f64;
    let (mut offset, score) = votes
        .iter()
        .map(|&(o, s)| {
            let support: f64 = votes
                .iter()
                .filter(|v| (v.0 - o).abs() < agree)
                .map(|v| v.1)
                .sum();
            (o, s, support)
        })
        .max_by(|a, b| a.2.total_cmp(&b.2).then(a.1.total_cmp(&b.1)))
        .map(|(o, s, _)| (o, s))
        .ok_or("the reference is silent")?;
    if score < 0.5 {
        return Err(format!(
            "could not line the files up (best correlation {score:.2}): is this the right reference?"
        ));
    }

    // 2. Track the offset on short blocks (drift barely smears them), each
    // searched near the previous offset.
    let tb = (sr / 5).min(rm.len());
    let tb_db = |p: usize| db(rm[p..p + tb].iter().map(|v| v * v).sum::<f64>() / tb as f64);
    let mut track: Vec<usize> = (0..=rm.len() - tb).step_by(sr / 10).collect();
    if track.last() != Some(&(rm.len() - tb)) {
        track.push(rm.len() - tb);
    }
    let block = tb;
    let search = sr / 33; // ±30 ms
    let mut points: Vec<(usize, f64, f64)> = Vec::new(); // (block centre, offset, score)
    for &p in &track {
        if tb_db(p) < SILENT_DB + 5.0 {
            continue;
        }
        let blk = &rm[p..p + block];
        let lo = (p as f64 + offset).round() as isize - search as isize;
        let lo_c = lo.max(0) as usize;
        let hi = ((p as f64 + offset).round() as isize + (block + search) as isize).max(0) as usize;
        let hi_c = hi.min(om.len());
        let local = (hi_c > lo_c + block)
            .then(|| best_match(blk, &om[lo_c..hi_c]))
            .flatten()
            .filter(|m| m.1 >= 0.5)
            .map(|(k, s)| (lo_c as f64 + k, s));
        // Far from the previous offset (a large timing jump) only on a strong
        // match of a 1 s block around this one: 0.2 s of a damaged stretch
        // can match a similar passage elsewhere (same notes, same drums).
        let found = local.or_else(|| {
            let lo = (p + block / 2)
                .saturating_sub(sr / 2)
                .min(rm.len() - sr.min(rm.len()));
            let long = &rm[lo..(lo + sr).min(rm.len())];
            best_match(long, &om)
                .filter(|m| m.1 >= 0.8)
                .map(|(k, sc)| (k + (p - lo) as f64, sc)) // lo ≤ p
        });
        if let Some((pos, s)) = found {
            offset = pos - p as f64;
            // When the offset drifts within the block, the match follows
            // where the block's energy is (a kick at its start), not its
            // middle: date the point at the energy centroid.
            let (mut m0, mut m1) = (0.0, 0.0);
            for (i, v) in blk.iter().enumerate() {
                m0 += v * v;
                m1 += i as f64 * v * v;
            }
            let centroid = if m0 > 0.0 {
                (m1 / m0).round() as usize
            } else {
                block / 2
            };
            points.push((p + centroid, offset, s));
        }
    }
    if points.is_empty() {
        return Err("no block of the reference could be found in the output".into());
    }

    // 3. Split at timing jumps; fit a line per segment.
    let jump = JUMP_S * sr as f64;
    let mut groups: Vec<Vec<(usize, f64)>> = vec![vec![(points[0].0, points[0].1)]];
    let mut glitches = Vec::new();
    for w in points.windows(2) {
        let (d, dt) = (w[1].1 - w[0].1, (w[1].0 - w[0].0) as f64);
        // 2500 ppm: beyond any drift correction.
        if d.abs() > jump.max(dt * 2.5e-3) {
            glitches.push(Glitch {
                time_s: w[0].0 as f64 / sr as f64,
                duration_s: dt / sr as f64,
                channel: None,
                kind: GlitchKind::TimingJump,
                level_db: d / sr as f64 * 1e3,
            });
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().push((w[1].0, w[1].1));
    }
    let lines: Vec<(f64, f64)> = groups
        .iter()
        .map(|g| {
            let pts: Vec<(f64, f64)> = g.iter().map(|&(x, y)| (x as f64, y)).collect();
            // Drop blocks that locked onto the wrong period of a tone.
            let (a, b) = fit(&pts);
            let res: Vec<f64> = pts.iter().map(|p| (p.1 - a - b * p.0).abs()).collect();
            let limit = (3.0 * percentile(&res, 0.5)).max(1.0);
            let kept: Vec<(f64, f64)> = pts
                .iter()
                .zip(&res)
                .filter(|(_, r)| **r <= limit)
                .map(|(p, _)| *p)
                .collect();
            fit(if kept.len() >= 2 { &kept } else { &pts })
        })
        .collect();
    let mut segments = vec![Segment {
        from: 0,
        a: lines[0].0,
        b: lines[0].1,
        knots: Vec::new(),
    }];
    // Place each boundary where the next segment's alignment starts to fit
    // better, window by window, between the two blocks around the jump.
    let win = sr / 100;
    for gi in 1..groups.len() {
        let prev_end = groups[gi - 1].last().unwrap().0;
        let next_start = groups[gi][0].0;
        let (pa, pb) = lines[gi - 1];
        let (na, nb) = lines[gi];
        let err = |a: f64, b: f64, w0: usize| {
            (w0..(w0 + win).min(rm.len()))
                .map(|i| {
                    let x = (i as f64 + a + b * i as f64).round();
                    let o = if x >= 0.0 && (x as usize) < om.len() {
                        om[x as usize]
                    } else {
                        0.0
                    };
                    (o - rm[i]).powi(2)
                })
                .sum::<f64>()
        };
        let wins: Vec<usize> = (prev_end..next_start).step_by(win).collect();
        // Boundary minimizing prev-error before + next-error after.
        let mut best = (f64::INFINITY, next_start);
        let ep: Vec<f64> = wins.iter().map(|&w0| err(pa, pb, w0)).collect();
        let en: Vec<f64> = wins.iter().map(|&w0| err(na, nb, w0)).collect();
        for cut in 0..=wins.len() {
            let total: f64 = ep[..cut].iter().sum::<f64>() + en[cut..].iter().sum::<f64>();
            if total < best.0 {
                best = (total, wins.get(cut).copied().unwrap_or(next_start));
            }
        }
        segments.push(Segment {
            from: best.1,
            a: na,
            b: nb,
            knots: Vec::new(),
        });
        if let Some(g) = glitches
            .iter_mut()
            .filter(|g| g.kind == GlitchKind::TimingJump)
            .nth(gi - 1)
        {
            g.time_s = best.1 as f64 / sr as f64;
            g.duration_s = win as f64 / sr as f64;
        }
    }
    // Refine: the block offsets above are smeared by drift within each
    // block. With the output resampled along the current estimate, what is
    // left is a small shift that short blocks measure precisely. Knots
    // follow a rate that changes over time; the line is refitted through
    // them, so its slope stays the mean drift.
    let n = rm.len();
    for pass in 0..3 {
        let (al, cov) = resample_along(&[om.as_slice()], &segments, n, false);
        let ends: Vec<usize> = segments
            .iter()
            .skip(1)
            .map(|s| s.from)
            .chain(std::iter::once(n))
            .collect();
        let pad = if pass == 0 { search } else { 8 };
        for (seg, &end) in segments.iter_mut().zip(&ends) {
            let mut knots = Vec::new();
            for &p in track
                .iter()
                .filter(|&&p| p >= seg.from + pad && p + tb + pad <= end)
            {
                if tb_db(p) < SILENT_DB + 5.0 || !cov[p - pad..p + tb + pad].iter().all(|&c| c) {
                    continue;
                }
                if let Some((k, sc)) = best_match(&rm[p..p + tb], &al[0][p - pad..p + tb + pad]) {
                    if sc >= 0.5 {
                        let at = (p + tb / 2) as f64;
                        knots.push((at, seg.offset(at) + k - pad as f64));
                    }
                }
            }
            if knots.is_empty() {
                continue;
            }
            // A knot locked onto the wrong period of a tone stands out from
            // its neighbours: replace it by their median.
            let vals: Vec<f64> = knots.iter().map(|k| k.1).collect();
            for (j, k) in knots.iter_mut().enumerate() {
                let near = &vals[j.saturating_sub(2)..(j + 3).min(vals.len())];
                let m = percentile(near, 0.5);
                if (k.1 - m).abs() > 0.25e-3 * sr as f64 {
                    k.1 = m;
                }
            }
            let (a, b) = if knots.len() >= 2 {
                fit(&knots)
            } else {
                (knots[0].1 - seg.b * knots[0].0, seg.b)
            };
            seg.a = a;
            seg.b = b;
            seg.knots = knots.iter().map(|&(p, o)| (p, o - a - b * p)).collect();
        }
    }
    let wander_s = segments
        .iter()
        .flat_map(|s| s.knots.iter().map(|k| k.1.abs()))
        .fold(0.0, f64::max)
        / sr as f64;
    let longest = (0..groups.len())
        .max_by_key(|&g| groups[g].last().unwrap().0 - groups[g][0].0)
        .unwrap();
    let drift_ppm = if groups[longest].len() >= 2 {
        segments[longest].b * 1e6
    } else {
        0.0
    };
    let latency_s = segments[0].offset(0.0) / sr as f64;
    let alignment = points
        .iter()
        .map(|&(c, o, s)| AlignPoint {
            time_s: c as f64 / sr as f64,
            offset_s: o / sr as f64,
            score: s,
        })
        .collect();

    // 4. Aligned output. Whole-sample offsets (raw, no resampling) are
    // compared exactly; anything else is interpolated.
    let ref_ch: Vec<Vec<f32>> = (0..chans).map(|c| reference.channel(c)).collect();
    let out_ch: Vec<Vec<f32>> = (0..chans).map(|c| out.channel(c)).collect();
    let integer = segments.iter().enumerate().all(|(si, s)| {
        let o = s.a.round();
        // Try the rounded offset: most samples must match exactly.
        s.b.abs() * n as f64 <= 0.5 && s.knots.iter().all(|k| k.1.abs() < 0.5) && {
            let end = segments.get(si + 1).map_or(n, |t| t.from);
            let mut same = 0usize;
            let mut total = 0usize;
            for i in (s.from..end).step_by(7) {
                let x = i as isize + o as isize;
                if x >= 0 && (x as usize) < om.len() && rm[i].abs() > 1e-6 {
                    total += 1;
                    if out_ch
                        .iter()
                        .zip(&ref_ch)
                        .all(|(oc, rc)| oc[x as usize] == rc[i])
                    {
                        same += 1;
                    }
                }
            }
            total > 0 && same * 2 > total
        }
    });
    let srcs: Vec<&[f32]> = out_ch.iter().map(|c| c.as_slice()).collect();
    let (aligned, covered) = resample_along(&srcs, &segments, n, integer);
    let first = covered.iter().position(|&c| c).unwrap_or(n);
    let last = covered.iter().rposition(|&c| c).map_or(0, |l| l + 1);
    let compared = covered.iter().filter(|&&c| c).count();

    let exact = integer.then(|| {
        let mut m = ExactMatch {
            compared_samples: 0,
            differing_samples: 0,
            max_abs_diff: 0.0,
        };
        for c in 0..chans as usize {
            for i in (0..n).filter(|&i| covered[i]) {
                let (r, o) = (ref_ch[c][i], aligned[c][i] as f32);
                m.compared_samples += 1;
                if r != o {
                    m.differing_samples += 1;
                    m.max_abs_diff = m.max_abs_diff.max((r - o).abs());
                }
            }
        }
        m
    });

    // 5. Channel swap.
    let corr = |a: &[f32], b: &[f64]| {
        let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
        for i in (0..n).filter(|&i| covered[i]) {
            let x = a[i] as f64;
            ab += x * b[i];
            aa += x * x;
            bb += b[i] * b[i];
        }
        if aa * bb > 0.0 {
            ab / (aa * bb).sqrt()
        } else {
            0.0
        }
    };
    let channels_swapped = chans == 2 && {
        let same = corr(&ref_ch[0], &aligned[0]) + corr(&ref_ch[1], &aligned[1]);
        let crossed = corr(&ref_ch[0], &aligned[1]) + corr(&ref_ch[1], &aligned[0]);
        crossed > same + 0.2
    };

    // 6. Windows: glitches and quality.
    let mut quality = Vec::new();
    for c in 0..chans as usize {
        let (r, o) = (&ref_ch[c], &aligned[c]);
        let nwin = n / win;
        let ref_db: Vec<f64> = (0..nwin)
            .map(|k| {
                db((k * win..(k + 1) * win)
                    .map(|i| (r[i] as f64).powi(2))
                    .sum::<f64>()
                    / win as f64)
            })
            .collect();
        let mut seg = Vec::new();
        for k in 0..nwin {
            let range = k * win..(k + 1) * win;
            if !range.clone().all(|i| covered[i]) {
                continue;
            }
            let (mut er, mut ee, mut eo) = (0.0, 0.0, 0.0);
            for i in range {
                let (x, y) = (r[i] as f64, o[i]);
                er += x * x;
                ee += (y - x).powi(2);
                eo += y * y;
            }
            let t = (k * win) as f64 / sr as f64;
            if ref_db[k] > SILENT_DB {
                let nr = db(ee / er);
                seg.push(-nr);
                // A codec spreads some of an attack into the window before
                // it (pre-echo): judge a window against a quarter of its
                // louder neighbour's energy too. A dropout or wrong audio
                // still stands out against the window's own energy.
                let near = [k.wrapping_sub(1), k + 1]
                    .iter()
                    .filter(|&&j| j < nwin)
                    .map(|&j| 10f64.powf(ref_db[j] / 10.0) * win as f64)
                    .fold(0.0, f64::max);
                let nr_local = db(ee / er.max(0.25 * near));
                if nr_local > DISTORTION_DB {
                    glitches.push(Glitch {
                        time_s: t,
                        duration_s: win as f64 / sr as f64,
                        channel: Some(c as u16),
                        kind: if eo < 0.1 * er {
                            GlitchKind::Dropout
                        } else {
                            GlitchKind::Distortion
                        },
                        level_db: nr,
                    });
                }
            } else {
                // Silent here and around (a codec may spread an attack's
                // pre-echo into the window before it).
                let quiet =
                    (k.saturating_sub(2)..(k + 3).min(nwin)).all(|j| ref_db[j] <= SILENT_DB);
                let level = db(eo / win as f64);
                if quiet && level > NOISE_DB {
                    glitches.push(Glitch {
                        time_s: t,
                        duration_s: win as f64 / sr as f64,
                        channel: Some(c as u16),
                        kind: GlitchKind::NoiseInSilence,
                        level_db: level,
                    });
                }
            }
        }
        // Spectral distance on 1024-sample windows.
        let nfft = 1024;
        let hann: Vec<f64> = (0..nfft)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / nfft as f64).cos())
            .collect();
        let bands: Vec<(usize, usize)> = {
            let mut v = Vec::new();
            let mut f = 50.0f64;
            let top = 16_000f64.min(sr as f64 / 2.0);
            while f * 2f64.powf(1.0 / 3.0) <= top {
                let hi = f * 2f64.powf(1.0 / 3.0);
                let (a, b) = (
                    (f * nfft as f64 / sr as f64).round() as usize,
                    (hi * nfft as f64 / sr as f64).round() as usize,
                );
                if b > a {
                    v.push((a, b));
                }
                f = hi;
            }
            v
        };
        let spectrum = |x: &dyn Fn(usize) -> f64, at: usize| {
            let mut buf: Vec<Complex> = (0..nfft)
                .map(|i| Complex {
                    re: x(at + i) * hann[i],
                    im: 0.0,
                })
                .collect();
            fft(&mut buf, false);
            bands
                .iter()
                .map(|&(a, b)| buf[a..b].iter().map(|c| c.norm_sqr()).sum::<f64>())
                .collect::<Vec<f64>>()
        };
        let mut lsd = Vec::new();
        let mut at = first;
        while at + nfft <= last {
            let lvl = db((at..at + nfft).map(|i| (r[i] as f64).powi(2)).sum::<f64>() / nfft as f64);
            if lvl > SILENT_DB {
                let pr = spectrum(&|i| r[i] as f64, at);
                let po = spectrum(&|i| o[i], at);
                let floor = pr.iter().copied().fold(0.0, f64::max) * 1e-6;
                let d: Vec<f64> = pr
                    .iter()
                    .zip(&po)
                    .filter(|(p, _)| **p > floor)
                    .map(|(p, q)| (db(p + floor) - db(q + floor)).powi(2))
                    .collect();
                if !d.is_empty() {
                    lsd.push((d.iter().sum::<f64>() / d.len() as f64).sqrt());
                }
            }
            at += nfft;
        }
        quality.push(ChannelQuality {
            active_windows: seg.len(),
            seg_snr_db: percentile(&seg, 0.5),
            seg_snr_p5_db: percentile(&seg, 0.05),
            spectral_distance_db: percentile(&lsd, 0.5),
        });
    }

    Ok(Comparison {
        latency_s,
        drift_ppm,
        wander_s,
        alignment,
        compared_s: compared as f64 / sr as f64,
        missing_start_s: first as f64 / sr as f64,
        missing_end_s: (n - last.max(first)) as f64 / sr as f64,
        exact,
        channels_swapped,
        channels: quality,
        glitches: merge_events(glitches, chans),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    fn clip() -> Wav {
        Wav {
            sample_rate: SR,
            channels: 2,
            samples: test_signal(SR, 4.0),
        }
    }

    /// `reference` delayed by `delay` samples, with silence around it.
    fn delayed(reference: &Wav, delay: usize, tail: usize) -> Wav {
        let mut samples = vec![0.0; delay * 2];
        samples.extend_from_slice(&reference.samples);
        samples.extend(std::iter::repeat_n(0.0, tail * 2));
        Wav {
            samples,
            ..reference.clone()
        }
    }

    #[test]
    fn identical_but_delayed_is_bit_exact() {
        let r = clip();
        let c = compare(&r, &delayed(&r, 12_345, 1000)).unwrap();
        assert!(
            (c.latency_s - 12_345.0 / 48_000.0).abs() < 1e-6,
            "{}",
            c.latency_s
        );
        assert!(c.drift_ppm.abs() < 1.0, "{}", c.drift_ppm);
        assert!(c.exact.unwrap().bit_exact(), "{:?}", c.exact);
        assert!(c.glitches.is_empty(), "{:?}", c.glitches);
        assert!(!c.channels_swapped);
        assert_eq!((c.missing_start_s, c.missing_end_s), (0.0, 0.0));
    }

    #[test]
    fn finds_a_dropout_and_counts_differing_samples() {
        let r = clip();
        let mut o = delayed(&r, 4800, 0);
        // Silence 20 ms at 1.0 s of the reference.
        let at = 4800 + 48_000;
        o.samples[at * 2..(at + 960) * 2]
            .iter_mut()
            .for_each(|s| *s = 0.0);
        let c = compare(&r, &o).unwrap();
        assert_eq!(c.glitches.len(), 1, "{:?}", c.glitches);
        let g = &c.glitches[0];
        assert_eq!(g.kind, GlitchKind::Dropout);
        assert!((g.time_s - 1.0).abs() < 0.011, "{g:?}");
        let e = c.exact.unwrap();
        assert!(!e.bit_exact() && e.differing_samples > 1000, "{e:?}");
    }

    #[test]
    fn finds_noise_in_silence() {
        let r = clip();
        let mut o = delayed(&r, 100, 0);
        // A click in the middle gap (2.0 s).
        o.samples[(100 + 96_000) * 2] = 0.8;
        let c = compare(&r, &o).unwrap();
        assert_eq!(c.glitches.len(), 1, "{:?}", c.glitches);
        assert_eq!(c.glitches[0].kind, GlitchKind::NoiseInSilence);
        assert_eq!(c.glitches[0].channel, Some(0));
    }

    #[test]
    fn measures_drift_and_stays_clean_when_resampled() {
        // Output played 500 ppm slow: stretched by linear-phase resampling.
        let r = clip();
        let ratio = 1.0 + 500e-6;
        let frames = (r.frames() as f64 * ratio) as usize;
        let mut samples = vec![0.0f32; 2000 * 2];
        for j in 0..frames {
            let x = j as f64 / ratio;
            let base = x.floor();
            let w = lanczos_weights(x - base);
            for c in 0..2 {
                let mut v = 0.0;
                for (k, wk) in w.iter().enumerate() {
                    let i = base as isize - 7 + k as isize;
                    if i >= 0 && (i as usize) < r.frames() {
                        v += r.samples[i as usize * 2 + c] as f64 * wk;
                    }
                }
                samples.push(v as f32);
            }
        }
        let o = Wav {
            samples,
            ..r.clone()
        };
        let c = compare(&r, &o).unwrap();
        assert!((c.drift_ppm - 500.0).abs() < 20.0, "{}", c.drift_ppm);
        assert!(c.exact.is_none());
        assert!(c.glitches.is_empty(), "{:?}", c.glitches);
        assert!(
            (c.latency_s * 48_000.0 - 2000.0).abs() < 0.05,
            "{}",
            c.latency_s
        );
        assert!(c.channels[0].seg_snr_db > 40.0, "{:?}", c.channels);
        assert!(c.channels[0].spectral_distance_db < 0.5, "{:?}", c.channels);
    }

    #[test]
    fn finds_a_timing_jump() {
        // 10 ms of the reference skipped at 1.6 s (a buffer reset).
        let r = clip();
        let cut = 76_800;
        let mut samples = vec![0.0; 2400 * 2];
        samples.extend_from_slice(&r.samples[..cut * 2]);
        samples.extend_from_slice(&r.samples[(cut + 480) * 2..]);
        let o = Wav {
            samples,
            ..r.clone()
        };
        let c = compare(&r, &o).unwrap();
        let jumps: Vec<_> = c
            .glitches
            .iter()
            .filter(|g| g.kind == GlitchKind::TimingJump)
            .collect();
        assert_eq!(jumps.len(), 1, "{:?}", c.glitches);
        assert!((jumps[0].time_s - 1.6).abs() < 0.02, "{:?}", jumps[0]);
        assert!(
            (jumps[0].level_db + 10.0).abs() < 0.5,
            "jump in ms: {:?}",
            jumps[0]
        );
    }

    #[test]
    fn detects_swapped_channels() {
        let r = clip();
        let mut o = delayed(&r, 480, 0);
        o.samples.chunks_exact_mut(2).for_each(|f| f.swap(0, 1));
        assert!(compare(&r, &o).unwrap().channels_swapped);
    }

    #[test]
    fn refuses_unrelated_audio() {
        let r = clip();
        let o = Wav {
            samples: test_signal(SR, 4.0).iter().rev().copied().collect(),
            ..r.clone()
        };
        assert!(compare(&r, &o).is_err());
    }
}
