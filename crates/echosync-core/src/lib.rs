//! EchoSync audio pipeline building blocks.
//!
//! Platform backends (WASAPI, PipeWire, AAudio…) implement [`AudioSource`] and
//! [`AudioSink`]; everything else in this crate is platform-independent.

pub mod adapt;
pub mod analysis;
pub mod codec;
pub mod drift;
pub mod jitter;
#[cfg(feature = "opus")]
pub mod opus_codec;
pub mod plc;
pub mod source;
pub mod wav;

pub use adapt::RateAdapter;
pub use codec::{new_codec, AudioCodec, CodecError, EncoderSettings, PcmCodec, PcmFormat};
pub use drift::{DriftController, JitterEstimator, Resampler};
pub use jitter::{JitterBuffer, JitterStats, Playout};
pub use source::{AudioSource, SineSource};

/// Audio is passed around as interleaved `f32` samples in [-1.0, 1.0].
pub type Sample = f32;

/// Receives decoded PCM and plays it (implemented by platform backends).
pub trait AudioSink: Send {
    /// Output sample rate of the device.
    fn sample_rate(&self) -> u32;
    /// Output channel count.
    fn channels(&self) -> u16;
    /// Queues interleaved samples for playback. Must not block for long.
    fn write(&mut self, samples: &[Sample]) -> std::io::Result<()>;
}
