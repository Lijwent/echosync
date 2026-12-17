//! `echosync` command-line tool.
//!
//! `send` streams the system audio output (WASAPI loopback on Windows,
//! PipeWire monitor on Linux), a test tone or a WAV file; `receive` plays it on the
//! default output (WASAPI / PipeWire). They talk over QUIC: audio in
//! datagrams, control on a stream, encrypted and authenticated with pinned
//! certificates after PIN pairing (M3). Receivers are found with mDNS.
//!
//!   echosync receive [--bind 0.0.0.0:47000] [--name NAME] [--pair] [--no-mdns]
//!                    [--allow-any-address] [--buffer-ms auto|N] [--queue-ms 20]
//!                    [--min-buffer-ms 20] [--max-buffer-ms 200] [--no-drift]
//!                    [--output system|none|wav:FILE] [--device NAME] [--seconds N]
//!   echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME]
//!                 [--source system|tone|file:WAV] [--device NAME]
//!                 [--codec opus|pcm|raw | --raw] [--frame-ms N]
//!                 [--bitrate 192] [--expected-loss 0] [--min-bitrate 64] [--no-adapt]
//!                 [--seconds N] [--freq 440] [--loss 0.0]
//!   echosync discover [--seconds 3]
//!   echosync devices [--forget NAME|ID] [--full]
//!   echosync capture <out.wav> [--seconds 5] [--device NAME]
//!   echosync compare <ref.wav> <out.wav> [--max-glitches N]
//!   echosync compare --tone 440 <out.wav> [--max-glitches N]
//!   echosync testsignal <out.wav> [--seconds 10]
//!
//! `compare` checks what a receiver played (`--output wav:FILE`) against
//! what was sent: latency, drift, glitches with timestamps, quality, and
//! bit-exactness for raw streams.

mod compare;
mod remote;

use echosync_audio::{
    open_null_playback, open_system_capture, open_system_playback, open_tapped_null_playback,
    CaptureConfig, CapturedStream, PlaybackConfig, PlaybackStream,
};
use echosync_core::{
    new_codec, AudioCodec, AudioSink, AudioSource, DriftController, EncoderSettings, JitterBuffer,
    JitterEstimator, Playout, RateAdapter, Resampler, SineSource,
};
use echosync_net::{
    advertise, is_local_address, listen, normalize_pin, DatagramError, ListenOptions,
    ListenerEvent, NetError, Session, DEFAULT_PORT,
};
use echosync_proto::{seq_diff, AudioHeader, Codec, Control, ReceiverReport, StreamConfig};
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("send") => send(&args[1..]),
        Some("receive") => receive(&args[1..]),
        Some("discover") => remote::discover(&args[1..]),
        Some("devices") => remote::devices(&args[1..]),
        Some("capture") => capture(&args[1..]),
        Some("compare") => compare::run(&args[1..]),
        Some("testsignal") => compare::testsignal(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  echosync receive [--bind ADDR] [--name NAME] [--pair] [--no-mdns] \
                 [--allow-any-address] [--buffer-ms auto|N] [--min-buffer-ms N] \
                 [--max-buffer-ms N] [--no-drift] [--queue-ms N] \
                 [--output system|none|wav:FILE] [--device NAME] [--seconds N]\n  \
                 echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME] \
                 [--source system|tone|file:WAV] [--device NAME] \
                 [--codec opus|pcm|raw | --raw] [--frame-ms N] [--bitrate KBPS] \
                 [--expected-loss PCT] [--min-bitrate KBPS] [--no-adapt] \
                 [--seconds N] [--freq HZ] [--loss P]\n  \
                 echosync discover [--seconds N]\n  \
                 echosync devices [--forget NAME|ID] [--full]\n  \
                 echosync capture OUT.wav [--seconds N] [--device NAME]\n  \
                 echosync compare REF.wav OUT.wav [--max-glitches N] [--verbose]\n  \
                 echosync compare --tone HZ OUT.wav [--max-glitches N]\n  \
                 echosync testsignal OUT.wav [--seconds N]"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + 'static,
{
    match args.iter().position(|a| a == name) {
        Some(i) => {
            let v = args
                .get(i + 1)
                .ok_or_else(|| format!("{name} needs a value"))?;
            Ok(v.parse()?)
        }
        None => Ok(default),
    }
}

/// Paces a loop at a fixed period without accumulating drift.
struct Ticker {
    next: Instant,
    period: Duration,
}

impl Ticker {
    fn new(period: Duration) -> Self {
        Self {
            next: Instant::now(),
            period,
        }
    }
    fn wait(&mut self) {
        self.next += self.period;
        if let Some(d) = self.next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
}

fn capture_config(args: &[String]) -> Result<CaptureConfig> {
    let cfg = StreamConfig::default();
    let device: String = opt(args, "--device", String::new())?;
    Ok(CaptureConfig {
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        device: (!device.is_empty()).then_some(device),
        ..CaptureConfig::default()
    })
}

/// Largest frame duration (whole ms) whose datagram fits `max` bytes.
fn max_frame_ms(cfg: &StreamConfig, bytes_per_sample: usize, max: usize) -> u16 {
    let per_ms = cfg.sample_rate as usize / 1000 * cfg.channels as usize * bytes_per_sample;
    (max.saturating_sub(echosync_proto::AUDIO_HEADER_LEN) / per_ms) as u16
}

/// A WAV file played once, then silence. Paced by the sender's timer, like
/// the tone, so runs are repeatable.
struct FileSource {
    samples: Vec<f32>,
    pos: usize,
    sample_rate: u32,
    channels: u16,
}

impl FileSource {
    fn open(path: &str, sample_rate: u32, channels: u16) -> Result<Self> {
        let w = echosync_core::wav::read(path)?;
        if w.sample_rate != sample_rate {
            return Err(format!(
                "{path} is {} Hz; the stream is {sample_rate} Hz (resample it first)",
                w.sample_rate
            )
            .into());
        }
        let samples = match (w.channels, channels) {
            (a, b) if a == b => w.samples,
            (1, n) => w
                .samples
                .iter()
                .flat_map(|&s| std::iter::repeat_n(s, n as usize))
                .collect(),
            (a, b) => return Err(format!("{path} has {a} channels; the stream has {b}").into()),
        };
        Ok(Self {
            samples,
            pos: 0,
            sample_rate,
            channels,
        })
    }

    fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    fn duration_s(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }
}

impl AudioSource for FileSource {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn read(&mut self, out: &mut [f32]) -> std::io::Result<()> {
        let n = out.len().min(self.samples.len().saturating_sub(self.pos));
        out[..n].copy_from_slice(&self.samples[self.pos..self.pos + n]);
        out[n..].fill(0.0);
        self.pos += n;
        Ok(())
    }
}

fn send(args: &[String]) -> Result<()> {
    let target_arg = args.first().filter(|a| !a.starts_with("--")).cloned();
    let pin = match opt(args, "--pin", String::new())?.as_str() {
        "" => None,
        p => Some(normalize_pin(p).ok_or("--pin needs 6 digits")?),
    };
    let source_kind: String = opt(args, "--source", "system".to_string())?;
    // 0 = until Ctrl-C.
    let seconds: f32 = opt(args, "--seconds", 0.0)?;
    let freq: f32 = opt(args, "--freq", 440.0)?;
    // Simulated loss, to see the receiver's concealment at work.
    let loss: f32 = opt(args, "--loss", 0.0)?;
    let codec_name: String = if flag(args, "--raw") {
        "raw".to_string()
    } else {
        opt(args, "--codec", "opus".to_string())?
    };
    let settings = EncoderSettings {
        bitrate: opt::<u32>(args, "--bitrate", 192)? * 1000,
        expected_loss_pct: opt(args, "--expected-loss", 0)?,
    };
    let min_bitrate = opt::<u32>(args, "--min-bitrate", 64)? * 1000;
    // Uncompressed frames use short durations so each one fits in a single
    // QUIC datagram (QUIC never fragments: larger ones cannot be sent).
    let (codec_kind, default_frame_ms, sample_bytes) = match codec_name.as_str() {
        "opus" => (Codec::Opus, 10, 0),
        "pcm" => (Codec::PcmS16, 5, 2), // 960 B per frame
        "raw" => (Codec::PcmF32, 3, 4), // 1152 B per frame
        other => return Err(format!("unknown --codec {other:?} (opus|pcm|raw)").into()),
    };
    let cfg = StreamConfig {
        codec: codec_kind,
        frame_ms: opt(args, "--frame-ms", default_frame_ms)?,
        ..StreamConfig::default()
    };
    if cfg.frame_ms == 0 {
        return Err("--frame-ms must be at least 1".into());
    }
    let file_source = match source_kind.strip_prefix("file:") {
        Some(path) => Some(FileSource::open(path, cfg.sample_rate, cfg.channels)?),
        None if matches!(source_kind.as_str(), "system" | "tone") => None,
        None => {
            return Err(format!("unknown --source {source_kind:?} (system|tone|file:WAV)").into())
        }
    };
    let file_frames = file_source.as_ref().map(|f| f.frames());
    let adapt = codec_kind == Codec::Opus && !flag(args, "--no-adapt");
    // Lets about 50 ms of audio wait when the link is congested; older
    // frames are dropped at the sender rather than arriving too late.
    let stream_bitrate = match codec_kind {
        Codec::Opus => settings.bitrate,
        _ => cfg.sample_rate * cfg.channels as u32 * sample_bytes as u32 * 8,
    };
    let send_buffer =
        echosync_net::audio_send_buffer(stream_bitrate, Duration::from_millis(cfg.frame_ms as u64));
    let name = remote::device_name(args)?;
    let (identity, mut trust) = remote::load_identity()?;
    let mut target = remote::resolve_target(target_arg.as_deref(), &trust)?;
    println!("connecting to {target}...");
    let mut session = remote::connect_to(&identity, &mut trust, &target, &name, pin, send_buffer)?;
    // Paired now: reconnects must not try to pair again with the same PIN.
    target.pin = None;

    // A real capture is paced by the sound card; the test tone by a timer.
    let mut capture: Option<CapturedStream> = None;
    let mut synthetic: Box<dyn AudioSource> = match file_source {
        Some(f) => {
            println!(
                "sending {} ({:.1} s)",
                source_kind.trim_start_matches("file:"),
                f.duration_s()
            );
            Box::new(f)
        }
        None => Box::new(SineSource::new(cfg.sample_rate, cfg.channels, freq)),
    };
    match source_kind.as_str() {
        "system" => {
            capture = Some(open_system_capture(capture_config(args)?)?);
            println!("capturing system audio output");
        }
        "tone" => println!("sending a {freq} Hz test tone"),
        _ => {}
    }

    let frame_len = cfg.samples_per_channel() * cfg.channels as usize;
    let mut pcm = vec![0.0f32; frame_len];
    let mut payload = Vec::new();
    // A file plays once, plus 0.2 s of silence so the receiver plays its
    // end out before the stream stops; --seconds overrides.
    let frames = match (&file_frames, seconds) {
        (Some(n), s) if s <= 0.0 => {
            (*n as u64 + cfg.sample_rate as u64 / 5).div_ceil(cfg.samples_per_channel() as u64)
        }
        _ => (seconds * 1000.0 / cfg.frame_ms as f32) as u64,
    };
    let mut rng = 0x2545_F491_4F6C_DD1Du64; // xorshift; no dependency needed
    let mut dropped = 0u32;
    let mut too_large = 0u32;
    let mut total: u64 = 0;
    // Test aid: run the tone's clock fast (+) or slow (−) to exercise the
    // receiver's drift correction. Real captures follow the sound card.
    let skew_ppm: f64 = opt(args, "--clock-skew-ppm", 0.0)?;
    let mut ticker = Ticker::new(Duration::from_secs_f64(
        cfg.frame_ms as f64 / 1000.0 / (1.0 + skew_ppm * 1e-6),
    ));

    loop {
        let peer = session.peer().clone();
        println!(
            "{} {} ({}, {}), rtt {:.1} ms",
            if peer.newly_paired {
                "paired with"
            } else {
                "connected to"
            },
            peer.name,
            peer.addr,
            peer.fingerprint.short(),
            session.rtt().as_secs_f64() * 1e3
        );
        if sample_bytes > 0 {
            let bytes = echosync_proto::AUDIO_HEADER_LEN + frame_len * sample_bytes;
            let max = session.max_datagram_size().unwrap_or(0);
            if bytes > max {
                return Err(format!(
                    "{bytes}-byte frames do not fit in one {max}-byte datagram; \
                     use --frame-ms {} or less",
                    max_frame_ms(&cfg, sample_bytes, max)
                )
                .into());
            }
        }
        // Each session is a new stream: fresh encoder, sequence and adaptation.
        let mut codec = new_codec(codec_kind, &cfg, settings)?;
        let mut adapter = RateAdapter::new(settings, min_bitrate);
        let mut report: Option<ReceiverReport> = None;
        session.send_control(Control::StreamConfig {
            config: cfg,
            bitrate: if codec_kind == Codec::Opus {
                settings.bitrate
            } else {
                0
            },
        });
        println!(
            "streaming: {:?}, {} ms frames{}",
            codec.kind(),
            cfg.frame_ms,
            if codec_kind == Codec::Opus {
                format!(", {} kbps target", settings.bitrate / 1000)
            } else {
                String::new()
            }
        );
        let mut sent_bytes = 0usize;
        let mut last_report = Instant::now();
        let mut seq: u32 = 0;
        let mut lost: Option<String> = None;
        while frames == 0 || total < frames {
            match capture.as_mut() {
                Some(c) => c.read(&mut pcm)?,
                None => {
                    ticker.wait();
                    synthetic.read(&mut pcm)?;
                }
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
            if (rng % 10_000) as f32 / 10_000.0 < loss {
                dropped += 1;
            } else {
                let packet = header.encode_packet(&payload);
                match session.send_audio(&packet) {
                    Ok(()) => sent_bytes += packet.len(),
                    // The path MTU shrank (black-hole fallback): the frame is lost.
                    Err(DatagramError::TooLarge(max)) => {
                        too_large += 1;
                        if too_large == 1 {
                            eprintln!(
                                "warning: {}-byte frame exceeds the {max}-byte datagram limit",
                                packet.len()
                            );
                        }
                    }
                    Err(DatagramError::Closed) => {}
                }
            }
            // Receiver reports (about once a second).
            while let Some(msg) = session.try_recv_control() {
                let Control::Report(r) = msg else { continue };
                report = Some(r);
                if !adapt {
                    continue;
                }
                if let Some(new) = adapter.on_report(r) {
                    codec.configure(new)?;
                    println!(
                        "adapt: loss {:.1}% -> bitrate {} kbps, expected loss {}%",
                        adapter.loss_pct(),
                        new.bitrate / 1000,
                        new.expected_loss_pct
                    );
                }
            }
            seq = seq.wrapping_add(1);
            total += 1;
            if let Some(why) = session.closed() {
                lost = Some(why);
                break;
            }

            if last_report.elapsed() >= Duration::from_secs(1) {
                let kbps = sent_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0;
                sent_bytes = 0;
                let capture_info = match &capture {
                    Some(c) => {
                        let s = c.stats();
                        let total = (s.captured + s.silence_filled).max(1) as f32;
                        format!(
                            " | capture: captured={:.0}% silence-filled={:.0}% buffered={}ms dropped={} overrun={}",
                            100.0 * s.captured as f32 / total,
                            100.0 * s.silence_filled as f32 / total,
                            c.buffered().as_millis(),
                            s.dropped_for_latency,
                            s.overrun
                        )
                    }
                    None => String::new(),
                };
                let receiver_info = match &report {
                    Some(r) => format!(
                        " | receiver: concealed={} jitter={:.1}ms buffer={}/{}ms drift={:+}ppm{}",
                        r.concealed,
                        r.jitter_us as f64 / 1000.0,
                        r.buffer_level_ms,
                        r.buffer_target_ms,
                        r.drift_ppm,
                        if adapt {
                            format!(" loss={:.1}%", adapter.loss_pct())
                        } else {
                            String::new()
                        }
                    ),
                    None => " | receiver: no report yet".to_string(),
                };
                // Congestion state: shows whether QUIC ever throttles the
                // stream (unsent = queued but not sent yet, or dropped as stale).
                let link = session.link_stats();
                println!(
                    "sent={seq} rate={kbps:.0}kbps rtt={:.1}ms | link: cwnd={}KB lost={} \
                     congestion={} unsent={}{capture_info}{receiver_info}",
                    link.rtt.as_secs_f64() * 1e3,
                    link.cwnd / 1024,
                    link.lost_packets,
                    link.congestion_events,
                    link.datagrams_queued.saturating_sub(link.datagrams_sent),
                );
                last_report = Instant::now();
            }
        }
        let Some(why) = lost else {
            session.send_control(Control::Stop);
            break;
        };

        // The receiver went away (restarted, network change): keep trying.
        println!("connection lost: {why}");
        drop(session);
        session = loop {
            std::thread::sleep(Duration::from_secs(1));
            // Keep the capture from piling up stale audio while waiting.
            if let Some(c) = capture.as_mut() {
                while c.buffered() >= Duration::from_millis(cfg.frame_ms as u64) {
                    c.read(&mut pcm)?;
                }
            }
            // A discovered receiver may come back at another address.
            if !target_arg.as_deref().is_some_and(|a| a.contains(':')) {
                if let Ok(t) = remote::resolve_target(target_arg.as_deref(), &trust) {
                    target = remote::Target { pin: None, ..t };
                }
            }
            println!("reconnecting to {target}...");
            match remote::connect_to(&identity, &mut trust, &target, &name, None, send_buffer) {
                Ok(s) => {
                    // Restart the tone clock, or it would burst out every frame
                    // it "missed" while disconnected.
                    ticker = Ticker::new(ticker.period);
                    break s;
                }
                Err(e) => {
                    if let Some(NetError::Rejected(_)) = e.downcast_ref::<NetError>() {
                        return Err(e);
                    }
                    println!("  {e}");
                }
            }
        };
    }
    println!("done: {total} frames, {dropped} dropped on purpose, {too_large} too large");
    Ok(())
}

/// Records the system output to a WAV file: checks capture without a network.
fn capture(args: &[String]) -> Result<()> {
    let path = args.first().ok_or("capture needs an output .wav path")?;
    let seconds: f32 = opt(args, "--seconds", 5.0)?;
    let config = capture_config(args)?;
    let mut stream = open_system_capture(config.clone())?;

    let frame_len = (config.sample_rate / 100) as usize * config.channels as usize;
    let total_frames = (seconds * 100.0) as usize;
    let mut all = Vec::with_capacity(total_frames * frame_len);
    let mut buf = vec![0.0f32; frame_len];
    println!("recording {seconds}s of system audio to {path}");
    for _ in 0..total_frames {
        stream.read(&mut buf)?;
        all.extend_from_slice(&buf);
    }
    let peak = all.iter().fold(0.0f32, |p, s| p.max(s.abs()));
    let s = stream.stats();
    drop(stream);
    echosync_core::wav::write_f32(path, config.sample_rate, config.channels, &all)?;
    println!(
        "wrote {path}: peak={peak:.3} captured={} silence-filled={} dropped={} overrun={} (samples per channel)",
        s.captured, s.silence_filled, s.dropped_for_latency, s.overrun
    );
    Ok(())
}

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
    /// Concealed frames inserted to raise the buffer to a higher target.
    stretched: u64,
    last_stretch: Instant,
    last_underrun: Option<Instant>,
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
            stretched: 0,
            last_stretch: Instant::now(),
            last_underrun: None,
        })
    }

    /// Takes in one audio datagram.
    fn on_packet(&mut self, cfg: &StreamConfig, packet: &[u8]) {
        let (h, payload) = match AudioHeader::decode_packet(packet) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("bad packet: {e}");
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
                    println!("stream codec: {kind:?}");
                    self.codec = c;
                    // Frames of the old codec cannot be decoded any more.
                    if self.jitter.stats().received > 0 {
                        self.jitter.reset();
                    }
                }
                Err(e) => {
                    eprintln!("dropping packet: {e}");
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
                println!(
                    "frame size: {:.1} ms, jitter buffer {} frames",
                    frame_duration(cfg, n).as_secs_f64() * 1000.0,
                    self.jitter.target()
                );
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
}

/// Frames needed to cover `target`, rounded up.
fn target_frames(cfg: &StreamConfig, frame_len: usize, target: Duration) -> usize {
    let per_channel = (frame_len / cfg.channels as usize).max(1);
    ((target.as_secs_f64() * cfg.sample_rate as f64).ceil() as usize).div_ceil(per_channel)
}

fn frame_duration(cfg: &StreamConfig, frame_len: usize) -> Duration {
    Duration::from_secs_f64((frame_len / cfg.channels as usize) as f64 / cfg.sample_rate as f64)
}

fn receive(args: &[String]) -> Result<()> {
    let bind: std::net::SocketAddr =
        opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?.parse()?;
    // Jitter buffer: "auto" follows measured network jitter within
    // [min, max]; a number fixes it.
    let buffer_opt: String = opt(args, "--buffer-ms", "auto".to_string())?;
    let fixed_buffer = match buffer_opt.as_str() {
        "auto" => None,
        n => Some(Duration::from_millis(n.parse()?)),
    };
    let min_buffer = Duration::from_millis(opt(args, "--min-buffer-ms", 20)?);
    let max_buffer = Duration::from_millis(opt(args, "--max-buffer-ms", 200)?);
    // Drift correction resamples slightly; --no-drift keeps raw streams bit-exact
    // at the cost of an eventual buffer reset when the clocks drift apart.
    let drift_enabled = !flag(args, "--no-drift");
    let output: String = opt(args, "--output", "system".to_string())?;
    let device: String = opt(args, "--device", String::new())?;
    // Audio kept queued in front of the device: absorbs scheduling hiccups of
    // this loop. Adds directly to latency.
    let queue_ms: u64 = opt(args, "--queue-ms", 20)?;
    // 0 = until Ctrl-C.
    let seconds: f32 = opt(args, "--seconds", 0.0)?;
    let allow_any_address = flag(args, "--allow-any-address");
    if !allow_any_address && !bind.ip().is_unspecified() && !is_local_address(bind.ip()) {
        println!("warning: {bind} is not a local-network address; senders will be refused");
    }

    let cfg = StreamConfig::default();
    let playback_config = PlaybackConfig {
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        device: (!device.is_empty()).then_some(device),
        ..PlaybackConfig::default()
    };
    // wav:FILE plays nowhere, at real-time pace, and records exactly what a
    // device would have played (written on exit): for checking the output.
    let recording = std::sync::Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
    let wav_path = output.strip_prefix("wav:").map(str::to_string);
    let mut out: PlaybackStream = match output.as_str() {
        "system" => open_system_playback(playback_config)?,
        "none" => open_null_playback(playback_config)?,
        _ if wav_path.is_some() => {
            let rec = recording.clone();
            open_tapped_null_playback(playback_config, move |period| {
                rec.lock().unwrap().extend_from_slice(period)
            })?
        }
        other => return Err(format!("unknown --output {other:?} (system|none|wav:FILE)").into()),
    };
    let queue_target = Duration::from_millis(queue_ms);

    let name = remote::device_name(args)?;
    let (identity, trust) = remote::load_identity()?;
    let listener = listen(
        &identity,
        trust,
        ListenOptions {
            bind,
            name: name.clone(),
            allow_any_address,
        },
    )?;
    let port = listener.local_addr().port();
    let _advert = if flag(args, "--no-mdns") {
        None
    } else {
        match advertise(&name, &identity.fingerprint, port) {
            Ok(a) => Some(a),
            Err(e) => {
                println!(
                    "warning: not discoverable on the network ({e}); senders need this address"
                );
                None
            }
        }
    };
    println!(
        "receiver {name:?} ({}) listening on {}, playing to {output} output \
         (jitter buffer {buffer_opt} ms, device queue {queue_ms} ms, drift correction {}); \
         Ctrl-C to stop",
        identity.fingerprint.short(),
        listener.local_addr(),
        if drift_enabled { "on" } else { "off" }
    );
    if flag(args, "--pair") || !listener.has_paired_senders() {
        let pin = listener.open_pairing();
        remote::show_pairing(&pin, &identity.fingerprint, port);
    }

    let initial_target = fixed_buffer.unwrap_or(Duration::from_millis(40));
    let mut stream = Stream::new(&cfg, initial_target, queue_target)?;
    let mut session: Option<Session> = None;
    let mut resampler = Resampler::new(cfg.channels);
    let mut resampled = Vec::with_capacity(stream.frame_len * 2);
    let mut last_tick = Instant::now();
    // How the device takes audio from its queue: in chunks of about
    // `device_period` (seconds), the last one at `last_drain`. Measured from
    // the drops of the queue between iterations.
    let mut device_period = 0.0f64;
    let mut last_drain = Instant::now();
    let mut queue_after_pull = Duration::ZERO;
    let mut rx_bytes = 0usize;
    let mut pcm = Vec::with_capacity(stream.frame_len);
    let mut peak = 0.0f32;

    let started = Instant::now();
    let mut last_report = Instant::now();
    while seconds <= 0.0 || started.elapsed().as_secs_f32() < seconds {
        while let Some(event) = listener.try_event() {
            match event {
                ListenerEvent::Connected(s) => {
                    let p = s.peer();
                    println!(
                        "streaming from {} ({}, {})",
                        p.name,
                        p.addr,
                        p.fingerprint.short()
                    );
                    if let Some(old) = session.replace(s) {
                        println!("  (replaces {})", old.peer().name);
                    }
                    // A new sender is a new stream: new clock, new timeline.
                    stream = Stream::new(&cfg, stream.buffer_target, queue_target)?;
                }
                ListenerEvent::Paired { name, fingerprint } => {
                    println!(
                        "paired with {name} ({}); pairing closed",
                        fingerprint.short()
                    )
                }
                ListenerEvent::Refused { addr, reason } => println!("refused {addr}: {reason}"),
                ListenerEvent::NewPin(pin) => {
                    println!("too many wrong PINs: new PIN");
                    remote::show_pairing(&pin, &identity.fingerprint, port);
                }
            }
        }
        if let Some(why) = session.as_ref().and_then(Session::closed) {
            println!("sender disconnected: {why}");
            session = None;
        }

        // Drain everything that arrived.
        if let Some(s) = &session {
            while let Some(packet) = s.try_recv_audio() {
                rx_bytes += packet.len();
                stream.on_packet(&cfg, &packet);
            }
            while let Some(msg) = s.try_recv_control() {
                match msg {
                    Control::StreamConfig { config, bitrate } => println!(
                        "stream: {:?}, {} ms frames{}",
                        config.codec,
                        config.frame_ms,
                        if bitrate > 0 {
                            format!(", {} kbps", bitrate / 1000)
                        } else {
                            String::new()
                        }
                    ),
                    Control::Stop => println!("sender stopped the stream"),
                    _ => {}
                }
            }
        }

        // Adaptive target: follow measured jitter, ignoring small changes.
        if fixed_buffer.is_none() {
            let t = stream.estimator.target(
                frame_duration(&cfg, stream.frame_len),
                min_buffer,
                max_buffer,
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
        // Tracked with --no-drift too (its ratio is then unused): the
        // smoothed level decides how underruns are handled below.
        if stream.playing {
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
        stream.jitter.set_hold_on_underrun(short);
        let queued_now = out.queued();
        if queued_now + Duration::from_micros(500) < queue_after_pull {
            let drop = (queue_after_pull - queued_now).as_secs_f64();
            device_period += 0.2 * (drop - device_period);
            last_drain = now;
        }
        last_tick = now;

        // The device clock paces playout: pull one frame from the jitter
        // buffer each time the device has drained one from its queue.
        while out.queued() < queue_target {
            pcm.clear();
            // Short of target and running dry because of it: stretch the
            // stream with a concealed frame, at most one per STRETCH_INTERVAL
            // so each is a brief, isolated patch. A jitter target that rose
            // by 50 ms is reached in a quarter second, where drift correction
            // alone would play slow for 25 s.
            if short
                && stream
                    .last_underrun
                    .is_some_and(|t| (STRETCH_SETTLE..STRETCH_AFTER_UNDERRUN).contains(&t.elapsed()))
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
                write_frame(
                    &pcm,
                    &mut resampler,
                    &mut resampled,
                    &mut out,
                    &stream.drift,
                    drift_enabled,
                    &mut peak,
                )?;
                continue;
            }
            let kind = next_frame(
                &mut stream.jitter,
                stream.codec.as_mut(),
                stream.frame_len,
                &mut stream.decode_errors,
                &mut pcm,
            )?;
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
                    pcm.splice(0..0, std::iter::repeat_n(0.0, samples(goal - expected)));
                } else {
                    let mut surplus = samples(expected - goal);
                    while surplus >= pcm.len() && stream.jitter.depth() > 0 {
                        surplus -= pcm.len();
                        pcm.clear();
                        next_frame(
                            &mut stream.jitter,
                            stream.codec.as_mut(),
                            stream.frame_len,
                            &mut stream.decode_errors,
                            &mut pcm,
                        )?;
                    }
                    pcm.drain(..surplus.min(pcm.len()));
                }
            }
            if kind == Next::Underrun {
                // Ran dry: the frame was concealed; stop the drift
                // controller from draining harder.
                stream.drift.on_underrun();
                stream.last_underrun = Some(Instant::now());
            }
            write_frame(
                &pcm,
                &mut resampler,
                &mut resampled,
                &mut out,
                &stream.drift,
                drift_enabled,
                &mut peak,
            )?;
        }

        queue_after_pull = out.queued();

        if last_report.elapsed() >= Duration::from_secs(1) {
            if let Some(sess) = &session {
                let s = stream.jitter.stats();
                let o = out.stats();
                println!(
                    "rx={} ({:.0}kbps) played={} concealed={} underrun={} stretched={} rebuffer={} late={} dup={} \
                     resets={} depth={} \
                     bad={} | out: queued={}ms device-underrun={}ms peak={:.2} \
                     | buffer: target={}ms level={}ms jitter={:.1}ms spike={:.0}ms drift={:+.0}ppm \
                     | rtt={:.1}ms",
                    s.received,
                    rx_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0,
                    s.played,
                    s.missing,
                    s.underruns,
                    stream.stretched,
                    s.rebuffers,
                    s.late,
                    s.duplicate,
                    s.resets,
                    stream.jitter.depth(),
                    stream.decode_errors,
                    out.queued().as_millis(),
                    o.underrun * 1000 / cfg.sample_rate as u64,
                    peak,
                    stream.buffer_target.as_millis(),
                    level.saturating_sub(queue_target).as_millis(),
                    stream.estimator.jitter().as_secs_f64() * 1e3,
                    stream.estimator.delay_peak().as_secs_f64() * 1e3,
                    if drift_enabled { stream.drift.ppm() } else { 0.0 },
                    sess.rtt().as_secs_f64() * 1e3
                );
                sess.send_control(Control::Report(ReceiverReport {
                    highest_sequence: stream.highest_seq.unwrap_or(0),
                    received: s.received as u32,
                    // Frames that failed to decode were concealed, not played.
                    played: s.played.saturating_sub(stream.decode_errors) as u32,
                    concealed: (s.missing + stream.decode_errors) as u32,
                    jitter_us: (stream.estimator.jitter().as_secs_f64() * 1e6) as u32,
                    buffer_target_ms: stream.buffer_target.as_millis().min(u16::MAX as u128) as u16,
                    buffer_level_ms: level
                        .saturating_sub(queue_target)
                        .as_millis()
                        .min(u16::MAX as u128) as u16,
                    drift_ppm: if drift_enabled {
                        stream.drift.ppm().round() as i32
                    } else {
                        0
                    },
                }));
            }
            peak = 0.0;
            rx_bytes = 0;
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Some(path) = wav_path {
        drop(out);
        let samples = std::mem::take(&mut *recording.lock().unwrap());
        echosync_core::wav::write_f32(&path, cfg.sample_rate, cfg.channels, &samples)?;
        println!(
            "wrote {} s of output to {path}",
            samples.len() / cfg.channels as usize / cfg.sample_rate as usize
        );
    }
    Ok(())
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

/// Produces the next frame of playout into `pcm`.
/// Shortest gap between two frames inserted to stretch the buffer.
const STRETCH_INTERVAL: Duration = Duration::from_millis(50);
/// Stretching only follows an underrun: a target that rose with no audio
/// running out is left to drift correction, which is inaudible.
const STRETCH_AFTER_UNDERRUN: Duration = Duration::from_secs(2);
/// Nor right after one: in a delay spike, holding the timeline already adds
/// the spike's length, and the late packets then arrive in a burst. Stretching
/// before the burst lands would overfill the buffer.
const STRETCH_SETTLE: Duration = Duration::from_millis(250);

/// Writes one decoded frame to the output, resampled for drift if enabled.
fn write_frame(
    pcm: &[f32],
    resampler: &mut Resampler,
    resampled: &mut Vec<f32>,
    out: &mut PlaybackStream,
    drift: &DriftController,
    drift_enabled: bool,
    peak: &mut f32,
) -> Result<()> {
    *peak = pcm.iter().fold(*peak, |p, s| p.max(s.abs()));
    if drift_enabled {
        resampled.clear();
        resampler.process(pcm, drift.ratio(), resampled);
        out.write(resampled)?;
    } else {
        out.write(pcm)?;
    }
    Ok(())
}

fn next_frame(
    jitter: &mut JitterBuffer,
    codec: &mut dyn AudioCodec,
    frame_len: usize,
    decode_errors: &mut u64,
    pcm: &mut Vec<f32>,
) -> Result<Next> {
    Ok(match jitter.pop() {
        Playout::Buffering => {
            pcm.resize(pcm.len() + frame_len, 0.0);
            Next::Buffering
        }
        Playout::Frame { payload, .. } => {
            let start = pcm.len();
            match codec.decode(&payload, pcm) {
                Ok(()) => Next::Audio,
                Err(e) => {
                    // A corrupt packet is treated like a lost one.
                    *decode_errors += 1;
                    if *decode_errors <= 5 {
                        eprintln!("{e}");
                    }
                    pcm.truncate(start);
                    codec.conceal(frame_len, pcm)?;
                    Next::Concealed
                }
            }
        }
        Playout::Missing { .. } => {
            codec.conceal(frame_len, pcm)?;
            Next::Concealed
        }
        Playout::Underrun { .. } => {
            codec.conceal(frame_len, pcm)?;
            Next::Underrun
        }
    })
}
