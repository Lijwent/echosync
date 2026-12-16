//! Simulates the receiver's playout loop (jitter buffer + drift controller +
//! a device that pulls audio in chunks) against a sender with a skewed clock
//! and network jitter, and checks it settles without underrun cycles.

use echosync_core::jitter::JitterBuffer;
use echosync_core::DriftController;
use std::time::Duration;

struct Outcome {
    /// Mean correction over the last minute, ppm.
    late_ppm: f64,
    /// Underrun frames over the last minute.
    late_underruns: u64,
    rebuffers: u64,
}

/// Time step 0.25 ms. Frames are 10 ms; the device pulls 256 samples
/// (5.3 ms) at a time, like a PipeWire quantum; the receiver loop runs every
/// 2 ms and tops the device queue up to 20 ms; the jitter target is 21 ms.
///
/// `stall_every`: every N seconds the sender stalls for 50 ms, then sends
/// what it held back in one burst (Windows loopback when audio stops).
fn simulate(skew_ppm: f64, seconds: f64, on_underrun: bool, stall_every: Option<f64>) -> Outcome {
    const FRAME: f64 = 0.010;
    const QUANTUM: f64 = 256.0 / 48_000.0;
    const QUEUE: f64 = 0.020;
    const TARGET: f64 = 0.021;
    let dt = 0.000_25;
    let target_frames = (TARGET / FRAME).ceil() as usize;
    let mut jb = JitterBuffer::new(target_frames);
    let mut ctl = DriftController::new(Duration::from_secs_f64(TARGET + QUEUE), 2000);

    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };

    // Packets in flight: (arrival time, sequence).
    let mut in_flight: Vec<(f64, u32)> = Vec::new();
    let mut next_send = 0.0;
    let mut seq = 0u32;
    let mut queued = 0.0f64; // device queue, seconds of output
    let mut next_pull = 0.0;
    let mut next_loop = 0.0;
    let mut last_loop = 0.0;
    let (mut ppm_sum, mut ppm_n, mut late_underruns) = (0.0, 0u64, 0u64);
    let late = seconds - 60.0;

    let steps = (seconds / dt) as usize;
    for i in 0..steps {
        let t = i as f64 * dt;
        // Sender: one frame per 10 ms of *its* clock; 0–3 ms network delay,
        // with an occasional 15 ms spike.
        if t >= next_send {
            let delay = rand() * 0.003 + if rand() < 0.01 { 0.015 } else { 0.0 };
            let mut at = t + delay;
            if let Some(every) = stall_every {
                let stall_start = (t / every).floor() * every;
                if stall_start > 0.0 && t < stall_start + 0.050 {
                    at = at.max(stall_start + 0.050);
                }
            }
            in_flight.push((at, seq));
            seq = seq.wrapping_add(1);
            next_send += FRAME / (1.0 + skew_ppm * 1e-6);
        }
        in_flight.retain(|&(at, s)| {
            if at <= t {
                jb.push(s, vec![0]);
                false
            } else {
                true
            }
        });
        // Device: pulls a whole quantum at once.
        if t >= next_pull {
            queued = (queued - QUANTUM).max(0.0);
            next_pull += QUANTUM;
        }
        // Receiver loop.
        if t >= next_loop {
            let level = Duration::from_secs_f64(jb.depth() as f64 * FRAME + queued);
            ctl.update(level, Duration::from_secs_f64(t - last_loop));
            last_loop = t;
            while queued < QUEUE {
                let before = jb.stats().underruns;
                let _ = jb.pop(); // every variant yields one frame of audio
                if jb.stats().underruns > before {
                    if on_underrun {
                        ctl.on_underrun();
                    }
                    if t >= late {
                        late_underruns += 1;
                    }
                }
                queued += FRAME * ctl.ratio();
            }
            next_loop += 0.002;
            if t >= late {
                ppm_sum += ctl.ppm();
                ppm_n += 1;
            }
        }
    }
    Outcome {
        late_ppm: ppm_sum / ppm_n as f64,
        late_underruns,
        rebuffers: jb.stats().rebuffers,
    }
}

#[test]
fn settles_on_the_clock_skew_without_underrun_cycles() {
    for skew in [-300.0, 0.0, 300.0] {
        let o = simulate(skew, 240.0, true, None);
        assert!(
            (o.late_ppm - skew).abs() < 60.0,
            "skew {skew}: correction {:.0} ppm",
            o.late_ppm
        );
        assert!(
            o.late_underruns <= 2,
            "skew {skew}: {} underruns in the last minute",
            o.late_underruns
        );
        assert_eq!(o.rebuffers, 0, "skew {skew}");
    }
}

#[test]
fn sender_stalls_are_concealed_without_rebuffering() {
    // A 50 ms hole is longer than the buffer: it must be concealed, not
    // refilled with silence, and the burst after it must not be learned as drift.
    for skew in [-300.0, 0.0, 300.0] {
        let o = simulate(skew, 240.0, true, Some(7.0));
        assert_eq!(o.rebuffers, 0, "skew {skew}");
        assert!(
            (o.late_ppm - skew).abs() < 30.0,
            "skew {skew}: correction {:.0} ppm",
            o.late_ppm
        );
    }
}

/// Not a check, a probe: `cargo test -p echosync-core --test playout_sim -- --ignored --nocapture`.
#[test]
#[ignore]
fn compare_with_and_without_underrun_hook() {
    for skew in [-500.0, -300.0, 0.0, 300.0] {
        for hook in [false, true] {
            for stall in [None, Some(7.0)] {
                let o = simulate(skew, 240.0, hook, stall);
                println!(
                    "skew {skew:+5.0} hook {hook:5} stall {stall:?}: correction {:+6.0} ppm, \
                     underruns last minute {:3}, rebuffers {}",
                    o.late_ppm, o.late_underruns, o.rebuffers
                );
            }
        }
    }
}
