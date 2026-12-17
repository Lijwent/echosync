//! End to end over loopback: a real receiver records what it plays
//! (`--output wav:FILE`), a real sender streams the stereo test clip
//! (`--source file:WAV`) through pairing and QUIC, and `compare` checks the
//! recording against the clip.

use echosync_core::analysis::{compare, test_signal, Comparison};
use echosync_core::wav::{self, Wav};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_echosync");
const CLIP_S: f64 = 4.0;

struct Run {
    cmp: Comparison,
    /// Packets the sender dropped on purpose (`--loss`).
    dropped: u32,
}

/// Streams the clip from a sender with `send_args` to a receiver with
/// `recv_args`, and compares what the receiver played with the clip.
fn run(recv_args: &[&str], send_args: &[&str]) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let clip_path = dir.path().join("clip.wav");
    let out_path = dir.path().join("out.wav");
    let clip = Wav {
        sample_rate: 48_000,
        channels: 2,
        samples: test_signal(48_000, CLIP_S),
    };
    wav::write_f32(&clip_path, 48_000, 2, &clip.samples).unwrap();

    let mut receiver = Command::new(BIN)
        .env("ECHOSYNC_CONFIG_DIR", dir.path().join("rx"))
        .args(["receive", "--no-mdns", "--bind", "127.0.0.1:0", "--seconds"])
        .arg((CLIP_S + 6.0).to_string())
        .arg("--output")
        .arg(format!("wav:{}", out_path.display()))
        .args(recv_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    // The pairing link carries the port and the PIN.
    let (tx, rx) = mpsc::channel();
    let stdout = receiver.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            let _ = tx.send(line);
        }
    });
    let link = loop {
        let line = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("receiver printed no pairing link");
        if let Some(i) = line.find("echosync://") {
            break line[i..].trim_end_matches('\'').to_string();
        }
    };
    let port = link.split(':').nth(2).unwrap().split('?').next().unwrap();
    let pin = link.split("pin=").nth(1).unwrap();

    let sender = Command::new(BIN)
        .env("ECHOSYNC_CONFIG_DIR", dir.path().join("tx"))
        .args([
            "send",
            &format!("127.0.0.1:{port}"),
            "--pin",
            pin,
            "--source",
        ])
        .arg(format!("file:{}", clip_path.display()))
        .args(send_args)
        .output()
        .unwrap();
    let sent = String::from_utf8_lossy(&sender.stdout).to_string();
    assert!(sender.status.success(), "sender failed: {sent}");
    let dropped = sent
        .lines()
        .find_map(|l| {
            l.split(" dropped on purpose")
                .next()
                .filter(|_| l.contains("dropped"))
        })
        .and_then(|l| l.split_whitespace().last()?.parse().ok())
        .unwrap_or(0);
    assert!(receiver.wait().unwrap().success(), "receiver failed");
    let log: Vec<String> = rx.try_iter().collect();

    let out = wav::read(&out_path).unwrap_or_else(|e| panic!("{e}\n{}", log.join("\n")));
    let cmp = compare(&clip, &out).unwrap_or_else(|e| panic!("{e}\n{}", log.join("\n")));
    assert!(!cmp.channels_swapped, "{cmp:#?}");
    assert_eq!(cmp.missing_start_s, 0.0, "{cmp:#?}");
    assert_eq!(cmp.missing_end_s, 0.0, "{cmp:#?}");
    Run { cmp, dropped }
}

#[test]
fn raw_is_bit_exact_without_drift_correction() {
    let r = run(&["--no-drift"], &["--raw"]);
    let e = r
        .cmp
        .exact
        .unwrap_or_else(|| panic!("no whole-sample alignment: {:#?}", r.cmp));
    // Loopback can still deliver a packet late under load: each such event
    // is one concealed 3 ms frame, and must show up as a glitch.
    assert!(r.cmp.glitches.len() <= 1, "{:#?}", r.cmp);
    assert!(
        e.bit_exact() || (r.cmp.glitches.len() == 1 && e.differing_samples <= 2 * 288),
        "{e:?} {:#?}",
        r.cmp.glitches
    );
    assert!(r.cmp.drift_ppm.abs() < 1.0, "{}", r.cmp.drift_ppm);
}

#[test]
fn opus_is_clean() {
    let r = run(&[], &[]);
    assert!(r.cmp.glitches.len() <= 1, "{:#?}", r.cmp.glitches);
    for q in &r.cmp.channels {
        assert!(q.seg_snr_db > 15.0, "{q:?}");
        assert!(q.spectral_distance_db < 3.0, "{q:?}");
    }
    // Playout starts with the buffer at its target, so the drift controller
    // has almost nothing to correct (it used to play ~800 ppm slow for many
    // seconds to fill a buffer that started half full).
    assert!(r.cmp.drift_ppm.abs() < 400.0, "{}", r.cmp.drift_ppm);
}

#[test]
fn opus_losses_show_up_as_glitches() {
    let r = run(&[], &["--loss", "0.05", "--no-adapt"]);
    assert!(r.dropped >= 5, "only {} packets dropped", r.dropped);
    let n = r.cmp.glitches.len() as u32;
    // Losses in silence are inaudible, and neighbours merge into one event.
    assert!(
        n >= r.dropped / 3 && n <= r.dropped + 1,
        "{n} glitches for {} losses: {:#?}",
        r.dropped,
        r.cmp.glitches
    );
}

#[test]
fn raw_with_a_fast_sender_clock_stays_clean() {
    let r = run(&[], &["--raw", "--clock-skew-ppm", "500"]);
    assert!(r.cmp.exact.is_none(), "drift correction resamples");
    assert!(r.cmp.glitches.len() <= 1, "{:#?}", r.cmp.glitches);
    for q in &r.cmp.channels {
        assert!(q.seg_snr_db > 30.0, "{q:?}");
    }
    assert!(r.cmp.drift_ppm.abs() < 2500.0, "{}", r.cmp.drift_ppm);
}
