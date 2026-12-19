//! What plays on this machine, told to the receiver, and the receiver's
//! media keys (headphones, lock screen) passed to that player.
//!
//! Asking the players blocks for a few milliseconds: it is done on a thread
//! of its own, never on the one that sends the audio.

use echosync_media::{Command, Player};
use echosync_proto::{NowPlaying, PlayerCommand};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the players are asked.
const POLL: Duration = Duration::from_secs(1);
/// After a command: the player needs a moment to change state.
const AFTER_COMMAND: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Shared {
    now: Mutex<Option<NowPlaying>>,
    /// Counts the changes of `now`.
    changes: AtomicU32,
}

/// Follows the players until dropped.
pub(crate) struct Players {
    shared: Arc<Shared>,
    seen: u32,
    /// The thread ends when this is dropped.
    commands: Sender<PlayerCommand>,
}

impl Players {
    /// `only`: the app whose sound is sent, if it is only one.
    pub fn follow(only: Option<String>) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let (commands, rx) = channel();
        let s = shared.clone();
        std::thread::Builder::new()
            .name("players".into())
            .spawn(move || {
                let mut id = String::new();
                let mut wait = Duration::ZERO;
                loop {
                    let command = match rx.recv_timeout(wait) {
                        Ok(c) => Some(c),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    };
                    let players = echosync_media::players().unwrap_or_default();
                    let chosen = choose(&players, &id, only.as_deref());
                    if let (Some(p), Some(c)) = (chosen, command.and_then(|c| resolve(c, chosen))) {
                        let _ = echosync_media::send(&p.id, c);
                    }
                    wait = if command.is_some() {
                        AFTER_COMMAND
                    } else {
                        POLL
                    };
                    id = chosen.map(|p| p.id.clone()).unwrap_or_default();
                    let now = chosen.map(describe);
                    let mut slot = s.now.lock().unwrap_or_else(|e| e.into_inner());
                    if *slot != now {
                        *slot = now;
                        s.changes.fetch_add(1, Ordering::Release);
                    }
                }
            })
            .ok()?;
        Some(Self {
            shared,
            seen: 0,
            commands,
        })
    }

    pub fn now(&self) -> Option<NowPlaying> {
        self.shared
            .now
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// What plays, if that changed since the last call. Cheap when not.
    pub fn changed(&mut self) -> Option<Option<NowPlaying>> {
        let n = self.shared.changes.load(Ordering::Acquire);
        if n == self.seen {
            return None;
        }
        self.seen = n;
        Some(self.now())
    }

    pub fn command(&self, command: PlayerCommand) {
        let _ = self.commands.send(command);
    }
}

/// The player to show: the one shown before (`id`) as long as nothing else
/// plays instead of it, so that a paused one can be started again.
fn choose<'a>(players: &'a [Player], id: &str, only: Option<&str>) -> Option<&'a Player> {
    let only = only.map(app_key);
    let list: Vec<&Player> = players
        .iter()
        .filter(|p| {
            only.as_ref()
                .is_none_or(|o| app_key(&p.id).contains(o) || app_key(&p.app).contains(o))
        })
        .collect();
    let same = list.iter().find(|p| p.id == id);
    same.filter(|p| p.playing)
        .or_else(|| list.iter().find(|p| p.playing))
        .or(same)
        .or(list.first())
        .copied()
}

/// "C:\…\Spotify.exe" and "Spotify" are the same app.
fn app_key(name: &str) -> String {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let lower = file.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// The key to press, if pressing one is needed.
fn resolve(command: PlayerCommand, player: Option<&Player>) -> Option<Command> {
    let playing = player?.playing;
    match command {
        PlayerCommand::Play if playing => None,
        PlayerCommand::Pause if !playing => None,
        PlayerCommand::Play | PlayerCommand::Pause | PlayerCommand::PlayPause => {
            Some(Command::PlayPause)
        }
        PlayerCommand::Next => Some(Command::Next),
        PlayerCommand::Previous => Some(Command::Previous),
    }
}

fn describe(p: &Player) -> NowPlaying {
    NowPlaying {
        app: p.app.clone(),
        title: p.title.clone(),
        artist: p.artist.clone(),
        playing: p.playing,
        can_play_pause: p.can_play_pause,
        can_next: p.can_next,
        can_previous: p.can_previous,
    }
    .shortened()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(id: &str, playing: bool) -> Player {
        Player {
            id: id.into(),
            app: id.into(),
            playing,
            ..Player::default()
        }
    }

    #[test]
    fn the_player_shown() {
        let id = |p: Option<&Player>| p.map(|p| p.id.clone()).unwrap_or_default();
        let paused = [player("a", false), player("b", false)];
        // Paused from the phone: still the one to resume.
        assert_eq!(id(choose(&paused, "b", None)), "b");
        assert_eq!(id(choose(&paused, "", None)), "a");
        let other = [player("a", true), player("b", false)];
        assert_eq!(id(choose(&other, "b", None)), "a");
        let both = [player("a", true), player("b", true)];
        assert_eq!(id(choose(&both, "b", None)), "b");
        // Only one app is sent.
        let exe = [player("Spotify.exe", true), player("chrome.exe", true)];
        assert_eq!(
            id(choose(&exe, "", Some("C:\\x\\chrome.exe"))),
            "chrome.exe"
        );
        assert!(choose(&exe, "", Some("game.exe")).is_none());
    }

    #[test]
    fn play_and_pause_are_not_toggles() {
        let (on, off) = (player("a", true), player("a", false));
        assert_eq!(resolve(PlayerCommand::Play, Some(&on)), None);
        assert_eq!(resolve(PlayerCommand::Pause, Some(&off)), None);
        assert_eq!(
            resolve(PlayerCommand::Pause, Some(&on)),
            Some(Command::PlayPause)
        );
        assert_eq!(resolve(PlayerCommand::Next, None), None);
    }
}
