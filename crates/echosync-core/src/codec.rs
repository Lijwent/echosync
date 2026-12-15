//! Codecs turn PCM frames into datagram payloads and back.

use crate::Sample;
use echosync_proto::{Codec, StreamConfig};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecError(pub String);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "codec error: {}", self.0)
    }
}

impl std::error::Error for CodecError {}

impl From<CodecError> for std::io::Error {
    fn from(e: CodecError) -> Self {
        std::io::Error::other(e)
    }
}

pub trait AudioCodec: Send {
    fn kind(&self) -> Codec;
    /// Encodes one frame of interleaved samples into `out` (replacing its contents).
    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>) -> Result<(), CodecError>;
    /// Decodes one payload, appending interleaved samples to `out`.
    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>) -> Result<(), CodecError>;
    /// Appends a replacement for a lost frame of `samples` interleaved samples
    /// (packet loss concealment).
    fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>) -> Result<(), CodecError>;
}

/// Encoder settings that only matter for lossy codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    /// Target bitrate in bits per second (Opus).
    pub bitrate: u32,
    /// Expected packet loss in percent. Opus then relies less on previous
    /// frames, which makes losses less audible at some cost in quality.
    pub expected_loss_pct: u8,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        Self {
            bitrate: 192_000,
            expected_loss_pct: 0,
        }
    }
}

/// Creates a codec for `kind`. Used by senders (from config) and receivers
/// (from the codec announced in each packet header).
pub fn new_codec(
    kind: Codec,
    stream: &StreamConfig,
    settings: EncoderSettings,
) -> Result<Box<dyn AudioCodec>, CodecError> {
    match kind {
        Codec::PcmS16 => Ok(Box::new(PcmS16Codec::default())),
        #[cfg(feature = "opus")]
        Codec::Opus => Ok(Box::new(crate::opus_codec::OpusCodec::new(
            stream, settings,
        )?)),
        other => {
            let _ = (stream, settings);
            Err(CodecError(format!(
                "codec {other:?} is not available in this build"
            )))
        }
    }
}

/// Uncompressed 16-bit little-endian PCM. Lossless LAN mode, ~1.5 Mbps stereo.
///
/// Concealment repeats the last frame with a fade-out, which hides a
/// single lost packet better than a hard drop to silence.
#[derive(Default)]
pub struct PcmS16Codec {
    last: Vec<Sample>,
}

impl AudioCodec for PcmS16Codec {
    fn kind(&self) -> Codec {
        Codec::PcmS16
    }

    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.clear();
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        Ok(())
    }

    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>) -> Result<(), CodecError> {
        let start = out.len();
        out.extend(
            payload
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / i16::MAX as f32),
        );
        self.last.clear();
        self.last.extend_from_slice(&out[start..]);
        Ok(())
    }

    fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>) -> Result<(), CodecError> {
        if self.last.len() != samples {
            out.extend(std::iter::repeat_n(0.0, samples));
            self.last.clear();
            return Ok(());
        }
        let n = samples as f32;
        for (i, s) in self.last.iter_mut().enumerate() {
            *s *= 1.0 - i as f32 / n; // linear fade; repeated losses decay to silence
        }
        out.extend_from_slice(&self.last);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_roundtrip_is_close() {
        let mut c = PcmS16Codec::default();
        let pcm: Vec<f32> = (0..960).map(|i| ((i as f32) * 0.01).sin() * 0.8).collect();
        let mut wire = Vec::new();
        c.encode(&pcm, &mut wire).unwrap();
        assert_eq!(wire.len(), 1920);
        let mut back = Vec::new();
        c.decode(&wire, &mut back).unwrap();
        for (a, b) in pcm.iter().zip(&back) {
            assert!((a - b).abs() < 1e-4);
        }
    }

    #[test]
    fn conceal_fades_last_frame() {
        let mut c = PcmS16Codec::default();
        let mut wire = Vec::new();
        c.encode(&[0.5; 4], &mut wire).unwrap();
        c.decode(&wire, &mut Vec::new()).unwrap();
        let mut out = Vec::new();
        c.conceal(4, &mut out).unwrap();
        assert!((out[0] - 0.5).abs() < 1e-3);
        assert!(out[3] < out[0]);
    }

    #[test]
    fn factory_builds_pcm() {
        let c = new_codec(Codec::PcmS16, &StreamConfig::default(), Default::default()).unwrap();
        assert_eq!(c.kind(), Codec::PcmS16);
    }
}
