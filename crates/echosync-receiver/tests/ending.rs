//! How a stream ends, over loopback with a real receiver loop whose output is
//! recorded: what was buffered is played, then silence. And a sender that is
//! forgotten is cut off.

use echosync_audio::{open_tapped_null_playback, PlaybackConfig};
use echosync_net::{audio_send_buffer, connect, ConnectOptions, Identity, Session, TrustStore};
use echosync_proto::{AudioHeader, Codec, Control};
use echosync_receiver::{run, BufferLimits, Controls, Event, PairAtStart, ReceiverOptions};
use std::f32::consts::TAU;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// 5 ms of 48 kHz stereo s16 per datagram.
const FRAME_MS: u64 = 5;
const FRAME: usize = 240;
const LEVEL: f32 = 0.5;

struct Harness {
    controls: Arc<Controls>,
    receiver: Option<std::thread::JoinHandle<()>>,
    events: mpsc::Receiver<Event>,
    /// Left channel of what the device played.
    played: Arc<Mutex<Vec<f32>>>,
    session: Session,
    seq: u32,
    dir: tempfile::TempDir,
}

impl Harness {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let controls = Arc::new(Controls::new());
        let played = Arc::new(Mutex::new(Vec::new()));
        let (tx, events) = mpsc::channel();
        let (c, p, store) = (controls.clone(), played.clone(), trust_file(&dir));
        let receiver = std::thread::spawn(move || {
            let limits = BufferLimits {
                min: Duration::from_millis(100),
                ..BufferLimits::DESKTOP
            };
            let opts = ReceiverOptions {
                bind: "127.0.0.1:0".parse().unwrap(),
                name: "test receiver".into(),
                mdns: false,
                pair: PairAtStart::Always,
                media: limits,
                live: limits,
                ..ReceiverOptions::default()
            };
            let mut out = open_tapped_null_playback(
                PlaybackConfig {
                    sample_rate: 48_000,
                    channels: 2,
                    ..PlaybackConfig::default()
                },
                move |period| p.lock().unwrap().extend(period.iter().step_by(2)),
            )
            .unwrap();
            let trust = TrustStore::load(&store).unwrap();
            let id = Identity::generate().unwrap();
            run(&opts, &id, trust, &mut out, &c, &mut |e| {
                let _ = tx.send(e);
            })
            .unwrap();
        });
        let (mut addr, mut pin) = (None, None);
        while addr.is_none() || pin.is_none() {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Listening { addr: a, .. } => addr = Some(a),
                Event::PairingOpen { pin: p, .. } => pin = Some(p),
                _ => {}
            }
        }
        let session = connect(
            &Identity::generate().unwrap(),
            &mut TrustStore::in_memory(),
            addr.unwrap(),
            &ConnectOptions {
                name: "Living room".into(),
                pin,
                expected: None,
                probe: false,
                timeout: Duration::from_secs(5),
                send_buffer: audio_send_buffer(1_536_000, Duration::from_millis(FRAME_MS)),
            },
        )
        .unwrap();
        Self {
            controls,
            receiver: Some(receiver),
            events,
            played,
            session,
            seq: 0,
            dir,
        }
    }

    /// Sends a 400 Hz tone in real time (whole periods per frame).
    fn tone(&mut self, length: Duration) {
        let start = Instant::now();
        for i in 0..(length.as_millis() as u64 / FRAME_MS) as u32 {
            let due = start + Duration::from_millis(FRAME_MS) * i;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let payload: Vec<u8> = (0..FRAME)
                .map(|n| (LEVEL * (TAU * n as f32 / 120.0).cos() * 32767.0) as i16)
                .flat_map(|s| [s, s])
                .flat_map(i16::to_le_bytes)
                .collect();
            let ts = self.seq as u64 * FRAME as u64;
            let h = AudioHeader::new(Codec::PcmS16, 1, self.seq, ts);
            let _ = self.session.send_audio(&h.encode_packet(&payload));
            self.seq += 1;
        }
    }

    fn wait_for(&self, what: &str, hit: impl Fn(&Event) -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let e = self.events.recv_timeout(left);
            if hit(&e.unwrap_or_else(|_| panic!("no event: {what}"))) {
                return;
            }
        }
    }

    /// Ends the receiver; returns everything it played.
    fn finish(mut self) -> Vec<f32> {
        self.controls.stop();
        self.receiver.take().unwrap().join().unwrap();
        let played = self.played.lock().unwrap().clone();
        played
    }
}

fn trust_file(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("paired.txt")
}

/// First and last sample heard, and the largest step between two samples
/// in the last 20 ms up to there and beyond.
fn heard(samples: &[f32]) -> (usize, usize, f32) {
    let first = samples.iter().position(|s| s.abs() > 1e-3).unwrap();
    let last = samples.iter().rposition(|s| s.abs() > 1e-3).unwrap();
    let tail = &samples[last - 960..(last + 960).min(samples.len())];
    let step = tail
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    (first, last, step)
}

/// The largest step between two samples where the sound begins.
fn onset(samples: &[f32]) -> f32 {
    let (first, ..) = heard(samples);
    let w = &samples[first.saturating_sub(1)..first + 480];
    w.windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// The tone's own largest step from one sample to the next, with some room.
const SMOOTH: f32 = LEVEL * TAU / 120.0 * 1.2;

#[test]
fn a_stopped_stream_plays_out_and_ends_in_silence() {
    let mut h = Harness::start();
    h.tone(Duration::from_secs(1));
    h.session.send_control(Control::Stop);
    h.wait_for("sender stopped", |e| *e == Event::SenderStopped);
    std::thread::sleep(Duration::from_millis(500));
    let played = h.finish();
    let (first, last, step) = heard(&played);
    // All that was sent, and nothing made up after it (concealment would add
    // some 50 ms or more).
    let ms = (last - first) as f64 / 48.0;
    assert!((960.0..=1015.0).contains(&ms), "heard {ms:.0} ms of 1000");
    assert!(onset(&played) < SMOOTH, "a click at the start");
    assert!(step < SMOOTH, "a click of {step} at the end");
}

#[test]
fn stopping_the_receiver_mid_sound_ends_in_silence() {
    let mut h = Harness::start();
    h.tone(Duration::from_millis(600));
    let played = h.finish();
    let (_, last, step) = heard(&played);
    assert!(step < SMOOTH, "a click of {step} at the end");
    let silence = (played.len() - last) as f64 / 48.0;
    assert!(
        silence >= 40.0,
        "only {silence:.0} ms of silence at the end"
    );
}

#[test]
fn a_forgotten_sender_is_cut_off() {
    let mut h = Harness::start();
    h.tone(Duration::from_millis(500));
    assert_eq!(h.session.closed(), None);
    // As the app does: another store on the same file.
    let mut trust = TrustStore::load(&trust_file(&h.dir)).unwrap();
    assert_eq!(trust.forget("Living room").unwrap(), 1);
    h.tone(Duration::from_millis(700));
    h.wait_for(
        "disconnected",
        |e| matches!(e, Event::Disconnected(why) if why == "not paired any more"),
    );
    let why = h.session.closed().expect("the sender is told");
    assert!(why.contains("removed this device"), "{why}");
    let played = h.finish();
    let (first, last, step) = heard(&played);
    let ms = (last - first) as f64 / 48.0;
    assert!(ms < 1000.0, "still heard {ms:.0} ms after the start");
    assert!(step < SMOOTH, "a click of {step} at the end");
}
