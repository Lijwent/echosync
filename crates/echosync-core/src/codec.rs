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
    /// Interleaved samples that `payload` decodes to, without decoding it.
    /// Receivers use it to follow the sender's frame size.
    fn packet_samples(&self, payload: &[u8]) -> Result<usize, CodecError>;
    /// Applies new encoder settings mid-stream. Uncompressed codecs ignore them.
    fn configure(&mut self, settings: EncoderSettings) -> Result<(), CodecError> {
        let _ = settings;
        Ok(())
    }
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
        Codec::PcmS16 => Ok(Box::new(PcmCodec::new(PcmFormat::S16, stream.channels))),
        Codec::PcmF32 => Ok(Box::new(PcmCodec::new(PcmFormat::F32, stream.channels))),
        #[cfg(feature = "opus")]
        Codec::Opus => Ok(Box::new(crate::opus_codec::OpusCodec::new(
            stream, settings,
        )?)),
        #[cfg(not(feature = "opus"))]
        Codec::Opus => {
            let _ = settings;
            Err(CodecError(
                "Opus is not available in this build (enable the `opus` feature)".into(),
            ))
        }
    }
}

/// Sample format of an uncompressed stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmFormat {
    /// 16-bit integer: ~1.5 Mbps stereo. Quantizes to 16 bits, otherwise exact.
    S16,
    /// 32-bit float, the samples exactly as captured ("raw"): ~3.1 Mbps stereo.
    F32,
}

impl PcmFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            PcmFormat::S16 => 2,
            PcmFormat::F32 => 4,
        }
    }
}

/// Uncompressed little-endian PCM, for LANs with bandwidth to spare.
///
/// Concealment repeats the last frame with a fade-out, which hides a
/// single lost packet better than a hard drop to silence.
pub struct PcmCodec {
    format: PcmFormat,
    channels: usize,
    last: Vec<Sample>,
}

impl PcmCodec {
    pub fn new(format: PcmFormat, channels: u16) -> Self {
        Self {
            format,
            channels: channels.max(1) as usize,
            last: Vec::new(),
        }
    }
}

impl AudioCodec for PcmCodec {
    fn kind(&self) -> Codec {
        match self.format {
            PcmFormat::S16 => Codec::PcmS16,
            PcmFormat::F32 => Codec::PcmF32,
        }
    }

    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.clear();
        out.reserve(pcm.len() * self.format.bytes_per_sample());
        match self.format {
            PcmFormat::S16 => {
                for &s in pcm {
                    let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            PcmFormat::F32 => {
                for &s in pcm {
                    out.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        Ok(())
    }

    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>) -> Result<(), CodecError> {
        self.packet_samples(payload)?;
        let start = out.len();
        match self.format {
            PcmFormat::S16 => out.extend(
                payload
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / i16::MAX as f32),
            ),
            PcmFormat::F32 => out.extend(
                payload
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            ),
        }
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

    fn packet_samples(&self, payload: &[u8]) -> Result<usize, CodecError> {
        let frame_bytes = self.format.bytes_per_sample() * self.channels;
        if payload.is_empty() || payload.len() % frame_bytes != 0 {
            return Err(CodecError(format!(
                "{:?} payload of {} bytes is not a whole number of {}-byte frames",
                self.format,
                payload.len(),
                frame_bytes
            )));
        }
        Ok(payload.len() / self.format.bytes_per_sample())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_roundtrip_is_close() {
        let mut c = PcmCodec::new(PcmFormat::S16, 2);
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
    fn raw_roundtrip_is_bit_exact() {
        let mut c = PcmCodec::new(PcmFormat::F32, 2);
        let pcm: Vec<f32> = (0..288).map(|i| ((i as f32) * 0.37).sin() * 0.9).collect();
        let mut wire = Vec::new();
        c.encode(&pcm, &mut wire).unwrap();
        assert_eq!(wire.len(), 288 * 4);
        assert_eq!(c.packet_samples(&wire).unwrap(), 288);
        let mut back = Vec::new();
        c.decode(&wire, &mut back).unwrap();
        assert_eq!(back, pcm);
    }

    #[test]
    fn rejects_truncated_pcm_payloads() {
        let mut c = PcmCodec::new(PcmFormat::F32, 2);
        assert!(c.decode(&[0u8; 12], &mut Vec::new()).is_err()); // 1.5 stereo frames
        assert!(c.packet_samples(&[]).is_err());
        assert_eq!(
            PcmCodec::new(PcmFormat::S16, 2)
                .packet_samples(&[0u8; 8])
                .unwrap(),
            4
        );
    }

    #[test]
    fn conceal_fades_last_frame() {
        let mut c = PcmCodec::new(PcmFormat::S16, 2);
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
        for kind in [Codec::PcmS16, Codec::PcmF32] {
            let c = new_codec(kind, &StreamConfig::default(), Default::default()).unwrap();
            assert_eq!(c.kind(), kind);
        }
    }
}
