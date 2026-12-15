//! Opus codec (libopus 1.6, bundled and built by the `opus` crate).
//!
//! Configured for music: `Application::Audio`, 48 kHz, 10 ms frames, 192 kbps
//! by default. At these bitrates Opus runs in CELT mode, where in-band FEC
//! does not apply, so packet loss is handled by Opus's own concealment (PLC).
//! `expected_loss_pct` makes CELT rely less on the previous frame, which helps
//! PLC hide losses.

use crate::codec::{AudioCodec, CodecError, EncoderSettings};
use crate::Sample;
use echosync_proto::{Codec, StreamConfig};
use opus::{Application, Bitrate, Channels, Decoder, Encoder};

/// Largest Opus packet allowed by RFC 6716.
const MAX_PACKET: usize = 1275;

pub struct OpusCodec {
    encoder: Encoder,
    decoder: Decoder,
    channels: usize,
    scratch: Vec<Sample>,
}

fn err(what: &'static str) -> impl Fn(opus::Error) -> CodecError {
    move |e| CodecError(format!("opus {what}: {e}"))
}

impl OpusCodec {
    pub fn new(stream: &StreamConfig, settings: EncoderSettings) -> Result<Self, CodecError> {
        let channels = match stream.channels {
            1 => Channels::Mono,
            2 => Channels::Stereo,
            n => {
                return Err(CodecError(format!(
                    "opus supports 1 or 2 channels, not {n}"
                )))
            }
        };
        let frame_samples = stream.samples_per_channel();
        // Opus frames are 2.5, 5, 10, 20, 40 or 60 ms long.
        let units_2_5ms = frame_samples * 400 / stream.sample_rate as usize;
        if frame_samples * 400 % stream.sample_rate as usize != 0
            || ![1, 2, 4, 8, 16, 24].contains(&units_2_5ms)
        {
            return Err(CodecError(format!(
                "{} ms is not a valid Opus frame duration",
                stream.frame_ms
            )));
        }
        let mut encoder = Encoder::new(stream.sample_rate, channels, Application::Audio)
            .map_err(err("encoder"))?;
        encoder
            .set_bitrate(Bitrate::Bits(settings.bitrate as i32))
            .map_err(err("bitrate"))?;
        encoder.set_vbr(true).map_err(err("vbr"))?;
        encoder
            .set_packet_loss_perc(settings.expected_loss_pct.min(100) as i32)
            .map_err(err("packet loss"))?;
        let decoder = Decoder::new(stream.sample_rate, channels).map_err(err("decoder"))?;
        Ok(Self {
            encoder,
            decoder,
            channels: stream.channels as usize,
            scratch: Vec::new(),
        })
    }
}

impl AudioCodec for OpusCodec {
    fn kind(&self) -> Codec {
        Codec::Opus
    }

    fn encode(&mut self, pcm: &[Sample], out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.resize(MAX_PACKET, 0);
        let n = self.encoder.encode_float(pcm, out).map_err(err("encode"))?;
        out.truncate(n);
        Ok(())
    }

    fn decode(&mut self, payload: &[u8], out: &mut Vec<Sample>) -> Result<(), CodecError> {
        // A packet may hold up to 120 ms; size the buffer from the packet itself.
        let frames = self
            .decoder
            .get_nb_samples(payload)
            .map_err(err("packet"))?;
        self.scratch.resize(frames * self.channels, 0.0);
        let n = self
            .decoder
            .decode_float(payload, &mut self.scratch, false)
            .map_err(err("decode"))?;
        out.extend_from_slice(&self.scratch[..n * self.channels]);
        Ok(())
    }

    fn configure(&mut self, settings: EncoderSettings) -> Result<(), CodecError> {
        self.encoder
            .set_bitrate(Bitrate::Bits(settings.bitrate as i32))
            .map_err(err("bitrate"))?;
        self.encoder
            .set_packet_loss_perc(settings.expected_loss_pct.min(100) as i32)
            .map_err(err("packet loss"))
    }

    fn packet_samples(&self, payload: &[u8]) -> Result<usize, CodecError> {
        Ok(self
            .decoder
            .get_nb_samples(payload)
            .map_err(err("packet"))?
            * self.channels)
    }

    fn conceal(&mut self, samples: usize, out: &mut Vec<Sample>) -> Result<(), CodecError> {
        // An empty packet asks libopus for its packet loss concealment.
        self.scratch.resize(samples, 0.0);
        let n = self
            .decoder
            .decode_float(&[], &mut self.scratch, false)
            .map_err(err("conceal"))?;
        out.extend_from_slice(&self.scratch[..n * self.channels]);
        // PLC returns exactly what was asked for; pad defensively if not.
        out.extend(std::iter::repeat_n(0.0, samples - n * self.channels));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frame: usize, n_frames: usize) -> Vec<f32> {
        (0..frame * n_frames)
            .flat_map(|i| {
                let v = (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin() * 0.5;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn roundtrip_preserves_a_tone() {
        let cfg = StreamConfig::default();
        let mut c = OpusCodec::new(&cfg, EncoderSettings::default()).unwrap();
        let frame = cfg.samples_per_channel();
        let input = sine(frame, 50); // 500 ms
        let (mut wire, mut out) = (Vec::new(), Vec::new());
        let mut bytes = 0;
        for chunk in input.chunks(frame * 2) {
            c.encode(chunk, &mut wire).unwrap();
            assert!(!wire.is_empty() && wire.len() <= MAX_PACKET);
            bytes += wire.len();
            c.decode(&wire, &mut out).unwrap();
        }
        assert_eq!(out.len(), input.len());
        // ~192 kbps → ~240 bytes per 10 ms frame; VBR may go lower on a pure tone.
        assert!(bytes / 50 < 400, "{} bytes/frame", bytes / 50);

        // Opus delays the signal by its lookahead; compare after aligning.
        let delay = 2
            * (0..200)
                .min_by(|&a, &b| {
                    let e = |d: usize| -> f32 {
                        (4800..9600)
                            .step_by(2)
                            .map(|i| (out[i + 2 * d] - input[i]).powi(2))
                            .sum()
                    };
                    e(a).partial_cmp(&e(b)).unwrap()
                })
                .unwrap();
        let (mut sig, mut noise) = (0.0f64, 0.0f64);
        for i in (4800..input.len() - delay).step_by(2) {
            sig += (input[i] as f64).powi(2);
            noise += ((out[i + delay] - input[i]) as f64).powi(2);
        }
        let snr_db = 10.0 * (sig / noise).log10();
        assert!(
            snr_db > 20.0,
            "SNR {snr_db:.1} dB (delay {} samples)",
            delay / 2
        );
    }

    #[test]
    fn conceal_produces_a_full_frame() {
        let cfg = StreamConfig::default();
        let mut c = OpusCodec::new(&cfg, EncoderSettings::default()).unwrap();
        let frame_len = cfg.samples_per_channel() * 2;
        let input = sine(cfg.samples_per_channel(), 5);
        let mut wire = Vec::new();
        let mut out = Vec::new();
        for chunk in input.chunks(frame_len) {
            c.encode(chunk, &mut wire).unwrap();
            c.decode(&wire, &mut out).unwrap();
        }
        out.clear();
        c.conceal(frame_len, &mut out).unwrap();
        assert_eq!(out.len(), frame_len);
        // PLC continues the tone instead of dropping to silence.
        assert!(out.iter().any(|s| s.abs() > 0.05));
    }

    #[test]
    fn rejects_unsupported_layouts() {
        let six_ch = StreamConfig {
            channels: 6,
            ..StreamConfig::default()
        };
        assert!(OpusCodec::new(&six_ch, EncoderSettings::default()).is_err());
        let odd_frame = StreamConfig {
            frame_ms: 15,
            ..StreamConfig::default()
        };
        assert!(OpusCodec::new(&odd_frame, EncoderSettings::default()).is_err());
    }
}
