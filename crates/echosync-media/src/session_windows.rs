//! Windows: EchoSync in the system media transport controls (the volume
//! flyout, the keyboard's media keys, headphones).

use crate::{Key, Player};
use windows::core::HSTRING;
use windows::Foundation::TypedEventHandler;
use windows::Media::Playback::MediaPlayer;
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls as Controls,
    SystemMediaTransportControlsButton as Button,
    SystemMediaTransportControlsButtonPressedEventArgs as Pressed,
};

fn err(e: windows::core::Error) -> String {
    format!("media session: {e}")
}

pub(crate) struct Session {
    /// Plays nothing: the way to these controls without a window.
    _player: MediaPlayer,
    controls: Controls,
}

impl Session {
    pub fn new(on_key: Box<dyn Fn(Key) + Send + Sync>) -> Result<Self, String> {
        let open = || -> windows::core::Result<Self> {
            let player = MediaPlayer::new()?;
            // Else the player answers the keys itself.
            player.CommandManager()?.SetIsEnabled(false)?;
            let controls = player.SystemMediaTransportControls()?;
            controls.SetIsEnabled(false)?;
            controls.ButtonPressed(&TypedEventHandler::<Controls, Pressed>::new(
                move |_, pressed| {
                    let Some(pressed) = pressed.as_ref() else {
                        return Ok(());
                    };
                    let key = match pressed.Button()? {
                        Button::Play => Key::Play,
                        Button::Pause | Button::Stop => Key::Pause,
                        Button::Next => Key::Next,
                        Button::Previous => Key::Previous,
                        _ => return Ok(()),
                    };
                    on_key(key);
                    Ok(())
                },
            ))?;
            Ok(Self {
                _player: player,
                controls,
            })
        };
        open().map_err(err)
    }

    pub fn show(&mut self, player: Option<&Player>) -> Result<(), String> {
        let c = &self.controls;
        let show = || -> windows::core::Result<()> {
            let Some(p) = player else {
                c.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                return c.SetIsEnabled(false);
            };
            c.SetIsEnabled(true)?;
            c.SetIsPlayEnabled(p.can_play_pause)?;
            c.SetIsPauseEnabled(p.can_play_pause)?;
            c.SetIsNextEnabled(p.can_next)?;
            c.SetIsPreviousEnabled(p.can_previous)?;
            c.SetPlaybackStatus(if p.playing {
                MediaPlaybackStatus::Playing
            } else {
                MediaPlaybackStatus::Paused
            })?;
            let display = c.DisplayUpdater()?;
            display.SetType(MediaPlaybackType::Music)?;
            let music = display.MusicProperties()?;
            music.SetTitle(&HSTRING::from(&p.title))?;
            music.SetArtist(&HSTRING::from(&p.artist))?;
            display.Update()
        };
        show().map_err(err)
    }
}
