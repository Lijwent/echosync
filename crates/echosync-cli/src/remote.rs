//! Finding, pairing with and connecting to other devices (M3): the parts of
//! the CLI that talk to people (PIN prompts, QR codes, device lists). The
//! work itself is in `echosync-sender` and `echosync-receiver`.

use crate::{flag, opt, Result};
use echosync_net::{
    browse, config_dir, default_device_name, Fingerprint, Identity, TrustStore, TRUST_FILE,
};
use echosync_sender::{is_paired, CodeReason, Event, Host, Typed};
use std::io::Write;
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::time::Duration;

pub fn load_identity() -> Result<(Identity, TrustStore)> {
    let dir = config_dir();
    let id = Identity::load_or_create(&dir)?;
    let trust = TrustStore::load(&dir.join(TRUST_FILE))?;
    Ok((id, trust))
}

pub fn device_name(args: &[String]) -> Result<String> {
    let n: String = opt(args, "--name", String::new())?;
    Ok(if n.is_empty() {
        default_device_name()
    } else {
        n
    })
}

/// Prints `link` as a QR code.
fn print_qr(link: &str) {
    if let Ok(code) = qrcode::QrCode::new(link.as_bytes()) {
        use qrcode::render::unicode::Dense1x2;
        // Light modules drawn as blocks: reads correctly on dark terminals.
        let img = code
            .render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        println!("{img}");
    }
}

/// Prints the PIN and the link, for a sender on another computer. No QR
/// code: only phones scan, and they scan the code of [`pair`] or `send`.
pub fn show_pairing(pin: &str, link: Option<&str>, fp: &Fingerprint) {
    println!();
    println!("  Pairing open. On the other computer, run `echosync send` and enter this PIN:");
    println!();
    println!("        {} {}", &pin[..3], &pin[3..]);
    println!();
    if let Some(link) = link {
        println!("  or: echosync send '{link}'");
    }
    println!("  To pair a phone, run `echosync pair` and scan its code with the phone.");
    println!("  This device: {}", fp.short());
    println!();
}

/// Lines typed on the terminal, read by one thread for the whole process:
/// a PIN prompt can then also give up waiting (the receiver scanned our
/// code) without leaving a second reader behind to swallow the next line.
fn stdin_lines() -> &'static std::sync::Mutex<std::sync::mpsc::Receiver<String>> {
    static LINES: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Receiver<String>>> =
        std::sync::OnceLock::new();
    LINES.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                if line.is_err() || tx.send(line.unwrap_or_default()).is_err() {
                    break;
                }
            }
        });
        std::sync::Mutex::new(rx)
    })
}

/// `send` on a terminal: prints what the sender does, reads PINs and
/// confirmations typed in.
pub struct Terminal {
    /// Stdin is a terminal.
    pub interactive: bool,
    /// What is being sent, printed when the source starts.
    pub source: String,
}

impl Terminal {
    /// Prints the code for a receiver to scan.
    fn show_code(link: &str, lifetime: Duration) {
        println!();
        print_qr(link);
        println!("  Scan this with the EchoSync app on the phone (\"Pair a device\"),");
        println!("  or on another computer: echosync receive --invite '{link}'");
        println!(
            "  The code changes every {} minutes.",
            lifetime.as_secs() / 60
        );
        println!();
    }
}

impl Host for Terminal {
    fn event(&mut self, event: Event) {
        match event {
            Event::Looking { name: Some(name) } => println!("looking for receiver {name:?}..."),
            Event::Looking { name: None } => println!("looking for receivers on the network..."),
            Event::TryingLastAddress { name, addr } => {
                println!("{name} not found on the network; trying its last address {addr}")
            }
            Event::Connecting {
                target,
                reconnect: false,
            } => println!("connecting to {target}..."),
            Event::Connecting {
                target,
                reconnect: true,
            } => println!("reconnecting to {target}..."),
            Event::ReconnectFailed(e) => println!("  {e}"),
            Event::NotPaired {
                name,
                addr,
                forgot_us: None,
            } => println!("{name} ({addr}) is not paired with this device yet."),
            Event::NotPaired { name, addr, .. } => {
                println!("{name} ({addr}) has removed this device from its paired devices.")
            }
            Event::PinRejected(r) => println!("{r}"),
            Event::PairingCode {
                link,
                lifetime,
                reason,
            } => match reason {
                CodeReason::NoPairedReceiver | CodeReason::Pairing => {
                    if reason == CodeReason::NoPairedReceiver {
                        println!(
                            "No paired receiver here yet: pair one by scanning this device's code."
                        );
                    }
                    Self::show_code(&link, lifetime);
                    if self.interactive {
                        println!("  Or type the PIN a receiver shows. Waiting...");
                    } else {
                        println!("  Waiting...");
                    }
                }
                CodeReason::ForReceiver(_) => Self::show_code(&link, lifetime),
                CodeReason::Renewed => {
                    println!("\nNew code (the previous one still works for a few minutes):");
                    Self::show_code(&link, lifetime);
                }
            },
            Event::ScanReportsUnavailable(e) => {
                println!("note: receivers cannot report a scan directly ({e})")
            }
            Event::PinPrompt { receiver } => {
                print!("Enter the PIN shown on {receiver}, or scan the code: ");
                let _ = std::io::stdout().flush();
            }
            Event::BadPin => println!("a PIN has 6 digits"),
            Event::PinNeedsOneReceiver { found } => println!(
                "{} receivers found: pair by scanning the code, or run `echosync send NAME`",
                if found == 0 { "no" } else { "several" }
            ),
            Event::Scanned { name } => {
                if self.interactive {
                    println!();
                }
                println!("{name} scanned the code; pairing...")
            }
            Event::FoundPaired { name } => println!("found {name}, paired before"),
            Event::PairingFailed { name, error } => println!("pairing with {name} failed: {error}"),
            Event::Connected {
                name,
                addr,
                fingerprint,
                rtt,
                newly_paired,
            } => println!(
                "{} {name} ({addr}, {}), rtt {:.1} ms",
                if newly_paired {
                    "paired with"
                } else {
                    "connected to"
                },
                fingerprint.short(),
                rtt.as_secs_f64() * 1e3
            ),
            Event::SourceStarted => println!("{}", self.source),
            Event::Streaming {
                codec,
                frame_ms,
                mode,
                bitrate,
            } => println!(
                "streaming: {codec:?}, {frame_ms} ms frames, {} mode{}",
                mode.as_str(),
                bitrate.map_or(String::new(), |b| format!(", {} kbps target", b / 1000))
            ),
            Event::Mode(m) => println!("mode: {}", m.as_str()),
            Event::Volume(v) => println!("receiver volume: {v} %"),
            Event::Adapted { loss_pct, settings } => println!(
                "adapt: loss {loss_pct:.1}% -> bitrate {} kbps, expected loss {}%",
                settings.bitrate / 1000,
                settings.expected_loss_pct
            ),
            Event::FrameTooLarge { bytes, max } => {
                eprintln!("warning: {bytes}-byte frame exceeds the {max}-byte datagram limit")
            }
            Event::Stats(s) => print_stats(&s),
            Event::ConnectionLost(why) => println!("connection lost: {why}"),
        }
    }

    fn interactive(&self) -> bool {
        self.interactive
    }

    fn typed(&mut self, wait: Duration) -> Typed {
        let lines = stdin_lines().lock().unwrap();
        if wait.is_zero() {
            match lines.try_recv() {
                Ok(l) => Typed::Line(l),
                Err(TryRecvError::Empty) => Typed::Nothing,
                Err(TryRecvError::Disconnected) => Typed::Closed,
            }
        } else {
            match lines.recv_timeout(wait) {
                Ok(l) => Typed::Line(l),
                Err(RecvTimeoutError::Timeout) => Typed::Nothing,
                Err(RecvTimeoutError::Disconnected) => Typed::Closed,
            }
        }
    }

    fn confirm_pairing(&mut self, receiver: &str, fingerprint: &Fingerprint) -> bool {
        let question = format!(
            "\n{receiver} ({}) scanned this device's code. Pair with it?",
            fingerprint.short()
        );
        if !self.interactive {
            println!("{question} yes (no terminal)");
            return true;
        }
        print!("{question} [Y/n] ");
        let _ = std::io::stdout().flush();
        let answer = stdin_lines().lock().unwrap().recv().unwrap_or_default();
        let yes = !answer.trim().to_ascii_lowercase().starts_with('n');
        if !yes {
            println!("Not paired; still waiting for a scan.");
        }
        yes
    }
}

/// The sender's line once a second (parsed by `tools/soak_report.py`).
fn print_stats(s: &echosync_sender::Stats) {
    let capture_info = match &s.capture {
        Some(c) => {
            let total = (c.stats.captured + c.stats.silence_filled).max(1) as f32;
            format!(
                " | capture: captured={:.0}% silence-filled={:.0}% buffered={}ms dropped={} overrun={}",
                100.0 * c.stats.captured as f32 / total,
                100.0 * c.stats.silence_filled as f32 / total,
                c.buffered.as_millis(),
                c.stats.dropped_for_latency,
                c.stats.overrun
            )
        }
        None => String::new(),
    };
    let receiver_info = match &s.report {
        Some(r) => format!(
            " | receiver: concealed={} underrun={} dev-underrun={}ms jitter={:.1}ms \
             buffer={}/{}ms drift={:+}ppm gaps={}/{}/{}ms{} latency={}ms device={}ms",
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
            s.loss_pct
                .map_or(String::new(), |l| format!(" loss={l:.1}%")),
            s.latency.map_or(0, |l| l.as_millis()),
            r.device_ms
        ),
        None => " | receiver: no report yet".to_string(),
    };
    // Congestion state: shows whether QUIC ever throttles the stream
    // (unsent = queued but not sent yet, or dropped as stale).
    let link = s.link;
    println!(
        "sent={} rate={:.0}kbps send-gap={}ms rtt={:.1}ms | link: cwnd={}KB lost={} \
         congestion={} unsent={}{capture_info}{receiver_info}",
        s.sent,
        s.kbps,
        s.send_gap.as_millis(),
        link.rtt.as_secs_f64() * 1e3,
        link.cwnd / 1024,
        link.lost_packets,
        link.congestion_events,
        link.datagrams_queued.saturating_sub(link.datagrams_sent),
    );
}

/// `echosync pair`: shows this device's code for a phone to scan, and pairs
/// without sending anything.
pub fn pair(args: &[String]) -> Result<()> {
    let (identity, mut trust) = load_identity()?;
    let mut terminal = Terminal {
        interactive: std::io::IsTerminal::is_terminal(&std::io::stdin()),
        source: String::new(),
    };
    let controls = echosync_sender::Controls::new();
    let name = device_name(args)?;
    if let Some(p) = echosync_sender::pair(&name, &identity, &mut trust, &controls, &mut terminal)
        .map_err(|e| e as Box<dyn std::error::Error>)?
    {
        println!(
            "paired with {} ({}); either device can now send to the other",
            p.name,
            p.fingerprint.short()
        );
    }
    Ok(())
}

/// `echosync discover`: lists receivers on the network.
pub fn discover(args: &[String]) -> Result<()> {
    let seconds: f32 = opt(args, "--seconds", 3.0)?;
    let (_, trust) = load_identity()?;
    println!("looking for receivers for {seconds} s...");
    let found = browse(Duration::from_secs_f32(seconds), |_| false)?;
    if found.is_empty() {
        println!("none found");
    }
    for d in found {
        let addrs: Vec<String> = d.addrs.iter().map(|a| a.to_string()).collect();
        println!(
            "  {:<24} {:<20} {}  {}",
            d.name,
            d.fingerprint.map_or("?".into(), |f| f.short()),
            if is_paired(&trust, &d) {
                "paired  "
            } else {
                "unpaired"
            },
            addrs.join(", ")
        );
    }
    Ok(())
}

/// `echosync devices [--forget NAME|ID]`: this device's identity and its
/// paired devices.
pub fn devices(args: &[String]) -> Result<()> {
    let (id, mut trust) = load_identity()?;
    let forget: String = opt(args, "--forget", String::new())?;
    if !forget.is_empty() {
        let n = trust.forget(&forget)?;
        println!("forgot {n} device(s) matching {forget:?}");
    }
    println!(
        "this device: {} ({})",
        default_device_name(),
        id.fingerprint.short()
    );
    println!("config: {}", config_dir().display());
    if flag(args, "--full") {
        println!("fingerprint: {}", id.fingerprint);
    }
    if trust.peers().is_empty() {
        println!("no paired devices");
    }
    for p in trust.peers() {
        println!(
            "  {:<24} {}  {}",
            p.name,
            p.fingerprint.short(),
            p.last_addr.map_or(String::new(), |a| a.to_string())
        );
    }
    Ok(())
}
