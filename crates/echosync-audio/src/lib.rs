//! Platform audio backends for EchoSync.
//!
//! - **Capture (sender):** [`open_system_capture`] records what the machine is
//!   playing. On Windows it uses WASAPI loopback on the default render device.
//!   On Linux it uses a PipeWire stream connected to the default sink's monitor.
//! - **Playback (receiver):** M1, next step.
//!
//! Each backend runs its own capture thread and feeds a lock-free ring buffer.
//! The pipeline reads from it through [`CapturedStream`], which implements
//! [`echosync_core::AudioSource`].

mod capture;
mod stream;

#[cfg(target_os = "linux")]
mod pipewire_capture;
#[cfg(windows)]
mod wasapi_capture;

pub use capture::{open_system_capture, CaptureConfig, CaptureError};
pub use stream::{CaptureStats, CapturedStream};
