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
//!                    [--invite echosync://pair?…] [--volume 100] [--keys]
//!   echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME]
//!                 [--source system|tone|file:WAV] [--device NAME] [--app APP] [--own-output]
//!                 [--codec opus|pcm|raw | --raw] [--frame-ms N]
//!                 [--bitrate 192] [--expected-loss 0] [--min-bitrate 64] [--no-adapt]
//!                 [--seconds N] [--freq 440] [--loss 0.0] [--qr] [--mode media|live]
//!                 [--no-player]
//!   echosync pair [--name NAME]
//!   echosync discover [--seconds 3]
//!   echosync devices [--forget NAME|ID] [--full]
//!   echosync outputs
//!   echosync apps
//!   echosync players [--send play|next|previous]
//!   echosync firewall [--allow] [--bind ADDR]     (Windows)
//!   echosync capture <out.wav> [--seconds 5] [--device NAME] [--app APP] [--own-output]
//!                    [--latency-ms N]
//!   echosync compare <ref.wav> <out.wav> [--max-glitches N]
//!   echosync compare --tone 440 <out.wav> [--max-glitches N]
//!   echosync testsignal <out.wav> [--seconds 10]
//!
//! `--own-output` (Linux): an "EchoSync" output becomes the default one, so
//! nothing is heard here and players keep video in sync with the receiver.
//! `capture --latency-ms` tells them a latency by hand, to test a player.
//!
//! `receive --keys` takes media keys for the sender's player from standard
//! input, one a line: `play`, `pause`, `next`, `previous`, or `volume N` for
//! the volume here. `send --no-player` keeps what plays to itself.
//!
//! `compare` checks what a receiver played (`--output wav:FILE`) against
//! what was sent: latency, drift, glitches with timestamps, quality, and
//! bit-exactness for raw streams.

mod compare;
mod remote;

use echosync_audio::{
    open_null_playback, open_system_capture, open_system_playback, open_tapped_null_playback,
    CaptureConfig, PlaybackConfig, PlaybackStream,
};
use echosync_core::{AudioSource, EncoderSettings};
use echosync_net::{is_local_address, normalize_pin, DEFAULT_PORT};
use echosync_proto::{Codec, StreamConfig};
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    if let Some(code) = echosync_net::firewall::handle_args() {
        return ExitCode::from(code);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("echosync {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let result = match args.first().map(String::as_str) {
        Some("send") => send(&args[1..]),
        Some("receive") => receive(&args[1..]),
        Some("pair") => remote::pair(&args[1..]),
        Some("discover") => remote::discover(&args[1..]),
        Some("devices") => remote::devices(&args[1..]),
        Some("outputs") => outputs(),
        Some("apps") => apps(),
        Some("firewall") => firewall(&args[1..]),
        Some("players") => players(&args[1..]),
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
                 [--invite LINK] [--volume PCT] [--keys]\n  \
                 echosync send [NAME | HOST[:PORT] | echosync://LINK] [--pin PIN] [--name NAME] \
                 [--source system|tone|file:WAV] [--device NAME] [--app APP] [--own-output] \
                 [--codec opus|pcm|raw | --raw] [--frame-ms N] [--bitrate KBPS] \
                 [--expected-loss PCT] [--min-bitrate KBPS] [--no-adapt] \
                 [--seconds N] [--freq HZ] [--loss P] [--qr] [--mode media|live] \
                 [--no-player]\n  \
                 echosync pair [--name NAME]\n  \
                 echosync discover [--seconds N]\n  \
                 echosync devices [--forget NAME|ID] [--full]\n  \
                 echosync outputs\n  \
                 echosync apps\n  \
                 echosync players [--send play|next|previous]\n  \
                 echosync firewall [--allow]   (Windows)\n  \
                 echosync capture OUT.wav [--seconds N] [--device NAME] [--app APP] \
                 [--own-output] [--latency-ms N]\n  \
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

fn capture_config(args: &[String]) -> Result<CaptureConfig> {
    let cfg = StreamConfig::default();
    let device: String = opt(args, "--device", String::new())?;
    let app: String = opt(args, "--app", String::new())?;
    Ok(CaptureConfig {
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        device: (!device.is_empty()).then_some(device),
        app: (!app.is_empty()).then_some(app),
        own_output: flag(args, "--own-output"),
        ..CaptureConfig::default()
    })
}

fn send(args: &[String]) -> Result<()> {
    use echosync_sender::{stream_config, Controls, FileSource, SenderOptions, Source};
    let target = args.first().filter(|a| !a.starts_with("--")).cloned();
    let pin = match opt(args, "--pin", String::new())?.as_str() {
        "" => None,
        p => Some(normalize_pin(p).ok_or("--pin needs 6 digits")?),
    };
    let source_kind: String = opt(args, "--source", "system".to_string())?;
    // 0 = until Ctrl-C.
    let seconds: f32 = opt(args, "--seconds", 0.0)?;
    let freq: f32 = opt(args, "--freq", 440.0)?;
    let codec_name: String = if flag(args, "--raw") {
        "raw".to_string()
    } else {
        opt(args, "--codec", "opus".to_string())?
    };
    let codec = match codec_name.as_str() {
        "opus" => Codec::Opus,
        "pcm" => Codec::PcmS16,
        "raw" => Codec::PcmF32,
        other => return Err(format!("unknown --codec {other:?} (opus|pcm|raw)").into()),
    };
    let default = stream_config(codec);
    let stream = StreamConfig {
        frame_ms: opt(args, "--frame-ms", default.frame_ms)?,
        ..default
    };
    if stream.frame_ms == 0 {
        return Err("--frame-ms must be at least 1".into());
    }
    let (source, description) = match source_kind.as_str() {
        "system" => (
            Source::System(capture_config(args)?),
            "capturing system audio output".to_string(),
        ),
        "tone" => (
            Source::Tone { freq },
            format!("sending a {freq} Hz test tone"),
        ),
        s => match s.strip_prefix("file:") {
            Some(path) => {
                let f = FileSource::open(path, stream.sample_rate, stream.channels)
                    .map_err(|e| e as Box<dyn std::error::Error>)?;
                let d = format!("sending {path} ({:.1} s)", f.duration_s());
                (Source::File(f), d)
            }
            None => {
                return Err(
                    format!("unknown --source {source_kind:?} (system|tone|file:WAV)").into(),
                )
            }
        },
    };
    let opts = SenderOptions {
        target,
        pin,
        name: remote::device_name(args)?,
        source,
        stream,
        encoder: EncoderSettings {
            bitrate: opt::<u32>(args, "--bitrate", 192)? * 1000,
            expected_loss_pct: opt(args, "--expected-loss", 0)?,
        },
        min_bitrate: opt::<u32>(args, "--min-bitrate", 64)? * 1000,
        adapt: !flag(args, "--no-adapt"),
        // Media (music, video a player can sync) or live (games, calls):
        // how much the receiver may buffer.
        mode: opt(args, "--mode", "media".to_string())?.parse()?,
        share_player: !flag(args, "--no-player"),
        wait_scan: flag(args, "--qr"),
        duration: (seconds > 0.0).then(|| Duration::from_secs_f32(seconds)),
        // Simulated loss, to see the receiver's concealment at work.
        loss: opt(args, "--loss", 0.0)?,
        // Test aid: run the tone's clock fast (+) or slow (−).
        clock_skew_ppm: opt(args, "--clock-skew-ppm", 0.0)?,
    };
    let (identity, mut trust) = remote::load_identity()?;
    let mut terminal = remote::Terminal {
        interactive: std::io::IsTerminal::is_terminal(&std::io::stdin()),
        source: description,
    };
    let summary =
        echosync_sender::run(opts, &identity, &mut trust, &Controls::new(), &mut terminal)
            .map_err(send_hint)?;
    println!(
        "done: {} frames, {} dropped on purpose, {} too large",
        summary.frames, summary.dropped, summary.too_large
    );
    Ok(())
}

/// Adds what to type to the sender's errors that need it.
fn send_hint(e: echosync_sender::Error) -> Box<dyn std::error::Error> {
    use echosync_sender::SendError;
    let hint = match e.downcast_ref::<SendError>() {
        Some(SendError::NoReceiver) => {
            "; start `echosync receive` on the other device, or give its address"
        }
        Some(SendError::SeveralReceivers(_)) => "\npick one with `echosync send NAME`",
        Some(SendError::PinRequired(_)) => {
            ": pass --pin, or the link shown by `echosync receive`, or --qr to show a code \
             for the receiver to scan"
        }
        Some(SendError::FrameTooLarge { max_frame_ms, .. }) => {
            return format!("{e} (--frame-ms {max_frame_ms})").into()
        }
        _ => "",
    };
    format!("{e}{hint}").into()
}

/// Records the system output to a WAV file: checks capture without a network.
/// Lists the media players here, or sends the first one a command.
fn players(args: &[String]) -> Result<()> {
    use echosync_media::Command;
    let list = echosync_media::players()?;
    let command = match opt(args, "--send", String::new())?.as_str() {
        "" => None,
        "play" => Some(Command::PlayPause),
        "next" => Some(Command::Next),
        "previous" => Some(Command::Previous),
        other => return Err(format!("unknown command {other:?}").into()),
    };
    if let Some(command) = command {
        let p = list.first().ok_or("no media player is running")?;
        echosync_media::send(&p.id, command)?;
        println!("sent to {}", p.app);
        return Ok(());
    }
    for p in &list {
        println!(
            "{}  {} ({}): {:?}, music: {}, \"{}\" by \"{}\"",
            if p.playing { "playing" } else { "paused " },
            p.app,
            p.id,
            p.kind,
            p.is_music(),
            p.title,
            p.artist
        );
    }
    if list.is_empty() {
        println!("no media player is running");
    }
    Ok(())
}

fn capture(args: &[String]) -> Result<()> {
    let path = args.first().ok_or("capture needs an output .wav path")?;
    let seconds: f32 = opt(args, "--seconds", 5.0)?;
    let config = capture_config(args)?;
    let mut stream = open_system_capture(config.clone())?;
    let latency_ms: u64 = opt(args, "--latency-ms", 0)?;
    if latency_ms > 0 {
        stream.set_latency(std::time::Duration::from_millis(latency_ms));
    }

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

/// Whether the firewall lets senders in; with `--allow`, adds the rule
/// (one administrator prompt).
#[cfg(windows)]
fn firewall(args: &[String]) -> Result<()> {
    use echosync_net::firewall::{ask_to_allow, check};
    let bind: std::net::SocketAddr =
        opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?.parse()?;
    if flag(args, "--allow") {
        ask_to_allow()?;
    }
    println!("{:?}", check(bind.port())?);
    Ok(())
}

#[cfg(not(windows))]
fn firewall(_args: &[String]) -> Result<()> {
    Err("only Windows needs this: here, open UDP port 47000 if a firewall is active".into())
}

/// Tells the user when senders will not get through. Reading the rules
/// takes a moment, so it does not hold up the receiver.
fn warn_about_firewall(port: u16) {
    #[cfg(windows)]
    std::thread::spawn(move || {
        use echosync_net::firewall::{check, Access};
        if matches!(check(port), Ok(Access::NoRule | Access::Blocked)) {
            eprintln!(
                "The Windows firewall does not let other devices reach this program. \
                 To allow it: echosync firewall --allow"
            );
        }
    });
    #[cfg(not(windows))]
    let _ = port;
}

fn receive(args: &[String]) -> Result<()> {
    use echosync_receiver::{
        BufferLimits, Controls, Event, PairAtStart, PlayerCommand, ReceiverOptions,
    };
    let bind: std::net::SocketAddr =
        opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?.parse()?;
    if !bind.ip().is_loopback() {
        warn_about_firewall(bind.port());
    }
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
        ..BufferLimits::DESKTOP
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
        ..BufferLimits::DESKTOP_MEDIA
    };
    // 0 = until Ctrl-C.
    let seconds: f32 = opt(args, "--seconds", 0.0)?;
    let opts = ReceiverOptions {
        bind,
        name: remote::device_name(args)?,
        mdns: !flag(args, "--no-mdns"),
        allow_any_address: flag(args, "--allow-any-address"),
        pair: if flag(args, "--pair") {
            PairAtStart::Always
        } else {
            PairAtStart::IfUnpaired
        },
        fixed_buffer,
        media,
        live,
        drift: !flag(args, "--no-drift"),
        duration: (seconds > 0.0).then(|| Duration::from_secs_f32(seconds)),
        volume: Some(opt(args, "--volume", 100)?),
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
             | rtt={:.1}ms playout={}ms device={}ms",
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
            s.rtt_ms,
            s.playout_ms,
            s.device_ms
        ),
        Event::NowPlaying(None) => println!("the sender's player: none"),
        Event::NowPlaying(Some(p)) => println!(
            "the sender's player: {} {}: {:?} by {:?}",
            p.app,
            if p.playing { "plays" } else { "paused" },
            p.title,
            p.artist
        ),
        Event::VolumeRequested(v) => println!("volume: {v} %, set by the sender"),
        Event::Warning(w) => eprintln!("{w}"),
    }
    };
    let controls = std::sync::Arc::new(Controls::new());
    if flag(args, "--keys") {
        let controls = controls.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(std::result::Result::ok) {
                match line.trim() {
                    "play" => controls.player(PlayerCommand::Play),
                    "pause" => controls.player(PlayerCommand::Pause),
                    "next" => controls.player(PlayerCommand::Next),
                    "previous" => controls.player(PlayerCommand::Previous),
                    l => match l.strip_prefix("volume ").and_then(|v| v.parse().ok()) {
                        Some(v) => controls.set_volume(v),
                        None => eprintln!("keys: play, pause, next, previous, volume N"),
                    },
                }
            }
        });
    }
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

/// `echosync outputs`: the audio outputs `--device` can name (to capture
/// with `send`, or to play to with `receive`).
fn outputs() -> Result<()> {
    let list = echosync_audio::list_outputs()?;
    if list.is_empty() {
        println!("no audio outputs");
    }
    for d in list {
        if d.id == d.name {
            println!("  {}", d.name);
        } else {
            println!("  {:<40} --device {}", d.name, d.id);
        }
    }
    Ok(())
}

/// `echosync apps`: the apps playing audio, which `--app` can name to send
/// only that app.
fn apps() -> Result<()> {
    let list = echosync_audio::list_apps()?;
    if list.is_empty() {
        println!("no app has an audio stream open");
    }
    for a in list {
        println!("  {:<30} --app {}", a.name, a.id);
    }
    Ok(())
}
