//! The producer side shared by all playback backends.
//!
//! The receiver writes decoded PCM with [`PlaybackStream`] (an
//! [`AudioSink`]); the device callback pulls it with [`PlaybackReader`]. The
//! device clock therefore paces playout: the receiver keeps a small amount of
//! audio queued (see [`PlaybackStream::queued`]) and tops it up as the device
//! drains it.

use crate::backend::{AudioError, BackendState};
use crate::playback::PlaybackConfig;
use echosync_core::{AudioSink, Sample};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// Statistics of a playback session, in samples per channel.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackStats {
    /// Samples the device consumed, including underrun silence.
    pub played: u64,
    /// Samples the device needed but the queue was empty (played as silence).
    pub underrun: u64,
}

/// A running audio output. Implements [`AudioSink`]. Dropping it stops the backend.
pub struct PlaybackStream {
    producer: Producer<Sample>,
    state: Arc<BackendState>,
    sample_rate: u32,
    channels: u16,
    /// Stops the backend thread when dropped.
    _guard: Box<dyn Send>,
}

/// Consumer half used inside the device callback.
pub(crate) struct PlaybackReader {
    consumer: Consumer<Sample>,
    pub state: Arc<BackendState>,
    /// Underruns only count once audio has started flowing.
    primed: bool,
}

impl PlaybackReader {
    /// Fills `out` from the queue and pads with silence on underrun.
    /// Real-time safe: no allocation, no locks.
    pub fn fill(&mut self, out: &mut [Sample]) {
        let n = out.len().min(self.consumer.slots());
        if let Ok(chunk) = self.consumer.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..n].copy_from_slice(b);
            chunk.commit_all();
        }
        out[n..].fill(0.0);
        self.primed |= n > 0;
        if self.primed && n < out.len() {
            self.state
                .xrun_samples
                .fetch_add((out.len() - n) as u64, Ordering::Relaxed);
        }
        self.state
            .processed_samples
            .fetch_add(out.len() as u64, Ordering::Relaxed);
    }
}

/// Creates the queue: the reader goes to the backend, which then hands a
/// guard to [`PendingPlayback::finish`].
pub(crate) fn channel(config: &PlaybackConfig) -> (PlaybackReader, PendingPlayback) {
    let capacity = (config.max_queued.as_secs_f64() * config.sample_rate as f64) as usize
        * config.channels as usize;
    let (producer, consumer) = RingBuffer::new(capacity.max(config.channels as usize));
    let state = Arc::new(BackendState::default());
    let reader = PlaybackReader {
        consumer,
        state: state.clone(),
        primed: false,
    };
    let pending = PendingPlayback {
        producer,
        state,
        sample_rate: config.sample_rate,
        channels: config.channels,
    };
    (reader, pending)
}

pub(crate) struct PendingPlayback {
    producer: Producer<Sample>,
    state: Arc<BackendState>,
    sample_rate: u32,
    channels: u16,
}

impl PendingPlayback {
    pub fn finish(self, guard: Box<dyn Send>) -> PlaybackStream {
        PlaybackStream {
            producer: self.producer,
            state: self.state,
            sample_rate: self.sample_rate,
            channels: self.channels,
            _guard: guard,
        }
    }
}

impl PlaybackStream {
    /// Audio waiting to be played (not counting the device's own buffer).
    pub fn queued(&self) -> Duration {
        let samples = self.producer.buffer().capacity() - self.producer.slots();
        let frames = samples / self.channels as usize;
        Duration::from_secs_f64(frames as f64 / self.sample_rate as f64)
    }

    /// How much later the device plays what it takes from the queue: its
    /// own buffer, the system's mixer, and (if the system knows it) the
    /// delay of Bluetooth headphones. Zero until known.
    pub fn device_latency(&self) -> Duration {
        Duration::from_micros(self.state.latency_us.load(Ordering::Relaxed))
    }

    pub fn stats(&self) -> PlaybackStats {
        let ch = self.channels as u64;
        PlaybackStats {
            played: self.state.processed_samples.load(Ordering::Relaxed) / ch,
            underrun: self.state.xrun_samples.load(Ordering::Relaxed) / ch,
        }
    }

    /// Queues as many samples as fit without waiting; returns how many.
    pub fn try_write(&mut self, samples: &[Sample]) -> usize {
        let n = samples.len().min(self.producer.slots());
        if let Ok(mut chunk) = self.producer.write_chunk(n) {
            let (a, b) = chunk.as_mut_slices();
            a.copy_from_slice(&samples[..a.len()]);
            b.copy_from_slice(&samples[a.len()..n]);
            chunk.commit_all();
        }
        n
    }

    fn check_backend(&self) -> std::io::Result<()> {
        match self.state.error() {
            Some(msg) => Err(AudioError::Backend(msg).into()),
            None if self.producer.is_abandoned() => {
                Err(AudioError::Backend("playback thread stopped".into()).into())
            }
            None => Ok(()),
        }
    }
}

impl AudioSink for PlaybackStream {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    /// Queues all of `samples`, waiting for the device to make room if needed.
    fn write(&mut self, samples: &[Sample]) -> std::io::Result<()> {
        let mut done = 0;
        loop {
            self.check_backend()?;
            done += self.try_write(&samples[done..]);
            if done == samples.len() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Sees each period a null output "plays".
pub(crate) type OutputTap = Box<dyn FnMut(&[Sample]) + Send>;

/// An output that plays nothing: a thread drains the queue at real-time pace.
/// Useful on headless machines and in tests. `tap`, if any, sees every
/// period exactly as a device would have played it.
pub(crate) fn open_null(
    config: PlaybackConfig,
    mut tap: Option<OutputTap>,
) -> Result<PlaybackStream, AudioError> {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    struct Guard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            if let Some(t) = self.1.take() {
                let _ = t.join();
            }
        }
    }

    let (mut reader, pending) = channel(&config);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let period = Duration::from_millis(10);
    let mut buf = vec![0.0; (config.sample_rate / 100) as usize * config.channels as usize];
    let thread = crate::backend::spawn("echosync-null-out", reader.state.clone(), move |ready| {
        let _ = ready.send(Ok(()));
        let mut next = Instant::now();
        while !thread_stop.load(Ordering::Relaxed) {
            reader.fill(&mut buf);
            if let Some(tap) = tap.as_mut() {
                tap(&buf);
            }
            next += period;
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        Ok(())
    })?;
    Ok(pending.finish(Box::new(Guard(stop, Some(thread)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> PlaybackConfig {
        PlaybackConfig {
            sample_rate: 1000,
            channels: 2,
            device: None,
            max_queued: Duration::from_millis(100), // 200 samples
        }
    }

    #[test]
    fn reader_plays_queued_audio_in_order() {
        let (mut r, p) = channel(&config());
        let mut s = p.finish(Box::new(()));
        s.write(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(s.queued(), Duration::from_millis(2));
        let mut out = [9.0; 4];
        r.fill(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(s.queued(), Duration::ZERO);
        assert_eq!(
            s.stats(),
            PlaybackStats {
                played: 2,
                underrun: 0
            }
        );
    }

    #[test]
    fn underrun_pads_silence_and_counts_only_after_priming() {
        let (mut r, p) = channel(&config());
        let mut s = p.finish(Box::new(()));
        let mut out = [9.0; 4];
        r.fill(&mut out); // nothing written yet: silence, not an underrun
        assert_eq!(out, [0.0; 4]);
        assert_eq!(s.stats().underrun, 0);
        s.write(&[1.0, 1.0]).unwrap();
        r.fill(&mut out);
        assert_eq!(out, [1.0, 1.0, 0.0, 0.0]);
        assert_eq!(
            s.stats(),
            PlaybackStats {
                played: 4,
                underrun: 1
            }
        );
    }

    #[test]
    fn try_write_stops_when_full() {
        let (_r, p) = channel(&config());
        let mut s = p.finish(Box::new(()));
        assert_eq!(s.try_write(&[0.0; 300]), 200);
        assert_eq!(s.queued(), Duration::from_millis(100));
    }

    #[test]
    fn write_reports_backend_errors() {
        let (r, p) = channel(&config());
        let mut s = p.finish(Box::new(()));
        r.state.fail("device gone");
        let e = s.write(&[0.0; 2]).unwrap_err();
        assert!(e.to_string().contains("device gone"));
    }

    #[test]
    fn null_output_drains_in_real_time() {
        let cfg = PlaybackConfig {
            sample_rate: 48_000,
            max_queued: Duration::from_millis(500),
            ..config()
        };
        let mut s = open_null(cfg, None).unwrap();
        s.write(&vec![0.5; 2 * 4800]).unwrap(); // 100 ms
        std::thread::sleep(Duration::from_millis(50));
        let q = s.queued();
        assert!(
            q > Duration::from_millis(20) && q < Duration::from_millis(80),
            "queued {q:?}"
        );
    }
}
