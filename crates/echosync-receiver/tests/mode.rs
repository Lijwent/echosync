//! A real receiver loop over loopback, fed by a sender built from the
//! transport: playback modes switched mid-stream, and holes in the arrivals
//! like a phone's dozing Wi-Fi.

use echosync_audio::{open_null_playback, PlaybackConfig};
use echosync_net::{
    audio_send_buffer, connect, ConnectOptions, Identity, Invite, Session, TrustStore,
};
use echosync_proto::{AudioHeader, Codec, Control, PlaybackMode};
use echosync_receiver::{run, BufferLimits, Controls, Event, PairAtStart, ReceiverOptions, Status};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FRAME_MS: u64 = 5;
/// 5 ms of 48 kHz stereo s16: one 960-byte datagram.
const FRAME_SAMPLES: usize = 240;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A receiver on loopback and a paired sender session to it.
struct Harness {
    controls: Arc<Controls>,
    receiver: Option<JoinHandle<()>>,
    events: mpsc::Receiver<Event>,
    session: Session,
    seq: u32,
    start: Instant,
}

impl Harness {
    fn start(media: BufferLimits, live: BufferLimits) -> Self {
        let controls = Arc::new(Controls::new());
        let (tx, events) = mpsc::channel::<Event>();
        let c = controls.clone();
        let receiver = std::thread::spawn(move || {
            let opts = ReceiverOptions {
                bind: "127.0.0.1:0".parse().unwrap(),
                name: "test receiver".into(),
                mdns: false,
                pair: PairAtStart::Always,
                media,
                live,
                ..ReceiverOptions::default()
            };
            let mut out = open_null_playback(PlaybackConfig {
                sample_rate: 48_000,
                channels: 2,
                ..PlaybackConfig::default()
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

        // Address and PIN from the receiver's events.
        let (mut addr, mut pin) = (None, None);
        while addr.is_none() || pin.is_none() {
            match events
                .recv_timeout(Duration::from_secs(5))
                .expect("receiver events")
            {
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
                timeout: Duration::from_secs(5),
                send_buffer: audio_send_buffer(1_536_000, ms(FRAME_MS)),
            },
        )
        .unwrap();
        Self {
            controls,
            receiver: Some(receiver),
            events,
            session,
            seq: 0,
            start: Instant::now(),
        }
    }

    /// Paced PCM frames (silence) for `secs`; returns the receiver's status
    /// reports meanwhile. Frames due during a pause go out in a burst after
    /// it, like packets an access point held while the phone dozed.
    fn stream_for(&mut self, secs: f64) -> Vec<Status> {
        let payload = vec![0u8; FRAME_SAMPLES * 2 * 2];
        let end = Instant::now() + Duration::from_secs_f64(secs);
        let mut got = Vec::new();
        while Instant::now() < end {
            let due = self.start + ms(FRAME_MS) * self.seq;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let ts = self.seq as u64 * FRAME_SAMPLES as u64;
            let h = AudioHeader::new(Codec::PcmS16, 1, self.seq, ts);
            self.session.send_audio(&h.encode_packet(&payload)).unwrap();
            self.seq += 1;
            while let Ok(e) = self.events.try_recv() {
                if let Event::Status(s) = e {
                    got.push(s);
                }
            }
        }
        got
    }

    /// Nothing sent for `pause`; the frames due meanwhile follow at once.
    fn hole(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.controls.stop();
        if let Some(r) = self.receiver.take() {
            let _ = r.join();
        }
    }
}

const LIVE: BufferLimits = BufferLimits {
    min: Duration::from_millis(20),
    max: Duration::from_millis(200),
    queue: Duration::from_millis(20),
    ..BufferLimits::DESKTOP
};
const MEDIA: BufferLimits = BufferLimits {
    min: Duration::from_millis(300),
    max: Duration::from_millis(400),
    queue: Duration::from_millis(40),
    ..BufferLimits::DESKTOP_MEDIA
};

#[test]
fn switching_modes_moves_the_buffer_quickly() {
    let mut h = Harness::start(MEDIA, LIVE);
    h.session.send_control(Control::Mode(PlaybackMode::Live));

    let live = h.stream_for(4.0);
    let last = live.last().expect("status reports");
    assert_eq!(last.mode, PlaybackMode::Live);
    assert!(last.target_ms <= 60, "live target {} ms", last.target_ms);
    let underruns = last.underruns;

    // Media: up to the 300 ms floor within a few seconds (stretching), not
    // the ~2 min drift correction alone would take.
    h.session.send_control(Control::Mode(PlaybackMode::Media));
    let media = h.stream_for(5.0);
    let last = media.last().unwrap();
    assert_eq!(last.mode, PlaybackMode::Media);
    assert!(last.target_ms >= 300, "media target {} ms", last.target_ms);
    assert!(
        last.level_ms >= 270,
        "media level {} ms after 5 s",
        last.level_ms
    );
    assert!(last.stretched > 0);
    assert_eq!(
        last.underruns, underruns,
        "the switch itself is no underrun"
    );

    // Back to live: the extra audio is trimmed within a few seconds.
    h.session.send_control(Control::Mode(PlaybackMode::Live));
    let live = h.stream_for(5.0);
    let last = live.last().unwrap();
    assert!(
        last.level_ms <= 100,
        "live level {} ms after 5 s",
        last.level_ms
    );
    assert!(last.trimmed > 0);
}

#[test]
fn a_hole_in_the_arrivals_is_not_clock_drift() {
    let mut h = Harness::start(MEDIA, LIVE);
    // Media (the default): fill to the 300 ms floor and settle.
    let before = h.stream_for(6.0);
    let settled = before.last().expect("status reports");
    assert!(settled.level_ms >= 280, "level {} ms", settled.level_ms);
    let underruns = settled.underruns;

    // A dozing phone: nothing for 250 ms, then the held packets at once.
    // The buffer covers it; drift control must not swing to its limit
    // (it did: the dip in the level looked like a slow sender clock).
    h.hole(ms(250));
    let after = h.stream_for(4.0);
    let worst = after.iter().map(|s| s.drift_ppm.abs()).fold(0.0, f64::max);
    assert!(worst < 500.0, "drift swung to {worst:.0} ppm after a hole");
    let last = after.last().unwrap();
    assert_eq!(
        last.underruns, underruns,
        "the 300 ms buffer covers a 250 ms hole"
    );
    assert!(
        last.level_ms >= 270,
        "level {} ms after the hole",
        last.level_ms
    );
}

#[test]
fn pairing_another_device_does_not_interrupt_the_stream() {
    let mut h = Harness::start(LIVE, LIVE);
    h.stream_for(1.0);
    // Another device's code is scanned here; it pairs and leaves.
    let id = Identity::generate().unwrap();
    let invite = Invite {
        fingerprint: id.fingerprint,
        pin: "135790".into(),
        name: "other PC".into(),
        addrs: vec![],
    };
    h.controls.accept_invite(invite.clone());
    h.stream_for(0.2);
    let s = connect(
        &id,
        &mut TrustStore::in_memory(),
        h.session.peer().addr,
        &ConnectOptions {
            name: invite.name,
            pin: Some(invite.pin),
            expected: None,
            probe: false,
            timeout: Duration::from_secs(5),
            send_buffer: audio_send_buffer(1_536_000, ms(FRAME_MS)),
        },
    )
    .unwrap();
    assert!(s.peer().newly_paired);
    drop(s);
    let before = h.session.closed();
    let status = h.stream_for(2.5);
    assert_eq!(before, None);
    assert_eq!(h.session.closed(), None, "the first sender was replaced");
    // Still counting the first sender's packets: a replaced stream restarts.
    let last = status.last().expect("status reports");
    assert!(last.received > 500, "{last:?}");
}
