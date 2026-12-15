//! Codecs turn PCM frames into datagram payloads and back.

use crate::Sample;
use echosync_proto::Codec;

pub trait AudioCodec: Send {
    fn kind(&self) -> Codec;
    /// Encodes one frame of interleaved samples.
    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>);
    /// Decodes one payload, appending interleaved samples to `out`.
    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>);
    /// Produces a replacement for a lost frame of `samples` interleaved samples
    /// (packet loss concealment). Opus will use its built-in PLC here.
    fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>);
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

    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>) {
        out.clear();
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>) {
        let start = out.len();
        out.extend(
            payload
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / i16::MAX as f32),
        );
        self.last.clear();
        self.last.extend_from_slice(&out[start..]);
    }

    fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>) {
        if self.last.len() != samples {
            out.extend(std::iter::repeat(0.0).take(samples));
            self.last.clear();
            return;
        }
        let n = samples as f32;
        for (i, s) in self.last.iter_mut().enumerate() {
            *s *= 1.0 - i as f32 / n; // linear fade; repeated losses decay to silence
        }
        out.extend_from_slice(&self.last);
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
        c.encode(&pcm, &mut wire);
        assert_eq!(wire.len(), 1920);
        let mut back = Vec::new();
        c.decode(&wire, &mut back);
        for (a, b) in pcm.iter().zip(&back) {
            assert!((a - b).abs() < 1e-4);
        }
    }

    #[test]
    fn conceal_fades_last_frame() {
        let mut c = PcmS16Codec::default();
        let mut wire = Vec::new();
        c.encode(&[0.5; 4], &mut wire);
        c.decode(&wire, &mut Vec::new());
        let mut out = Vec::new();
        c.conceal(4, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-3);
        assert!(out[3] < out[0]);
    }
}
