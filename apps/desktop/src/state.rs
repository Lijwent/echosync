//! What the app knows: its settings, what runs, and the receivers around.

use echosync_net::{Fingerprint, Identity, TrustStore, TrustedPeer, TRUST_FILE};
use echosync_proto::{NowPlaying, PlaybackMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};

/// Settings kept in the config directory, next to `paired.txt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The receiver to send to, by name; `None`: a paired receiver on the
    /// network (or pairing by code when there is none).
    pub receiver: Option<String>,
    /// "auto" (see `auto_mode`), "media" or "live".
    pub mode: String,
    /// Start receiving when the app starts.
    pub receive_on_start: bool,
    /// The output whose sound is sent (an `OutputDevice::id`); `None`: the
    /// default output.
    pub capture_device: Option<String>,
    /// Linux: send what the default output plays, which is then heard here
    /// too, instead of making EchoSync's own output the default one.
    pub capture_shared: bool,
    /// Send only this app (an `AudioApp::id`) instead of a whole output.
    pub capture_app: Option<String>,
    /// The output received audio plays on; `None`: the default output.
    pub playback_device: Option<String>,
    /// UDP port this PC receives on. Others learn it from the network.
    pub port: u16,
    /// Volume of received audio, in percent (on top of the output's own).
    pub volume: u8,
    /// A language of `lang`; "": the system's.
    pub language: String,
    /// "light" or "dark"; "": as the system.
    pub theme: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            receiver: None,
            mode: crate::auto_mode::AUTO.to_string(),
            receive_on_start: false,
            capture_device: None,
            capture_shared: false,
            capture_app: None,
            playback_device: None,
            port: echosync_net::DEFAULT_PORT,
            volume: 100,
            language: String::new(),
            theme: String::new(),
        }
    }
}

const SETTINGS_FILE: &str = "desktop.json";

impl Settings {
    /// The saved settings, or the defaults if there are none (or they do
    /// not parse).
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(SETTINGS_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(dir.join(SETTINGS_FILE), text)
    }

    /// The mode chosen by hand; `None`: automatic.
    pub fn fixed_mode(&self) -> Option<PlaybackMode> {
        self.mode.parse().ok()
    }

    /// Whether everything is sent through EchoSync's own output (Linux).
    pub fn own_output(&self) -> bool {
        cfg!(target_os = "linux") && self.capture_device.is_none() && !self.capture_shared
    }

    /// Whether the players sent from here are told how late they are heard.
    pub fn players_know_latency(&self) -> bool {
        self.own_output() || (cfg!(target_os = "linux") && self.capture_app.is_some())
    }
}

/// What the window sends to a running sender or pairing.
pub enum UiInput {
    Pin(String),
    Confirm(bool),
}

pub struct SenderRun {
    /// Tells this run from a later one when it ends.
    pub id: u64,
    pub controls: Arc<echosync_sender::Controls>,
    pub input: mpsc::Sender<UiInput>,
    /// The receiver streamed to, once connected.
    pub connected: Option<(String, Fingerprint)>,
    /// Showing the code, waiting to be paired.
    pub pairing: bool,
    /// The playback mode asked for last.
    pub mode: PlaybackMode,
    /// The receiver's volume, in percent, once it said.
    pub volume: Option<u8>,
}

/// "Pair a device" (see `pairing.rs`).
pub struct PairingRun {
    pub id: u64,
    pub controls: Arc<echosync_sender::Controls>,
    pub input: mpsc::Sender<UiInput>,
}

pub struct ReceiverRun {
    pub id: u64,
    pub controls: Arc<echosync_receiver::Controls>,
    /// The sender playing, if any.
    pub playing: Option<(String, Fingerprint)>,
    /// What its media player plays.
    pub player: Option<NowPlaying>,
}

/// A receiver seen on the network.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub name: String,
    pub fingerprint: Option<Fingerprint>,
    pub paired: bool,
}

#[derive(Default)]
pub struct Inner {
    pub settings: Settings,
    pub sender: Option<SenderRun>,
    pub receiver: Option<ReceiverRun>,
    pub pairing: Option<PairingRun>,
    pub found: Vec<Found>,
    /// Paired devices that turned out to have removed this PC: to be paired
    /// again before anything can be sent to them.
    pub forgot_us: Vec<Fingerprint>,
    /// Windows: the firewall keeps senders out ("no-rule" or "blocked").
    pub firewall: Option<&'static str>,
    /// Set once the latest receiver thread has let go of the port.
    pub last_receiver: Option<Arc<std::sync::atomic::AtomicBool>>,
    next_id: u64,
}

impl Inner {
    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Notes whether a paired device still knows this PC.
    pub fn set_forgot_us(&mut self, device: Fingerprint, forgot: bool) {
        self.forgot_us.retain(|f| *f != device);
        if forgot {
            self.forgot_us.push(device);
        }
    }
}

/// Managed by Tauri; reached with `app.state::<App>()`.
pub struct App {
    pub dir: PathBuf,
    pub identity: Identity,
    pub name: String,
    inner: Mutex<Inner>,
}

impl App {
    pub fn new(dir: PathBuf) -> Result<Self, String> {
        let identity = Identity::load_or_create(&dir).map_err(|e| e.to_string())?;
        let inner = Inner {
            settings: Settings::load(&dir),
            ..Inner::default()
        };
        Ok(Self {
            dir,
            identity,
            name: echosync_net::default_device_name(),
            inner: Mutex::new(inner),
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic in another thread leaves the data usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn trust(&self) -> Result<TrustStore, String> {
        TrustStore::load(&self.dir.join(TRUST_FILE)).map_err(|e| e.to_string())
    }

    /// Whether any device is paired with this one.
    pub fn has_paired_devices(&self) -> bool {
        self.trust().is_ok_and(|t| !t.peers().is_empty())
    }

    /// The devices to offer in "Send to": paired, or seen on the network.
    /// Paired ones first, then the others, by name; each name once.
    pub fn receivers(&self, inner: &Inner) -> Vec<(String, bool)> {
        let mut list: Vec<(String, bool)> = Vec::new();
        let paired = self.trust().map(|t| t.peers().to_vec()).unwrap_or_default();
        let still = |p: &&TrustedPeer| !inner.forgot_us.contains(&p.fingerprint);
        let paired_names = paired.iter().map(|p| p.name.clone());
        let seen = inner.found.iter().map(|f| f.name.clone());
        for name in paired_names.chain(seen) {
            if !list.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                let is_paired = paired
                    .iter()
                    .filter(still)
                    .any(|p| p.name.eq_ignore_ascii_case(&name));
                list.push((name, is_paired));
            }
        }
        list.sort_by_key(|(n, p)| (!p, n.to_lowercase()));
        list
    }

    /// Everything the window shows, for `get_state`.
    pub fn snapshot(&self) -> Value {
        let inner = self.lock();
        let trust = self.trust();
        let paired: Vec<Value> = trust
            .as_ref()
            .map(|t| t.peers().to_vec())
            .unwrap_or_default()
            .iter()
            .map(|p| {
                let sending = inner.sender.as_ref().and_then(|s| s.connected.as_ref());
                let playing = inner.receiver.as_ref().and_then(|r| r.playing.as_ref());
                json!({
                    "name": p.name,
                    "sendingTo": sending.is_some_and(|(_, f)| *f == p.fingerprint),
                    "playingFrom": playing.is_some_and(|(_, f)| *f == p.fingerprint),
                    "fingerprint": p.fingerprint.to_string(),
                    "short": p.fingerprint.short(),
                    "forgotUs": inner.forgot_us.contains(&p.fingerprint),
                    "online": inner.found.iter().any(|f| f.fingerprint == Some(p.fingerprint)),
                })
            })
            .collect();
        let receivers: Vec<Value> = self
            .receivers(&inner)
            .into_iter()
            .map(|(name, paired)| {
                let online = inner
                    .found
                    .iter()
                    .any(|f| f.name.eq_ignore_ascii_case(&name));
                json!({ "name": name, "paired": paired, "online": online })
            })
            .collect();
        json!({
            "name": self.name,
            "fingerprint": self.identity.fingerprint.short(),
            "version": env!("CARGO_PKG_VERSION"),
            "configDir": self.dir.display().to_string(),
            "settings": inner.settings,
            "linux": cfg!(target_os = "linux"),
            "sendingMode": inner.sender.as_ref().map(|s| s.mode.as_str()),
            "sending": inner.sender.is_some(),
            "sendingTo": inner.sender.as_ref().and_then(|s| s.connected.as_ref()).map(|c| &c.0),
            "receiving": inner.receiver.is_some(),
            "firewall": inner.firewall,
            "playingFrom": inner.receiver.as_ref().and_then(|r| r.playing.as_ref()).map(|p| &p.0),
            "player": inner.receiver.as_ref().and_then(|r| r.player.as_ref()).map(|p| json!({
                "app": p.app,
                "title": p.title,
                "artist": p.artist,
                "playing": p.playing,
                "canPlayPause": p.can_play_pause,
                "canNext": p.can_next,
                "canPrevious": p.can_previous,
            })),
            "receiverVolume": inner.sender.as_ref().and_then(|s| s.volume),
            "pairing": inner.pairing.is_some(),
            "receivers": receivers,
            "paired": paired,
            "trustError": trust.err(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_version_as_the_libraries_and_the_phone() {
        let root = include_str!("../../../Cargo.toml");
        let line = format!("version = \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(
            root.lines().any(|l| l == line),
            "apps/desktop/Cargo.toml and the root Cargo.toml must have the same version"
        );
    }

    #[test]
    fn settings_roundtrip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("es-desktop-{}", std::process::id()));
        assert_eq!(Settings::load(&dir), Settings::default());
        let s = Settings {
            receiver: Some("Living room".into()),
            mode: "live".into(),
            receive_on_start: true,
            capture_device: Some("Speakers".into()),
            capture_shared: true,
            capture_app: Some("firefox.exe".into()),
            playback_device: None,
            port: 47123,
            volume: 40,
            language: "fr".into(),
            theme: "dark".into(),
        };
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        assert_eq!(s.fixed_mode(), Some(PlaybackMode::Live));
        assert!(!s.own_output());
        // Unknown or missing fields fall back to defaults.
        std::fs::write(dir.join(SETTINGS_FILE), r#"{"mode":"odd","extra":1}"#).unwrap();
        let s = Settings::load(&dir);
        assert_eq!(s.fixed_mode(), None);
        assert_eq!(s.receiver, None);
        assert_eq!(s.port, 47000);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
