//! The media players running on this machine: what they play, and the
//! commands of a media key (play/pause, next, previous).
//!
//! Windows: the system's media sessions (what the volume flyout shows).
//! Linux: MPRIS on the session D-Bus. Elsewhere there are none.
//!
//! Calls block for a few milliseconds (they ask the players): not for a
//! user interface thread.

#[cfg(target_os = "linux")]
mod mpris;
#[cfg(windows)]
mod smtc;

/// A player, as it was when [`players`] was called.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Player {
    /// What [`send`] takes. Windows: the app's user model id, often its
    /// executable's name. Linux: the D-Bus name.
    pub id: String,
    /// The app's name, as far as it can be told.
    pub app: String,
    pub playing: bool,
    pub kind: Kind,
    pub title: String,
    pub artist: String,
    pub can_play_pause: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

/// What a player says it plays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    Music,
    Video,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    PlayPause,
    Next,
    Previous,
}

/// Programs that only play music.
const MUSIC_APPS: [&str; 24] = [
    "spotify",
    "applemusic",
    "itunes",
    "deezer",
    "tidal",
    "qobuz",
    "amazon music",
    "amazonmusic",
    "foobar2000",
    "musicbee",
    "winamp",
    "aimp",
    "mediamonkey",
    "plexamp",
    "zunemusic",
    "rhythmbox",
    "lollypop",
    "elisa",
    "strawberry",
    "clementine",
    "audacious",
    "amberol",
    "quodlibet",
    "cmus",
];

/// Browsers: films as often as music, and they call everything music.
const BROWSERS: [&str; 9] = [
    "chrome",
    "chromium",
    "firefox",
    "msedge",
    "brave",
    "opera",
    "vivaldi",
    "librewolf",
    "zen",
];

impl Player {
    /// Whether it surely plays music: no picture to keep in sync.
    pub fn is_music(&self) -> bool {
        let names = format!("{} {}", self.id, self.app).to_lowercase();
        let one_of = |list: &[&str]| list.iter().any(|n| names.contains(n));
        one_of(&MUSIC_APPS) || (self.kind == Kind::Music && !one_of(&BROWSERS))
    }
}

/// The running players; the one a media key would reach comes first.
pub fn players() -> Result<Vec<Player>, String> {
    #[cfg(target_os = "linux")]
    let list = mpris::players();
    #[cfg(windows)]
    let list = smtc::players();
    #[cfg(not(any(target_os = "linux", windows)))]
    let list = Ok(Vec::new());
    list
}

/// Sends a command to a player ([`Player::id`]).
pub fn send(id: &str, command: Command) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let sent = mpris::send(id, command);
    #[cfg(windows)]
    let sent = smtc::send(id, command);
    #[cfg(not(any(target_os = "linux", windows)))]
    let sent = {
        let _ = (id, command);
        Err("no media players on this system".to_string())
    };
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(id: &str, kind: Kind) -> Player {
        Player {
            id: id.into(),
            kind,
            ..Player::default()
        }
    }

    #[test]
    fn music_is_told_from_films() {
        assert!(player("Spotify.exe", Kind::Unknown).is_music());
        assert!(player("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", Kind::Music).is_music());
        assert!(player("SomePlayer.exe", Kind::Music).is_music());
        assert!(!player("SomePlayer.exe", Kind::Video).is_music());
        assert!(!player("org.mpris.MediaPlayer2.mpv", Kind::Unknown).is_music());
        // A browser says "music" for a film too.
        assert!(!player("chrome.exe", Kind::Music).is_music());
    }
}
