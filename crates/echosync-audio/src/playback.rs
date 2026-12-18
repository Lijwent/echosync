use crate::backend::AudioError;
use crate::playback_stream::PlaybackStream;
use std::time::Duration;

/// Where and in which format to play.
///
/// As with capture, the OS converts from `sample_rate` / `channels` to the
/// device format (PipeWire's adapter, WASAPI's `AUTOCONVERTPCM`).
#[derive(Debug, Clone)]
pub struct PlaybackConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// Output device instead of the default one.
    /// PipeWire: a node name or serial (`target.object`).
    /// Windows: the device's friendly name, as shown in Sound settings.
    pub device: Option<String>,
    /// Capacity of the queue in front of the device. The receiver normally
    /// keeps far less than this queued; it only bounds [`AudioSink::write`].
    ///
    /// [`AudioSink::write`]: echosync_core::AudioSink::write
    pub max_queued: Duration,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            device: None,
            max_queued: Duration::from_millis(500),
        }
    }
}

/// Opens the system's default (or configured) audio output.
///
/// Returns once the backend is running. Dropping the stream stops it.
pub fn open_system_playback(config: PlaybackConfig) -> Result<PlaybackStream, AudioError> {
    #[cfg(target_os = "linux")]
    {
        crate::pipewire::playback::open(config)
    }
    #[cfg(windows)]
    {
        crate::wasapi::playback::open(config)
    }
    #[cfg(target_os = "android")]
    {
        crate::aaudio::open(config)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    {
        let _ = config;
        Err(AudioError::Unsupported)
    }
}

/// Opens an output that discards audio at real-time pace (headless machines, tests).
pub fn open_null_playback(config: PlaybackConfig) -> Result<PlaybackStream, AudioError> {
    crate::playback_stream::open_null(config, None)
}

/// Like [`open_null_playback`], but hands each 10 ms period of interleaved
/// samples, as it would have been played, to `tap` (on the output thread).
/// Lets a receiver record its exact output for analysis.
pub fn open_tapped_null_playback(
    config: PlaybackConfig,
    tap: impl FnMut(&[f32]) + Send + 'static,
) -> Result<PlaybackStream, AudioError> {
    crate::playback_stream::open_null(config, Some(Box::new(tap)))
}
