//! The EchoSync receiver and sender for the mobile apps, exposed through
//! UniFFI. The sender is in [`sender`]; the rest is about the receiver.
//!
//! Kotlin starts a [`Receiver`] with a [`ReceiverConfig`] and a
//! [`ReceiverListener`]; the receiver runs on its own thread (the same loop
//! as the desktop `echosync receive`, see `echosync-receiver`) and reports
//! [`ReceiverEvent`]s to the listener from that thread. Errors, including
//! setup errors, arrive as the final [`ReceiverEvent::Stopped`].

use echosync_audio::{open_system_playback, open_tapped_null_playback, PlaybackConfig};
use echosync_net::{Identity, TrustStore, TRUST_FILE};
use echosync_proto::StreamConfig;
use echosync_receiver::{
    BufferLimits, Controls, Event, PairAtStart, PlayerCommand, ReceiverOptions, Status,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

mod sender;
pub use sender::{Sender, SenderConfig, SenderEvent, SenderListener, SenderStatus};

uniffi::setup_scaffolding!();

/// How to run the receiver.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ReceiverConfig {
    /// Where the device identity and paired senders are kept (the app's
    /// private files directory).
    pub config_dir: String,
    /// Display name shown to senders.
    pub name: String,
    /// UDP port to listen on (47000 by default on the desktop).
    pub port: u16,
    /// Advertise with mDNS (needs a Wi‑Fi multicast lock on Android).
    pub mdns: bool,
    /// Open pairing by PIN at start. Normally off: the phone pairs by
    /// scanning a code ([`Receiver::accept_invite`]).
    pub pair: bool,
    /// Fix the jitter buffer instead of following measured jitter.
    pub fixed_buffer_ms: Option<u32>,
    /// Debugging: record what would be played to this WAV file (written when
    /// the receiver stops) instead of playing it.
    pub record_wav: Option<String>,
}

/// Once per second while a sender is connected.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ReceiverStatus {
    pub kbps: f64,
    pub received: u64,
    pub played: u64,
    pub concealed: u64,
    pub underruns: u64,
    pub stretched: u64,
    pub trimmed: u64,
    pub rebuffers: u64,
    pub late: u64,
    pub target_ms: u64,
    pub level_ms: u64,
    pub queued_ms: u64,
    pub device_underrun_ms: u64,
    pub jitter_ms: f64,
    pub spike_ms: f64,
    pub drift_ppm: f64,
    pub rtt_ms: f64,
    pub peak: f32,
    /// "media" or "live", as the sender asked.
    pub mode: String,
}

impl From<Status> for ReceiverStatus {
    fn from(s: Status) -> Self {
        Self {
            kbps: s.kbps,
            received: s.received,
            played: s.played,
            concealed: s.concealed,
            underruns: s.underruns,
            stretched: s.stretched,
            trimmed: s.trimmed,
            rebuffers: s.rebuffers,
            late: s.late,
            target_ms: s.target_ms,
            level_ms: s.level_ms,
            queued_ms: s.queued_ms,
            device_underrun_ms: s.device_underrun_ms,
            jitter_ms: s.jitter_ms,
            spike_ms: s.spike_ms,
            drift_ppm: s.drift_ppm,
            rtt_ms: s.rtt_ms,
            peak: s.peak,
            mode: s.mode.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum ReceiverEvent {
    /// Listening on `address`; `fingerprint` is this device's short ID.
    Listening {
        address: String,
        fingerprint: String,
    },
    /// Not discoverable with mDNS: senders need the address.
    MdnsUnavailable {
        reason: String,
    },
    /// Pairing is open: a sender enters `pin`, or uses `link`.
    /// `retry`: a new PIN after too many wrong ones.
    PairingOpen {
        pin: String,
        link: Option<String>,
        retry: bool,
    },
    Paired {
        name: String,
        fingerprint: String,
    },
    /// The sender of a scanned code was told (or not: `error`; it then
    /// finds this phone itself within a few seconds).
    ScanAnnounced {
        sender: String,
        error: Option<String>,
    },
    Refused {
        address: String,
        reason: String,
    },
    Connected {
        name: String,
        address: String,
        fingerprint: String,
    },
    Disconnected {
        reason: String,
    },
    /// The sender's stream: codec name, frame length, bitrate (0 if not given).
    StreamInfo {
        codec: String,
        frame_ms: u16,
        bitrate_kbps: u32,
    },
    SenderStopped,
    /// What the sender's media player plays (null: no player).
    NowPlaying {
        now: Option<RemotePlayer>,
    },
    /// The sender set the volume, in percent: apply it, then say what it
    /// became with [`Receiver::set_volume`].
    VolumeRequested {
        percent: u8,
    },
    Status {
        status: ReceiverStatus,
    },
    Warning {
        message: String,
    },
    /// The receiver ended; `error` says why if it failed.
    Stopped {
        error: Option<String>,
    },
}

/// The media player on the sending device.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemotePlayer {
    pub app: String,
    /// Empty when the player does not say.
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

/// A media key, for the player on the sending device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MediaKey {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
}

/// Receives the events of a [`Receiver`], on the receiver's thread.
/// Implementations must return quickly (post to the UI thread).
#[uniffi::export(with_foreign)]
pub trait ReceiverListener: Send + Sync {
    fn on_event(&self, event: ReceiverEvent);
}

/// A running receiver.
#[derive(uniffi::Object)]
pub struct Receiver {
    controls: Arc<Controls>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[uniffi::export]
impl Receiver {
    /// Starts receiving on a new thread. Always succeeds; failures arrive as
    /// [`ReceiverEvent::Stopped`].
    #[uniffi::constructor]
    pub fn start(config: ReceiverConfig, listener: Arc<dyn ReceiverListener>) -> Arc<Self> {
        let controls = Arc::new(Controls::new());
        let c = controls.clone();
        let thread = std::thread::Builder::new()
            .name("echosync-receiver".into())
            .spawn(move || {
                raise_priority();
                let result = run(&config, &c, listener.as_ref());
                listener.on_event(ReceiverEvent::Stopped {
                    error: result.err().map(|e| e.to_string()),
                });
            })
            .ok();
        Arc::new(Self {
            controls,
            thread: Mutex::new(thread),
        })
    }

    /// Opens pairing with a new PIN (announced by a `PairingOpen` event).
    pub fn open_pairing(&self) {
        self.controls.open_pairing();
    }

    /// A sender's pairing code (`echosync://pair?…`, its QR code) was
    /// scanned: lets that sender pair for the next 5 minutes. Returns the
    /// sender's name (its short ID if it has none), or null if `link` is not
    /// a pairing code.
    pub fn accept_invite(&self, link: String) -> Option<String> {
        let invite = echosync_net::Invite::parse(&link).ok()?;
        let name = if invite.name.is_empty() {
            invite.fingerprint.short()
        } else {
            invite.name.clone()
        };
        self.controls.accept_invite(invite);
        Some(name)
    }

    /// The volume is this now, in percent: the sender shows it.
    pub fn set_volume(&self, percent: u8) {
        self.controls.set_volume(percent);
    }

    /// Passes a media key to the player on the sending device.
    pub fn media_key(&self, key: MediaKey) {
        self.controls.player(match key {
            MediaKey::Play => PlayerCommand::Play,
            MediaKey::Pause => PlayerCommand::Pause,
            MediaKey::PlayPause => PlayerCommand::PlayPause,
            MediaKey::Next => PlayerCommand::Next,
            MediaKey::Previous => PlayerCommand::Previous,
        });
    }

    /// Stops the receiver and waits for it to end (a few milliseconds).
    pub fn stop(&self) {
        self.controls.stop();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.controls.stop();
    }
}

/// A device paired with this one (either may send to the other).
#[derive(Debug, Clone, uniffi::Record)]
pub struct PairedDevice {
    pub name: String,
    pub fingerprint: String,
}

/// The devices paired with this one.
#[uniffi::export]
pub fn paired_devices(config_dir: String) -> Vec<PairedDevice> {
    let path = PathBuf::from(config_dir).join(TRUST_FILE);
    let Ok(trust) = TrustStore::load(&path) else {
        return Vec::new();
    };
    trust
        .peers()
        .iter()
        .map(|p| PairedDevice {
            name: p.name.clone(),
            fingerprint: p.fingerprint.short(),
        })
        .collect()
}

/// Forgets paired devices whose name or ID matches `key`; returns how many.
#[uniffi::export]
pub fn forget_device(config_dir: String, key: String) -> u32 {
    let path = PathBuf::from(config_dir).join(TRUST_FILE);
    let Ok(mut trust) = TrustStore::load(&path) else {
        return 0;
    };
    trust.forget(&key).unwrap_or(0) as u32
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Media (music, video a player can sync): a phone in a pocket has its
/// screen off, and its Wi‑Fi then dozes. Every 20–60 s nothing arrives for
/// ~210 ms, and packets queued behind a doze can be ~330 ms late (the access
/// point holds them; pings stall the same way, so it is the radio, not the
/// app, and Android offers no way to stop it). The buffer covers that from
/// the start, not only after the first hole was measured and played as a
/// glitch. With the screen off, the receive loop also sometimes misses its
/// turn for up to ~70 ms: the device queue covers that. A busy evening
/// network had rare holes of 475–547 ms: the first is a glitch, and the
/// buffer then has room for the next ones.
const PHONE_MEDIA: BufferLimits = BufferLimits {
    min: Duration::from_millis(350),
    max: Duration::from_millis(700),
    queue: Duration::from_millis(100),
    hold: BufferLimits::MEDIA_HOLD,
};
/// Live (games, calls): as little as a phone with its screen on needs
/// (gaps up to ~70 ms). A doze is then a short dropout, not lasting lag:
/// the cap keeps one from raising the target to its length for minutes.
const PHONE_LIVE: BufferLimits = BufferLimits {
    min: Duration::from_millis(40),
    max: Duration::from_millis(150),
    queue: Duration::from_millis(40),
    ..BufferLimits::DESKTOP
};

fn run(
    config: &ReceiverConfig,
    controls: &Controls,
    listener: &dyn ReceiverListener,
) -> Result<()> {
    let dir = PathBuf::from(&config.config_dir);
    let identity = Identity::load_or_create(&dir)?;
    let trust = TrustStore::load(&dir.join(TRUST_FILE))?;
    let opts = ReceiverOptions {
        bind: SocketAddr::from(([0, 0, 0, 0], config.port)),
        name: config.name.clone(),
        mdns: config.mdns,
        pair: if config.pair {
            PairAtStart::Always
        } else {
            PairAtStart::Never
        },
        fixed_buffer: config
            .fixed_buffer_ms
            .map(|ms| Duration::from_millis(ms as u64)),
        media: PHONE_MEDIA,
        live: PHONE_LIVE,
        // The phone's own media volume.
        volume: None,
        ..ReceiverOptions::default()
    };
    let cfg = StreamConfig::default();
    let playback = PlaybackConfig {
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        ..PlaybackConfig::default()
    };
    let recording = Arc::new(Mutex::new(Vec::<f32>::new()));
    let mut out = match &config.record_wav {
        None => open_system_playback(playback)?,
        Some(_) => {
            let rec = recording.clone();
            open_tapped_null_playback(playback, move |period| {
                rec.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(period)
            })?
        }
    };
    let mut on_event = |e: Event| {
        if let Some(e) = convert(e) {
            listener.on_event(e);
        }
    };
    let result = echosync_receiver::run(&opts, &identity, trust, &mut out, controls, &mut on_event);
    drop(out);
    if let Some(path) = &config.record_wav {
        let samples = std::mem::take(&mut *recording.lock().unwrap_or_else(|e| e.into_inner()));
        echosync_core::wav::write_f32(path, cfg.sample_rate, cfg.channels, &samples)?;
    }
    result
}

fn convert(e: Event) -> Option<ReceiverEvent> {
    Some(match e {
        Event::MdnsUnavailable(reason) => ReceiverEvent::MdnsUnavailable { reason },
        Event::Listening { addr, fingerprint } => ReceiverEvent::Listening {
            // Bound to all interfaces: show the address senders would use.
            address: match echosync_net::local_ip() {
                Some(ip) if addr.ip().is_unspecified() => SocketAddr::new(ip, addr.port()),
                _ => addr,
            }
            .to_string(),
            fingerprint: fingerprint.short(),
        },
        Event::PairingOpen { pin, link, retry } => ReceiverEvent::PairingOpen { pin, link, retry },
        Event::ScanAnnounced { sender, error } => ReceiverEvent::ScanAnnounced { sender, error },
        Event::Paired { name, fingerprint } => ReceiverEvent::Paired {
            name,
            fingerprint: fingerprint.short(),
        },
        Event::Refused { addr, reason } => ReceiverEvent::Refused {
            address: addr.to_string(),
            reason,
        },
        Event::Connected {
            name,
            addr,
            fingerprint,
            ..
        } => ReceiverEvent::Connected {
            name,
            address: addr.to_string(),
            fingerprint: fingerprint.short(),
        },
        Event::Disconnected(reason) => ReceiverEvent::Disconnected { reason },
        Event::StreamInfo {
            codec,
            frame_ms,
            bitrate,
        } => ReceiverEvent::StreamInfo {
            codec: format!("{codec:?}"),
            frame_ms,
            bitrate_kbps: bitrate / 1000,
        },
        Event::SenderStopped => ReceiverEvent::SenderStopped,
        Event::NowPlaying(now) => ReceiverEvent::NowPlaying {
            now: now.map(|p| RemotePlayer {
                app: p.app,
                title: p.title,
                artist: p.artist,
                playing: p.playing,
                can_play_pause: p.can_play_pause,
                can_next: p.can_next,
                can_previous: p.can_previous,
            }),
        },
        Event::VolumeRequested(percent) => ReceiverEvent::VolumeRequested { percent },
        Event::Status(s) => ReceiverEvent::Status { status: s.into() },
        Event::Warning(message) => ReceiverEvent::Warning { message },
        // Details the app does not show (the mode is in the status).
        Event::CodecChanged(_) | Event::FrameSize { .. } | Event::Mode(_) => return None,
    })
}

/// Runs the calling loop at audio priority, like Android's
/// `THREAD_PRIORITY_AUDIO`: it has work every few milliseconds.
fn raise_priority() {
    #[cfg(target_os = "android")]
    // SAFETY: plain syscalls on the current thread.
    unsafe {
        let tid = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, -16);
    }
}
