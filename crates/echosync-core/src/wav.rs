//! WAV files: reads 16/24/32-bit integer and 32-bit float PCM (plain or
//! `WAVE_FORMAT_EXTENSIBLE`), writes 32-bit float.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Decoded audio: interleaved samples in [-1, 1].
#[derive(Debug, Clone, PartialEq)]
pub struct Wav {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

impl Wav {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }

    pub fn duration_s(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }

    /// One channel's samples.
    pub fn channel(&self, c: u16) -> Vec<f32> {
        self.samples
            .iter()
            .skip(c as usize)
            .step_by(self.channels as usize)
            .copied()
            .collect()
    }
}

fn invalid(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}

pub fn read(path: impl AsRef<Path>) -> std::io::Result<Wav> {
    let path = path.as_ref();
    parse(&std::fs::read(path)?).map_err(|e| invalid(format!("{}: {e}", path.display())))
}

pub fn parse(b: &[u8]) -> Result<Wav, String> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // tag, channels, rate, bits
    let mut pos = 12;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let size = u32_at(pos + 4) as usize;
        let body = pos + 8;
        // Streamed files may leave the size at 0 or 0xFFFFFFFF.
        let end = body.saturating_add(size).min(b.len());
        match id {
            b"fmt " => {
                if end - body < 16 {
                    return Err("short fmt chunk".into());
                }
                let mut tag = u16_at(body);
                if tag == 0xFFFE && end - body >= 26 {
                    tag = u16_at(body + 24); // first bytes of the subformat GUID
                }
                fmt = Some((tag, u16_at(body + 2), u32_at(body + 4), u16_at(body + 14)));
            }
            b"data" => {
                let (tag, channels, sample_rate, bits) = fmt.ok_or("data before fmt")?;
                if channels == 0 {
                    return Err("0 channels".into());
                }
                let data = &b[body..if size == 0 { b.len() } else { end }];
                let samples: Vec<f32> = match (tag, bits) {
                    (3, 32) => data
                        .chunks_exact(4)
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect(),
                    (1, 16) => data
                        .chunks_exact(2)
                        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
                        .collect(),
                    (1, 24) => data
                        .chunks_exact(3)
                        .map(|c| i32::from_le_bytes([0, c[0], c[1], c[2]]) as f32 / 2_147_483_648.0)
                        .collect(),
                    (1, 32) => data
                        .chunks_exact(4)
                        .map(|c| {
                            i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0
                        })
                        .collect(),
                    _ => return Err(format!("unsupported format {tag} with {bits} bits")),
                };
                let whole = samples.len() / channels as usize * channels as usize;
                let mut samples = samples;
                samples.truncate(whole);
                return Ok(Wav {
                    sample_rate,
                    channels,
                    samples,
                });
            }
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    Err("no data chunk".into())
}

/// Writes 32-bit float PCM.
pub fn write_f32(
    path: impl AsRef<Path>,
    sample_rate: u32,
    channels: u16,
    samples: &[f32],
) -> std::io::Result<()> {
    let data_len = (samples.len() * 4) as u32;
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_len).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // WAVE_FORMAT_IEEE_FLOAT
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&(sample_rate * channels as u32 * 4).to_le_bytes())?; // byte rate
    w.write_all(&(channels * 4).to_le_bytes())?; // block align
    w.write_all(&32u16.to_le_bytes())?; // bits per sample
    w.write_all(b"data")?;
    w.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_roundtrip() {
        let dir = std::env::temp_dir().join(format!("echosync-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.wav");
        let samples = vec![0.0, 0.5, -0.5, 1.0, -1.0, 0.25];
        write_f32(&path, 48_000, 2, &samples).unwrap();
        let w = read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((w.sample_rate, w.channels), (48_000, 2));
        assert_eq!(w.samples, samples);
        assert_eq!(w.channel(1), vec![0.5, 1.0, 0.25]);
    }

    #[test]
    fn parses_16_bit_pcm_with_extra_chunks() {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        b.extend_from_slice(b"LIST\x03\0\0\0abc\0"); // odd size: padded
        b.extend_from_slice(b"fmt \x10\0\0\0");
        for v in [1u16, 1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&44_100u32.to_le_bytes());
        b.extend_from_slice(&88_200u32.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data\x04\0\0\0");
        b.extend_from_slice(&16384i16.to_le_bytes());
        b.extend_from_slice(&(-32768i16).to_le_bytes());
        let w = parse(&b).unwrap();
        assert_eq!((w.sample_rate, w.channels), (44_100, 1));
        assert_eq!(w.samples, vec![0.5, -1.0]);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"hello").is_err());
        assert!(parse(b"RIFF\0\0\0\0WAVEdata\0\0\0\0").is_err());
    }
}
