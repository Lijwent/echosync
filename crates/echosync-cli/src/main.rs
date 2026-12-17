//! `echosync` command-line tool.
//!
//! M1 (in progress): `send` streams the system audio output (WASAPI loopback
//! on Windows, PipeWire monitor on Linux) or a test tone over plain UDP;
//! `receive` plays it on the default output (WASAPI / PipeWire).
//!
//!   echosync receive [--bind 0.0.0.0:47000] [--buffer-ms auto|N] [--queue-ms 20]
//!                    [--min-buffer-ms 20] [--max-buffer-ms 200] [--no-drift]
//!                    [--output system|none] [--device NAME] [--seconds N]
//!   echosync send <host:port> [--source system|tone] [--device NAME]
//!                 [--codec opus|pcm|raw | --raw] [--frame-ms N]
//!                 [--bitrate 192] [--expected-loss 0] [--min-bitrate 64] [--no-adapt]
//!                 [--seconds N] [--freq 440] [--loss 0.0]
//!   echosync capture <out.wav> [--seconds 5] [--device NAME]

mod wav;

use echosync_audio::{
    open_null_playback, open_system_capture, open_system_playback, CaptureConfig, CapturedStream,
    PlaybackConfig, PlaybackStream,
};
use echosync_core::{
    new_codec, AudioCodec, AudioSink, AudioSource, DriftController, EncoderSettings, JitterBuffer,
    JitterEstimator, Playout, RateAdapter, Resampler, SineSource,
};
use echosync_proto::{
    seq_diff, AudioHeader, Codec, ReceiverReport, StreamConfig, AUDIO_HEADER_LEN,
};
use std::net::UdpSocket;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 47000;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("send") => send(&args[1..]),
        Some("receive") => receive(&args[1..]),
        Some("capture") => capture(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  echosync receive [--bind ADDR] [--buffer-ms auto|N] [--min-buffer-ms N] \
                 [--max-buffer-ms N] [--no-drift] [--queue-ms N] \
                 [--output system|none] [--device NAME] [--seconds N]\n  \
                 echosync send HOST:PORT [--source system|tone] [--device NAME] \
                 [--codec opus|pcm|raw | --raw] [--frame-ms N] [--bitrate KBPS] \
                 [--expected-loss PCT] [--min-bitrate KBPS] [--no-adapt] \
                 [--seconds N] [--freq HZ] [--loss P]\n  \
                 echosync capture OUT.wav [--seconds N] [--device NAME]"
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

/// Largest UDP payload that fits one Ethernet frame (1500 MTU − IPv4 − UDP).
/// Bigger datagrams are fragmented, and losing any fragment loses the frame.
const MAX_UNFRAGMENTED: usize = 1472;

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

fn send(args: &[String]) -> Result<()> {
    let target = args.first().ok_or("send needs a HOST:PORT target")?;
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
    // Uncompressed frames use shorter durations so each one fits in a single
    // unfragmented datagram (see MAX_UNFRAGMENTED).
    let (codec_kind, default_frame_ms) = match codec_name.as_str() {
        "opus" => (Codec::Opus, 10),
        "pcm" => (Codec::PcmS16, 5), // 960 B per frame
        "raw" => (Codec::PcmF32, 3), // 1152 B per frame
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
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(target)?;
    // Non-blocking so receiver reports can be polled between frames.
    socket.set_nonblocking(true)?;
    let adapt = codec_kind == Codec::Opus && !flag(args, "--no-adapt");
    let mut adapter = RateAdapter::new(settings, opt::<u32>(args, "--min-bitrate", 64)? * 1000);
    let mut report: Option<ReceiverReport> = None;
    let mut rbuf = [0u8; 512];

    // A real capture is paced by the sound card; the test tone by a timer.
    let mut capture: Option<CapturedStream> = None;
    let mut tone = SineSource::new(cfg.sample_rate, cfg.channels, freq);
    match source_kind.as_str() {
        "system" => {
            capture = Some(open_system_capture(capture_config(args)?)?);
            println!("capturing system audio output");
        }
        "tone" => println!("sending a {freq} Hz test tone"),
        other => return Err(format!("unknown --source {other:?} (system|tone)").into()),
    }

    let mut codec = new_codec(codec_kind, &cfg, settings)?;
    let frame_len = cfg.samples_per_channel() * cfg.channels as usize;
    if codec_kind != Codec::Opus {
        let bytes = AUDIO_HEADER_LEN + frame_len * if codec_kind == Codec::PcmF32 { 4 } else { 2 };
        if bytes > MAX_UNFRAGMENTED {
            println!(
                "warning: {bytes}-byte datagrams exceed {MAX_UNFRAGMENTED} bytes and will be \
                 fragmented; use a smaller --frame-ms on lossy networks"
            );
        }
    }
    let mut pcm = vec![0.0f32; frame_len];
    let mut sent_bytes = 0usize;
    let mut payload = Vec::new();
    let frames = (seconds * 1000.0 / cfg.frame_ms as f32) as u32;
    let mut rng = 0x2545_F491_4F6C_DD1Du64; // xorshift; no dependency needed
    let mut dropped = 0u32;

    println!(
        "streaming to {target}: {:?}, {} ms frames{}",
        codec.kind(),
        cfg.frame_ms,
        if codec_kind == Codec::Opus {
            format!(", {} kbps target", settings.bitrate / 1000)
        } else {
            String::new()
        }
    );
    // Test aid: run the tone's clock fast (+) or slow (−) to exercise the
    // receiver's drift correction. Real captures follow the sound card.
    let skew_ppm: f64 = opt(args, "--clock-skew-ppm", 0.0)?;
    let mut ticker = Ticker::new(Duration::from_secs_f64(
        cfg.frame_ms as f64 / 1000.0 / (1.0 + skew_ppm * 1e-6),
    ));
    let mut last_report = Instant::now();
    let mut seq: u32 = 0;
    while frames == 0 || seq < frames {
        match capture.as_mut() {
            Some(c) => c.read(&mut pcm)?,
            None => {
                ticker.wait();
                tone.read(&mut pcm)?;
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
            match socket.send(&header.encode_packet(&payload)) {
                Ok(n) => sent_bytes += n,
                // Socket buffer full: the frame is lost, like on the network.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => dropped += 1,
                Err(e) => return Err(e.into()),
            }
        }
        // Receiver reports (about once a second).
        loop {
            match socket.recv(&mut rbuf) {
                Ok(n) => {
                    let Ok(Some(r)) = ReceiverReport::decode(&rbuf[..n]) else {
                        continue;
                    };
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
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                // ICMP "port unreachable" (receiver not started yet) surfaces
                // here on connected UDP sockets: ignore and keep sending.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        seq = seq.wrapping_add(1);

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
            println!("sent={seq} rate={kbps:.0}kbps{capture_info}{receiver_info}");
            last_report = Instant::now();
        }
    }
    println!("done: {seq} frames, {dropped} dropped on purpose");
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
    wav::write_f32(path, config.sample_rate, config.channels, &all)?;
    println!(
        "wrote {path}: peak={peak:.3} captured={} silence-filled={} dropped={} overrun={} (samples per channel)",
        s.captured, s.silence_filled, s.dropped_for_latency, s.overrun
    );
    Ok(())
}

fn receive(args: &[String]) -> Result<()> {
    let bind: String = opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?;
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

    let cfg = StreamConfig::default();
    // Interleaved samples per frame; follows the sender (see below).
    let mut frame_len = cfg.samples_per_channel() * cfg.channels as usize;
    let playback_config = PlaybackConfig {
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        device: (!device.is_empty()).then_some(device),
        ..PlaybackConfig::default()
    };
    let mut out: PlaybackStream = match output.as_str() {
        "system" => open_system_playback(playback_config)?,
        "none" => open_null_playback(playback_config)?,
        other => return Err(format!("unknown --output {other:?} (system|none)").into()),
    };
    let queue_target = Duration::from_millis(queue_ms);

    let socket = UdpSocket::bind(&bind)?;
    socket.set_nonblocking(true)?;
    let mut buffer_target = fixed_buffer.unwrap_or(Duration::from_millis(40));
    // Frames needed to cover `target`, rounded up.
    let target_frames = |frame_len: usize, target: Duration| {
        let per_channel = (frame_len / cfg.channels as usize).max(1);
        ((target.as_secs_f64() * cfg.sample_rate as f64).ceil() as usize).div_ceil(per_channel)
    };
    let frame_duration = |frame_len: usize| {
        Duration::from_secs_f64((frame_len / cfg.channels as usize) as f64 / cfg.sample_rate as f64)
    };
    let mut jitter = JitterBuffer::new(target_frames(frame_len, buffer_target));
    let mut estimator = JitterEstimator::new(cfg.sample_rate);
    // The controller holds the *total* buffered audio (jitter buffer + device
    // queue): it changes smoothly, while each part jumps by whole frames.
    let mut drift = DriftController::new(buffer_target + queue_target, 2000);
    let mut resampler = Resampler::new(cfg.channels);
    let mut resampled = Vec::with_capacity(frame_len * 2);
    let mut playing = false;
    let mut last_tick = Instant::now();
    // Replaced by whatever codec the first packet header announces.
    let mut codec: Box<dyn AudioCodec> = new_codec(Codec::PcmS16, &cfg, Default::default())?;
    let mut decode_errors = 0u64;
    let mut rx_bytes = 0usize;
    // Where reports go: the address the audio comes from.
    let mut peer: Option<std::net::SocketAddr> = None;
    let mut highest_seq: Option<u32> = None;
    let mut pcm = Vec::with_capacity(frame_len);
    let mut buf = [0u8; 65_536];
    let mut peak = 0.0f32;

    println!(
        "listening on {bind}, playing to {output} output \
         (jitter buffer {buffer_opt} ms, device queue {queue_ms} ms, drift correction {}); \
         Ctrl-C to stop",
        if drift_enabled { "on" } else { "off" }
    );
    let started = Instant::now();
    let mut last_report = Instant::now();
    while seconds <= 0.0 || started.elapsed().as_secs_f32() < seconds {
        // Drain everything that arrived.
        loop {
            match socket.recv_from(&mut buf) {
                Ok((n, from)) => match AudioHeader::decode_packet(&buf[..n]) {
                    Ok((h, payload)) => {
                        rx_bytes += n;
                        // decode_packet already validated the codec id.
                        let kind = h.codec()?;
                        estimator.on_packet(started.elapsed(), h.timestamp);
                        if kind != codec.kind() {
                            match new_codec(kind, &cfg, Default::default()) {
                                Ok(c) => {
                                    println!("stream codec: {kind:?}");
                                    codec = c;
                                    // Frames of the old codec cannot be decoded any more.
                                    if jitter.stats().received > 0 {
                                        jitter.reset();
                                    }
                                }
                                Err(e) => {
                                    eprintln!("dropping packet: {e}");
                                    continue;
                                }
                            }
                        }
                        // Follow the sender's frame duration (Opus 10 ms,
                        // PCM 5 ms, raw 3 ms by default, or --frame-ms).
                        if let Ok(n) = codec.packet_samples(payload) {
                            if n != frame_len {
                                frame_len = n;
                                jitter.set_target(target_frames(n, buffer_target));
                                println!(
                                    "frame size: {:.1} ms, jitter buffer {} frames",
                                    (n / cfg.channels as usize) as f64 * 1000.0
                                        / cfg.sample_rate as f64,
                                    jitter.target()
                                );
                            }
                        }
                        if h.is_marker() && jitter.depth() > 0 {
                            jitter.reset();
                        }
                        peer = Some(from);
                        if highest_seq.is_none_or(|s| seq_diff(h.sequence, s) > 0) {
                            highest_seq = Some(h.sequence);
                        }
                        jitter.push(h.sequence, payload.to_vec());
                    }
                    Err(e) => eprintln!("bad packet: {e}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        // Adaptive target: follow measured jitter, ignoring small changes.
        if fixed_buffer.is_none() {
            let t = estimator.target(frame_duration(frame_len), min_buffer, max_buffer);
            if t.abs_diff(buffer_target) > Duration::from_millis(2) {
                buffer_target = t;
                jitter.set_target(target_frames(frame_len, t));
                drift.set_target(t + queue_target);
            }
        }
        // Drift: hold the jitter buffer at its target by nudging the playback rate.
        let now = Instant::now();
        let level = frame_duration(frame_len) * jitter.depth() as u32 + out.queued();
        if drift_enabled && playing {
            drift.update(level, now - last_tick);
        }
        last_tick = now;

        // The device clock paces playout: pull one frame from the jitter
        // buffer each time the device has drained one from its queue.
        while out.queued() < queue_target {
            pcm.clear();
            let kind = next_frame(
                &mut jitter,
                codec.as_mut(),
                frame_len,
                &mut decode_errors,
                &mut pcm,
            )?;
            playing = kind != Next::Buffering;
            if kind == Next::Underrun {
                // Ran dry: the frame was concealed; stop the drift
                // controller from draining harder.
                drift.on_underrun();
            }
            peak = pcm.iter().fold(peak, |p, s| p.max(s.abs()));
            if drift_enabled {
                resampled.clear();
                resampler.process(&pcm, drift.ratio(), &mut resampled);
                out.write(&resampled)?;
            } else {
                out.write(&pcm)?;
            }
        }

        if last_report.elapsed() >= Duration::from_secs(1) {
            let s = jitter.stats();
            let o = out.stats();
            println!(
                "rx={} ({:.0}kbps) played={} concealed={} underrun={} rebuffer={} late={} dup={} \
                 resets={} depth={} \
                 bad={decode_errors} | out: queued={}ms device-underrun={}ms peak={:.2} \
                 | buffer: target={}ms level={}ms jitter={:.1}ms spike={:.0}ms drift={:+.0}ppm",
                s.received,
                rx_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0,
                s.played,
                s.missing,
                s.underruns,
                s.rebuffers,
                s.late,
                s.duplicate,
                s.resets,
                jitter.depth(),
                out.queued().as_millis(),
                o.underrun * 1000 / cfg.sample_rate as u64,
                peak,
                buffer_target.as_millis(),
                level.saturating_sub(queue_target).as_millis(),
                estimator.jitter().as_secs_f64() * 1e3,
                estimator.delay_peak().as_secs_f64() * 1e3,
                drift.ppm()
            );
            if let Some(peer) = peer {
                let r = ReceiverReport {
                    highest_sequence: highest_seq.unwrap_or(0),
                    received: s.received as u32,
                    // Frames that failed to decode were concealed, not played.
                    played: s.played.saturating_sub(decode_errors) as u32,
                    concealed: (s.missing + decode_errors) as u32,
                    jitter_us: (estimator.jitter().as_secs_f64() * 1e6) as u32,
                    buffer_target_ms: buffer_target.as_millis().min(u16::MAX as u128) as u16,
                    buffer_level_ms: level
                        .saturating_sub(queue_target)
                        .as_millis()
                        .min(u16::MAX as u128) as u16,
                    drift_ppm: drift.ppm().round() as i32,
                };
                // Best effort: a lost report is covered by the next one.
                let _ = socket.send_to(&r.encode(), peer);
            }
            peak = 0.0;
            rx_bytes = 0;
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(2));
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
