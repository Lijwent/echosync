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
//!                    [--media-min-buffer-ms N] [--media-max-buffer-ms N] [--media-queue-ms N]
//!                    [--output system|none|wav:FILE] [--device NAME] [--seconds N]
//!                    [--invite echosync://pair?…]
//!   echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME]
//!                 [--source system|tone|file:WAV] [--device NAME]
//!                 [--codec opus|pcm|raw | --raw] [--frame-ms N]
//!                 [--bitrate 192] [--expected-loss 0] [--min-bitrate 64] [--no-adapt]
//!                 [--seconds N] [--freq 440] [--loss 0.0] [--qr] [--mode media|live]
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
use echosync_core::{new_codec, AudioSource, EncoderSettings, RateAdapter, SineSource};
use echosync_net::{is_local_address, normalize_pin, DatagramError, NetError, DEFAULT_PORT};
use echosync_proto::{AudioHeader, Codec, Control, ReceiverReport, StreamConfig};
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
                 [--max-buffer-ms N] [--no-drift] [--queue-ms N] [--media-min-buffer-ms N] \
                 [--media-max-buffer-ms N] [--media-queue-ms N] \
                 [--output system|none|wav:FILE] [--device NAME] [--seconds N] \
                 [--invite LINK]\n  \
                 echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME] \
                 [--source system|tone|file:WAV] [--device NAME] \
                 [--codec opus|pcm|raw | --raw] [--frame-ms N] [--bitrate KBPS] \
                 [--expected-loss PCT] [--min-bitrate KBPS] [--no-adapt] \
                 [--seconds N] [--freq HZ] [--loss P] [--qr] [--mode media|live]\n  \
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
    // Media (music, video a player can sync) or live (games, calls): how
    // much the receiver may buffer.
    let mode: echosync_proto::PlaybackMode = opt(args, "--mode", "media".to_string())?.parse()?;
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
    let wait_scan = flag(args, "--qr");
    let (identity, mut trust) = remote::load_identity()?;
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let resolved = remote::resolve_target(target_arg.as_deref(), &trust, interactive || wait_scan)?;
    let (mut target, mut session) = match resolved {
        remote::Resolved::Target(target) => {
            println!("connecting to {target}...");
            let session = remote::connect_to(
                &identity,
                &mut trust,
                &target,
                &name,
                pin,
                send_buffer,
                wait_scan,
            )?;
            (target, session)
        }
        remote::Resolved::ByCode => {
            remote::pair_by_code(&identity, &mut trust, &name, send_buffer, interactive)?
        }
    };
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
        session.send_control(Control::Mode(mode));
        println!(
            "streaming: {:?}, {} ms frames, {} mode{}",
            codec.kind(),
            cfg.frame_ms,
            mode.as_str(),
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
        // Longest gap between two sends this second (sender-side stalls).
        let mut last_send: Option<Instant> = None;
        let mut max_send_gap = Duration::ZERO;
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
                let t = Instant::now();
                if let Some(l) = last_send {
                    max_send_gap = max_send_gap.max(t - l);
                }
                last_send = Some(t);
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
                        " | receiver: concealed={} underrun={} dev-underrun={}ms jitter={:.1}ms \
                         buffer={}/{}ms drift={:+}ppm gaps={}/{}/{}ms{}",
                        r.concealed,
                        r.underruns,
                        r.device_underrun_ms,
                        r.jitter_us as f64 / 1000.0,
                        r.buffer_level_ms,
                        r.buffer_target_ms,
                        r.drift_ppm,
                        r.max_gap_net_ms,
                        r.max_gap_loop_ms,
                        r.max_loop_ms,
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
                    "sent={seq} rate={kbps:.0}kbps send-gap={}ms rtt={:.1}ms | link: cwnd={}KB lost={} \
                     congestion={} unsent={}{capture_info}{receiver_info}",
                    max_send_gap.as_millis(),
                    link.rtt.as_secs_f64() * 1e3,
                    link.cwnd / 1024,
                    link.lost_packets,
                    link.congestion_events,
                    link.datagrams_queued.saturating_sub(link.datagrams_sent),
                );
                last_report = Instant::now();
                max_send_gap = Duration::ZERO;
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
                if let Ok(remote::Resolved::Target(t)) =
                    remote::resolve_target(target_arg.as_deref(), &trust, false)
                {
                    target = remote::Target { pin: None, ..t };
                }
            }
            println!("reconnecting to {target}...");
            match remote::connect_to(
                &identity,
                &mut trust,
                &target,
                &name,
                None,
                send_buffer,
                wait_scan,
            ) {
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

fn receive(args: &[String]) -> Result<()> {
    use echosync_receiver::{BufferLimits, Controls, Event, ReceiverOptions};
    let bind: std::net::SocketAddr =
        opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?.parse()?;
    // Jitter buffer: "auto" follows measured network jitter within
    // [min, max]; a number fixes it.
    let buffer_opt: String = opt(args, "--buffer-ms", "auto".to_string())?;
    let fixed_buffer = match buffer_opt.as_str() {
        "auto" => None,
        n => Some(Duration::from_millis(n.parse()?)),
    };
    let output: String = opt(args, "--output", "system".to_string())?;
    let device: String = opt(args, "--device", String::new())?;
    let queue_ms: u64 = opt(args, "--queue-ms", 20)?;
    // The same for both modes unless the media ones are given: on a LAN
    // there is nothing to cover (the phone app buffers more for media).
    let live = BufferLimits {
        min: Duration::from_millis(opt(args, "--min-buffer-ms", 20)?),
        max: Duration::from_millis(opt(args, "--max-buffer-ms", 200)?),
        queue: Duration::from_millis(queue_ms),
    };
    let media_min = opt(args, "--media-min-buffer-ms", live.min.as_millis() as u64)?;
    let media = BufferLimits {
        min: Duration::from_millis(media_min),
        // A higher media floor lifts the default cap with it.
        max: Duration::from_millis(opt(
            args,
            "--media-max-buffer-ms",
            (live.max.as_millis() as u64).max(media_min),
        )?),
        queue: Duration::from_millis(opt(args, "--media-queue-ms", queue_ms)?),
    };
    // 0 = until Ctrl-C.
    let seconds: f32 = opt(args, "--seconds", 0.0)?;
    let opts = ReceiverOptions {
        bind,
        name: remote::device_name(args)?,
        mdns: !flag(args, "--no-mdns"),
        allow_any_address: flag(args, "--allow-any-address"),
        pair: flag(args, "--pair"),
        fixed_buffer,
        media,
        live,
        drift: !flag(args, "--no-drift"),
        duration: (seconds > 0.0).then(|| Duration::from_secs_f32(seconds)),
    };
    if !opts.allow_any_address && !bind.ip().is_unspecified() && !is_local_address(bind.ip()) {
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

    let (identity, trust) = remote::load_identity()?;
    let fingerprint = identity.fingerprint;
    let mut on_event = |e: Event| {
        match e {
        Event::MdnsUnavailable(e) => {
            println!("warning: not discoverable on the network ({e}); senders need this address")
        }
        Event::Listening { addr, fingerprint } => println!(
            "receiver {:?} ({}) listening on {addr}, playing to {output} output \
             (jitter buffer {buffer_opt} ms, device queue {queue_ms} ms, drift correction {}); \
             Ctrl-C to stop",
            opts.name,
            fingerprint.short(),
            if opts.drift { "on" } else { "off" }
        ),
        Event::PairingOpen { pin, link, retry } => {
            if retry {
                println!("too many wrong PINs: new PIN");
            }
            remote::show_pairing(&pin, link.as_deref(), &fingerprint);
        }
        Event::ScanAnnounced { sender, error: None } => {
            println!("told {sender} its code was scanned; confirm there")
        }
        Event::ScanAnnounced {
            sender,
            error: Some(e),
        } => println!("could not reach {sender} directly ({e}); it will find this receiver"),
        Event::Paired { name, fingerprint } => {
            println!(
                "paired with {name} ({}); pairing closed",
                fingerprint.short()
            )
        }
        Event::Refused { addr, reason } => println!("refused {addr}: {reason}"),
        Event::Connected {
            name,
            addr,
            fingerprint,
            replaced,
        } => {
            println!("streaming from {name} ({addr}, {})", fingerprint.short());
            if let Some(old) = replaced {
                println!("  (replaces {old})");
            }
        }
        Event::Disconnected(why) => println!("sender disconnected: {why}"),
        Event::StreamInfo {
            codec,
            frame_ms,
            bitrate,
        } => println!(
            "stream: {codec:?}, {frame_ms} ms frames{}",
            if bitrate > 0 {
                format!(", {} kbps", bitrate / 1000)
            } else {
                String::new()
            }
        ),
        Event::CodecChanged(codec) => println!("stream codec: {codec:?}"),
        Event::FrameSize { ms, buffer_frames } => {
            println!("frame size: {ms:.1} ms, jitter buffer {buffer_frames} frames")
        }
        Event::SenderStopped => println!("sender stopped the stream"),
        Event::Mode(m) => {
            let l = opts.limits(m);
            println!(
                "mode: {} (buffer {}-{} ms, device queue {} ms)",
                m.as_str(),
                l.min.as_millis(),
                l.max.as_millis(),
                l.queue.as_millis()
            )
        }
        Event::Status(s) => println!(
            "rx={} ({:.0}kbps) played={} concealed={} underrun={} stretched={} trimmed={} rebuffer={} \
             late={} dup={} resets={} depth={} bad={} \
             | out: queued={}ms device-underrun={}ms peak={:.2} \
             | buffer: target={}ms level={}ms jitter={:.1}ms spike={:.0}ms drift={:+.0}ppm \
             | rtt={:.1}ms",
            s.received,
            s.kbps,
            s.played,
            s.concealed,
            s.underruns,
            s.stretched,
            s.trimmed,
            s.rebuffers,
            s.late,
            s.duplicate,
            s.resets,
            s.depth,
            s.decode_errors,
            s.queued_ms,
            s.device_underrun_ms,
            s.peak,
            s.target_ms,
            s.level_ms,
            s.jitter_ms,
            s.spike_ms,
            s.drift_ppm,
            s.rtt_ms
        ),
        Event::Warning(w) => eprintln!("{w}"),
    }
    };
    let controls = Controls::new();
    // A sender's code (shown by `send`), e.g. copied from its terminal.
    let invite: String = opt(args, "--invite", String::new())?;
    if !invite.is_empty() {
        let invite = echosync_net::Invite::parse(&invite)?;
        println!(
            "accepting a pairing from {:?} ({})",
            invite.name,
            invite.fingerprint.short()
        );
        controls.accept_invite(invite);
    }
    echosync_receiver::run(&opts, &identity, trust, &mut out, &controls, &mut on_event)
        .map_err(|e| e as Box<dyn std::error::Error>)?;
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
