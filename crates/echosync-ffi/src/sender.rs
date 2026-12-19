//! Sending what the phone plays (Android 10+).
//!
//! Only Java code can capture other apps' audio (`AudioRecord` with a media
//! projection), so the app records and hands each buffer to [`Sender::push`];
//! finding the receiver, encoding and streaming are `echosync-sender`, as on
//! the desktop.

use echosync_audio::{open_pushed_capture, CaptureConfig, CaptureFeed};
use echosync_net::{Identity, NetError, TrustStore, TRUST_FILE};
use echosync_proto::RejectReason;
use echosync_sender::{Controls, Event, Host, SendError, SenderOptions, Source};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// How to run the sender.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SenderConfig {
    /// Where the device identity and paired devices are kept.
    pub config_dir: String,
    /// Display name shown to the receiver.
    pub name: String,
    /// The paired device to send to: its name, or `HOST:PORT`.
    pub target: String,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum SenderEvent {
    /// Connecting, or reconnecting after a loss.
    Connecting { target: String },
    Connected {
        name: String,
        address: String,
        /// The receiver's short ID.
        fingerprint: String,
    },
    /// The receiver's volume, in percent: after connecting, and whenever it
    /// changes.
    Volume { percent: u8 },
    /// The receiver went away; reconnecting.
    ConnectionLost { reason: String },
    /// Once per second while streaming.
    Status { status: SenderStatus },
    /// The sender ended; `problem` says why if it failed.
    Stopped { problem: Option<SendProblem> },
}

/// Why sending failed. The app has its own words for each, per language.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SendProblem {
    /// The receiver does not know this phone (any more).
    NotPaired,
    /// Not found, or it does not answer.
    NotReceiving,
    /// Anything else, in English.
    Other { reason: String },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SenderStatus {
    pub kbps: f64,
    pub rtt_ms: f64,
    /// Share of the audio that was captured, not filled in with silence
    /// because nothing arrived in time, since the start (0 to 1).
    pub captured: f64,
    /// Dropouts on the receiver (`None` before its first report).
    pub underruns: Option<u32>,
}

/// Receives the events of a [`Sender`], on the sender's thread.
/// Implementations must return quickly (post to the UI thread).
#[uniffi::export(with_foreign)]
pub trait SenderListener: Send + Sync {
    fn on_event(&self, event: SenderEvent);
}

/// A running sender.
#[derive(uniffi::Object)]
pub struct Sender {
    controls: Arc<Controls>,
    feed: Mutex<CaptureFeed>,
}

#[uniffi::export]
impl Sender {
    /// Connects and streams on a new thread. Always succeeds; failures
    /// arrive as [`SenderEvent::Stopped`].
    #[uniffi::constructor]
    pub fn start(config: SenderConfig, listener: Arc<dyn SenderListener>) -> Arc<Self> {
        let controls = Arc::new(Controls::new());
        let (feed, stream) = open_pushed_capture(CaptureConfig::default());
        let c = controls.clone();
        let l = listener.clone();
        let spawned = std::thread::Builder::new()
            .name("echosync-sender".into())
            .spawn(move || {
                crate::raise_priority();
                let opts = SenderOptions {
                    target: Some(config.target.clone()),
                    name: config.name.clone(),
                    source: Source::Captured(stream),
                    ..SenderOptions::default()
                };
                let result = run(&config, opts, &c, l.clone());
                l.on_event(SenderEvent::Stopped {
                    problem: result.err().map(describe),
                });
            });
        if let Err(e) = spawned {
            listener.on_event(SenderEvent::Stopped {
                problem: Some(SendProblem::Other {
                    reason: format!("cannot start a thread: {e}"),
                }),
            });
        }
        Arc::new(Self {
            controls,
            feed: Mutex::new(feed),
        })
    }

    /// Captured audio: interleaved stereo at 48 kHz, 32-bit little-endian
    /// floats. Never blocks.
    pub fn push(&self, pcm: Vec<u8>) {
        let samples: Vec<f32> = pcm
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        self.feed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(&samples);
    }

    /// Sets the receiver's volume; [`SenderEvent::Volume`] follows.
    pub fn set_volume(&self, percent: u8) {
        self.controls.set_volume(percent);
    }

    /// Ends the sender, without waiting: [`SenderEvent::Stopped`] follows
    /// (within a frame while streaming, a few seconds while connecting).
    pub fn stop(&self) {
        self.controls.stop();
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.controls.stop();
    }
}

fn run(
    config: &SenderConfig,
    opts: SenderOptions,
    controls: &Controls,
    listener: Arc<dyn SenderListener>,
) -> crate::Result<()> {
    let dir = PathBuf::from(&config.config_dir);
    let identity = Identity::load_or_create(&dir)?;
    let mut trust = TrustStore::load(&dir.join(TRUST_FILE))?;
    echosync_sender::run(opts, &identity, &mut trust, controls, &mut Phone(listener))?;
    Ok(())
}

/// Which of the problems the app has words for.
fn describe(e: echosync_sender::Error) -> SendProblem {
    let unpaired = matches!(
        e.downcast_ref::<SendError>(),
        Some(SendError::PinRequired(_))
    ) || matches!(
        e.downcast_ref::<NetError>(),
        Some(NetError::PinRequired { .. } | NetError::Rejected(RejectReason::NotPaired))
    );
    if unpaired {
        SendProblem::NotPaired
    } else if matches!(
        e.downcast_ref::<SendError>(),
        Some(SendError::NotFound(_) | SendError::NoAnswer { .. })
    ) {
        SendProblem::NotReceiving
    } else {
        SendProblem::Other {
            reason: e.to_string(),
        }
    }
}

struct Phone(Arc<dyn SenderListener>);

impl Host for Phone {
    fn event(&mut self, event: Event) {
        let event = match event {
            Event::Connecting { target, .. } => SenderEvent::Connecting {
                target: target.name,
            },
            Event::Connected {
                name,
                addr,
                fingerprint,
                ..
            } => SenderEvent::Connected {
                name,
                address: addr.to_string(),
                fingerprint: fingerprint.short(),
            },
            Event::Volume(percent) => SenderEvent::Volume { percent },
            Event::ConnectionLost(reason) => SenderEvent::ConnectionLost { reason },
            Event::Stats(s) => SenderEvent::Status {
                status: SenderStatus {
                    kbps: s.kbps,
                    rtt_ms: s.link.rtt.as_secs_f64() * 1e3,
                    captured: s.capture.map_or(0.0, |c| {
                        let total = c.stats.captured + c.stats.silence_filled;
                        c.stats.captured as f64 / total.max(1) as f64
                    }),
                    underruns: s.report.map(|r| r.underruns),
                },
            },
            _ => return,
        };
        self.0.on_event(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echosync_net::{connect, listen, ConnectOptions, ListenOptions, ListenerEvent};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct Events(Mutex<mpsc::Sender<SenderEvent>>);
    impl SenderListener for Events {
        fn on_event(&self, event: SenderEvent) {
            let _ = self.0.lock().unwrap().send(event);
        }
    }

    fn start(dir: &std::path::Path, target: String) -> (Arc<Sender>, mpsc::Receiver<SenderEvent>) {
        let (tx, rx) = mpsc::channel();
        let config = SenderConfig {
            config_dir: dir.display().to_string(),
            name: "phone".into(),
            target,
        };
        (Sender::start(config, Arc::new(Events(Mutex::new(tx)))), rx)
    }

    /// The whole way for pushed audio: paired beforehand, connected, sent.
    #[test]
    fn pushed_audio_reaches_a_paired_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let pc = Identity::generate().unwrap();
        let listener = listen(
            &pc,
            TrustStore::in_memory(),
            ListenOptions {
                bind: "127.0.0.1:0".parse().unwrap(),
                name: "PC".into(),
                allow_any_address: false,
            },
        )
        .unwrap();
        let addr = listener.local_addr();

        // Not paired: says so instead of waiting for a PIN.
        let (_s, rx) = start(dir.path(), addr.to_string());
        let problem = loop {
            if let SenderEvent::Stopped { problem } =
                rx.recv_timeout(Duration::from_secs(10)).unwrap()
            {
                break problem.expect("a problem");
            }
        };
        assert_eq!(problem, SendProblem::NotPaired);

        let mut trust = TrustStore::load(&dir.path().join(TRUST_FILE)).unwrap();
        let pin = listener.open_pairing();
        connect(
            &Identity::load_or_create(dir.path()).unwrap(),
            &mut trust,
            addr,
            &ConnectOptions {
                name: "phone".into(),
                pin: Some(pin),
                expected: None,
                probe: false,
                timeout: Duration::from_secs(5),
                send_buffer: 4096,
            },
        )
        .unwrap();

        let (s, rx) = start(dir.path(), addr.to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut sessions = Vec::new();
        let mut packets = 0;
        while packets < 20 {
            assert!(Instant::now() < deadline, "{packets} packets");
            // 10 ms of stereo f32.
            s.push(0.1f32.to_le_bytes().repeat(960));
            while let Some(e) = listener.try_event() {
                if let ListenerEvent::Connected(c) = e {
                    sessions.push(c);
                }
            }
            for c in &sessions {
                while c.try_recv_audio().is_some() {
                    packets += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        s.stop();
        loop {
            if let SenderEvent::Stopped { problem } =
                rx.recv_timeout(Duration::from_secs(5)).unwrap()
            {
                assert_eq!(problem, None);
                break;
            }
        }
    }
}
