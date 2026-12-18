//! Playback modes over loopback: a real receiver loop, a sender built from
//! the transport, and the mode switched mid-stream.

use echosync_audio::{open_null_playback, PlaybackConfig};
use echosync_net::{audio_send_buffer, connect, ConnectOptions, Identity, TrustStore};
use echosync_proto::{AudioHeader, Codec, Control, PlaybackMode};
use echosync_receiver::{run, BufferLimits, Controls, Event, ReceiverOptions, Status};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FRAME_MS: u64 = 5;
/// 5 ms of 48 kHz stereo s16: one 960-byte datagram.
const FRAME_SAMPLES: usize = 240;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn switching_modes_moves_the_buffer_quickly() {
    let controls = Arc::new(Controls::new());
    let (tx, rx) = mpsc::channel::<Event>();
    let c = controls.clone();
    let receiver = std::thread::spawn(move || {
        let opts = ReceiverOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "mode test".into(),
            mdns: false,
            pair: true,
            media: BufferLimits {
                min: ms(300),
                max: ms(400),
                queue: ms(40),
            },
            live: BufferLimits {
                min: ms(20),
                max: ms(200),
                queue: ms(20),
            },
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
        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("receiver events")
        {
            Event::Listening { addr: a, .. } => addr = Some(a),
            Event::PairingOpen { pin: p, .. } => pin = Some(p),
            _ => {}
        }
    }
    let sid = Identity::generate().unwrap();
    let session = connect(
        &sid,
        &mut TrustStore::in_memory(),
        addr.unwrap(),
        &ConnectOptions {
            name: "mode sender".into(),
            pin,
            expected: None,
            probe: false,
            timeout: Duration::from_secs(5),
            send_buffer: audio_send_buffer(1_536_000, ms(FRAME_MS)),
        },
    )
    .unwrap();
    session.send_control(Control::Mode(PlaybackMode::Live));

    // Paced PCM frames (silence) for `secs`, returning the receiver's status
    // reports meanwhile.
    let payload = vec![0u8; FRAME_SAMPLES * 2 * 2];
    let mut seq = 0u32;
    let start = Instant::now();
    let mut stream_for = |secs: u64| -> Vec<Status> {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut got = Vec::new();
        while Instant::now() < end {
            let due = start + ms(FRAME_MS) * seq;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let h = AudioHeader::new(Codec::PcmS16, 1, seq, seq as u64 * FRAME_SAMPLES as u64);
            session.send_audio(&h.encode_packet(&payload)).unwrap();
            seq += 1;
            while let Ok(e) = rx.try_recv() {
                if let Event::Status(s) = e {
                    got.push(s);
                }
            }
        }
        got
    };

    let live = stream_for(4);
    let last = live.last().expect("status reports");
    assert_eq!(last.mode, PlaybackMode::Live);
    assert!(last.target_ms <= 60, "live target {} ms", last.target_ms);
    let underruns = last.underruns;

    // Media: up to the 300 ms floor within a few seconds (stretching), not
    // the ~2 min drift correction alone would take.
    session.send_control(Control::Mode(PlaybackMode::Media));
    let media = stream_for(5);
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
    session.send_control(Control::Mode(PlaybackMode::Live));
    let live = stream_for(5);
    let last = live.last().unwrap();
    assert!(
        last.level_ms <= 100,
        "live level {} ms after 5 s",
        last.level_ms
    );
    assert!(last.trimmed > 0);

    controls.stop();
    receiver.join().unwrap();
}
