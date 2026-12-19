//! The tray icon and its menu, rebuilt whenever the state changes.

use crate::state::App;
use crate::{pairing, receiving, sending, show_window};
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Wry};

const TRAY: &str = "main";

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let mut tray = TrayIconBuilder::with_id(TRAY)
        .tooltip("EchoSync")
        .menu(&menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// Rebuilds the menu and the tooltip from the current state.
pub fn refresh(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY) else {
        return;
    };
    if let Ok(m) = menu(app) {
        let _ = tray.set_menu(Some(m));
    }
    let _ = tray.set_tooltip(Some(tooltip(app)));
}

fn tooltip(app: &AppHandle) -> String {
    let state = app.state::<App>();
    let inner = state.lock();
    let mut parts = Vec::new();
    if let Some(s) = &inner.sender {
        parts.push(match &s.connected {
            Some((r, _)) => format!("sending to {r}"),
            None => "sending (connecting)".to_string(),
        });
    }
    if let Some(r) = &inner.receiver {
        parts.push(match &r.playing {
            Some((s, _)) => format!("playing from {s}"),
            None => "receiving".to_string(),
        });
    }
    if parts.is_empty() {
        "EchoSync: idle".into()
    } else {
        format!("EchoSync: {}", parts.join(", "))
    }
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let state = app.state::<App>();
    let (sending, receiving, chosen, mode, receivers) = {
        let inner = state.lock();
        (
            inner.sender.is_some(),
            inner.receiver.is_some(),
            inner.settings.receiver.clone(),
            inner.settings.fixed_mode(),
            state.receivers(&inner),
        )
    };

    let send = MenuItem::with_id(
        app,
        "send",
        if sending {
            "Stop sending"
        } else {
            "Start sending"
        },
        true,
        None::<&str>,
    )?;

    let auto = CheckMenuItem::with_id(
        app,
        "to:",
        "Automatic",
        true,
        chosen.is_none(),
        None::<&str>,
    )?;
    let mut targets: Vec<CheckMenuItem<Wry>> = Vec::new();
    for (name, paired) in &receivers {
        let label = if *paired {
            name.clone()
        } else {
            format!("{name} (not paired)")
        };
        let checked = chosen
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(name));
        targets.push(CheckMenuItem::with_id(
            app,
            format!("to:{name}"),
            label,
            true,
            checked,
            None::<&str>,
        )?);
    }
    let mut to_items: Vec<&dyn IsMenuItem<Wry>> = vec![&auto];
    to_items.extend(targets.iter().map(|t| t as &dyn IsMenuItem<Wry>));
    let send_to = Submenu::with_items(app, "Send to", true, &to_items)?;

    let auto_mode = CheckMenuItem::with_id(
        app,
        "mode:auto",
        "Auto (follows what plays)",
        true,
        mode.is_none(),
        None::<&str>,
    )?;
    let media = CheckMenuItem::with_id(
        app,
        "mode:media",
        "Media (films, music: buffers more, no dropouts)",
        true,
        mode == Some(echosync_proto::PlaybackMode::Media),
        None::<&str>,
    )?;
    let live = CheckMenuItem::with_id(
        app,
        "mode:live",
        "Live (games, calls: lowest latency)",
        true,
        mode == Some(echosync_proto::PlaybackMode::Live),
        None::<&str>,
    )?;
    let mode_menu = Submenu::with_items(app, "Mode", true, &[&auto_mode, &media, &live])?;

    let receive = CheckMenuItem::with_id(
        app,
        "receive",
        "Receive on this PC",
        true,
        receiving,
        None::<&str>,
    )?;
    let pair = MenuItem::with_id(app, "pair", "Pair a device…", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open EchoSync", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    Menu::with_items(
        app,
        &[
            &send,
            &send_to,
            &mode_menu,
            &PredefinedMenuItem::separator(app)?,
            &receive,
            &PredefinedMenuItem::separator(app)?,
            &pair,
            &open,
            &quit,
        ],
    )
}

fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "send" => {
            if app.state::<App>().lock().sender.is_some() {
                sending::stop(app);
            } else {
                sending::start(app);
            }
        }
        "receive" => {
            if app.state::<App>().lock().receiver.is_some() {
                receiving::stop(app);
            } else {
                receiving::switch_on(app);
            }
        }
        "pair" => pairing::start(app),
        "open" => show_window(app),
        "quit" => crate::quit(app),
        _ => {
            if let Some(name) = id.strip_prefix("to:") {
                crate::choose_receiver(app, (!name.is_empty()).then(|| name.to_string()));
            } else if let Some(mode) = id.strip_prefix("mode:") {
                crate::choose_mode(app, mode);
            }
        }
    }
}
