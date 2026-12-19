//! The EchoSync sender, shared by the command-line tool and the desktop app.
//!
//! [`run`] finds a receiver (or pairs with one, by PIN or by its scanning
//! our code), captures the system output (or plays a tone or a file),
//! encodes it, adapts the bitrate to the receiver's reports, and streams it
//! over a QUIC session, reconnecting when the receiver goes away. It reports
//! what happens through a [`Host`]; the caller decides how to show it (the
//! CLI prints lines, the tray app updates its window). [`Controls`] stops it
//! or changes the playback mode from another thread.

mod connect;
mod latency;
mod player;
mod source;

pub use connect::{is_paired, Target, CODE_LIFETIME};
pub use echosync_proto::{NowPlaying, PlaybackMode};
pub use source::FileSource;

use connect::{resolve_target, Connector, Resolved};
use echosync_audio::{open_system_capture, CaptureConfig, CaptureStats, CapturedStream};
use echosync_core::{new_codec, AudioSource, EncoderSettings, RateAdapter, SineSource};
use echosync_net::{
    DatagramError, Fingerprint, Identity, LinkStats, NetError, PeerInfo, TrustStore,
};
use echosync_proto::{AudioHeader, Codec, Control, ReceiverReport, RejectReason, StreamConfig};
use latency::LatencyTracker;
use player::Players;
use source::Ticker;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// What to stream.
pub enum Source {
    /// The system audio output (WASAPI loopback, PipeWire monitor).
    System(CaptureConfig),
    /// A capture already running, in the stream's format (Android).
    Captured(CapturedStream),
    /// A sine tone, paced by a timer.
    Tone { freq: f32 },
    /// A WAV file played once, paced by a timer.
    File(FileSource),
}

/// How the sender connects and streams.
pub struct SenderOptions {
    /// The receiver: a name, `HOST[:PORT]`, an `echosync://` link, or `None`
    /// for a paired receiver on the network (or pairing by code).
    pub target: Option<String>,
    /// PIN for pairing with an unpaired receiver.
    pub pin: Option<String>,
    /// Our name, shown to receivers.
    pub name: String,
    pub source: Source,
    /// Codec and frame duration; sample rate and channels are the protocol's.
    pub stream: StreamConfig,
    pub encoder: EncoderSettings,
    /// Rate adaptation (Opus only) goes no lower than this, in bits per second.
    pub min_bitrate: u32,
    pub adapt: bool,
    pub mode: PlaybackMode,
    /// Tell the receiver what the media player here plays, and let its media
    /// keys control it. Only for [`Source::System`].
    pub share_player: bool,
    /// With nobody to type a PIN ([`Host::interactive`]), still show a code
    /// and wait for a receiver to scan it.
    pub wait_scan: bool,
    /// Stop after this much audio. `None`: until [`Controls::stop`], or the
    /// end of a file (plus 0.2 s of silence so the receiver plays it out).
    pub duration: Option<Duration>,
    /// Test aid: drop this fraction of frames on purpose.
    pub loss: f32,
    /// Test aid: run the timer of a tone or file fast (+) or slow (−), to
    /// exercise the receiver's drift correction. Captures follow the sound card.
    pub clock_skew_ppm: f64,
}

impl Default for SenderOptions {
    fn default() -> Self {
        Self {
            target: None,
            pin: None,
            name: echosync_net::default_device_name(),
            source: Source::System(CaptureConfig::default()),
            stream: stream_config(Codec::Opus),
            encoder: EncoderSettings {
                bitrate: 192_000,
                expected_loss_pct: 0,
            },
            min_bitrate: 64_000,
            adapt: true,
            mode: PlaybackMode::Media,
            share_player: true,
            wait_scan: false,
            duration: None,
            loss: 0.0,
            clock_skew_ppm: 0.0,
        }
    }
}

/// The stream of a codec, with its default frame duration. Uncompressed
/// frames are short so each fits in a single QUIC datagram (QUIC never
/// fragments: larger ones cannot be sent).
pub fn stream_config(codec: Codec) -> StreamConfig {
    StreamConfig {
        codec,
        frame_ms: match codec {
            Codec::Opus => 10,
            Codec::PcmS16 => 5, // 960 B per frame
            Codec::PcmF32 => 3, // 1152 B per frame
        },
        ..StreamConfig::default()
    }
}

/// Bytes per sample of an uncompressed codec; 0 for Opus.
fn sample_bytes(codec: Codec) -> usize {
    match codec {
        Codec::Opus => 0,
        Codec::PcmS16 => 2,
        Codec::PcmF32 => 4,
    }
}

/// Largest frame duration (whole ms) whose datagram fits `max` bytes.
fn max_frame_ms(cfg: &StreamConfig, bytes_per_sample: usize, max: usize) -> u16 {
    let per_ms = cfg.sample_rate as usize / 1000 * cfg.channels as usize * bytes_per_sample;
    (max.saturating_sub(echosync_proto::AUDIO_HEADER_LEN) / per_ms) as u16
}

/// What the sender needs from whoever runs it.
pub trait Host {
    /// Something happened; called on the sender's thread.
    fn event(&mut self, event: Event);

    /// Whether someone is there to type a PIN and confirm a pairing.
    fn interactive(&self) -> bool {
        false
    }

    /// A line the user typed (a PIN), waiting up to `wait` for one. Only
    /// called when [`Self::interactive`].
    fn typed(&mut self, wait: Duration) -> Typed {
        std::thread::sleep(wait);
        Typed::Nothing
    }

    /// A receiver scanned our code: pair with it? Without anyone to ask,
    /// yes (the code was shown on purpose).
    fn confirm_pairing(&mut self, _receiver: &str, _fingerprint: &Fingerprint) -> bool {
        true
    }
}

/// Answer of [`Host::typed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    Nothing,
    Line(String),
    /// No more input will come.
    Closed,
}

/// Lets another thread steer a running sender.
#[derive(Debug, Default)]
pub struct Controls {
    stop: AtomicBool,
    mode: Mutex<Option<PlaybackMode>>,
    volume: Mutex<Option<u8>>,
}

impl Controls {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ends [`run`]: within a frame while streaming, within a few hundred
    /// ms while connecting.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Asks the receiver for another playback mode.
    pub fn set_mode(&self, mode: PlaybackMode) {
        *self.mode.lock().unwrap() = Some(mode);
    }

    /// Sets the receiver's volume, in percent. What it became comes back as
    /// [`Event::Volume`].
    pub fn set_volume(&self, percent: u8) {
        *self.volume.lock().unwrap() = Some(percent.min(100));
    }

    fn take_volume(&self) -> Option<u8> {
        self.volume.lock().unwrap().take()
    }

    fn take_mode(&self) -> Option<PlaybackMode> {
        self.mode.lock().unwrap().take()
    }

    /// Sleeps for `d`, or less if stopped; returns whether stopped.
    fn sleep(&self, d: Duration) -> bool {
        let end = Instant::now() + d;
        while !self.stopped() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        true
    }
}

/// Why a pairing code is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeReason {
    /// The user wants to pair a device ([`pair`]).
    Pairing,
    /// No paired receiver around: any receiver may scan it (a PIN typed
    /// in pairs with the only unpaired one around).
    NoPairedReceiver,
    /// The receiver asked for is not paired: it may scan it, or show a PIN.
    ForReceiver(String),
    /// The previous code expired; it still works for a while.
    Renewed,
}

/// Capture state, once per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureInfo {
    pub stats: CaptureStats,
    /// Captured audio waiting to be sent.
    pub buffered: Duration,
}

/// Once per second while streaming.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    /// Frames sent in this session.
    pub sent: u32,
    /// Send rate over the last second.
    pub kbps: f64,
    /// Longest gap between two sends over the last second (sender stalls).
    pub send_gap: Duration,
    pub link: LinkStats,
    /// `None` for a tone or a file.
    pub capture: Option<CaptureInfo>,
    /// The receiver's latest report.
    pub report: Option<ReceiverReport>,
    /// Loss seen by rate adaptation, when it runs.
    pub loss_pct: Option<f64>,
    /// How late the audio is heard on the receiver, from its being played
    /// here. `None` until the receiver plays.
    pub latency: Option<Duration>,
}

/// Something the user may want to know about.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Looking for receivers on the network (`name`: one of that name).
    Looking {
        name: Option<String>,
    },
    /// The receiver was not discovered: trying the address it had last.
    TryingLastAddress {
        name: String,
        addr: SocketAddr,
    },
    Connecting {
        target: Target,
        reconnect: bool,
    },
    /// A reconnection attempt failed; another follows.
    ReconnectFailed(String),
    /// The receiver asked for is not paired yet: a PIN or a scan is needed.
    NotPaired {
        name: String,
        addr: SocketAddr,
        /// It was paired with this device, and has removed it since.
        forgot_us: Option<Fingerprint>,
    },
    /// The PIN was refused; another may be typed.
    PinRejected(RejectReason),
    /// Show this code for a receiver to scan (a QR code of `link`). It is
    /// replaced after `lifetime`.
    PairingCode {
        link: String,
        lifetime: Duration,
        reason: CodeReason,
    },
    /// Receivers cannot report a scan directly; they are found by checking.
    ScanReportsUnavailable(String),
    /// Waiting for the PIN shown on this receiver (or for a scan).
    PinPrompt {
        receiver: String,
    },
    /// A line typed was not a 6-digit PIN.
    BadPin,
    /// A PIN was typed with no receiver picked, and `found` (0 or several)
    /// unpaired receivers are around: it cannot tell which one.
    PinNeedsOneReceiver {
        found: usize,
    },
    /// The receiver asked for scanned the code; pairing.
    Scanned {
        name: String,
    },
    /// A paired receiver showed up while the code was shown.
    FoundPaired {
        name: String,
    },
    PairingFailed {
        name: String,
        error: String,
    },
    Connected {
        name: String,
        addr: SocketAddr,
        fingerprint: Fingerprint,
        rtt: Duration,
        newly_paired: bool,
    },
    /// The source started (after the first connection).
    SourceStarted,
    Streaming {
        codec: Codec,
        frame_ms: u16,
        mode: PlaybackMode,
        /// Target bitrate (Opus).
        bitrate: Option<u32>,
    },
    /// The playback mode changed while streaming.
    Mode(PlaybackMode),
    /// The receiver's volume, in percent: at the start and on changes there.
    Volume(u8),
    /// Rate adaptation changed the encoder.
    Adapted {
        loss_pct: f64,
        settings: EncoderSettings,
    },
    /// A frame did not fit in a datagram (the path MTU shrank) and was lost.
    /// Reported once per session.
    FrameTooLarge {
        bytes: usize,
        max: usize,
    },
    Stats(Stats),
    /// The receiver went away; reconnecting.
    ConnectionLost(String),
}

/// Errors worth telling apart (others are plain messages).
#[derive(Debug, Clone, PartialEq)]
pub enum SendError {
    NoReceiver,
    /// No receiver of this name on the network, nor a known address.
    NotFound(String),
    /// Several receivers and none picked: names and addresses.
    SeveralReceivers(Vec<(String, SocketAddr)>),
    /// The receiver needs a PIN and none can be asked for.
    PinRequired(String),
    /// No answer at all from the receiver.
    NoAnswer {
        name: String,
        addr: SocketAddr,
    },
    /// No receiver scanned the code in time.
    NotScanned,
    /// Input closed while waiting for a PIN.
    NoPin,
    FrameTooLarge {
        bytes: usize,
        max: usize,
        max_frame_ms: u16,
    },
    /// [`Controls::stop`] while connecting.
    Stopped,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::NoReceiver => write!(f, "no receiver found on the network"),
            SendError::NotFound(name) => {
                write!(f, "{name} was not found: is it receiving, on this network?")
            }
            SendError::SeveralReceivers(found) => {
                write!(f, "several receivers found:")?;
                for (name, addr) in found {
                    write!(f, "\n  {name:?} at {addr}")?;
                }
                Ok(())
            }
            SendError::PinRequired(e) => write!(f, "{e}"),
            SendError::NoAnswer { name, addr } => write!(
                f,
                "no answer from {name} ({addr}): is EchoSync receiving there? If it is, \
                 its firewall must allow incoming UDP on port {} (on Windows, allow \
                 echosync.exe for the network's profile, Private or Public)",
                addr.port()
            ),
            SendError::NotScanned => write!(f, "no receiver scanned the code in time"),
            SendError::NoPin => write!(f, "no PIN entered"),
            SendError::FrameTooLarge {
                bytes,
                max,
                max_frame_ms,
            } => write!(
                f,
                "{bytes}-byte frames do not fit in one {max}-byte datagram; \
                 frames of {max_frame_ms} ms or less do"
            ),
            SendError::Stopped => write!(f, "stopped"),
        }
    }
}

impl std::error::Error for SendError {}

/// What a finished [`run`] sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub frames: u64,
    /// Dropped on purpose ([`SenderOptions::loss`]).
    pub dropped: u32,
    /// Lost because they did not fit in a datagram.
    pub too_large: u32,
}

/// The audio being sent: a capture paced by the sound card, or a synthetic
/// source paced by a timer.
enum Input {
    Capture(CapturedStream),
    Timed(Box<dyn AudioSource>, Ticker),
}

/// Pairs with another device without streaming: shows our code until a
/// device scans it (or a PIN that a receiver shows is typed in), then
/// returns the device paired with. `None` if stopped. Pairing is mutual:
/// either device may then send to the other.
pub fn pair(
    name: &str,
    identity: &Identity,
    trust: &mut TrustStore,
    controls: &Controls,
    host: &mut dyn Host,
) -> Result<Option<PeerInfo>> {
    let mut c = Connector {
        id: identity,
        trust,
        host,
        controls,
        name: name.to_string(),
        // No audio: the smallest there is.
        send_buffer: echosync_net::audio_send_buffer(0, Duration::from_millis(10)),
        wait_scan: true,
    };
    match c.pair_by_code(CodeReason::Pairing) {
        Ok((_, session)) => Ok(Some(session.peer().clone())),
        Err(e) if is_stopped(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Runs the sender until [`Controls::stop`], the end of
/// [`SenderOptions::duration`] (or of a file), or an error.
///
/// `trust` is updated with the receiver paired or connected to.
pub fn run(
    opts: SenderOptions,
    identity: &Identity,
    trust: &mut TrustStore,
    controls: &Controls,
    host: &mut dyn Host,
) -> Result<Summary> {
    let cfg = opts.stream;
    if cfg.frame_ms == 0 {
        return Err("frames must last at least 1 ms".into());
    }
    let codec_kind = cfg.codec;
    let sample_bytes = sample_bytes(codec_kind);
    let adapt = codec_kind == Codec::Opus && opts.adapt;
    // Lets about 50 ms of audio wait when the link is congested; older
    // frames are dropped at the sender rather than arriving too late.
    let stream_bitrate = match codec_kind {
        Codec::Opus => opts.encoder.bitrate,
        _ => cfg.sample_rate * cfg.channels as u32 * sample_bytes as u32 * 8,
    };
    let send_buffer =
        echosync_net::audio_send_buffer(stream_bitrate, Duration::from_millis(cfg.frame_ms as u64));
    let frame_len = cfg.samples_per_channel() * cfg.channels as usize;
    let frames: u64 = match (opts.duration, &opts.source) {
        (Some(d), _) => (d.as_secs_f64() * 1000.0 / cfg.frame_ms as f64) as u64,
        (None, Source::File(f)) => (f.frames() as u64 + cfg.sample_rate as u64 / 5)
            .div_ceil(cfg.samples_per_channel() as u64),
        (None, _) => 0,
    };
    let mut summary = Summary::default();

    let mut c = Connector {
        id: identity,
        trust,
        host,
        controls,
        name: opts.name.clone(),
        send_buffer,
        wait_scan: opts.wait_scan,
    };
    let by_code = c.host.interactive() || opts.wait_scan;
    let connected = match resolve_target(opts.target.as_deref(), c.trust, by_code, c.host) {
        Ok(Resolved::Target(target)) => {
            c.host.event(Event::Connecting {
                target: target.clone(),
                reconnect: false,
            });
            c.connect_to(&target, opts.pin.clone()).map(|s| (target, s))
        }
        Ok(Resolved::ByCode) => c.pair_by_code(CodeReason::NoPairedReceiver),
        Err(e) => Err(e),
    };
    let (mut target, mut session) = match connected {
        Ok(c) => c,
        Err(e) if is_stopped(&e) => return Ok(summary),
        Err(e) => return Err(e),
    };
    // Paired now: reconnects must not try to pair again with the same PIN.
    target.pin = None;

    let tick =
        Duration::from_secs_f64(cfg.frame_ms as f64 / 1000.0 / (1.0 + opts.clock_skew_ppm * 1e-6));
    let mut players = match &opts.source {
        Source::System(config) if opts.share_player => Players::follow(config.app.clone()),
        _ => None,
    };
    let mut input = match opts.source {
        Source::System(config) => Input::Capture(open_system_capture(CaptureConfig {
            sample_rate: cfg.sample_rate,
            channels: cfg.channels,
            ..config
        })?),
        Source::Captured(stream) => Input::Capture(stream),
        Source::Tone { freq } => Input::Timed(
            Box::new(SineSource::new(cfg.sample_rate, cfg.channels, freq)),
            Ticker::new(tick),
        ),
        Source::File(f) => Input::Timed(Box::new(f), Ticker::new(tick)),
    };
    c.host.event(Event::SourceStarted);

    let mut mode = opts.mode;
    let mut latency = LatencyTracker::default();
    let mut pcm = vec![0.0f32; frame_len];
    let mut payload = Vec::new();
    let mut rng = 0x2545_F491_4F6C_DD1Du64; // xorshift; no dependency needed

    loop {
        let peer = session.peer().clone();
        c.host.event(Event::Connected {
            name: peer.name,
            addr: peer.addr,
            fingerprint: peer.fingerprint,
            rtt: session.rtt(),
            newly_paired: peer.newly_paired,
        });
        if sample_bytes > 0 {
            let bytes = echosync_proto::AUDIO_HEADER_LEN + frame_len * sample_bytes;
            let max = session.max_datagram_size().unwrap_or(0);
            if bytes > max {
                return Err(SendError::FrameTooLarge {
                    bytes,
                    max,
                    max_frame_ms: max_frame_ms(&cfg, sample_bytes, max),
                }
                .into());
            }
        }
        // Each session is a new stream: fresh encoder, sequence and adaptation.
        let mut codec = new_codec(codec_kind, &cfg, opts.encoder)?;
        let mut adapter = RateAdapter::new(opts.encoder, opts.min_bitrate);
        let mut report: Option<ReceiverReport> = None;
        session.send_control(Control::StreamConfig {
            config: cfg,
            bitrate: if codec_kind == Codec::Opus {
                opts.encoder.bitrate
            } else {
                0
            },
        });
        session.send_control(Control::Mode(mode));
        // Meant for the receiver before.
        controls.take_volume();
        if let Some(now) = players.as_ref().and_then(Players::now) {
            session.send_control(Control::NowPlaying(Some(now)));
        }
        c.host.event(Event::Streaming {
            codec: codec.kind(),
            frame_ms: cfg.frame_ms,
            mode,
            bitrate: (codec_kind == Codec::Opus).then_some(opts.encoder.bitrate),
        });
        let mut sent_bytes = 0usize;
        let mut too_large_here = 0u32;
        let mut last_report = Instant::now();
        let mut seq: u32 = 0;
        let mut lost: Option<String> = None;
        // Longest gap between two sends this second (sender-side stalls).
        let mut last_send: Option<Instant> = None;
        let mut max_send_gap = Duration::ZERO;
        latency.restart();
        // Captured audio left waiting after each read, smoothed.
        let mut waiting = 0.0f64;
        // Captured while connecting, or while waiting (minutes, perhaps) to
        // be paired again: the receiver would play that old sound first.
        if let Input::Capture(c) = &mut input {
            c.discard();
        }
        while !controls.stopped() && (frames == 0 || summary.frames < frames) {
            match &mut input {
                Input::Capture(c) => {
                    c.read(&mut pcm)?;
                    waiting += 0.02 * (c.buffered().as_secs_f64() - waiting);
                }
                Input::Timed(s, ticker) => {
                    ticker.wait();
                    s.read(&mut pcm)?;
                }
            }
            if let Some(m) = controls.take_mode().filter(|&m| m != mode) {
                mode = m;
                session.send_control(Control::Mode(m));
                c.host.event(Event::Mode(m));
            }
            if let Some(v) = controls.take_volume() {
                session.send_control(Control::Volume(v));
            }
            if let Some(now) = players.as_mut().and_then(Players::changed) {
                session.send_control(Control::NowPlaying(now));
            }
            codec.encode(&pcm, &mut payload)?;
            let ts = seq as u64 * cfg.samples_per_channel() as u64;
            let mut header = AudioHeader::new(codec.kind(), 1, seq, ts);
            if seq == 0 {
                header = header.with_marker();
            }
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            if (rng % 10_000) as f32 / 10_000.0 < opts.loss {
                summary.dropped += 1;
            } else {
                let packet = header.encode_packet(&payload);
                let t = Instant::now();
                if let Some(l) = last_send {
                    max_send_gap = max_send_gap.max(t - l);
                }
                last_send = Some(t);
                match session.send_audio(&packet) {
                    Ok(()) => sent_bytes += packet.len(),
                    // The path MTU shrank (black-hole fallback): the frame is lost.
                    Err(DatagramError::TooLarge(max)) => {
                        summary.too_large += 1;
                        too_large_here += 1;
                        if too_large_here == 1 {
                            c.host.event(Event::FrameTooLarge {
                                bytes: packet.len(),
                                max,
                            });
                        }
                    }
                    Err(DatagramError::Closed) => {}
                }
            }
            // Receiver reports (about once a second).
            while let Some(msg) = session.try_recv_control() {
                let r = match msg {
                    Control::Report(r) => r,
                    Control::Volume(v) => {
                        c.host.event(Event::Volume(v.min(100)));
                        continue;
                    }
                    Control::Player(command) => {
                        if let Some(p) = &players {
                            p.command(command);
                        }
                        continue;
                    }
                    _ => continue,
                };
                report = Some(r);
                // Older audio would miss its turn there. Twice the target,
                // so that the receiver sees how late it got and grows it.
                session.set_patience(Duration::from_millis(2 * u64::from(r.buffer_target_ms)));
                let measured = latency::end_to_end(
                    codec_kind,
                    Duration::from_millis(cfg.frame_ms as u64),
                    Duration::from_secs_f64(waiting),
                    session.rtt(),
                    &r,
                );
                if let (Some(l), Input::Capture(c)) =
                    (measured.and_then(|l| latency.add(l)), &input)
                {
                    c.set_latency(l);
                }
                if !adapt {
                    continue;
                }
                if let Some(new) = adapter.on_report(r) {
                    codec.configure(new)?;
                    c.host.event(Event::Adapted {
                        loss_pct: adapter.loss_pct(),
                        settings: new,
                    });
                }
            }
            seq = seq.wrapping_add(1);
            summary.frames += 1;
            if let Some(why) = session.closed() {
                lost = Some(why);
                break;
            }

            if last_report.elapsed() >= Duration::from_secs(1) {
                let kbps = sent_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0;
                sent_bytes = 0;
                let capture = match &input {
                    Input::Capture(c) => Some(CaptureInfo {
                        stats: c.stats(),
                        buffered: c.buffered(),
                    }),
                    Input::Timed(..) => None,
                };
                c.host.event(Event::Stats(Stats {
                    sent: seq,
                    kbps,
                    send_gap: max_send_gap,
                    link: session.link_stats(),
                    capture,
                    report,
                    loss_pct: adapt.then(|| adapter.loss_pct()),
                    latency: latency.current(),
                }));
                last_report = Instant::now();
                max_send_gap = Duration::ZERO;
            }
        }
        let Some(why) = lost else {
            session.send_control(Control::Stop);
            return Ok(summary);
        };

        // The receiver went away (restarted, network change): keep trying.
        c.host.event(Event::ConnectionLost(why));
        drop(session);
        session = loop {
            if controls.sleep(Duration::from_secs(1)) {
                return Ok(summary);
            }
            // Keep the capture from piling up stale audio while waiting.
            if let Input::Capture(c) = &mut input {
                while c.buffered() >= Duration::from_millis(cfg.frame_ms as u64) {
                    c.read(&mut pcm)?;
                }
            }
            // A discovered receiver may come back at another address.
            if !opts.target.as_deref().is_some_and(|a| a.contains(':')) {
                if let Ok(Resolved::Target(t)) =
                    resolve_target(opts.target.as_deref(), c.trust, false, c.host)
                {
                    target = Target { pin: None, ..t };
                }
            }
            c.host.event(Event::Connecting {
                target: target.clone(),
                reconnect: true,
            });
            match c.connect_to(&target, None) {
                Ok(s) => {
                    // Restart the timer, or it would burst out every frame
                    // it "missed" while disconnected.
                    if let Input::Timed(_, ticker) = &mut input {
                        *ticker = Ticker::new(ticker.period);
                    }
                    break s;
                }
                Err(e) if is_stopped(&e) => return Ok(summary),
                Err(e) => {
                    if let Some(NetError::Rejected(_)) = e.downcast_ref::<NetError>() {
                        return Err(e);
                    }
                    c.host.event(Event::ReconnectFailed(e.to_string()));
                }
            }
        };
    }
}

fn is_stopped(e: &Error) -> bool {
    e.downcast_ref::<SendError>() == Some(&SendError::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_limits() {
        let cfg = stream_config(Codec::PcmF32);
        // 3 ms of stereo f32 at 48 kHz: 1152 B, plus the header.
        assert_eq!(max_frame_ms(&cfg, 4, 1200), 3);
        assert_eq!(stream_config(Codec::Opus).frame_ms, 10);
    }

    #[test]
    fn stop_wakes_a_sleep() {
        let controls = Controls::new();
        assert!(!controls.sleep(Duration::from_millis(10)));
        controls.stop();
        let t = Instant::now();
        assert!(controls.sleep(Duration::from_secs(5)));
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
