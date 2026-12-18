//! Audio the sender can stream besides the system output: a WAV file, and
//! the timer that paces it (and the test tone).

use crate::Result;
use echosync_core::AudioSource;
use std::time::{Duration, Instant};

/// A WAV file played once, then silence. Paced by the sender's timer, like
/// the tone, so runs are repeatable.
pub struct FileSource {
    samples: Vec<f32>,
    pos: usize,
    sample_rate: u32,
    channels: u16,
}

impl FileSource {
    /// Opens `path` for a stream of `sample_rate` and `channels` (a mono
    /// file is spread over all channels; the rate must match).
    pub fn open(path: &str, sample_rate: u32, channels: u16) -> Result<Self> {
        let w = echosync_core::wav::read(path)?;
        if w.sample_rate != sample_rate {
            return Err(format!(
                "{path} is {} Hz; the stream is {sample_rate} Hz (resample it first)",
                w.sample_rate
            )
            .into());
        }
        let samples = match (w.channels, channels) {
            (a, b) if a == b => w.samples,
            (1, n) => w
                .samples
                .iter()
                .flat_map(|&s| std::iter::repeat_n(s, n as usize))
                .collect(),
            (a, b) => return Err(format!("{path} has {a} channels; the stream has {b}").into()),
        };
        Ok(Self {
            samples,
            pos: 0,
            sample_rate,
            channels,
        })
    }

    /// Length in samples per channel.
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    pub fn duration_s(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }
}

impl AudioSource for FileSource {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn read(&mut self, out: &mut [f32]) -> std::io::Result<()> {
        let n = out.len().min(self.samples.len().saturating_sub(self.pos));
        out[..n].copy_from_slice(&self.samples[self.pos..self.pos + n]);
        out[n..].fill(0.0);
        self.pos += n;
        Ok(())
    }
}

/// Paces a loop at a fixed period without accumulating drift.
pub(crate) struct Ticker {
    next: Instant,
    pub period: Duration,
}

impl Ticker {
    pub fn new(period: Duration) -> Self {
        Self {
            next: Instant::now(),
            period,
        }
    }

    pub fn wait(&mut self) {
        self.next += self.period;
        if let Some(d) = self.next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
}
