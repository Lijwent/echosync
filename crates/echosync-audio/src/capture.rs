use crate::backend::AudioError;
use crate::capture_stream::CapturedStream;
use std::time::Duration;

/// What to capture and in which format.
///
/// Both backends ask the OS to convert to `sample_rate` / `channels`
/// (PipeWire's adapter, WASAPI's `AUTOCONVERTPCM`), so the stream always
/// comes out as interleaved `f32` in exactly this format.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// Output device to capture instead of the default one.
    /// PipeWire: a node name or serial (`target.object`).
    /// Windows: the device's friendly name, as shown in Sound settings.
    pub device: Option<String>,
    /// How long `read` waits past the expected arrival time of a frame before
    /// filling it with silence. Covers the gaps when nothing plays: WASAPI
    /// loopback stops delivering data, and a PipeWire sink may suspend.
    pub silence_after: Duration,
    /// Captured audio beyond this much is dropped, which bounds latency if the
    /// consumer falls behind.
    pub max_buffered: Duration,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            device: None,
            silence_after: Duration::from_millis(50),
            max_buffered: Duration::from_millis(200),
        }
    }
}

impl CaptureConfig {
    /// Ring buffer size in interleaved samples: one second.
    pub(crate) fn ring_capacity(&self) -> usize {
        self.sample_rate as usize * self.channels as usize
    }
}

/// Starts capturing the system's audio output.
///
/// Returns once the backend is running (or failed to start). Dropping the
/// returned stream stops the capture thread.
pub fn open_system_capture(config: CaptureConfig) -> Result<CapturedStream, AudioError> {
    #[cfg(target_os = "linux")]
    {
        crate::pipewire::capture::open(config)
    }
    #[cfg(windows)]
    {
        crate::wasapi::capture::open(config)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = config;
        Err(AudioError::Unsupported)
    }
}
