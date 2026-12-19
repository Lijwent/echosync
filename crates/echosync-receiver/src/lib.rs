//! The EchoSync receiver, shared by the command-line tool and the apps.
//!
//! [`run`] listens for senders (QUIC, PIN pairing, mDNS advertisement),
//! puts their audio through the adaptive jitter buffer, corrects clock drift,
//! and plays it on a [`PlaybackStream`]. It reports what happens through
//! [`Event`]s; the caller decides how to show them (the CLI prints lines, the
//! Android app updates its UI). [`Controls`] stops it or reopens pairing
//! from another thread.

use echosync_audio::PlaybackStream;
use echosync_core::{
    new_codec, AudioCodec, AudioSink, DriftController, JitterBuffer, JitterEstimator, Playout,
    Resampler,
};
use echosync_net::{
    advertise, listen, local_ip, pairing_link, Fingerprint, Identity, Invite, ListenOptions,
    ListenerEvent, NetError, Session, TrustStore, DEFAULT_PORT,
};
use echosync_proto::{seq_diff, AudioHeader, Codec, Control, ReceiverReport, StreamConfig};
pub use echosync_proto::{NowPlaying, PlaybackMode, PlayerCommand};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// How the receiver listens and buffers.
#[derive(Debug, Clone)]
pub struct ReceiverOptions {
    pub bind: SocketAddr,
    /// Display name shown to senders.
    pub name: String,
    /// Advertise on the network with mDNS.
    pub mdns: bool,
    /// Accept senders from outside the local network.
    pub allow_any_address: bool,
    /// Open pairing at start (a PIN for a sender to type).
    pub pair: PairAtStart,
    /// A fixed jitter buffer target instead of following measured jitter.
    pub fixed_buffer: Option<Duration>,
    /// Buffering for each [`PlaybackMode`] the sender may ask for (media
    /// when it says nothing).
    pub media: BufferLimits,
    pub live: BufferLimits,
    /// Drift correction (slight resampling). Off keeps raw streams
    /// bit-exact, at the cost of an eventual buffer reset when clocks drift.
    pub drift: bool,
    /// Stop after this long (`None`: until [`Controls::stop`]).
    pub duration: Option<Duration>,
    /// Starting volume in percent, applied by the receiver itself. `None`:
    /// the caller has its own (the phone's media volume). It then applies
    /// [`Event::VolumeRequested`] and says what came out of it with
    /// [`Controls::set_volume`].
    pub volume: Option<u8>,
}

impl Default for ReceiverOptions {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            name: echosync_net::default_device_name(),
            mdns: true,
            allow_any_address: false,
            pair: PairAtStart::IfUnpaired,
            fixed_buffer: None,
            media: BufferLimits::DESKTOP_MEDIA,
            live: BufferLimits::DESKTOP,
            drift: true,
            duration: None,
            volume: Some(100),
        }
    }
}

/// When [`run`] opens pairing by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairAtStart {
    Always,
    /// When no device is paired yet.
    IfUnpaired,
    /// Only [`Controls::open_pairing`] does (the apps: their way to pair is
    /// the phone scanning a code).
    Never,
}

impl ReceiverOptions {
    pub fn limits(&self, mode: PlaybackMode) -> BufferLimits {
        match mode {
            PlaybackMode::Media => self.media,
            PlaybackMode::Live => self.live,
        }
    }
}

/// How much one playback mode may buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferLimits {
    /// Range of the adaptive jitter buffer target.
    pub min: Duration,
    pub max: Duration,
    /// Audio kept queued in front of the device: absorbs scheduling hiccups
    /// of the receive loop. Adds directly to latency.
    pub queue: Duration,
    /// How long the target stays raised after late packets.
    pub hold: Duration,
}

impl BufferLimits {
    /// A computer on a LAN, live.
    pub const DESKTOP: BufferLimits = BufferLimits {
        min: Duration::from_millis(20),
        max: Duration::from_millis(200),
        queue: Duration::from_millis(20),
        hold: JitterEstimator::DEFAULT_DELAY_HOLD,
    };

    /// The same for media: no reason to buffer more from the start, but what
    /// came late once stays covered for longer.
    pub const DESKTOP_MEDIA: BufferLimits = BufferLimits {
        hold: Self::MEDIA_HOLD,
        ..Self::DESKTOP
    };

    /// On a busy Wi‑Fi network the long holes come minutes apart. Media can
    /// wait, so one is enough to stay ready for the next.
    pub const MEDIA_HOLD: Duration = Duration::from_secs(600);

    fn clamp(&self, target: Duration) -> Duration {
        target.clamp(self.min, self.max)
    }
}

/// Lets another thread steer a running receiver.
#[derive(Debug, Default)]
pub struct Controls {
    stop: AtomicBool,
    pair: AtomicBool,
    close_pairing: AtomicBool,
    invite: std::sync::Mutex<Option<Invite>>,
    volume: std::sync::Mutex<Option<u8>>,
    commands: std::sync::Mutex<Vec<PlayerCommand>>,
}

impl Controls {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ends [`run`] within a few milliseconds.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Opens pairing (a new PIN) for a new sender.
    pub fn open_pairing(&self) {
        self.pair.store(true, Ordering::Relaxed);
    }

    /// Ends the pairing [`Self::open_pairing`] opened: its PIN stops working.
    pub fn close_pairing(&self) {
        self.pair.store(false, Ordering::Relaxed);
        self.close_pairing.store(true, Ordering::Relaxed);
    }

    /// A sender's invite was scanned: let that sender pair with its PIN.
    pub fn accept_invite(&self, invite: Invite) {
        *self.invite.lock().unwrap() = Some(invite);
    }

    /// The volume is this now, in percent: the sender is told. Where the
    /// receiver applies it itself ([`ReceiverOptions::volume`]), this sets it.
    pub fn set_volume(&self, percent: u8) {
        *self.volume.lock().unwrap() = Some(percent.min(100));
    }

    /// Presses a media key for the sender's player.
    pub fn player(&self, command: PlayerCommand) {
        self.commands.lock().unwrap().push(command);
    }
}

/// Once per second while a sender is connected.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// Packets received from this sender.
    pub received: u64,
    /// Receive rate over the last second.
    pub kbps: f64,
    pub played: u64,
    /// Lost frames concealed.
    pub concealed: u64,
    /// Times the buffer ran dry (each concealed).
    pub underruns: u64,
    /// Concealed frames inserted to raise the buffer to a higher target.
    pub stretched: u64,
    /// Frames dropped to bring an overfull buffer back to its target.
    pub trimmed: u64,
    pub rebuffers: u64,
    pub late: u64,
    pub duplicate: u64,
    pub resets: u64,
    /// Frames in the jitter buffer.
    pub depth: usize,
    pub decode_errors: u64,
    /// Audio queued in front of the device.
    pub queued_ms: u64,
    /// Silence the device played because the queue was empty.
    pub device_underrun_ms: u64,
    /// Peak sample level over the last second.
    pub peak: f32,
    pub target_ms: u64,
    pub level_ms: u64,
    pub jitter_ms: f64,
    /// Recent peak packet lateness.
    pub spike_ms: f64,
    /// Drift correction (positive: playing fast); 0 when disabled.
    pub drift_ppm: f64,
    pub rtt_ms: f64,
    /// From a packet's arrival to its audio being heard.
    pub playout_ms: u64,
    /// The output device's part of it.
    pub device_ms: u64,
    pub mode: PlaybackMode,
}

/// Something the user may want to know about.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Not advertised with mDNS (senders need the address).
    MdnsUnavailable(String),
    /// Listening; sent once, after setup.
    Listening {
        addr: SocketAddr,
        fingerprint: Fingerprint,
    },
    /// Pairing is open with this PIN. `link` carries address, fingerprint and
    /// PIN for a sender (and for a QR code), when a LAN address is known.
    /// `retry`: a new PIN after too many wrong ones.
    PairingOpen {
        pin: String,
        link: Option<String>,
        retry: bool,
    },
    Paired {
        name: String,
        fingerprint: Fingerprint,
    },
    /// We told the sender of a scanned code that we scanned it (`error`:
    /// why not; the sender still finds us itself, more slowly).
    ScanAnnounced {
        sender: String,
        error: Option<String>,
    },
    Refused {
        addr: SocketAddr,
        reason: String,
    },
    /// A sender connected; `replaced` names the one it took over from.
    Connected {
        name: String,
        addr: SocketAddr,
        fingerprint: Fingerprint,
        replaced: Option<String>,
    },
    Disconnected(String),
    /// The sender announced its stream.
    StreamInfo {
        codec: Codec,
        frame_ms: u16,
        bitrate: u32,
    },
    /// Packets switched to another codec.
    CodecChanged(Codec),
    /// The sender's frame size changed (or was first seen).
    FrameSize {
        ms: f64,
        buffer_frames: usize,
    },
    SenderStopped,
    /// The sender asked for this playback mode (media is assumed until then).
    Mode(PlaybackMode),
    /// What the sender's media player plays (`None`: no player). Forgotten
    /// when the sender disconnects or another takes over.
    NowPlaying(Option<NowPlaying>),
    /// The sender set the volume, in percent.
    VolumeRequested(u8),
    Status(Status),
    /// Something odd but survivable (bad packet, decode error).
    Warning(String),
}

/// Runs the receiver until [`Controls::stop`] or [`ReceiverOptions::duration`].
///
/// `out` is the opened output (any [`PlaybackStream`]: a device, or a null
/// or recording output). `on_event` is called on this thread.
pub fn run(
    opts: &ReceiverOptions,
    identity: &Identity,
    trust: TrustStore,
    out: &mut PlaybackStream,
    controls: &Controls,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    for (name, l) in [("media", opts.media), ("live", opts.live)] {
        if l.min > l.max {
            return Err(format!(
                "{name} buffer: minimum {} ms is above maximum {} ms",
                l.min.as_millis(),
                l.max.as_millis()
            )
            .into());
        }
    }
    let cfg = StreamConfig::default();
    let mut mode = PlaybackMode::Media;
    let mut limits = opts.limits(mode);
    let mut queue_target = limits.queue;

    let listener = listen(
        identity,
        trust,
        ListenOptions {
            bind: opts.bind,
            name: opts.name.clone(),
            allow_any_address: opts.allow_any_address,
        },
    )
    .map_err(|e| -> Error {
        match e {
            NetError::Io(e) if e.kind() == std::io::ErrorKind::AddrInUse => format!(
                "UDP port {} is already used by another program: choose another port",
                opts.bind.port()
            )
            .into(),
            e => e.into(),
        }
    })?;
    let port = listener.local_addr().port();
    let _advert = if opts.mdns {
        match advertise(&opts.name, &identity.fingerprint, listener.local_addr()) {
            Ok(a) => Some(a),
            Err(e) => {
                on_event(Event::MdnsUnavailable(e.to_string()));
                None
            }
        }
    } else {
        None
    };
    on_event(Event::Listening {
        addr: listener.local_addr(),
        fingerprint: identity.fingerprint,
    });
    let pairing_event = |pin: String, retry: bool| Event::PairingOpen {
        link: local_ip()
            .map(|ip| pairing_link(SocketAddr::new(ip, port), &identity.fingerprint, &pin)),
        pin,
        retry,
    };
    let pair = match opts.pair {
        PairAtStart::Always => true,
        PairAtStart::IfUnpaired => !listener.has_paired_devices(),
        PairAtStart::Never => false,
    };
    if pair {
        let pin = listener.open_pairing();
        on_event(pairing_event(pin, false));
    }

    let initial_target = opts.fixed_buffer.unwrap_or(limits.clamp(INITIAL_TARGET));
    let mut stream = Stream::new(&cfg, initial_target, queue_target)?;
    let mut session: Option<Session> = None;
    // The session's sender said it was done: nothing new to expect.
    let mut sender_done = false;
    // Connected, but silent so far: a sender that only pairs or checks on us
    // must not interrupt the one playing.
    let mut waiting: Vec<Session> = Vec::new();
    let mut volume = opts.volume.map(|v| v.min(100));
    let mut out = Output::new(out, cfg.channels, opts.drift, opts.volume);
    let mut last_tick = Instant::now();
    // How the device takes audio from its queue: in chunks of about
    // `device_period` (seconds), the last one at `last_drain`. Measured from
    // the drops of the queue between iterations.
    let mut device_period = 0.0f64;
    let mut last_drain = Instant::now();
    let mut queue_after_pull = Duration::ZERO;
    let mut rx_bytes = 0usize;
    let mut pcm = Vec::with_capacity(stream.frame_len);
    // Longest gaps this second, to locate stalls: between two packets taken
    // by this loop, and between two passes of the loop.
    let mut last_packet: Option<Instant> = None;
    let mut max_gap_loop = Duration::ZERO;
    let mut max_loop = Duration::ZERO;

    let started = Instant::now();
    let mut last_refusal: Option<((std::net::IpAddr, String), Instant)> = None;
    let mut last_report = Instant::now();
    while !controls.stopped() && opts.duration.is_none_or(|d| started.elapsed() < d) {
        if controls.close_pairing.swap(false, Ordering::Relaxed) {
            listener.close_pairing();
        }
        if controls.pair.swap(false, Ordering::Relaxed) {
            let pin = listener.open_pairing();
            on_event(pairing_event(pin, false));
        }
        if let Some(invite) = controls.invite.lock().unwrap().take() {
            listener.accept_invite(&invite);
            listener.announce_scan(&invite);
        }
        let set = controls.volume.lock().unwrap().take();
        if set.is_some() && set != volume {
            volume = set;
            out.set_volume(set);
            if let Some(s) = &session {
                s.send_control(Control::Volume(set.unwrap_or(100)));
            }
        }
        for command in controls.commands.lock().unwrap().drain(..) {
            if let Some(s) = &session {
                s.send_control(Control::Player(command));
            }
        }
        while let Some(event) = listener.try_event() {
            match event {
                ListenerEvent::Connected(s) => waiting.push(*s),
                ListenerEvent::Paired { name, fingerprint } => {
                    on_event(Event::Paired { name, fingerprint })
                }
                ListenerEvent::Refused { addr, reason } => {
                    // A sender waiting for its code to be scanned checks
                    // once a second: report the first refusal only.
                    let key = (addr.ip(), reason.clone());
                    let repeat = last_refusal
                        .as_ref()
                        .is_some_and(|(k, t)| *k == key && t.elapsed() < REFUSAL_QUIET);
                    last_refusal = Some((key, Instant::now()));
                    if !repeat {
                        on_event(Event::Refused { addr, reason })
                    }
                }
                ListenerEvent::NewPin(pin) => on_event(pairing_event(pin, true)),
                ListenerEvent::ScanAnnounced { sender, error } => {
                    on_event(Event::ScanAnnounced { sender, error })
                }
            }
        }
        waiting.retain(|s| s.active() || s.closed().is_none());
        if let Some(i) = waiting.iter().position(Session::active) {
            let s = waiting.remove(i);
            let p = s.peer().clone();
            if let Some(v) = volume {
                s.send_control(Control::Volume(v));
            }
            let replaced = session.replace(s).map(|old| old.peer().name.clone());
            on_event(Event::Connected {
                name: p.name,
                addr: p.addr,
                fingerprint: p.fingerprint,
                replaced,
            });
            // A new sender is a new stream: new clock, new timeline,
            // media until it says otherwise.
            mode = PlaybackMode::Media;
            limits = opts.limits(mode);
            queue_target = queue_for(limits.queue, device_period);
            let target = opts
                .fixed_buffer
                .unwrap_or(limits.clamp(stream.buffer_target));
            if stream.fade_out(&cfg, &mut pcm, on_event)? {
                out.write(&pcm, &stream.drift)?;
            }
            stream = Stream::new(&cfg, target, queue_target)?;
            last_packet = None;
            sender_done = false;
        }
        if let Some(why) = session.as_ref().and_then(Session::closed) {
            // What is buffered is still played, unless the sender was
            // forgotten here: that is meant to silence it.
            stream.ending = Some(if session.as_ref().is_some_and(Session::unpaired) {
                Ending::Now
            } else {
                Ending::PlayOut
            });
            on_event(Event::Disconnected(why));
            session = None;
        }

        // Drain everything that arrived.
        if let Some(s) = &session {
            while let Some(packet) = s.try_recv_audio() {
                // After the last frame: a straggler starts nothing new.
                if sender_done && stream.ending.is_none() {
                    continue;
                }
                let t = Instant::now();
                if let Some(l) = last_packet {
                    max_gap_loop = max_gap_loop.max(t - l);
                }
                last_packet = Some(t);
                rx_bytes += packet.len();
                stream.on_packet(&cfg, &packet, on_event);
            }
            while let Some(msg) = s.try_recv_control() {
                match msg {
                    Control::StreamConfig { config, bitrate } => on_event(Event::StreamInfo {
                        codec: config.codec,
                        frame_ms: config.frame_ms,
                        bitrate,
                    }),
                    Control::Stop => {
                        sender_done = true;
                        stream.ending = Some(Ending::PlayOut);
                        on_event(Event::SenderStopped)
                    }
                    Control::Mode(m) if m != mode => {
                        mode = m;
                        limits = opts.limits(m);
                        queue_target = queue_for(limits.queue, device_period);
                        if opts.fixed_buffer.is_none() {
                            let t = limits.clamp(stream.buffer_target);
                            if !stream.playing {
                                // Not started yet: buffer up to the new
                                // floor before playing at all.
                                stream.buffer_target = t;
                                stream
                                    .jitter
                                    .set_target(target_frames(&cfg, stream.frame_len, t));
                            } else if t > stream.buffer_target {
                                // Reached by stretching (below), not by
                                // drift correction's 2 ms per second.
                                stream.raised = Some(Instant::now());
                            }
                        }
                        stream.drift.set_target(stream.buffer_target + queue_target);
                        on_event(Event::Mode(m));
                    }
                    Control::NowPlaying(p) => {
                        on_event(Event::NowPlaying(p.map(NowPlaying::shortened)))
                    }
                    Control::Volume(v) => {
                        let v = v.min(100);
                        if opts.volume.is_some() {
                            volume = Some(v);
                            out.set_volume(volume);
                            s.send_control(Control::Volume(v));
                        } else {
                            // The caller's answer goes out even if its
                            // volume had no step closer to the one asked.
                            volume = None;
                        }
                        on_event(Event::VolumeRequested(v));
                    }
                    _ => {}
                }
            }
        }

        // Adaptive target: follow measured jitter, ignoring small changes.
        if opts.fixed_buffer.is_none() {
            stream.estimator.set_delay_hold(limits.hold);
            let t = stream.estimator.target(
                frame_duration(&cfg, stream.frame_len),
                limits.min,
                limits.max,
            );
            if t.abs_diff(stream.buffer_target) > Duration::from_millis(2) {
                stream.buffer_target = t;
                stream
                    .jitter
                    .set_target(target_frames(&cfg, stream.frame_len, t));
                stream.drift.set_target(t + queue_target);
            }
        }
        // Drift: hold the jitter buffer at its target by nudging the playback rate.
        let now = Instant::now();
        let level =
            frame_duration(&cfg, stream.frame_len) * stream.jitter.depth() as u32 + out.queued();
        // A hole in the arrivals (a phone's Wi-Fi dozing, a stall) empties
        // the buffer for a moment, then the late packets land in a burst.
        // That is delay, not clock drift: the controller sits it out, and a
        // little after, instead of swinging to its limit and back.
        let in_hole = stream.last_arrival.elapsed() > HOLE;
        if in_hole {
            stream.drift_resumes = now + HOLE_SETTLE;
        }
        // Tracked with drift correction off too (its ratio is then unused):
        // the smoothed level decides how underruns are handled below.
        if stream.playing && now >= stream.drift_resumes {
            stream.drift.update(level, now - last_tick);
        }
        // Short of target by more than half a frame (the jitter target rose
        // after playout started): an underrun waits for the late frame instead
        // of dropping it, and the stream is stretched below. Each adds a frame
        // of buffering, leaving the level within half a frame of target; drift
        // correction alone adds 2 ms per second at most.
        let frame = frame_duration(&cfg, stream.frame_len);
        let is_short = |d: &DriftController| d.level() + frame / 2 < d.target();
        let mut short = is_short(&stream.drift);
        // In a hole the smoothed level is frozen, so it cannot say "short":
        // hold the timeline anyway, the late packets are coming.
        stream.jitter.set_hold_on_underrun(short || in_hole);
        let queued_now = out.queued();
        if queued_now + Duration::from_micros(500) < queue_after_pull {
            let drop = (queue_after_pull - queued_now).as_secs_f64();
            device_period += 0.2 * (drop - device_period);
            last_drain = now;
            // A device that takes more at once than the queue holds runs
            // dry before every pull: keep at least a period queued.
            let q = queue_for(limits.queue, device_period);
            if q.abs_diff(queue_target) > Duration::from_millis(2) {
                queue_target = q;
                stream.drift.set_target(stream.buffer_target + queue_target);
            }
        }
        max_loop = max_loop.max(now - last_tick);
        last_tick = now;

        // The device clock paces playout: pull one frame from the jitter
        // buffer each time the device has drained one from its queue.
        while out.queued() < queue_target {
            pcm.clear();
            // The stream is over. Its last frame fades out: a buffer that
            // runs dry would be taken for packet loss, and the frames the
            // codec makes up for those are heard as a burst of static.
            if let Some(ending) = stream.ending {
                if ending == Ending::Now || !stream.playing || stream.jitter.depth() <= 1 {
                    if !stream.fade_out(&cfg, &mut pcm, on_event)? {
                        pcm.resize(stream.frame_len, 0.0);
                    }
                    stream = Stream::new(&cfg, stream.buffer_target, queue_target)?;
                } else {
                    stream.next_frame(&mut pcm, on_event)?;
                }
                out.write(&pcm, &stream.drift)?;
                continue;
            }
            // Short of target and running dry because of it: stretch the
            // stream with a concealed frame, at most one per STRETCH_INTERVAL
            // so each is a brief, isolated patch. A jitter target that rose
            // by 50 ms is reached in a quarter second, where drift correction
            // alone would play slow for 25 s.
            if short
                && (stream.last_underrun.is_some_and(|t| {
                    (STRETCH_SETTLE..STRETCH_AFTER_UNDERRUN).contains(&t.elapsed())
                }) || stream.raised.is_some_and(|t| t.elapsed() < STRETCH_AFTER_RAISE))
                && stream.playing
                && stream.jitter.depth() > 0
                // The smoothed level lags by a second: after a delay spike,
                // the late burst refills the buffer at once while the average
                // still looks short. Stretching then would overfill it.
                && frame * stream.jitter.depth() as u32 + out.queued() + frame / 2
                    < stream.drift.target()
                && stream.last_stretch.elapsed() >= STRETCH_INTERVAL
            {
                stream.codec.conceal(stream.frame_len, &mut pcm)?;
                stream.drift.add_level(frame);
                stream.stretched += 1;
                stream.last_stretch = Instant::now();
                short = is_short(&stream.drift);
                out.write(&pcm, &stream.drift)?;
                continue;
            }
            // Just switched to a mode that buffers more, and the jitter
            // buffer ran out (the larger device queue took it): hold the
            // timeline with a concealed frame. The same as a held underrun,
            // but it is the switch, not the network.
            if stream.playing
                && stream.jitter.depth() == 0
                && stream
                    .raised
                    .is_some_and(|t| t.elapsed() < STRETCH_AFTER_RAISE)
            {
                stream.codec.conceal(stream.frame_len, &mut pcm)?;
                stream.drift.add_level(frame);
                stream.stretched += 1;
                out.write(&pcm, &stream.drift)?;
                continue;
            }
            // Far over target: a delay spike (Wi-Fi power save, a stall)
            // was held through, then delivered in a burst, leaving hundreds
            // of ms more latency than needed. Drift correction would take
            // minutes to drain that at 2 ms/s; drop frames instead, one per
            // STRETCH_INTERVAL, the mirror of stretching. Decided on the
            // smoothed level so ordinary jitter never trims, and stopped on
            // the instantaneous one so the lag cannot make it overshoot.
            let target = stream.drift.target();
            if stream.playing
                && !short
                && stream
                    .last_underrun
                    .is_none_or(|t| t.elapsed() >= STRETCH_SETTLE)
                && stream.drift.level() > target + (target / 4).max(TRIM_MARGIN)
                && stream.jitter.depth() >= 2
                && frame * stream.jitter.depth() as u32 + out.queued() > target + frame
                && stream.last_trim.elapsed() >= STRETCH_INTERVAL
            {
                // Decoded, not skipped: the decoder state stays continuous.
                stream.next_frame(&mut pcm, on_event)?;
                pcm.clear();
                stream.drift.remove_level(frame);
                stream.trimmed += 1;
                stream.last_trim = Instant::now();
                continue;
            }
            let kind = stream.next_frame(&mut pcm, on_event)?;
            let starting = kind != Next::Buffering && !stream.playing;
            stream.playing = kind != Next::Buffering;
            if starting {
                // Playout (re)starts. Left alone, the buffered audio would
                // start up to a frame or more off the drift controller's
                // target (packets arrive at their own phase, or in a burst),
                // and the controller would play slow or fast for many seconds
                // to fix it. Nothing of this stream has been heard yet, so set
                // it now: silence in front of the first frame if short, the
                // stream's first samples dropped if over.
                //
                // The target is for the controller's *average* level, which
                // from here changes only by arrivals (+1 frame) and device
                // drains (−1 period). Playout starts right after a drain, so
                // drains will average half a period behind; arrivals average
                // ahead by how much of a frame interval has passed since the
                // last packet, minus half.
                let frame = frame_duration(&cfg, stream.frame_len).as_secs_f64();
                let phase = (stream.last_arrival.elapsed().as_secs_f64() / frame).min(1.0);
                let since_drain = last_drain.elapsed().as_secs_f64().min(device_period);
                let expected = frame * (stream.jitter.depth() as f64 + 0.5 + phase)
                    + out.queued().as_secs_f64()
                    + device_period / 2.0
                    - since_drain;
                let goal = (stream.buffer_target + queue_target).as_secs_f64();
                let samples =
                    |secs: f64| (secs * cfg.sample_rate as f64) as usize * cfg.channels as usize;
                if expected < goal {
                    fade(&mut pcm, cfg.channels, |t| t);
                    pcm.splice(0..0, std::iter::repeat_n(0.0, samples(goal - expected)));
                } else {
                    let mut surplus = samples(expected - goal);
                    while surplus >= pcm.len() && stream.jitter.depth() > 0 {
                        surplus -= pcm.len();
                        pcm.clear();
                        stream.next_frame(&mut pcm, on_event)?;
                    }
                    pcm.drain(..surplus.min(pcm.len()));
                    fade(&mut pcm, cfg.channels, |t| t);
                }
            }
            if kind == Next::Underrun {
                // Ran dry: the frame was concealed; stop the drift
                // controller from draining harder.
                stream.drift.on_underrun();
                stream.last_underrun = Some(Instant::now());
            }
            out.write(&pcm, &stream.drift)?;
        }

        queue_after_pull = out.queued();

        if last_report.elapsed() >= Duration::from_secs(1) {
            if let Some(sess) = &session {
                let s = stream.jitter.stats();
                let o = out.stats();
                let drift_ppm = if opts.drift { stream.drift.ppm() } else { 0.0 };
                let level_ms = level.saturating_sub(queue_target).as_millis() as u64;
                // The smoothed level: one reading swings by a frame.
                let device = out.device_latency();
                let playout = if stream.playing {
                    stream.drift.level() + device
                } else {
                    Duration::ZERO
                };
                on_event(Event::Status(Status {
                    received: s.received,
                    kbps: rx_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0,
                    played: s.played,
                    concealed: s.missing,
                    underruns: s.underruns,
                    stretched: stream.stretched,
                    trimmed: stream.trimmed,
                    rebuffers: s.rebuffers,
                    late: s.late,
                    duplicate: s.duplicate,
                    resets: s.resets,
                    depth: stream.jitter.depth(),
                    decode_errors: stream.decode_errors,
                    queued_ms: out.queued().as_millis() as u64,
                    device_underrun_ms: o.underrun * 1000 / cfg.sample_rate as u64,
                    peak: out.peak,
                    target_ms: stream.buffer_target.as_millis() as u64,
                    level_ms,
                    jitter_ms: stream.estimator.jitter().as_secs_f64() * 1e3,
                    spike_ms: stream.estimator.delay_peak().as_secs_f64() * 1e3,
                    drift_ppm,
                    rtt_ms: sess.rtt().as_secs_f64() * 1e3,
                    playout_ms: playout.as_millis() as u64,
                    device_ms: device.as_millis() as u64,
                    mode,
                }));
                sess.send_control(Control::Report(ReceiverReport {
                    highest_sequence: stream.highest_seq.unwrap_or(0),
                    received: s.received as u32,
                    // Frames that failed to decode were concealed, not played.
                    played: s.played.saturating_sub(stream.decode_errors) as u32,
                    concealed: (s.missing + stream.decode_errors) as u32,
                    jitter_us: (stream.estimator.jitter().as_secs_f64() * 1e6) as u32,
                    buffer_target_ms: stream.buffer_target.as_millis().min(u16::MAX as u128) as u16,
                    buffer_level_ms: level_ms.min(u16::MAX as u64) as u16,
                    drift_ppm: drift_ppm.round() as i32,
                    underruns: s.underruns as u32,
                    device_underrun_ms: (o.underrun * 1000 / cfg.sample_rate as u64) as u32,
                    max_gap_net_ms: ms_u16(sess.take_max_datagram_gap()),
                    max_gap_loop_ms: ms_u16(max_gap_loop),
                    max_loop_ms: ms_u16(max_loop),
                    playout_ms: ms_u16(playout),
                    device_ms: ms_u16(device),
                }));
            }
            out.peak = 0.0;
            rx_bytes = 0;
            max_gap_loop = Duration::ZERO;
            max_loop = Duration::ZERO;
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    // Close before the goodbye below, so the sender knows at once.
    if let Some(s) = &session {
        s.close();
    }
    // Leave the device on silence: cut mid-sound it clicks, and some keep
    // what was in their own buffer and play it when next opened.
    if stream.fade_out(&cfg, &mut pcm, on_event)? {
        // In one go, through the resampler like every frame before.
        pcm.resize(pcm.len() + samples_in(&cfg, CLOSING_SILENCE), 0.0);
        out.write(&pcm, &stream.drift)?;
        let since = Instant::now();
        while !out.queued().is_zero() && since.elapsed() < CLOSING_WAIT {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(())
}

/// Silence played before the output is closed: more than a device's own
/// buffer holds.
const CLOSING_SILENCE: Duration = Duration::from_millis(60);
/// Longest wait for the queue to play out when closing.
const CLOSING_WAIT: Duration = Duration::from_millis(300);

/// Interleaved samples in `d`.
fn samples_in(cfg: &StreamConfig, d: Duration) -> usize {
    (d.as_secs_f64() * cfg.sample_rate as f64) as usize * cfg.channels as usize
}

/// How a stream whose sender is gone ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Once what is buffered has been played.
    PlayOut,
    /// With the next frame.
    Now,
}

/// The device queue to keep: the mode's, or a device period plus
/// [`QUEUE_MARGIN`] if that is more. `period` is in seconds (0 until
/// measured), counted up to [`MAX_DEVICE_PERIOD`] (a long stall is not a
/// period).
fn queue_for(configured: Duration, period: f64) -> Duration {
    let period = Duration::from_secs_f64(period.clamp(0.0, MAX_DEVICE_PERIOD.as_secs_f64()));
    configured.max(period + QUEUE_MARGIN)
}

fn ms_u16(d: Duration) -> u16 {
    d.as_millis().min(u16::MAX as u128) as u16
}

/// What the device queue holds beyond one device period: the receive loop
/// tops it up every pass (~2 ms) and may be late by a few.
const QUEUE_MARGIN: Duration = Duration::from_millis(5);
/// Longest device period believed (PipeWire's largest default quantum is
/// 8192 frames, 170 ms at 48 kHz; desktops use 1024 or less).
const MAX_DEVICE_PERIOD: Duration = Duration::from_millis(100);
/// The same refusal from the same address within this long is not reported again.
const REFUSAL_QUIET: Duration = Duration::from_secs(30);
/// How far the smoothed level must exceed its target (or a quarter of the
/// target, if more) before frames are trimmed.
const TRIM_MARGIN: Duration = Duration::from_millis(30);
/// Shortest gap between two frames inserted to stretch the buffer.
const STRETCH_INTERVAL: Duration = Duration::from_millis(50);
/// No packet for this long is a hole in the arrivals, not jitter (normal
/// gaps on Wi-Fi stay under ~70 ms; a dozing phone's are ~210 ms).
const HOLE: Duration = Duration::from_millis(80);
/// Drift control resumes this long after a hole, once the late burst landed.
const HOLE_SETTLE: Duration = Duration::from_millis(300);
/// Where a stream starts before jitter has been measured.
const INITIAL_TARGET: Duration = Duration::from_millis(40);
/// A switch to a mode that buffers more is reached by stretching for this
/// long (30 frames of 10 ms take 1.5 s at one per STRETCH_INTERVAL).
const STRETCH_AFTER_RAISE: Duration = Duration::from_secs(3);
/// Stretching otherwise only follows an underrun: a target that rose with no audio
/// running out is left to drift correction, which is inaudible.
const STRETCH_AFTER_UNDERRUN: Duration = Duration::from_secs(2);
/// Nor right after one: in a delay spike, holding the timeline already adds
/// the spike's length, and the late packets then arrive in a burst. Stretching
/// before the burst lands would overfill the buffer.
const STRETCH_SETTLE: Duration = Duration::from_millis(250);

/// Receiver state that belongs to one sender's stream; rebuilt when a new
/// sender connects.
struct Stream {
    jitter: JitterBuffer,
    estimator: JitterEstimator,
    drift: DriftController,
    /// Replaced by whatever codec the packet headers announce.
    codec: Box<dyn AudioCodec>,
    /// Interleaved samples per frame; follows the sender.
    frame_len: usize,
    buffer_target: Duration,
    decode_errors: u64,
    highest_seq: Option<u32>,
    playing: bool,
    started: Instant,
    last_arrival: Instant,
    /// Drift control is paused until then (see `HOLE`).
    drift_resumes: Instant,
    /// Concealed frames inserted to raise the buffer to a higher target.
    stretched: u64,
    last_stretch: Instant,
    trimmed: u64,
    last_trim: Instant,
    last_underrun: Option<Instant>,
    /// When a mode change raised the target (stretching may follow).
    raised: Option<Instant>,
    /// The sender is gone: how to finish.
    ending: Option<Ending>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Not playing yet (or again): silence.
    Buffering,
    Audio,
    /// Lost or undecodable: concealed by the codec.
    Concealed,
    /// The buffer ran dry: concealed.
    Underrun,
}

impl Stream {
    fn new(cfg: &StreamConfig, buffer_target: Duration, queue_target: Duration) -> Result<Self> {
        let frame_len = cfg.samples_per_channel() * cfg.channels as usize;
        Ok(Self {
            jitter: JitterBuffer::new(target_frames(cfg, frame_len, buffer_target)),
            estimator: JitterEstimator::new(cfg.sample_rate),
            // The controller holds the *total* buffered audio (jitter buffer +
            // device queue): it changes smoothly, while each part jumps by
            // whole frames.
            drift: DriftController::new(buffer_target + queue_target, 2000),
            codec: new_codec(Codec::PcmS16, cfg, Default::default())?,
            frame_len,
            buffer_target,
            decode_errors: 0,
            highest_seq: None,
            playing: false,
            started: Instant::now(),
            last_arrival: Instant::now(),
            drift_resumes: Instant::now(),
            stretched: 0,
            last_stretch: Instant::now(),
            trimmed: 0,
            last_trim: Instant::now(),
            last_underrun: None,
            raised: None,
            ending: None,
        })
    }

    /// The next frame, faded to silence, into `pcm`: the last one of this
    /// stream. Returns false, with `pcm` empty, if nothing was playing.
    fn fade_out(
        &mut self,
        cfg: &StreamConfig,
        pcm: &mut Vec<f32>,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<bool> {
        pcm.clear();
        if !self.playing {
            return Ok(false);
        }
        self.next_frame(pcm, on_event)?;
        self.playing = false;
        fade(pcm, cfg.channels, |t| 1.0 - t);
        Ok(true)
    }

    /// Takes in one audio datagram.
    fn on_packet(&mut self, cfg: &StreamConfig, packet: &[u8], on_event: &mut dyn FnMut(Event)) {
        let (h, payload) = match AudioHeader::decode_packet(packet) {
            Ok(p) => p,
            Err(e) => {
                on_event(Event::Warning(format!("bad packet: {e}")));
                return;
            }
        };
        // decode_packet already validated the codec id.
        let Ok(kind) = h.codec() else { return };
        self.estimator
            .on_packet(self.started.elapsed(), h.timestamp);
        self.last_arrival = Instant::now();
        if kind != self.codec.kind() {
            match new_codec(kind, cfg, Default::default()) {
                Ok(c) => {
                    on_event(Event::CodecChanged(kind));
                    self.codec = c;
                    // Frames of the old codec cannot be decoded any more.
                    if self.jitter.stats().received > 0 {
                        self.jitter.reset();
                    }
                }
                Err(e) => {
                    on_event(Event::Warning(format!("dropping packet: {e}")));
                    return;
                }
            }
        }
        // Follow the sender's frame duration (Opus 10 ms, PCM 5 ms, raw 3 ms
        // by default, or --frame-ms).
        if let Ok(n) = self.codec.packet_samples(payload) {
            if n != self.frame_len {
                self.frame_len = n;
                self.jitter
                    .set_target(target_frames(cfg, n, self.buffer_target));
                on_event(Event::FrameSize {
                    ms: frame_duration(cfg, n).as_secs_f64() * 1000.0,
                    buffer_frames: self.jitter.target(),
                });
            }
        }
        if h.is_marker() && self.jitter.depth() > 0 {
            self.jitter.reset();
        }
        if self.highest_seq.is_none_or(|s| seq_diff(h.sequence, s) > 0) {
            self.highest_seq = Some(h.sequence);
        }
        self.jitter.push(h.sequence, payload.to_vec());
    }

    /// Produces the next frame of playout into `pcm`.
    fn next_frame(&mut self, pcm: &mut Vec<f32>, on_event: &mut dyn FnMut(Event)) -> Result<Next> {
        let frame_len = self.frame_len;
        Ok(match self.jitter.pop() {
            Playout::Buffering => {
                pcm.resize(pcm.len() + frame_len, 0.0);
                Next::Buffering
            }
            Playout::Frame { payload, .. } => {
                let start = pcm.len();
                match self.codec.decode(&payload, pcm) {
                    Ok(()) => Next::Audio,
                    Err(e) => {
                        // A corrupt packet is treated like a lost one.
                        self.decode_errors += 1;
                        if self.decode_errors <= 5 {
                            on_event(Event::Warning(e.to_string()));
                        }
                        pcm.truncate(start);
                        self.codec.conceal(frame_len, pcm)?;
                        Next::Concealed
                    }
                }
            }
            Playout::Missing { .. } => {
                self.codec.conceal(frame_len, pcm)?;
                Next::Concealed
            }
            Playout::Underrun { .. } => {
                self.codec.conceal(frame_len, pcm)?;
                Next::Underrun
            }
        })
    }
}

/// Scales `pcm` by `gain`, given how far into it each sample is (up to 1):
/// sound that starts or stops at once, mid-wave, clicks.
fn fade(pcm: &mut [f32], channels: u16, gain: impl Fn(f32) -> f32) {
    let ch = channels as usize;
    let frames = pcm.len() / ch;
    for (i, s) in pcm.chunks_mut(ch).enumerate() {
        let g = gain((i + 1) as f32 / frames as f32);
        s.iter_mut().for_each(|x| *x *= g);
    }
}

/// Frames needed to cover `target`, rounded up.
fn target_frames(cfg: &StreamConfig, frame_len: usize, target: Duration) -> usize {
    let per_channel = (frame_len / cfg.channels as usize).max(1);
    ((target.as_secs_f64() * cfg.sample_rate as f64).ceil() as usize).div_ceil(per_channel)
}

fn frame_duration(cfg: &StreamConfig, frame_len: usize) -> Duration {
    Duration::from_secs_f64((frame_len / cfg.channels as usize) as f64 / cfg.sample_rate as f64)
}

/// The output, behind drift correction and the volume.
struct Output<'a> {
    stream: &'a mut PlaybackStream,
    channels: u16,
    /// `None`: no drift correction.
    resampler: Option<Resampler>,
    resampled: Vec<f32>,
    /// Gain at the end of the last frame, and the one to reach over the next.
    gain: f32,
    goal: f32,
    /// The receiver applies the volume itself.
    own_volume: bool,
    /// Peak of what was received (before the volume) since it was last reset.
    peak: f32,
}

impl std::ops::Deref for Output<'_> {
    type Target = PlaybackStream;
    fn deref(&self) -> &PlaybackStream {
        self.stream
    }
}

impl<'a> Output<'a> {
    fn new(stream: &'a mut PlaybackStream, channels: u16, drift: bool, volume: Option<u8>) -> Self {
        let gain = volume.map_or(1.0, volume_gain);
        Self {
            stream,
            channels,
            resampler: drift.then(|| Resampler::new(channels)),
            resampled: Vec::new(),
            gain,
            goal: gain,
            own_volume: volume.is_some(),
            peak: 0.0,
        }
    }

    fn set_volume(&mut self, percent: Option<u8>) {
        if let (true, Some(v)) = (self.own_volume, percent) {
            self.goal = volume_gain(v);
        }
    }

    /// Writes one decoded frame. At full volume without drift correction,
    /// its samples are not touched.
    fn write(&mut self, pcm: &[f32], drift: &DriftController) -> Result<()> {
        self.peak = pcm.iter().fold(self.peak, |p, s| p.max(s.abs()));
        self.resampled.clear();
        match &mut self.resampler {
            Some(r) => r.process(pcm, drift.ratio(), &mut self.resampled),
            None => self.resampled.extend_from_slice(pcm),
        }
        if self.gain != 1.0 || self.goal != 1.0 {
            // Over the length of the frame: a jump would click.
            let (from, to) = (self.gain, self.goal);
            fade(&mut self.resampled, self.channels, |t| {
                from + (to - from) * t
            });
            self.gain = to;
        }
        self.stream.write(&self.resampled)?;
        Ok(())
    }
}

/// Loudness is heard on a curve: 50 % should sound like about half. Cubic,
/// like the volume sliders of PulseAudio and PipeWire.
fn volume_gain(percent: u8) -> f32 {
    (percent.min(100) as f32 / 100.0).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curve() {
        assert_eq!(volume_gain(0), 0.0);
        assert_eq!(volume_gain(50), 0.125);
        assert_eq!(volume_gain(100), 1.0);
        assert_eq!(volume_gain(255), 1.0);
    }

    #[test]
    fn device_queue_covers_a_period() {
        let ms = Duration::from_millis;
        // Unmeasured, or a 10 ms device: the configured queue.
        assert_eq!(queue_for(ms(20), 0.0), ms(20));
        assert_eq!(queue_for(ms(20), 0.010), ms(20));
        // A PipeWire quantum of 1024 frames (21.3 ms) at 48 kHz.
        let q = queue_for(ms(20), 1024.0 / 48_000.0);
        assert!(q > ms(26) && q < ms(27), "{q:?}");
        // A stall is not a period.
        assert_eq!(queue_for(ms(20), 2.0), ms(105));
    }
}
