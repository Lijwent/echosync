//! What a receiver and its sender tell each other besides the audio: what
//! plays, media keys, and the volume.

use echosync_audio::{open_tapped_null_playback, PlaybackConfig};
use echosync_net::{connect, ConnectOptions, Identity, Session, TrustStore};
use echosync_proto::{AudioHeader, Codec, Control, NowPlaying, PlayerCommand};
use echosync_receiver::{run, Controls, Event, PairAtStart, ReceiverOptions};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
/// 5 ms of 48 kHz stereo.
const SAMPLES: usize = 480;

struct Harness {
    controls: Arc<Controls>,
    events: Receiver<Event>,
    /// The level of the last period played.
    level: Arc<Mutex<f32>>,
    session: Session,
    seq: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn start(volume: Option<u8>) -> Self {
        let controls = Arc::new(Controls::new());
        let level = Arc::new(Mutex::new(0.0f32));
        let (tx, events) = channel();
        let (c, l) = (controls.clone(), level.clone());
        let thread = std::thread::spawn(move || {
            let opts = ReceiverOptions {
                bind: "127.0.0.1:0".parse().unwrap(),
                mdns: false,
                pair: PairAtStart::Always,
                volume,
                ..ReceiverOptions::default()
            };
            let config = PlaybackConfig {
                sample_rate: 48_000,
                channels: 2,
                ..PlaybackConfig::default()
            };
            let mut out = open_tapped_null_playback(config, move |p| {
                *l.lock().unwrap() = p.iter().fold(0.0, |m, s| s.abs().max(m));
            })
            .unwrap();
            let id = Identity::generate().unwrap();
            run(
                &opts,
                &id,
                TrustStore::in_memory(),
                &mut out,
                &c,
                &mut |e| {
                    let _ = tx.send(e);
                },
            )
            .unwrap();
        });
        let (mut addr, mut pin) = (None, None);
        while addr.is_none() || pin.is_none() {
            match events.recv_timeout(WAIT).expect("receiver events") {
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
                name: "test sender".into(),
                pin,
                expected: None,
                probe: false,
                timeout: WAIT,
                send_buffer: 65_536,
            },
        )
        .unwrap();
        Self {
            controls,
            events,
            level,
            session,
            seq: 0,
            thread: Some(thread),
        }
    }

    /// Streams a constant level of 0.5 until `done` says so.
    fn stream_until<T>(&mut self, what: &str, mut done: impl FnMut(&Self) -> Option<T>) -> T {
        let payload: Vec<u8> = std::iter::repeat_n((i16::MAX / 2).to_le_bytes(), SAMPLES)
            .flatten()
            .collect();
        let end = Instant::now() + WAIT;
        loop {
            assert!(Instant::now() < end, "timed out: {what}");
            let h = AudioHeader::new(Codec::PcmS16, 1, self.seq, self.seq as u64 * 240);
            self.session.send_audio(&h.encode_packet(&payload)).unwrap();
            self.seq += 1;
            if let Some(v) = done(self) {
                return v;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn event(&mut self, what: &str, want: impl Fn(&Event) -> bool) {
        self.stream_until(what, |h| {
            h.events.try_iter().any(|e| want(&e)).then_some(())
        })
    }

    fn message(&mut self, what: &str, want: Control) {
        self.stream_until(what, |h| {
            while let Some(m) = h.session.try_recv_control() {
                if m == want {
                    return Some(());
                }
            }
            None
        })
    }

    fn level(&mut self, want: f32) {
        self.stream_until(&format!("level {want}"), |h| {
            ((*h.level.lock().unwrap() - want).abs() < 0.01).then_some(())
        })
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.controls.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn media_keys_and_titles() {
    let mut h = Harness::start(Some(100));
    let now = NowPlaying {
        app: "Player".into(),
        title: "A song".into(),
        playing: true,
        can_next: true,
        ..NowPlaying::default()
    };
    h.session
        .send_control(Control::NowPlaying(Some(now.clone())));
    h.event("the title", |e| *e == Event::NowPlaying(Some(now.clone())));
    h.controls.player(PlayerCommand::Next);
    h.message("the key", Control::Player(PlayerCommand::Next));
}

#[test]
fn volume_applied_by_the_receiver() {
    let mut h = Harness::start(Some(50));
    h.message("the volume at the start", Control::Volume(50));
    h.level(0.5 * 0.125);
    // Set by the sender.
    h.session.send_control(Control::Volume(100));
    h.event("the request", |e| *e == Event::VolumeRequested(100));
    h.level(0.5);
    // Set here.
    h.controls.set_volume(0);
    h.message("the new volume", Control::Volume(0));
    h.level(0.0);
}

#[test]
fn volume_applied_by_the_phone() {
    let mut h = Harness::start(None);
    h.controls.set_volume(40);
    h.message("the phone's volume", Control::Volume(40));
    h.session.send_control(Control::Volume(43));
    h.event("the request", |e| *e == Event::VolumeRequested(43));
    // The phone has no step closer to 43 %: the sender must hear it anyway.
    h.controls.set_volume(40);
    h.message("what it became", Control::Volume(40));
    // The samples are the phone's business.
    h.level(0.5);
}
