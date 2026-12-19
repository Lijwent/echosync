//! Receiving on this PC: runs `echosync_receiver::run` on a thread, playing
//! to the chosen output, and turns its events into messages for the window.

use crate::sending::changed;
use crate::state::{App, ReceiverRun};
use crate::{pairing, sending};
use echosync_audio::{open_system_playback, PlaybackConfig};
use echosync_net::{Fingerprint, Invite};
use echosync_proto::StreamConfig;
use echosync_receiver::{Controls, Event, PairAtStart, ReceiverOptions};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// How long a new receiver waits for the previous one to let go of the port.
const PREVIOUS_STOP_WAIT: Duration = Duration::from_secs(3);

/// Starts receiving, unless already receiving.
pub fn start(app: &AppHandle) {
    let state = app.state::<App>();
    let mut inner = state.lock();
    if inner.receiver.is_some() {
        return;
    }
    let id = inner.next_id();
    let device = inner.settings.playback_device.clone();
    let port = inner.settings.port;
    let controls = Arc::new(Controls::new());
    let finished = Arc::new(AtomicBool::new(false));
    let previous = inner.last_receiver.replace(finished.clone());
    inner.receiver = Some(ReceiverRun {
        id,
        controls: controls.clone(),
        playing: None,
    });
    // The pairing panel is open: now there is a PIN to show, too.
    if inner.pairing.is_some() {
        controls.open_pairing();
    }
    drop(inner);

    let app2 = app.clone();
    std::thread::Builder::new()
        .name("receiver".into())
        .spawn(move || {
            // A receiver just stopped (switched off and on, another output)
            // still holds the port for a moment.
            let since = Instant::now();
            while previous
                .as_ref()
                .is_some_and(|p| !p.load(Ordering::Acquire))
                && since.elapsed() < PREVIOUS_STOP_WAIT
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let state = app2.state::<App>();
            let opts = ReceiverOptions {
                bind: ([0, 0, 0, 0], port).into(),
                name: state.name.clone(),
                // Pairing has its own button, with a code for the phone.
                pair: PairAtStart::Never,
                ..ReceiverOptions::default()
            };
            let cfg = StreamConfig::default();
            let result = (|| -> Result<(), String> {
                let trust = state.trust()?;
                let mut out = open_system_playback(PlaybackConfig {
                    sample_rate: cfg.sample_rate,
                    channels: cfg.channels,
                    device,
                    ..PlaybackConfig::default()
                })
                .map_err(|e| format!("cannot open the audio output: {e}"))?;
                let mut on_event = |e: Event| on_event(&app2, id, e);
                echosync_receiver::run(
                    &opts,
                    &state.identity,
                    trust,
                    &mut out,
                    &controls,
                    &mut on_event,
                )
                .map_err(|e| e.to_string())
            })();
            // The port and the output are released.
            finished.store(true, Ordering::Release);
            {
                let mut inner = state.lock();
                if inner.receiver.as_ref().is_some_and(|r| r.id == id) {
                    inner.receiver = None;
                }
            }
            let _ = app2.emit(
                "receiver",
                json!({ "kind": "stopped", "error": result.err() }),
            );
            changed(&app2);
        })
        .expect("spawn the receiver thread");
    changed(app);
    check_firewall(app);
}

/// Looks up whether senders can get in, for the window to show.
pub fn check_firewall(app: &AppHandle) {
    #[cfg(windows)]
    {
        use echosync_net::firewall::{check, Access};
        let app = app.clone();
        std::thread::spawn(move || {
            let port = app.state::<App>().lock().settings.port;
            let problem = match check(port) {
                Ok(Access::NoRule) => Some("no-rule"),
                Ok(Access::Blocked) => Some("blocked"),
                // Not readable: no reason to alarm anyone.
                Ok(Access::Allowed) | Err(_) => None,
            };
            app.state::<App>().lock().firewall = problem;
            changed(&app);
        });
    }
    #[cfg(not(windows))]
    let _ = app;
}

/// Switched on by the user: with nothing paired yet, pairing comes next.
pub fn switch_on(app: &AppHandle) {
    start(app);
    if !app.state::<App>().has_paired_devices() {
        pairing::start(app);
    }
}

pub fn stop(app: &AppHandle) {
    if let Some(r) = app.state::<App>().lock().receiver.take() {
        r.controls.stop();
    }
    changed(app);
}

/// Restarts a running receiver, e.g. on another output (the new one waits
/// for the old one to release the port).
pub fn restart(app: &AppHandle) {
    if app.state::<App>().lock().receiver.is_some() {
        stop(app);
        start(app);
    }
}

/// A sender's code (its `echosync://pair?…` link), pasted in.
pub fn accept_invite(app: &AppHandle, link: &str) -> Result<String, String> {
    let invite = Invite::parse(link.trim()).map_err(|e| e.to_string())?;
    let state = app.state::<App>();
    let inner = state.lock();
    let r = inner
        .receiver
        .as_ref()
        .ok_or("start receiving first".to_string())?;
    let name = invite.name.clone();
    r.controls.accept_invite(invite);
    Ok(name)
}

fn set_playing(app: &AppHandle, id: u64, from: Option<(String, Fingerprint)>) {
    let state = app.state::<App>();
    let mut inner = state.lock();
    // The device this PC sends to now sends here: its user reversed the
    // direction. Both at once would play each other's sound in a loop.
    let reversed = from.as_ref().is_some_and(|(_, fp)| {
        let sending_to = inner.sender.as_ref().and_then(|s| s.connected.as_ref());
        sending_to.is_some_and(|(_, to)| to == fp)
    });
    if let Some((_, fp)) = &from {
        inner.set_forgot_us(*fp, false);
    }
    if let Some(r) = inner.receiver.as_mut().filter(|r| r.id == id) {
        r.playing = from;
    }
    drop(inner);
    if reversed {
        sending::stop(app);
    }
    changed(app);
}

fn on_event(app: &AppHandle, id: u64, event: Event) {
    match &event {
        Event::Connected {
            name, fingerprint, ..
        } => set_playing(app, id, Some((name.clone(), *fingerprint))),
        Event::Disconnected(_) => set_playing(app, id, None),
        // Paired by the PIN shown here: the panel has done its job.
        Event::Paired { fingerprint, .. } => {
            pairing::stop(app);
            let state = app.state::<App>();
            state.lock().set_forgot_us(*fingerprint, false);
            changed(app);
        }
        _ => {}
    }
    let _ = app.emit("receiver", receiver_event(event));
}

fn receiver_event(event: Event) -> Value {
    let log = |kind: &str, text: String| json!({ "kind": kind, "text": text });
    match event {
        Event::MdnsUnavailable(e) => log(
            "info",
            format!("Not discoverable on the network ({e}); senders need this PC's address."),
        ),
        Event::Listening { addr, .. } => log("info", format!("Listening on {addr}.")),
        Event::PairingOpen { pin, retry, .. } => json!({
            "kind": "pairing",
            "pin": pin,
            "text": retry.then_some("Too many wrong PINs: new PIN."),
        }),
        Event::Paired { name, .. } => json!({
            "kind": "paired",
            "text": format!("Paired with {name}."),
        }),
        Event::ScanAnnounced {
            sender,
            error: None,
        } => log(
            "info",
            format!("Told {sender} its code was scanned; confirm there."),
        ),
        Event::ScanAnnounced {
            sender,
            error: Some(e),
        } => log(
            "info",
            format!("Could not reach {sender} directly ({e}); it will find this PC."),
        ),
        Event::Refused { addr, reason } => log("info", format!("Refused {addr}: {reason}")),
        Event::Connected { name, addr, .. } => json!({
            "kind": "connected",
            "sender": name,
            "text": format!("Playing from {name} ({addr})."),
        }),
        Event::Disconnected(why) => log("disconnected", format!("Sender disconnected: {why}")),
        Event::StreamInfo {
            codec,
            frame_ms,
            bitrate,
        } => log(
            "info",
            format!(
                "Stream: {codec:?}, {frame_ms} ms frames{}",
                if bitrate > 0 {
                    format!(", {} kbps", bitrate / 1000)
                } else {
                    String::new()
                }
            ),
        ),
        Event::CodecChanged(c) => log("info", format!("Stream codec: {c:?}")),
        Event::FrameSize { .. } => json!({ "kind": "ignore" }),
        Event::SenderStopped => log("info", "The sender stopped the stream.".into()),
        Event::Mode(m) => log("info", format!("Mode: {}", m.as_str())),
        Event::Status(s) => json!({
            "kind": "status",
            "kbps": s.kbps.round(),
            "levelMs": s.level_ms,
            "targetMs": s.target_ms,
            "jitterMs": (s.jitter_ms * 10.0).round() / 10.0,
            "concealed": s.concealed,
            "underruns": s.underruns,
            "driftPpm": s.drift_ppm.round(),
            "rttMs": (s.rtt_ms * 10.0).round() / 10.0,
            "mode": s.mode.as_str(),
        }),
        Event::Warning(w) => log("info", w),
    }
}
