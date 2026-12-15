//! `echosync` command-line tool.
//!
//! M1 (in progress): `send` streams the system audio output (WASAPI loopback
//! on Windows, PipeWire monitor on Linux) or a test tone over plain UDP;
//! `receive` plays it on the default output (WASAPI / PipeWire).
//!
//!   echosync receive [--bind 0.0.0.0:47000] [--buffer-ms 40] [--queue-ms 20]
//!                    [--output system|none] [--device NAME] [--seconds N]
//!   echosync send <host:port> [--source system|tone] [--device NAME]
//!                 [--codec opus|pcm|raw | --raw] [--frame-ms N]
//!                 [--bitrate 192] [--expected-loss 0]
//!                 [--seconds N] [--freq 440] [--loss 0.0]
//!   echosync capture <out.wav> [--seconds 5] [--device NAME]

mod wav;

use echosync_audio::{
    open_null_playback, open_system_capture, open_system_playback, CaptureConfig, CapturedStream,
    PlaybackConfig, PlaybackStream,
};
use echosync_core::{
    new_codec, AudioCodec, AudioSink, AudioSource, EncoderSettings, JitterBuffer, Playout,
    SineSource,
};
use echosync_proto::{AudioHeader, Codec, StreamConfig, AUDIO_HEADER_LEN};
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
                "usage:\n  echosync receive [--bind ADDR] [--buffer-ms N] [--queue-ms N] \
                 [--output system|none] [--device NAME] [--seconds N]\n  \
                 echosync send HOST:PORT [--source system|tone] [--device NAME] \
                 [--codec opus|pcm|raw | --raw] [--frame-ms N] [--bitrate KBPS] \
                 [--expected-loss PCT] \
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
    let mut ticker = Ticker::new(Duration::from_millis(cfg.frame_ms as u64));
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
            sent_bytes += socket.send(&header.encode_packet(&payload))?;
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
            println!("sent={seq} rate={kbps:.0}kbps{capture_info}");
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
    let buffer_ms: usize = opt(args, "--buffer-ms", 40)?;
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
    // Frames needed to cover buffer_ms, rounded up.
    let target_frames = |frame_len: usize| {
        let per_channel = (frame_len / cfg.channels as usize).max(1);
        (buffer_ms * cfg.sample_rate as usize / 1000).div_ceil(per_channel)
    };
    let mut jitter = JitterBuffer::new(target_frames(frame_len));
    // Replaced by whatever codec the first packet header announces.
    let mut codec: Box<dyn AudioCodec> = new_codec(Codec::PcmS16, &cfg, Default::default())?;
    let mut decode_errors = 0u64;
    let mut rx_bytes = 0usize;
    let mut pcm = Vec::with_capacity(frame_len);
    let mut silence = vec![0.0f32; frame_len];
    let mut buf = [0u8; 65_536];
    let mut peak = 0.0f32;

    println!(
        "listening on {bind}, playing to {output} output \
         (jitter buffer {buffer_ms} ms, device queue {queue_ms} ms); Ctrl-C to stop"
    );
    let started = Instant::now();
    let mut last_report = Instant::now();
    while seconds <= 0.0 || started.elapsed().as_secs_f32() < seconds {
        // Drain everything that arrived.
        loop {
            match socket.recv(&mut buf) {
                Ok(n) => match AudioHeader::decode_packet(&buf[..n]) {
                    Ok((h, payload)) => {
                        rx_bytes += n;
                        // decode_packet already validated the codec id.
                        let kind = h.codec()?;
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
                                silence.resize(n, 0.0);
                                jitter.set_target(target_frames(n));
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
                        jitter.push(h.sequence, payload.to_vec());
                    }
                    Err(e) => eprintln!("bad packet: {e}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        // The device clock paces playout: pull one frame from the jitter
        // buffer each time the device has drained one from its queue.
        while out.queued() < queue_target {
            pcm.clear();
            match jitter.pop() {
                Playout::Buffering => pcm.extend_from_slice(&silence),
                Playout::Frame { payload, .. } => {
                    if let Err(e) = codec.decode(&payload, &mut pcm) {
                        // A corrupt packet is treated like a lost one.
                        decode_errors += 1;
                        if decode_errors <= 5 {
                            eprintln!("{e}");
                        }
                        pcm.clear();
                        codec.conceal(frame_len, &mut pcm)?;
                    }
                }
                Playout::Missing { .. } => codec.conceal(frame_len, &mut pcm)?,
            }
            peak = pcm.iter().fold(peak, |p, s| p.max(s.abs()));
            out.write(&pcm)?;
        }

        if last_report.elapsed() >= Duration::from_secs(1) {
            let s = jitter.stats();
            let o = out.stats();
            println!(
                "rx={} ({:.0}kbps) played={} concealed={} late={} dup={} resets={} depth={} \
                 bad={decode_errors} | out: queued={}ms underrun={}ms peak={:.2}",
                s.received,
                rx_bytes as f64 * 8.0 / last_report.elapsed().as_secs_f64() / 1000.0,
                s.played,
                s.missing,
                s.late,
                s.duplicate,
                s.resets,
                jitter.depth(),
                out.queued().as_millis(),
                o.underrun * 1000 / cfg.sample_rate as u64,
                peak
            );
            peak = 0.0;
            rx_bytes = 0;
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}
