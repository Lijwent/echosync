//! Linux: EchoSync as an MPRIS player. The desktop's media keys, its volume
//! menu and Bluetooth headphones (through BlueZ) find it there.

use crate::{Key, Player};
use std::collections::HashMap;
use zbus::blocking::{connection, Connection};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const NAME: &str = "org.mpris.MediaPlayer2.echosync";
const PATH: &str = "/org/mpris/MediaPlayer2";

fn err(e: impl std::fmt::Display) -> String {
    format!("media session: {e}")
}

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        "EchoSync"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "EchoSync"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Remote {
    player: Player,
    on_key: Box<dyn Fn(Key) + Send + Sync>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Remote {
    fn play(&self) {
        (self.on_key)(Key::Play)
    }
    fn pause(&self) {
        (self.on_key)(Key::Pause)
    }
    fn stop(&self) {
        (self.on_key)(Key::Pause)
    }
    fn play_pause(&self) {
        (self.on_key)(Key::PlayPause)
    }
    fn next(&self) {
        (self.on_key)(Key::Next)
    }
    fn previous(&self) {
        (self.on_key)(Key::Previous)
    }
    #[zbus(property)]
    fn playback_status(&self) -> &str {
        if self.player.playing {
            "Playing"
        } else {
            "Paused"
        }
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let owned = |v: Value| v.try_to_owned().ok();
        let track = ObjectPath::from_static_str_unchecked("/dev/echosync/track");
        [
            ("mpris:trackid", owned(Value::from(track))),
            ("xesam:title", owned(Value::from(self.player.title.clone()))),
            (
                "xesam:artist",
                owned(Value::from(vec![self.player.artist.clone()])),
            ),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_string(), v?)))
        .collect()
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.player.can_play_pause
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.player.can_play_pause
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.player.can_next
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.player.can_previous
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        0
    }
}

pub(crate) struct Session {
    bus: Connection,
    shown: bool,
}

impl Session {
    pub fn new(on_key: Box<dyn Fn(Key) + Send + Sync>) -> Result<Self, String> {
        let remote = Remote {
            player: Player::default(),
            on_key,
        };
        let bus = connection::Builder::session()
            .and_then(|b| b.serve_at(PATH, Root))
            .and_then(|b| b.serve_at(PATH, remote))
            .and_then(|b| b.build())
            .map_err(err)?;
        Ok(Self { bus, shown: false })
    }

    /// The player is on the bus only while there is something to control.
    pub fn show(&mut self, player: Option<&Player>) -> Result<(), String> {
        let Some(player) = player else {
            if std::mem::take(&mut self.shown) {
                self.bus.release_name(NAME).map_err(err)?;
            }
            return Ok(());
        };
        let remote = self
            .bus
            .object_server()
            .interface::<_, Remote>(PATH)
            .map_err(err)?;
        remote.get_mut().player = player.clone();
        if !self.shown {
            self.bus.request_name(NAME).map_err(err)?;
            self.shown = true;
        }
        let (r, to) = (remote.get(), remote.signal_emitter());
        zbus::block_on(async {
            r.playback_status_changed(to).await?;
            r.metadata_changed(to).await?;
            r.can_play_changed(to).await?;
            r.can_pause_changed(to).await?;
            r.can_go_next_changed(to).await?;
            r.can_go_previous_changed(to).await
        })
        .map_err(err)
    }
}
