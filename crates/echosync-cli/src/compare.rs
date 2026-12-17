//! `echosync compare` and `echosync testsignal`: offline checks of what a
//! receiver played (`receive --output wav:FILE`) against what was sent.

use crate::{opt, Result};
use echosync_core::analysis::{analyze_tone, compare, test_signal, Glitch};
use echosync_core::wav;

/// Glitches listed in full; the rest are counted.
const LISTED: usize = 20;

fn print_glitches(glitches: &[Glitch]) {
    println!("glitches: {}", glitches.len());
    for g in glitches.iter().take(LISTED) {
        let channel = match g.channel {
            None => "all".to_string(),
            Some(c) => c.to_string(),
        };
        let level = if g.kind == echosync_core::analysis::GlitchKind::TimingJump {
            format!("{:+.2} ms", g.level_db)
        } else {
            format!("{:.1} dB", g.level_db)
        };
        println!(
            "  {:8.3} s  {:5.0} ms  ch {channel:<3}  {:<16} {level}",
            g.time_s,
            g.duration_s * 1e3,
            g.kind.to_string()
        );
    }
    if glitches.len() > LISTED {
        println!("  ... and {} more", glitches.len() - LISTED);
    }
}

/// `echosync compare REF.wav OUT.wav` or `echosync compare --tone HZ OUT.wav`;
/// `--verbose` lists the alignment points.
/// Exits with an error when `--max-glitches N` is exceeded.
pub fn run(args: &[String]) -> Result<()> {
    let files: Vec<&String> = {
        let mut v = Vec::new();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--verbose" {
            } else if a.starts_with("--") {
                it.next(); // the other options take a value
            } else {
                v.push(a);
            }
        }
        v
    };
    let max_glitches: Option<usize> = match opt(args, "--max-glitches", String::new())?.as_str() {
        "" => None,
        n => Some(n.parse()?),
    };
    let tone: f64 = opt(args, "--tone", 0.0)?;
    let glitches = if tone > 0.0 {
        let [path] = files[..] else {
            return Err("usage: echosync compare --tone HZ OUT.wav".into());
        };
        let w = wav::read(path)?;
        let r = analyze_tone(&w, tone)?;
        println!(
            "tone {tone} Hz: {:.1} s analysed per channel, amplitude {:.3}",
            r.analysed_s, r.amplitude
        );
        println!(
            "SNR: median {:.1} dB, worst window {:.1} dB; largest phase step {:.3} rad",
            r.snr_median_db, r.snr_min_db, r.max_phase_step
        );
        print_glitches(&r.glitches);
        r.glitches.len()
    } else {
        let [reference, out] = files[..] else {
            return Err("usage: echosync compare REF.wav OUT.wav".into());
        };
        let (rw, ow) = (wav::read(reference)?, wav::read(out)?);
        let c = compare(&rw, &ow)?;
        println!(
            "offset {:.2} ms, drift {:+.1} ppm (wandering up to {:.2} ms), {:.1} s compared \
             ({} alignment points)",
            c.latency_s * 1e3,
            c.drift_ppm,
            c.wander_s * 1e3,
            c.compared_s,
            c.alignment.len()
        );
        if crate::flag(args, "--verbose") {
            println!("alignment (reference time: output offset, correlation):");
            for a in &c.alignment {
                println!(
                    "  {:7.2} s: {:9.3} ms  {:.2}",
                    a.time_s,
                    a.offset_s * 1e3,
                    a.score
                );
            }
        }
        if c.missing_start_s > 0.0 || c.missing_end_s > 0.0 {
            println!(
                "not covered by the output: {:.2} s at the start, {:.2} s at the end",
                c.missing_start_s, c.missing_end_s
            );
        }
        match c.exact {
            Some(e) if e.bit_exact() => println!("bit-exact ({} samples)", e.compared_samples),
            Some(e) => println!(
                "not bit-exact: {} of {} samples differ, by up to {:.6}",
                e.differing_samples, e.compared_samples, e.max_abs_diff
            ),
            None => println!("bit-exactness: n/a (output is resampled)"),
        }
        if c.channels_swapped {
            println!("warning: left and right channels are swapped");
        }
        for (i, q) in c.channels.iter().enumerate() {
            println!(
                "channel {i}: segmental SNR median {:.1} dB, 5th percentile {:.1} dB, \
                 spectral distance {:.2} dB ({} active 10 ms windows)",
                q.seg_snr_db, q.seg_snr_p5_db, q.spectral_distance_db, q.active_windows
            );
        }
        print_glitches(&c.glitches);
        c.glitches.len()
    };
    match max_glitches {
        Some(max) if glitches > max => {
            Err(format!("{glitches} glitches, more than --max-glitches {max}").into())
        }
        _ => Ok(()),
    }
}

/// `echosync testsignal OUT.wav [--seconds N]`: writes the stereo test clip.
pub fn testsignal(args: &[String]) -> Result<()> {
    let path = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .ok_or("usage: echosync testsignal OUT.wav [--seconds N]")?;
    let seconds: f64 = opt(args, "--seconds", 10.0)?;
    let sr = echosync_proto::StreamConfig::default().sample_rate;
    wav::write_f32(path, sr, 2, &test_signal(sr, seconds))?;
    println!("wrote a {seconds} s stereo test clip to {path}");
    Ok(())
}
