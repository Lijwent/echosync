//! Windows: the system media transport controls' sessions.

use crate::{Command, Kind, Player};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackType;

fn err(e: windows::core::Error) -> String {
    format!("media sessions: {e}")
}

/// All sessions, the current one first.
fn sessions() -> Result<Vec<Session>, String> {
    let manager = Manager::RequestAsync()
        .and_then(|op| op.join())
        .map_err(err)?;
    let list = manager.GetSessions().map_err(err)?;
    let mut all: Vec<Session> = list.into_iter().collect();
    // Fails when there is none.
    if let Ok(current) = manager
        .GetCurrentSession()
        .and_then(|s| s.SourceAppUserModelId())
    {
        all.sort_by_key(|s| s.SourceAppUserModelId().ok().as_ref() != Some(&current));
    }
    Ok(all)
}

fn describe(s: &Session) -> windows::core::Result<Player> {
    let id = s.SourceAppUserModelId()?.to_string();
    let info = s.GetPlaybackInfo()?;
    let controls = info.Controls()?;
    let kind = match info.PlaybackType().and_then(|t| t.Value()) {
        Ok(MediaPlaybackType::Music) => Kind::Music,
        Ok(MediaPlaybackType::Video) => Kind::Video,
        _ => Kind::Unknown,
    };
    // A player may have none yet.
    let (title, artist) = s
        .TryGetMediaPropertiesAsync()
        .and_then(|op| op.join())
        .and_then(|p| Ok((p.Title()?.to_string(), p.Artist()?.to_string())))
        .unwrap_or_default();
    Ok(Player {
        app: app_name(&id),
        id,
        playing: info.PlaybackStatus()? == Status::Playing,
        kind,
        title,
        artist,
        can_play_pause: controls.IsPlayPauseToggleEnabled()?
            || controls.IsPlayEnabled()?
            || controls.IsPauseEnabled()?,
        can_next: controls.IsNextEnabled()?,
        can_previous: controls.IsPreviousEnabled()?,
    })
}

/// "Spotify.exe" → "Spotify"; "SpotifyAB.SpotifyMusic_zpd!Spotify" → "Spotify".
fn app_name(id: &str) -> String {
    let name = id.rsplit(['!', '\\']).next().unwrap_or(id);
    let name = if name.eq_ignore_ascii_case("app") {
        // The package says more: "Publisher.Name_hash!App".
        let package = id.split(['!', '_']).next().unwrap_or(id);
        package.rsplit('.').next().unwrap_or(package)
    } else {
        name
    };
    let cut = name.len().saturating_sub(4);
    match name.get(cut..) {
        Some(ext) if ext.eq_ignore_ascii_case(".exe") => name[..cut].to_string(),
        _ => name.to_string(),
    }
}

pub(crate) fn players() -> Result<Vec<Player>, String> {
    // One that ended meanwhile is left out.
    Ok(sessions()?
        .iter()
        .filter_map(|s| describe(s).ok())
        .collect())
}

pub(crate) fn send(id: &str, command: Command) -> Result<(), String> {
    let session = sessions()?
        .into_iter()
        .find(|s| s.SourceAppUserModelId().is_ok_and(|i| i == id))
        .ok_or_else(|| format!("{id} is not playing"))?;
    let done = match command {
        Command::PlayPause => session.TryTogglePlayPauseAsync(),
        Command::Next => session.TrySkipNextAsync(),
        Command::Previous => session.TrySkipPreviousAsync(),
    }
    .and_then(|op| op.join())
    .map_err(err)?;
    if done {
        Ok(())
    } else {
        Err(format!("{id} refused the command"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(app_name("Spotify.exe"), "Spotify");
        assert_eq!(
            app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(
            app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!App"),
            "ZuneMusic"
        );
        assert_eq!(app_name("é"), "é");
    }

    #[test]
    fn listing_works_without_players() {
        // Session 0 (SSH) may refuse; it must not panic either way.
        let _ = players();
    }
}
