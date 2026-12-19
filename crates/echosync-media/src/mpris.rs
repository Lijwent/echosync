//! Linux: players with an MPRIS interface on the session D-Bus.

use crate::{Command, Kind, Player};
use std::collections::HashMap;
use zbus::blocking::{fdo, Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

fn err(e: impl std::fmt::Display) -> String {
    format!("media players: {e}")
}

fn text(v: &Value) -> String {
    match v {
        Value::Str(s) => s.to_string(),
        // Artists come as a list.
        Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(", "),
        Value::Value(v) => text(v),
        _ => String::new(),
    }
}

fn describe(bus: &Connection, id: &str) -> Result<Player, String> {
    let props = fdo::PropertiesProxy::builder(bus)
        .destination(id.to_string())
        .and_then(|b| b.path(PATH))
        .map_err(err)?
        .build()
        .map_err(err)?;
    let all = |interface: &'static str| -> Result<HashMap<String, OwnedValue>, String> {
        let name = zbus::names::InterfaceName::from_static_str(interface).map_err(err)?;
        props.get_all(name).map_err(err)
    };
    let p = all(PLAYER)?;
    let get = |key: &str| p.get(key).map(|v| text(v)).unwrap_or_default();
    let can = |key: &str| matches!(p.get(key).map(|v| &**v), Some(Value::Bool(true)));
    let meta = |key: &str| match p.get("Metadata").map(|v| &**v) {
        Some(Value::Dict(d)) => d
            .iter()
            .find(|(k, _)| text(k) == key)
            .map(|(_, v)| text(v))
            .unwrap_or_default(),
        _ => String::new(),
    };
    let app = all("org.mpris.MediaPlayer2")
        .ok()
        .and_then(|m| m.get("Identity").map(|v| text(v)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.trim_start_matches(PREFIX).to_string());
    Ok(Player {
        id: id.to_string(),
        app,
        playing: get("PlaybackStatus") == "Playing",
        kind: Kind::Unknown, // MPRIS does not say.
        title: meta("xesam:title"),
        artist: meta("xesam:artist"),
        can_play_pause: can("CanPlay") || can("CanPause"),
        can_next: can("CanGoNext"),
        can_previous: can("CanGoPrevious"),
    })
}

pub(crate) fn players() -> Result<Vec<Player>, String> {
    let bus = Connection::session().map_err(err)?;
    let names = fdo::DBusProxy::new(&bus)
        .and_then(|d| Ok(d.list_names()?))
        .map_err(err)?;
    // One that quit meanwhile is left out.
    let mut all: Vec<Player> = names
        .iter()
        .filter(|n| n.starts_with(PREFIX))
        .filter_map(|n| describe(&bus, n).ok())
        .collect();
    all.sort_by_key(|p| !p.playing);
    Ok(all)
}

pub(crate) fn send(id: &str, command: Command) -> Result<(), String> {
    let method = match command {
        Command::PlayPause => "PlayPause",
        Command::Next => "Next",
        Command::Previous => "Previous",
    };
    let bus = Connection::session().map_err(err)?;
    Proxy::new(&bus, id, PATH, PLAYER)
        .and_then(|p| p.call_method(method, &()))
        .map(|_| ())
        .map_err(err)
}
