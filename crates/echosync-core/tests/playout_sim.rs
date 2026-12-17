//! Simulates the receiver's playout loop (jitter estimator + jitter buffer +
//! drift controller + a device that pulls audio in chunks) against a sender
//! with a skewed clock and network jitter, and checks that it settles without
//! underrun cycles.

use echosync_core::jitter::JitterBuffer;
use echosync_core::{DriftController, JitterEstimator};
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
enum Network {
    /// 0–3 ms of delay, plus a 15 ms spike on 1 % of packets.
    Steady,
    /// As `Steady`, and every N seconds the sender stalls 50 ms, then sends
    /// what it held back in one burst (Windows loopback before the keep-alive).
    Stalls(f64),
    /// As `Steady`, and every N seconds three packets in a row arrive 35 ms
    /// late (seen on a real Windows → Linux LAN link).
    Spikes(f64),
}

struct Outcome {
    /// Mean correction over the last minute, ppm.
    late_ppm: f64,
    /// Underrun frames over the last minute.
    late_underruns: u64,
    /// Mean jitter-buffer target over the last minute, ms.
    late_target_ms: f64,
    rebuffers: u64,
}

/// Time step 0.25 ms. Frames are 10 ms; the device pulls 256 samples
/// (5.3 ms) at a time, like a PipeWire quantum; the receiver loop runs every
/// 2 ms and tops the device queue up to 20 ms. As in the receiver, the
/// jitter target follows the estimator within 20–200 ms.
fn simulate(skew_ppm: f64, seconds: f64, network: Network) -> Outcome {
    const FRAME: f64 = 0.010;
    const QUANTUM: f64 = 256.0 / 48_000.0;
    const QUEUE: f64 = 0.020;
    let (min, max) = (Duration::from_millis(20), Duration::from_millis(200));
    let frame = Duration::from_secs_f64(FRAME);
    let frames_for = |target: Duration| (target.as_secs_f64() / FRAME).ceil() as usize;
    let dt = 0.000_25;

    let mut target = Duration::from_millis(40);
    let mut estimator = JitterEstimator::new(48_000);
    let mut jb = JitterBuffer::new(frames_for(target));
    let mut ctl = DriftController::new(target + Duration::from_secs_f64(QUEUE), 2000);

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
    let mut playing = false;
    let (mut ppm_sum, mut target_sum, mut n, mut late_underruns) = (0.0, 0.0, 0u64, 0u64);
    let late = seconds - 60.0;

    let steps = (seconds / dt) as usize;
    for i in 0..steps {
        let t = i as f64 * dt;
        // Sender: one frame per 10 ms of *its* clock.
        if t >= next_send {
            let mut at = t + rand() * 0.003 + if rand() < 0.01 { 0.015 } else { 0.0 };
            match network {
                Network::Steady => {}
                Network::Stalls(every) => {
                    let start = (t / every).floor() * every;
                    if start > 0.0 && t < start + 0.050 {
                        at = at.max(start + 0.050);
                    }
                }
                Network::Spikes(every) => {
                    let start = (t / every).floor() * every;
                    if start > 0.0 && t >= start && t < start + 3.0 * FRAME {
                        at += 0.035;
                    }
                }
            }
            in_flight.push((at, seq));
            seq = seq.wrapping_add(1);
            next_send += FRAME / (1.0 + skew_ppm * 1e-6);
        }
        in_flight.retain(|&(at, s)| {
            if at <= t {
                estimator.on_packet(Duration::from_secs_f64(at), s as u64 * 480);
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
        // Receiver loop, in the same order as `echosync receive`.
        if t >= next_loop {
            let new_target = estimator.target(frame, min, max);
            if new_target.abs_diff(target) > Duration::from_millis(2) {
                target = new_target;
                jb.set_target(frames_for(target));
                ctl.set_target(target + Duration::from_secs_f64(QUEUE));
            }
            let level = Duration::from_secs_f64(jb.depth() as f64 * FRAME + queued);
            if playing {
                ctl.update(level, Duration::from_secs_f64(t - last_loop));
            }
            last_loop = t;
            while queued < QUEUE {
                let before = jb.stats();
                let _ = jb.pop(); // every variant yields one frame of audio
                let after = jb.stats();
                playing = after.played + after.missing + after.underruns
                    > before.played + before.missing + before.underruns;
                if after.underruns > before.underruns {
                    ctl.on_underrun();
                    if t >= late {
                        late_underruns += 1;
                    }
                }
                queued += FRAME * ctl.ratio();
            }
            next_loop += 0.002;
            if t >= late {
                ppm_sum += ctl.ppm();
                target_sum += target.as_secs_f64() * 1e3;
                n += 1;
            }
        }
    }
    Outcome {
        late_ppm: ppm_sum / n as f64,
        late_underruns,
        late_target_ms: target_sum / n as f64,
        rebuffers: jb.stats().rebuffers,
    }
}

#[test]
fn settles_on_the_clock_skew_without_underrun_cycles() {
    for skew in [-300.0, 0.0, 300.0] {
        let o = simulate(skew, 240.0, Network::Steady);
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
        assert!(o.late_target_ms < 35.0, "target {:.0} ms", o.late_target_ms);
        assert_eq!(o.rebuffers, 0, "skew {skew}");
    }
}

#[test]
fn recurring_delay_spikes_are_absorbed() {
    // After the first spike, the target covers the next ones: no underruns
    // once settled, and the drift estimate is not disturbed.
    for skew in [-300.0, 0.0, 300.0] {
        let o = simulate(skew, 240.0, Network::Spikes(30.0));
        assert_eq!(o.late_underruns, 0, "skew {skew}");
        assert!(
            (o.late_ppm - skew).abs() < 60.0,
            "skew {skew}: correction {:.0} ppm",
            o.late_ppm
        );
        assert!(o.late_target_ms < 60.0, "target {:.0} ms", o.late_target_ms);
    }
}

#[test]
fn sender_stalls_are_absorbed_without_rebuffering() {
    for skew in [-300.0, 0.0, 300.0] {
        let o = simulate(skew, 240.0, Network::Stalls(7.0));
        assert_eq!(o.rebuffers, 0, "skew {skew}");
        assert!(o.late_underruns <= 3, "skew {skew}: {}", o.late_underruns);
        assert!(
            (o.late_ppm - skew).abs() < 60.0,
            "skew {skew}: correction {:.0} ppm",
            o.late_ppm
        );
    }
}

/// Not a check, a probe: `cargo test -p echosync-core --test playout_sim -- --ignored --nocapture`.
#[test]
#[ignore]
fn print_scenarios() {
    for network in [Network::Steady, Network::Spikes(30.0), Network::Stalls(7.0)] {
        for skew in [-500.0, 0.0, 500.0] {
            let o = simulate(skew, 240.0, network);
            println!(
                "{network:?} skew {skew:+5.0}: correction {:+6.0} ppm, target {:3.0} ms, \
                 underruns last minute {:3}, rebuffers {}",
                o.late_ppm, o.late_target_ms, o.late_underruns, o.rebuffers
            );
        }
    }
}
