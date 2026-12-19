//! EchoSync tray app (M5): sends this PC's audio to a receiver, or receives
//! on it. The tray menu starts and stops both; the window shows paired
//! devices, pairing codes and PINs, and live stats. The work is done by
//! `echosync-sender` and `echosync-receiver`, the same code as the CLI.
//!
//! `--minimized` starts in the tray without showing the window.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auto_mode;
mod lang;
mod pairing;
mod receiving;
mod sending;
mod state;
mod tray;

use echosync_net::Browser;
use lang::tr;
use serde_json::Value;
use state::{App, Found, UiInput};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt;

pub fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// A QR code of `text`, as an SVG document.
pub fn qr_svg(text: &str) -> String {
    use qrcode::render::svg;
    qrcode::QrCode::new(text.as_bytes())
        .map(|c| {
            c.render::<svg::Color>()
                .min_dimensions(220, 220)
                .quiet_zone(true)
                .build()
        })
        .unwrap_or_default()
}

fn save_settings(app: &AppHandle, change: impl FnOnce(&mut state::Settings)) {
    let state = app.state::<App>();
    let settings = {
        let mut inner = state.lock();
        change(&mut inner.settings);
        inner.settings.clone()
    };
    if let Err(e) = settings.save(&state.dir) {
        let _ = app.emit("error", tr!("settings.not_saved", why = e));
    }
}

/// Sends to this receiver from now on (`None`: automatic).
pub fn choose_receiver(app: &AppHandle, name: Option<String>) {
    save_settings(app, |s| s.receiver = name);
    sending::restart(app);
    sending::changed(app);
}

pub fn choose_mode(app: &AppHandle, mode: &str) {
    let fixed = mode.parse::<echosync_proto::PlaybackMode>().ok();
    if fixed.is_none() && mode != auto_mode::AUTO {
        return;
    }
    save_settings(app, |s| s.mode = mode.to_string());
    // Automatic: `auto_mode::run` sets it within a second.
    if let (Some(m), Some(s)) = (fixed, &mut app.state::<App>().lock().sender) {
        s.mode = m;
        s.controls.set_mode(m);
    }
    sending::changed(app);
}

/// Stops what runs, lets the sender tell its receiver, and exits.
pub fn quit(app: &AppHandle) {
    let stopping = {
        let state = app.state::<App>();
        let mut inner = state.lock();
        let s = inner.sender.take().map(|s| s.controls.stop()).is_some();
        let r = inner.receiver.take().map(|r| r.controls.stop()).is_some();
        s || r
    };
    if stopping {
        std::thread::sleep(Duration::from_millis(300));
    }
    app.exit(0);
}

/// Keeps the list of receivers on the network up to date.
fn discover(app: AppHandle) {
    let mut browser = match Browser::start() {
        Ok(b) => b,
        Err(e) => {
            let _ = app.emit("error", tr!("problem.discovery", why = e));
            return;
        }
    };
    let own = app.state::<App>().identity.fingerprint;
    loop {
        browser.next(Duration::from_secs(1));
        let state = app.state::<App>();
        let trust = state.trust().ok();
        let found: Vec<Found> = browser
            .poll()
            .into_iter()
            .filter(|d| d.fingerprint != Some(own))
            .map(|d| Found {
                paired: d
                    .fingerprint
                    .is_some_and(|fp| trust.as_ref().is_some_and(|t| t.is_trusted(&fp))),
                name: d.name,
                fingerprint: d.fingerprint,
            })
            .collect();
        let changed = {
            let mut inner = state.lock();
            let changed = inner.found != found;
            inner.found = found;
            changed
        };
        if changed {
            sending::changed(&app);
        }
    }
}

#[tauri::command]
fn get_state(app: AppHandle) -> Value {
    app.state::<App>().snapshot()
}

/// The window's texts, in the language chosen.
#[tauri::command]
fn get_texts() -> Value {
    lang::for_window()
}

#[tauri::command]
fn set_language(app: AppHandle, language: String) {
    lang::choose(&language);
    save_settings(&app, |s| s.language = language);
    sending::changed(&app);
}

#[tauri::command]
fn set_theme(app: AppHandle, theme: String) {
    apply_theme(&app, &theme);
    save_settings(&app, |s| s.theme = theme);
    sending::changed(&app);
}

/// The window's frame; the page does its own part.
fn apply_theme(app: &AppHandle, theme: &str) {
    let theme = match theme {
        "light" => Some(tauri::Theme::Light),
        "dark" => Some(tauri::Theme::Dark),
        _ => None,
    };
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_theme(theme);
    }
}

#[tauri::command]
fn start_sending(app: AppHandle) {
    sending::start(&app);
}

#[tauri::command]
fn stop_sending(app: AppHandle) {
    sending::stop(&app);
}

#[tauri::command]
fn set_receiver(app: AppHandle, name: Option<String>) {
    choose_receiver(&app, name.filter(|n| !n.is_empty()));
}

#[tauri::command]
fn send_to(app: AppHandle, name: String) {
    sending::send_to(&app, name);
}

#[tauri::command]
fn set_mode(app: AppHandle, mode: String) {
    choose_mode(&app, &mode);
}

#[tauri::command]
fn enter_pin(app: AppHandle, pin: String) {
    sending::input(&app, UiInput::Pin(pin));
}

#[tauri::command]
fn confirm_pairing(app: AppHandle, yes: bool) {
    sending::input(&app, UiInput::Confirm(yes));
}

#[tauri::command]
fn start_receiving(app: AppHandle) {
    receiving::switch_on(&app);
}

#[tauri::command]
fn stop_receiving(app: AppHandle) {
    receiving::stop(&app);
}

#[tauri::command]
fn set_receive_on_start(app: AppHandle, on: bool) {
    save_settings(&app, |s| s.receive_on_start = on);
}

/// Receives on this port from now on.
#[tauri::command]
fn set_port(app: AppHandle, port: u16) -> Result<(), String> {
    // Below are the system's own ports, which need privileges on Linux.
    if port < 1024 {
        return Err(tr!("settings.port_range"));
    }
    if app.state::<App>().lock().settings.port != port {
        save_settings(&app, |s| s.port = port);
        receiving::restart(&app);
        sending::changed(&app);
    }
    Ok(())
}

/// The volume received audio plays at here, in percent. `save`: the slider
/// was let go.
#[tauri::command]
fn set_volume(app: AppHandle, percent: u8, save: bool) {
    let percent = percent.min(100);
    if save {
        save_settings(&app, |s| s.volume = percent);
    }
    if let Some(r) = &app.state::<App>().lock().receiver {
        r.controls.set_volume(percent);
    }
}

/// The volume of the device sent to. It answers with what it became.
#[tauri::command]
fn set_receiver_volume(app: AppHandle, percent: u8) {
    if let Some(s) = &app.state::<App>().lock().sender {
        s.controls.set_volume(percent);
    }
}

/// A media key for the player on the device playing here.
#[tauri::command]
fn media_key(app: AppHandle, key: String) {
    use echosync_proto::PlayerCommand;
    let command = match key.as_str() {
        "play" => PlayerCommand::Play,
        "pause" => PlayerCommand::Pause,
        "next" => PlayerCommand::Next,
        "previous" => PlayerCommand::Previous,
        _ => return,
    };
    if let Some(r) = &app.state::<App>().lock().receiver {
        r.controls.player(command);
    }
}

/// The audio outputs, for "Capture from" and "Play to".
#[tauri::command]
fn list_outputs() -> Result<Vec<Value>, String> {
    let list = echosync_audio::list_outputs().map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .map(|d| serde_json::json!({ "id": d.id, "name": d.name }))
        .collect())
}

/// The apps playing audio, for "From".
#[tauri::command]
fn list_apps() -> Result<Vec<Value>, String> {
    let list = echosync_audio::list_apps().map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .map(|a| serde_json::json!({ "id": a.id, "name": a.name }))
        .collect())
}

/// Sends the sound of this output (`None`: the default one), or only this
/// app's. `shared` (Linux): with no output given, record the default one
/// instead of replacing it.
#[tauri::command]
fn set_capture(
    app: AppHandle,
    device: Option<String>,
    only_app: Option<String>,
    shared: Option<bool>,
) {
    save_settings(&app, |s| {
        s.capture_device = device.filter(|i| !i.is_empty());
        s.capture_app = only_app.filter(|i| !i.is_empty());
        s.capture_shared = shared.unwrap_or(false);
    });
    sending::restart(&app);
}

/// Plays received audio on this output (`None`: the default one).
#[tauri::command]
fn set_playback_device(app: AppHandle, id: Option<String>) {
    save_settings(&app, |s| s.playback_device = id.filter(|i| !i.is_empty()));
    receiving::restart(&app);
}

#[tauri::command]
fn start_pairing(app: AppHandle) {
    pairing::start(&app);
}

/// Closes the pairing panel: this pairing, or the sender showing its code.
#[tauri::command]
fn stop_pairing(app: AppHandle) {
    pairing::stop(&app);
    let sender_pairs = {
        let state = app.state::<App>();
        let inner = state.lock();
        inner.sender.as_ref().is_some_and(|s| s.pairing)
    };
    if sender_pairs {
        sending::stop(&app);
    }
}

#[tauri::command]
fn accept_invite(app: AppHandle, link: String) -> Result<String, String> {
    receiving::accept_invite(&app, &link)
}

/// Forgets a paired device (by its full fingerprint): it may not connect to
/// this PC any more. A stream from it or to it ends.
#[tauri::command]
fn forget(app: AppHandle, fingerprint: String) -> Result<(), String> {
    let state = app.state::<App>();
    let mut trust = state.trust()?;
    if trust.forget(&fingerprint).map_err(|e| e.to_string())? == 0 {
        return Err(tr!("devices.no_such"));
    }
    let sending_to_it = {
        let mut inner = state.lock();
        inner
            .forgot_us
            .retain(|f| trust.peers().iter().any(|p| p.fingerprint == *f));
        let to = inner.sender.as_ref().and_then(|s| s.connected.as_ref());
        to.is_some_and(|(_, f)| f.to_string() == fingerprint)
    };
    // The other way round, the receiver closes the connection itself.
    if sending_to_it {
        sending::stop(&app);
    }
    sending::changed(&app);
    Ok(())
}

/// Adds the firewall rule, through Windows' administrator prompt.
#[tauri::command]
async fn allow_firewall(app: AppHandle) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Waits for the user: not on the window's thread.
        let done = tauri::async_runtime::spawn_blocking(echosync_net::firewall::ask_to_allow).await;
        receiving::check_firewall(&app);
        done.map_err(|e| e.to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Err("only for Windows".into())
    }
}

/// Whether the app starts when the user signs in.
#[tauri::command]
fn get_autostart(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_autostart(app: AppHandle, on: bool) -> Result<(), String> {
    let a = app.autolaunch();
    if on { a.enable() } else { a.disable() }.map_err(|e| e.to_string())
}

fn main() {
    if let Some(code) = echosync_net::firewall::handle_args() {
        std::process::exit(code.into());
    }
    let minimized = std::env::args().any(|a| a == "--minimized");
    let app_state = match App::new(echosync_net::config_dir()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("echosync-desktop: cannot load this device's identity: {e}");
            std::process::exit(1);
        }
    };
    let settings = app_state.lock().settings.clone();
    lang::choose(&settings.language);
    let receive_on_start = settings.receive_on_start;
    tauri::Builder::default()
        // Two copies would both listen on the receiver port: a second
        // start shows the running one's window instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_window(app)
        }))
        // The name under which Windows lists it, and which the uninstaller
        // removes.
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name("EchoSync")
                .arg("--minimized")
                .build(),
        )
        .manage(app_state)
        .setup(move |app| {
            let handle = app.handle().clone();
            apply_theme(&handle, &settings.theme);
            tray::create(&handle)?;
            let h = handle.clone();
            let h2 = app.handle().clone();
            std::thread::Builder::new()
                .name("auto-mode".into())
                .spawn(move || auto_mode::run(h2))?;
            std::thread::Builder::new()
                .name("discovery".into())
                .spawn(move || discover(h))?;
            if receive_on_start {
                receiving::start(&handle);
            }
            if !minimized {
                show_window(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
                // Nobody sees the code any more.
                pairing::stop(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            get_texts,
            set_language,
            set_theme,
            start_sending,
            stop_sending,
            set_receiver,
            send_to,
            set_mode,
            enter_pin,
            confirm_pairing,
            start_receiving,
            stop_receiving,
            set_receive_on_start,
            set_port,
            set_volume,
            set_receiver_volume,
            media_key,
            list_outputs,
            list_apps,
            set_capture,
            set_playback_device,
            start_pairing,
            stop_pairing,
            accept_invite,
            forget,
            allow_firewall,
            get_autostart,
            set_autostart,
        ])
        .run(tauri::generate_context!())
        .expect("run the EchoSync app");
}
