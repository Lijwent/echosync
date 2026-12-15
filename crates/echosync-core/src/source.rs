//! Audio sources: the sender side of the pipeline.

use crate::Sample;

/// Produces captured PCM (implemented by WASAPI loopback / PipeWire monitor backends).
pub trait AudioSource: Send {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// Fills `out` completely with interleaved samples. Backends must emit
    /// silence when the system plays nothing (WASAPI loopback goes quiet).
    fn read(&mut self, out: &mut [Sample]) -> std::io::Result<()>;
}

/// Test-tone generator, used by the CLI before real capture backends exist.
pub struct SineSource {
    sample_rate: u32,
    channels: u16,
    freq: f32,
    phase: f32,
}

impl SineSource {
    pub fn new(sample_rate: u32, channels: u16, freq: f32) -> Self {
        Self {
            sample_rate,
            channels,
            freq,
            phase: 0.0,
        }
    }
}

impl AudioSource for SineSource {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn read(&mut self, out: &mut [Sample]) -> std::io::Result<()> {
        let step = std::f32::consts::TAU * self.freq / self.sample_rate as f32;
        for frame in out.chunks_mut(self.channels as usize) {
            let v = self.phase.sin() * 0.25;
            frame.fill(v);
            self.phase = (self.phase + step) % std::f32::consts::TAU;
        }
        Ok(())
    }
}
