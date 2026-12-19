//! "Auto" mode: media while something plays that can be buffered, live
//! otherwise.
//!
//! Buffering more only hurts when it puts sound behind a picture. On Linux,
//! players are told how late they are heard and hold the picture back, so
//! any player counts as media. Where they are not told (Windows, or a real
//! output captured on Linux), only music does.

use crate::sending;
use crate::state::App;
use echosync_media::Player;
use echosync_proto::PlaybackMode;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

/// The setting's value.
pub const AUTO: &str = "auto";

/// How long nothing must play before going back to live: a pause or the gap
/// between two tracks is not worth two switches.
const LINGER: Duration = Duration::from_secs(10);

/// What the players ask for now. `told`: they know how late they are heard.
fn wanted(players: &[Player], told: bool) -> PlaybackMode {
    if players.iter().any(|p| p.playing && (told || p.is_music())) {
        PlaybackMode::Media
    } else {
        PlaybackMode::Live
    }
}

/// Goes to media at once, and back to live after [`LINGER`].
struct Follower {
    mode: PlaybackMode,
    last_media: Option<Instant>,
}

impl Follower {
    fn update(&mut self, wanted: PlaybackMode, now: Instant) -> PlaybackMode {
        match wanted {
            PlaybackMode::Media => {
                self.last_media = Some(now);
                self.mode = PlaybackMode::Media;
            }
            PlaybackMode::Live => {
                if self.last_media.is_none_or(|t| now - t >= LINGER) {
                    self.mode = PlaybackMode::Live;
                }
            }
        }
        self.mode
    }
}

/// The mode to start sending in.
pub fn starting_mode(told: bool) -> PlaybackMode {
    wanted(&echosync_media::players().unwrap_or_default(), told)
}

/// Follows the players for as long as the app runs.
pub fn run(app: AppHandle) {
    let mut follower: Option<Follower> = None;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let state = app.state::<App>();
        let (active, told) = {
            let inner = state.lock();
            (
                inner.settings.mode == AUTO && inner.sender.is_some(),
                inner.settings.players_know_latency(),
            )
        };
        if !active {
            follower = None;
            continue;
        }
        let now = wanted(&echosync_media::players().unwrap_or_default(), told);
        let f = follower.get_or_insert(Follower {
            mode: now,
            last_media: None,
        });
        let mode = f.update(now, Instant::now());
        let changed = {
            let mut inner = state.lock();
            // Changed by hand meanwhile: that stands.
            if inner.settings.mode != AUTO {
                continue;
            }
            match &mut inner.sender {
                Some(s) if s.mode != mode => {
                    s.mode = mode;
                    s.controls.set_mode(mode);
                    true
                }
                _ => false,
            }
        };
        if changed {
            sending::changed(&app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echosync_media::Kind;

    fn player(id: &str, kind: Kind, playing: bool) -> Player {
        Player {
            id: id.into(),
            kind,
            playing,
            ..Player::default()
        }
    }

    #[test]
    fn films_are_media_only_if_the_picture_can_wait() {
        let film = [player("vlc.exe", Kind::Video, true)];
        assert_eq!(wanted(&film, false), PlaybackMode::Live);
        assert_eq!(wanted(&film, true), PlaybackMode::Media);
        let music = [player("Spotify.exe", Kind::Music, true)];
        assert_eq!(wanted(&music, false), PlaybackMode::Media);
        let paused = [player("Spotify.exe", Kind::Music, false)];
        assert_eq!(wanted(&paused, false), PlaybackMode::Live);
        assert_eq!(wanted(&[], true), PlaybackMode::Live);
    }

    #[test]
    fn a_short_pause_does_not_switch() {
        let t = Instant::now();
        let mut f = Follower {
            mode: PlaybackMode::Live,
            last_media: None,
        };
        assert_eq!(f.update(PlaybackMode::Live, t), PlaybackMode::Live);
        assert_eq!(f.update(PlaybackMode::Media, t), PlaybackMode::Media);
        let at = |s| t + Duration::from_secs(s);
        assert_eq!(f.update(PlaybackMode::Live, at(5)), PlaybackMode::Media);
        assert_eq!(f.update(PlaybackMode::Live, at(10)), PlaybackMode::Live);
    }
}
