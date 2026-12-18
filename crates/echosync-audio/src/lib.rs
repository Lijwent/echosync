//! Platform audio backends for EchoSync.
//!
//! - **Capture (sender):** [`open_system_capture`] records what the machine is
//!   playing: WASAPI loopback on Windows, the default sink's monitor through
//!   PipeWire on Linux. Read it through [`CapturedStream`] (an `AudioSource`).
//! - **Playback (receiver):** [`open_system_playback`] opens the default
//!   output: WASAPI on Windows, PipeWire on Linux. Write to it through
//!   [`PlaybackStream`] (an `AudioSink`).
//! - **Outputs:** [`list_outputs`] names the outputs both can be pointed at.
//! - **Apps:** [`list_apps`] names the apps playing audio; capture can take only
//!   one of them ([`CaptureConfig::app`]).
//!
//! Every backend runs its own thread and exchanges audio with the caller
//! through a lock-free `rtrb` ring buffer. The OS converts to and from the
//! fixed stream format, f32 at the configured rate and channel count.

mod apps;
mod backend;
mod devices;
// No capture backend on Android yet (sending from Android is v2).
#[cfg_attr(target_os = "android", allow(dead_code))]
mod capture;
#[cfg_attr(target_os = "android", allow(dead_code))]
mod capture_stream;
mod playback;
mod playback_stream;

#[cfg(target_os = "android")]
mod aaudio;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(windows)]
mod wasapi;

pub use apps::{list_apps, AudioApp};
pub use backend::AudioError;
pub use capture::{open_system_capture, CaptureConfig};
pub use capture_stream::{CaptureStats, CapturedStream};
pub use devices::{list_outputs, OutputDevice};
pub use playback::{
    open_null_playback, open_system_playback, open_tapped_null_playback, PlaybackConfig,
};
pub use playback_stream::{PlaybackStats, PlaybackStream};
