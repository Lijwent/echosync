//! Sending this PC's audio: runs `echosync_sender::run` on a thread and
//! turns its events into messages for the window.

use crate::state::{App, SenderRun, UiInput};
use crate::{qr_svg, show_window, tray};
use echosync_audio::CaptureConfig;
use echosync_net::Fingerprint;
use echosync_sender::{CodeReason, Controls, Event, Host, SendError, SenderOptions, Source, Typed};
use serde_json::{json, Value};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// Starts sending, unless already sending.
pub fn start(app: &AppHandle) {
    let state = app.state::<App>();
    let mut inner = state.lock();
    if inner.sender.is_some() {
        return;
    }
    let id = inner.next_id();
    let controls = Arc::new(Controls::new());
    let (tx, rx) = mpsc::channel();
    let opts = SenderOptions {
        target: inner.settings.receiver.clone(),
        name: state.name.clone(),
        source: Source::System(CaptureConfig {
            device: inner.settings.capture_device.clone(),
            app: inner.settings.capture_app.clone(),
            ..CaptureConfig::default()
        }),
        mode: inner.settings.mode(),
        ..SenderOptions::default()
    };
    inner.sender = Some(SenderRun {
        id,
        controls: controls.clone(),
        input: tx,
        connected: None,
    });
    drop(inner);

    let app2 = app.clone();
    std::thread::Builder::new()
        .name("sender".into())
        .spawn(move || {
            let state = app2.state::<App>();
            let mut host = Gui {
                app: app2.clone(),
                id,
                input: rx,
                controls: controls.clone(),
            };
            let result = state.trust().and_then(|mut trust| {
                echosync_sender::run(opts, &state.identity, &mut trust, &controls, &mut host)
                    .map_err(describe)
            });
            {
                let mut inner = state.lock();
                if inner.sender.as_ref().is_some_and(|s| s.id == id) {
                    inner.sender = None;
                }
            }
            let _ = app2.emit(
                "sender",
                json!({ "kind": "stopped", "error": result.err() }),
            );
            changed(&app2);
        })
        .expect("spawn the sender thread");
    changed(app);
}

/// Stops sending (the thread ends on its own, within a frame).
pub fn stop(app: &AppHandle) {
    if let Some(s) = app.state::<App>().lock().sender.take() {
        s.controls.stop();
    }
    changed(app);
}

/// Restarts a running sender, e.g. for another receiver.
pub fn restart(app: &AppHandle) {
    let running = app.state::<App>().lock().sender.is_some();
    if running {
        stop(app);
        start(app);
    }
}

/// Passes a PIN or a confirmation to the running sender.
pub fn input(app: &AppHandle, input: UiInput) {
    if let Some(s) = &app.state::<App>().lock().sender {
        let _ = s.input.send(input);
    }
}

/// The window and the tray show the new state.
pub fn changed(app: &AppHandle) {
    tray::refresh(app);
    let _ = app.emit("state", ());
}

/// An error in words for the window.
fn describe(e: echosync_sender::Error) -> String {
    match e.downcast_ref::<SendError>() {
        Some(SendError::NoReceiver) => {
            "No receiver found on the network. Start EchoSync on the other device.".into()
        }
        Some(SendError::SeveralReceivers(_)) => {
            "Several receivers found: pick one under \"Send to\".".into()
        }
        _ => e.to_string(),
    }
}

/// The sender's [`Host`]: the window.
struct Gui {
    app: AppHandle,
    id: u64,
    input: mpsc::Receiver<UiInput>,
    controls: Arc<Controls>,
}

impl Gui {
    fn emit(&self, v: Value) {
        let _ = self.app.emit("sender", v);
    }

    fn set_connected(&self, name: Option<String>) {
        let state = self.app.state::<App>();
        let mut inner = state.lock();
        if let Some(s) = inner.sender.as_mut().filter(|s| s.id == self.id) {
            s.connected = name;
        }
        drop(inner);
        changed(&self.app);
    }
}

impl Host for Gui {
    fn event(&mut self, event: Event) {
        match &event {
            // Something to scan or type: bring the window up.
            Event::PairingCode { .. } | Event::NotPaired { .. } => show_window(&self.app),
            Event::Connected { name, .. } => self.set_connected(Some(name.clone())),
            Event::ConnectionLost(_) => self.set_connected(None),
            _ => {}
        }
        self.emit(sender_event(event));
    }

    fn interactive(&self) -> bool {
        true
    }

    fn typed(&mut self, wait: Duration) -> Typed {
        match self.input.recv_timeout(wait) {
            Ok(UiInput::Pin(p)) => Typed::Line(p),
            Ok(UiInput::Confirm(_)) | Err(mpsc::RecvTimeoutError::Timeout) => Typed::Nothing,
            Err(mpsc::RecvTimeoutError::Disconnected) => Typed::Closed,
        }
    }

    fn confirm_pairing(&mut self, receiver: &str, fingerprint: &Fingerprint) -> bool {
        show_window(&self.app);
        self.emit(json!({
            "kind": "confirm",
            "receiver": receiver,
            "fingerprint": fingerprint.short(),
        }));
        while !self.controls.stopped() {
            match self.input.recv_timeout(Duration::from_millis(200)) {
                Ok(UiInput::Confirm(yes)) => return yes,
                Ok(UiInput::Pin(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        false
    }
}

/// A sender event as the window takes it: `kind`, a line for the log
/// (`text`), and the fields the window uses.
fn sender_event(event: Event) -> Value {
    let log = |kind: &str, text: String| json!({ "kind": kind, "text": text });
    match event {
        Event::Looking { name: Some(n) } => log("info", format!("Looking for {n}…")),
        Event::Looking { name: None } => log("info", "Looking for receivers…".into()),
        Event::TryingLastAddress { name, addr } => log(
            "info",
            format!("{name} not found on the network; trying its last address {addr}"),
        ),
        Event::Connecting { target, reconnect } => log(
            "connecting",
            format!(
                "{} {target}…",
                if reconnect { "Reconnecting to" } else { "Connecting to" }
            ),
        ),
        Event::ReconnectFailed(e) => log("info", e),
        Event::NotPaired { name, .. } => json!({
            "kind": "not-paired",
            "receiver": name,
            "text": format!("{name} is not paired with this PC yet."),
        }),
        Event::PinRejected(r) => log("pin-rejected", r.to_string()),
        Event::PairingCode {
            link,
            lifetime,
            reason,
        } => json!({
            "kind": "code",
            "qr": qr_svg(&link),
            "link": link,
            "minutes": lifetime.as_secs() / 60,
            "receiver": match &reason {
                CodeReason::ForReceiver(r) => Some(r.clone()),
                _ => None,
            },
            "text": match reason {
                CodeReason::NoPairedReceiver => "No paired receiver here yet: scan this PC's code \
                    with the EchoSync app, or type the PIN a receiver shows.".to_string(),
                CodeReason::ForReceiver(r) => format!("Scan this code on {r}, or type the PIN it shows."),
                CodeReason::Renewed => "New code (the previous one still works for a few minutes).".into(),
            },
        }),
        Event::ScanReportsUnavailable(e) => log(
            "info",
            format!("Receivers cannot report a scan directly ({e}); they are checked instead."),
        ),
        Event::PinPrompt { receiver } => json!({
            "kind": "pin-prompt",
            "receiver": receiver,
            "text": format!("Enter the PIN shown on {receiver}, or scan the code."),
        }),
        Event::BadPin => log("pin-rejected", "A PIN has 6 digits.".into()),
        Event::PinNeedsOneReceiver { found } => log(
            "pin-rejected",
            format!(
                "{} unpaired receivers found: scan the code, or pick the receiver under \"Send to\".",
                if found == 0 { "No" } else { "Several" }
            ),
        ),
        Event::Scanned { name } => log("info", format!("{name} scanned the code; pairing…")),
        Event::FoundPaired { name } => log("info", format!("Found {name}, paired before.")),
        Event::PairingFailed { name, error } => {
            log("pin-rejected", format!("Pairing with {name} failed: {error}"))
        }
        Event::Connected {
            name,
            addr,
            rtt,
            newly_paired,
            ..
        } => json!({
            "kind": "connected",
            "receiver": name,
            "text": format!(
                "{} {name} ({addr}), round trip {:.1} ms",
                if newly_paired { "Paired with" } else { "Connected to" },
                rtt.as_secs_f64() * 1e3
            ),
        }),
        Event::SourceStarted => log("info", "Capturing this PC's audio output.".into()),
        Event::Streaming {
            codec,
            frame_ms,
            mode,
            bitrate,
        } => log(
            "info",
            format!(
                "Streaming {codec:?}, {frame_ms} ms frames, {} mode{}",
                mode.as_str(),
                bitrate.map_or(String::new(), |b| format!(", {} kbps", b / 1000))
            ),
        ),
        Event::Mode(m) => log("info", format!("Mode: {}", m.as_str())),
        Event::Adapted { loss_pct, settings } => log(
            "info",
            format!(
                "Loss {loss_pct:.1}%: bitrate {} kbps",
                settings.bitrate / 1000
            ),
        ),
        Event::FrameTooLarge { bytes, max } => log(
            "info",
            format!("A {bytes}-byte frame did not fit in a {max}-byte datagram and was lost."),
        ),
        Event::Stats(s) => json!({
            "kind": "stats",
            "kbps": s.kbps.round(),
            "rttMs": (s.link.rtt.as_secs_f64() * 1e4).round() / 10.0,
            "lossPct": s.loss_pct,
            "buffered": s.capture.map(|c| c.buffered.as_millis() as u64),
            "receiver": s.report.map(|r| json!({
                "levelMs": r.buffer_level_ms,
                "targetMs": r.buffer_target_ms,
                "jitterMs": r.jitter_us as f64 / 1000.0,
                "concealed": r.concealed,
                "underruns": r.underruns,
                "driftPpm": r.drift_ppm,
            })),
        }),
        Event::ConnectionLost(why) => log("lost", format!("Connection lost: {why}")),
    }
}
