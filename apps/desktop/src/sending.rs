//! Sending this PC's audio: runs `echosync_sender::run` on a thread and
//! turns its events into messages for the window.

use crate::lang::tr;
use crate::state::{App, Found, SenderRun, UiInput};
use crate::{auto_mode, pairing, qr_svg, show_window, tray};
use echosync_audio::CaptureConfig;
use echosync_net::{Fingerprint, NetError};
use echosync_proto::{PlaybackMode, RejectReason};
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
    let chosen = inner.settings.receiver.clone();
    // A fixed mode, or live until the players are asked (on the thread
    // below: it takes a moment).
    let fixed_mode = inner.settings.fixed_mode();
    let told = inner.settings.players_know_latency();
    let mut opts = SenderOptions {
        target: inner.settings.receiver.clone(),
        name: state.name.clone(),
        source: Source::System(CaptureConfig {
            device: inner.settings.capture_device.clone(),
            app: inner.settings.capture_app.clone(),
            own_output: inner.settings.own_output(),
            ..CaptureConfig::default()
        }),
        mode: fixed_mode.unwrap_or(PlaybackMode::Live),
        ..SenderOptions::default()
    };
    inner.sender = Some(SenderRun {
        id,
        controls: controls.clone(),
        input: tx,
        connected: None,
        pairing: false,
        mode: opts.mode,
        volume: None,
    });
    drop(inner);

    let app2 = app.clone();
    std::thread::Builder::new()
        .name("sender".into())
        .spawn(move || {
            let state = app2.state::<App>();
            if fixed_mode.is_none() {
                opts.mode = auto_mode::starting_mode(told);
                let mut inner = state.lock();
                if let Some(s) = inner.sender.as_mut().filter(|s| s.id == id) {
                    s.mode = opts.mode;
                }
            }
            let mut host = Gui::new(app2.clone(), "sender", id, rx, controls.clone());
            let result = state.trust().map_err(Problem::other).and_then(|mut trust| {
                echosync_sender::run(opts, &state.identity, &mut trust, &controls, &mut host)
                    .map_err(|e| describe(e, chosen.as_deref(), &state.lock().found))
            });
            {
                let mut inner = state.lock();
                if inner.sender.as_ref().is_some_and(|s| s.id == id) {
                    inner.sender = None;
                }
            }
            let _ = app2.emit(
                "sender",
                match result.err() {
                    None => json!({ "kind": "stopped" }),
                    Some(p) => json!({ "kind": "stopped", "error": p.text, "help": p.help }),
                },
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

/// Sends to this device (its "Send" button). If it is the one playing here,
/// it stops once we connect: the direction is reversed.
pub fn send_to(app: &AppHandle, name: String) {
    crate::choose_receiver(app, Some(name));
    start(app);
}

/// Passes a PIN or a confirmation to whichever shows the pairing panel.
pub fn input(app: &AppHandle, input: UiInput) {
    let state = app.state::<App>();
    let inner = state.lock();
    if let Some(p) = &inner.pairing {
        let _ = p.input.send(input);
    } else if let Some(s) = &inner.sender {
        let _ = s.input.send(input);
    }
}

/// The window and the tray show the new state.
pub fn changed(app: &AppHandle) {
    tray::refresh(app);
    let _ = app.emit("state", ());
}

/// Why sending ended, in words for the window.
#[derive(Debug, PartialEq)]
struct Problem {
    text: String,
    /// The "Help" section says more.
    help: bool,
}

impl Problem {
    fn other(text: String) -> Self {
        Self { text, help: false }
    }
}

/// Names the likely cause: `chosen` is the device picked (`None`:
/// automatic), `found` those that say on the network that they receive.
fn describe(e: echosync_sender::Error, chosen: Option<&str>, found: &[Found]) -> Problem {
    let help = |text: String| Problem { text, help: true };
    match e.downcast_ref::<SendError>() {
        Some(SendError::NoReceiver) => help(tr!("problem.no_receiver")),
        Some(SendError::NoAnswer { name, .. } | SendError::NotFound(name)) => {
            let name = chosen.unwrap_or(name);
            let receiving = found.iter().any(|f| f.name.eq_ignore_ascii_case(name));
            help(if receiving {
                tr!("problem.no_answer", name = name)
            } else {
                tr!("problem.not_receiving", name = name)
            })
        }
        Some(SendError::SeveralReceivers(_)) => Problem::other(tr!("problem.several")),
        _ => match e.downcast_ref::<NetError>() {
            Some(NetError::Rejected(r)) => Problem {
                text: rejected(r),
                help: *r == RejectReason::NotPaired,
            },
            _ => Problem::other(e.to_string()),
        },
    }
}

/// Why the other device refused, in words.
pub fn rejected(r: &RejectReason) -> String {
    match r {
        RejectReason::NotPaired => tr!("problem.not_paired"),
        RejectReason::PairingClosed => tr!("problem.pairing_closed"),
        RejectReason::WrongPin => tr!("problem.wrong_pin"),
        RejectReason::TooManyAttempts => tr!("problem.many_pins"),
        RejectReason::VersionMismatch(_) => tr!("problem.version"),
        // Dealt with while pairing.
        RejectReason::InviteReady => r.to_string(),
    }
}

/// The name of a mode, as the window shows it.
pub fn mode_name(mode: PlaybackMode) -> String {
    match mode {
        PlaybackMode::Media => tr!("mode.media"),
        PlaybackMode::Live => tr!("mode.live"),
    }
}

/// The [`Host`] of a sender or a pairing: the window.
pub struct Gui {
    app: AppHandle,
    /// The window's event channel: "sender" or "pairing".
    channel: &'static str,
    id: u64,
    input: mpsc::Receiver<UiInput>,
    controls: Arc<Controls>,
}

impl Gui {
    pub fn new(
        app: AppHandle,
        channel: &'static str,
        id: u64,
        input: mpsc::Receiver<UiInput>,
        controls: Arc<Controls>,
    ) -> Self {
        Self {
            app,
            channel,
            id,
            input,
            controls,
        }
    }

    fn emit(&self, v: Value) {
        let _ = self.app.emit(self.channel, v);
    }

    /// Changes this sender's entry (a pairing has none).
    fn update(&self, change: impl FnOnce(&mut SenderRun)) {
        let state = self.app.state::<App>();
        let mut inner = state.lock();
        if let Some(s) = inner.sender.as_mut().filter(|s| s.id == self.id) {
            change(s);
        }
        drop(inner);
        changed(&self.app);
    }
}

impl Host for Gui {
    fn event(&mut self, event: Event) {
        if let Event::NotPaired {
            forgot_us: Some(fp),
            ..
        } = &event
        {
            let state = self.app.state::<App>();
            state.lock().set_forgot_us(*fp, true);
            changed(&self.app);
        }
        match &event {
            // Something to scan or type: bring the window up.
            Event::PairingCode { .. } | Event::NotPaired { .. } => {
                if self.channel == "sender" {
                    // One panel: this sender's code takes it over.
                    pairing::stop(&self.app);
                    self.update(|s| s.pairing = true);
                }
                show_window(&self.app)
            }
            Event::Connected {
                name, fingerprint, ..
            } => {
                let state = self.app.state::<App>();
                state.lock().set_forgot_us(*fingerprint, false);
                self.update(|s| {
                    s.connected = Some((name.clone(), *fingerprint));
                    s.pairing = false;
                })
            }
            Event::ConnectionLost(_) => self.update(|s| {
                s.connected = None;
                s.volume = None;
            }),
            Event::Volume(v) => {
                let v = *v;
                self.update(|s| s.volume = Some(v))
            }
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
        Event::Looking { name: Some(n) } => log("info", tr!("log.looking_for", name = n)),
        Event::Looking { name: None } => log("info", tr!("log.looking")),
        Event::TryingLastAddress { name, addr } => {
            log("info", tr!("log.last_address", name = name, addr = addr))
        }
        Event::Connecting { target, reconnect } => log(
            "connecting",
            if reconnect {
                tr!("log.reconnecting", name = target)
            } else {
                tr!("log.connecting", name = target)
            },
        ),
        Event::ReconnectFailed(e) => log("info", e),
        Event::NotPaired {
            name, forgot_us, ..
        } => json!({
            "kind": "not-paired",
            "receiver": name,
            "text": if forgot_us.is_some() {
                tr!("log.removed_us", name = name)
            } else {
                tr!("log.not_paired", name = name)
            },
        }),
        Event::PinRejected(r) => log("pin-rejected", rejected(&r)),
        Event::PairingCode {
            link,
            lifetime,
            reason,
        } => json!({
            "kind": "code",
            "qr": qr_svg(&link),
            "link": link,
            "minutes": lifetime.as_secs() / 60,
            "renewed": reason == CodeReason::Renewed,
            "receiver": match &reason {
                CodeReason::ForReceiver(r) => Some(r.clone()),
                _ => None,
            },
            "text": match reason {
                CodeReason::Pairing => tr!("pair.scan"),
                CodeReason::NoPairedReceiver => tr!("pair.scan_first"),
                // After the "not-paired" event, which says why.
                CodeReason::ForReceiver(_) => tr!("pair.scan_receiver"),
                CodeReason::Renewed => tr!("pair.renewed"),
            },
        }),
        Event::ScanReportsUnavailable(e) => log("info", tr!("log.no_scan_reports", why = e)),
        Event::PinPrompt { receiver } => json!({ "kind": "pin-prompt", "receiver": receiver }),
        Event::BadPin => log("pin-rejected", tr!("pair.six_digits")),
        Event::PinNeedsOneReceiver { found } => log(
            "pin-rejected",
            if found == 0 {
                tr!("pair.no_computer")
            } else {
                tr!("pair.several")
            },
        ),
        Event::Scanned { name } => log("info", tr!("log.scanned", name = name)),
        Event::FoundPaired { name } => log("info", tr!("log.found_paired", name = name)),
        Event::PairingFailed { name, error } => log(
            "pin-rejected",
            tr!("pair.failed_with", name = name, why = error),
        ),
        Event::Connected {
            name,
            addr,
            rtt,
            newly_paired,
            ..
        } => {
            let ms = format!("{:.1}", rtt.as_secs_f64() * 1e3);
            let text = if newly_paired {
                tr!("log.paired_with", name = name, addr = addr, ms = ms)
            } else {
                tr!("log.connected", name = name, addr = addr, ms = ms)
            };
            json!({ "kind": "connected", "receiver": name, "text": text })
        }
        Event::SourceStarted => log("info", tr!("log.capturing")),
        Event::Streaming {
            codec, frame_ms, ..
        } => log(
            "info",
            tr!(
                "log.streaming",
                codec = format!("{codec:?}"),
                frame = frame_ms
            ),
        ),
        Event::Mode(m) => log("info", tr!("log.mode", mode = mode_name(m))),
        // In the state.
        Event::Volume(_) => json!({ "kind": "ignore" }),
        Event::Adapted { loss_pct, settings } => log(
            "info",
            tr!(
                "log.adapted",
                loss = format!("{loss_pct:.1}"),
                kbps = settings.bitrate / 1000
            ),
        ),
        Event::FrameTooLarge { bytes, max } => {
            log("info", tr!("log.too_large", bytes = bytes, max = max))
        }
        Event::Stats(s) => json!({
            "kind": "stats",
            "kbps": s.kbps.round(),
            "rttMs": (s.link.rtt.as_secs_f64() * 1e4).round() / 10.0,
            "lossPct": s.loss_pct,
            "latencyMs": s.latency.map(|l| l.as_millis() as u64),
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
        Event::ConnectionLost(why) => log("lost", tr!("log.lost", why = why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_answer_names_the_likely_cause() {
        let no_answer = || -> echosync_sender::Error {
            SendError::NoAnswer {
                name: "Living room".into(),
                addr: "192.168.1.20:47000".parse().unwrap(),
            }
            .into()
        };
        let off = describe(no_answer(), Some("Living room"), &[]);
        assert!(off.text.contains("is not receiving"), "{}", off.text);
        assert!(off.help);
        let found = [Found {
            name: "living room".into(),
            fingerprint: None,
            paired: true,
        }];
        let blocked = describe(no_answer(), None, &found);
        assert!(blocked.text.contains("does not answer"), "{}", blocked.text);
        for p in [off, blocked] {
            assert!(!p.text.to_lowercase().contains("firewall"), "{}", p.text);
        }
    }
}
