//! "Pair a device": shows this PC's code for a phone to scan, whatever runs
//! and whichever way the sound will go. While this PC receives, it also
//! shows a PIN for another computer to type; a PIN shown by another
//! computer can be typed here.

use crate::lang::tr;
use crate::sending::{changed, Gui};
use crate::show_window;
use crate::state::{App, PairingRun};
use echosync_sender::Controls;
use serde_json::json;
use std::sync::{mpsc, Arc};
use tauri::{AppHandle, Emitter, Manager};

/// Shows the pairing panel, unless it is already shown (by this, or by a
/// sender with no paired receiver).
pub fn start(app: &AppHandle) {
    show_window(app);
    let state = app.state::<App>();
    let mut inner = state.lock();
    if inner.pairing.is_some() || inner.sender.as_ref().is_some_and(|s| s.pairing) {
        return;
    }
    let id = inner.next_id();
    let controls = Arc::new(Controls::new());
    let (tx, rx) = mpsc::channel();
    inner.pairing = Some(PairingRun {
        id,
        controls: controls.clone(),
        input: tx,
    });
    if let Some(r) = &inner.receiver {
        r.controls.open_pairing();
    }
    drop(inner);

    let app2 = app.clone();
    std::thread::Builder::new()
        .name("pairing".into())
        .spawn(move || {
            let state = app2.state::<App>();
            let mut host = Gui::new(app2.clone(), "pairing", id, rx, controls.clone());
            let result = state.trust().and_then(|mut trust| {
                echosync_sender::pair(
                    &state.name,
                    &state.identity,
                    &mut trust,
                    &controls,
                    &mut host,
                )
                .map_err(|e| e.to_string())
            });
            if let Ok(Some(p)) = &result {
                state.lock().set_forgot_us(p.fingerprint, false);
            }
            // Stopped, and perhaps replaced by a later run: nothing to show.
            if !end(&app2, Some(id)) {
                return;
            }
            let _ = app2.emit(
                "pairing",
                match result {
                    Ok(Some(p)) => json!({
                        "kind": "paired",
                        "text": tr!("pair.paired", name = p.name),
                    }),
                    Ok(None) => json!({ "kind": "stopped" }),
                    Err(e) => json!({ "kind": "stopped", "error": e }),
                },
            );
            changed(&app2);
        })
        .expect("spawn the pairing thread");
    changed(app);
}

/// Closes the panel; the code and the PIN stop working.
pub fn stop(app: &AppHandle) {
    if end(app, None) {
        let _ = app.emit("pairing", json!({ "kind": "stopped" }));
        changed(app);
    }
}

/// Ends the pairing (`id`: only that run). Returns whether there was one.
fn end(app: &AppHandle, id: Option<u64>) -> bool {
    let state = app.state::<App>();
    let mut inner = state.lock();
    if id.is_some() && inner.pairing.as_ref().map(|p| p.id) != id {
        return false;
    }
    let Some(p) = inner.pairing.take() else {
        return false;
    };
    p.controls.stop();
    if let Some(r) = &inner.receiver {
        r.controls.close_pairing();
    }
    true
}
