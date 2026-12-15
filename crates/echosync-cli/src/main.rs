//! `echosync` command-line tool.
//!
//! M0: streams a test tone over plain UDP so that the protocol, codec and
//! jitter buffer can be exercised end to end before the real capture and
//! playback backends exist.
//!
//!   echosync receive [--bind 0.0.0.0:47000] [--buffer-ms 40]
//!   echosync send <host:port> [--seconds 10] [--freq 440] [--loss 0.0]

use echosync_core::{AudioCodec, AudioSource, JitterBuffer, PcmS16Codec, Playout, SineSource};
use echosync_proto::{AudioHeader, StreamConfig};
use std::net::UdpSocket;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 47000;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("send") => send(&args[1..]),
        Some("receive") => receive(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  echosync receive [--bind ADDR] [--buffer-ms N]\n  \
                 echosync send HOST:PORT [--seconds N] [--freq HZ] [--loss P]"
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

fn opt<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + 'static,
{
    match args.iter().position(|a| a == name) {
        Some(i) => {
            let v = args.get(i + 1).ok_or_else(|| format!("{name} needs a value"))?;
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
        Self { next: Instant::now(), period }
    }
    fn wait(&mut self) {
        self.next += self.period;
        if let Some(d) = self.next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
}

fn send(args: &[String]) -> Result<()> {
    let target = args.first().ok_or("send needs a HOST:PORT target")?;
    let seconds: f32 = opt(args, "--seconds", 10.0)?;
    let freq: f32 = opt(args, "--freq", 440.0)?;
    // Simulated loss, to see the receiver's concealment at work.
    let loss: f32 = opt(args, "--loss", 0.0)?;

    let cfg = StreamConfig::default();
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(target)?;

    let mut source = SineSource::new(cfg.sample_rate, cfg.channels, freq);
    let mut codec = PcmS16Codec::default();
    let frame_len = cfg.samples_per_channel() * cfg.channels as usize;
    let mut pcm = vec![0.0f32; frame_len];
    let mut payload = Vec::new();
    let frames = (seconds * 1000.0 / cfg.frame_ms as f32) as u32;
    let mut rng = 0x2545_F491_4F6C_DD1Du64; // xorshift; no dependency needed
    let mut dropped = 0u32;

    println!("sending {seconds}s of {freq} Hz to {target} ({frames} frames of {} ms)", cfg.frame_ms);
    let mut ticker = Ticker::new(Duration::from_millis(cfg.frame_ms as u64));
    for seq in 0..frames {
        source.read(&mut pcm)?;
        codec.encode(&pcm, &mut payload);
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
            socket.send(&header.encode_packet(&payload))?;
        }
        ticker.wait();
    }
    println!("done: {frames} frames, {dropped} dropped on purpose");
    Ok(())
}

fn receive(args: &[String]) -> Result<()> {
    let bind: String = opt(args, "--bind", format!("0.0.0.0:{DEFAULT_PORT}"))?;
    let buffer_ms: usize = opt(args, "--buffer-ms", 40)?;

    let cfg = StreamConfig::default();
    let frame_period = Duration::from_millis(cfg.frame_ms as u64);
    let frame_len = cfg.samples_per_channel() * cfg.channels as usize;

    let socket = UdpSocket::bind(&bind)?;
    socket.set_nonblocking(true)?;
    let mut jitter = JitterBuffer::new(buffer_ms / cfg.frame_ms as usize);
    let mut codec = PcmS16Codec::default();
    let mut pcm = Vec::with_capacity(frame_len);
    let mut buf = [0u8; 65_536];
    let mut peak = 0.0f32;

    println!("listening on {bind} (jitter buffer {buffer_ms} ms); Ctrl-C to stop");
    let mut ticker = Ticker::new(frame_period);
    let mut last_report = Instant::now();
    loop {
        // Drain everything that arrived since the last tick.
        loop {
            match socket.recv(&mut buf) {
                Ok(n) => match AudioHeader::decode_packet(&buf[..n]) {
                    Ok((h, payload)) => {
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

        // Playout clock: one frame per period. Until playback backends exist,
        // the decoded audio is only measured (peak level), not played.
        pcm.clear();
        match jitter.pop() {
            Playout::Buffering => {}
            Playout::Frame { payload, .. } => codec.decode(&payload, &mut pcm),
            Playout::Missing { .. } => codec.conceal(frame_len, &mut pcm),
        }
        peak = pcm.iter().fold(peak, |p, s| p.max(s.abs()));

        if last_report.elapsed() >= Duration::from_secs(1) {
            let s = jitter.stats();
            println!(
                "rx={} played={} concealed={} late={} dup={} resets={} depth={} peak={:.2}",
                s.received, s.played, s.missing, s.late, s.duplicate, s.resets, jitter.depth(), peak
            );
            peak = 0.0;
            last_report = Instant::now();
        }
        ticker.wait();
    }
}
