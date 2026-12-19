//! The consumer side shared by all capture backends.
//!
//! A backend thread pushes interleaved `f32` samples into an `rtrb` ring
//! buffer; [`CapturedStream::read`] pulls fixed-size frames out of it. Two
//! cases need care:
//!
//! - **Nothing is playing.** WASAPI loopback then delivers no data at all, and
//!   a PipeWire sink may suspend. `read` waits until a frame is overdue by
//!   `silence_after`, then returns silence, keeping the stream running at
//!   wall-clock pace until data comes back.
//! - **The consumer falls behind.** Anything buffered beyond `max_buffered`
//!   is dropped, so latency cannot grow without bound.

use crate::backend::{AudioError, BackendState};
use crate::capture::CaptureConfig;
use echosync_core::{AudioSource, Sample};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Producer half handed to a backend thread.
pub(crate) struct CaptureWriter {
    producer: Producer<Sample>,
    pub shared: Arc<BackendState>,
}

impl CaptureWriter {
    /// Pushes as many samples as fit; the rest are counted as overrun.
    /// Real-time safe: no allocation, no locks.
    pub fn push(&mut self, samples: &[Sample]) {
        let n = samples.len().min(self.producer.slots());
        if let Ok(mut chunk) = self.producer.write_chunk(n) {
            let (a, b) = chunk.as_mut_slices();
            a.copy_from_slice(&samples[..a.len()]);
            b.copy_from_slice(&samples[a.len()..n]);
            chunk.commit_all();
        }
        self.shared
            .processed_samples
            .fetch_add(samples.len() as u64, Ordering::Relaxed);
        if n < samples.len() {
            self.shared
                .xrun_samples
                .fetch_add((samples.len() - n) as u64, Ordering::Relaxed);
        }
    }
}

/// Audio captured outside this crate, pushed in: on Android only Java code
/// can capture what the phone plays. See [`open_pushed_capture`].
pub struct CaptureFeed(CaptureWriter);

impl CaptureFeed {
    /// Adds captured audio (interleaved `f32`, in the stream's format).
    /// Never blocks; what does not fit in the one-second buffer is lost.
    pub fn push(&mut self, samples: &[Sample]) {
        self.0.push(samples)
    }

    /// Ends the stream with this error, returned by the next read.
    pub fn fail(&self, message: impl Into<String>) {
        self.0.shared.fail(message)
    }
}

/// A capture fed by the caller through the [`CaptureFeed`]. The stream ends
/// when the feed is dropped.
pub fn open_pushed_capture(config: CaptureConfig) -> (CaptureFeed, CapturedStream) {
    let (writer, pending) = CapturedStream::channel(&config);
    (CaptureFeed(writer), pending.finish(Box::new(())))
}

/// Statistics of a capture session, in samples per channel.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CaptureStats {
    /// Samples delivered to the caller from captured data.
    pub captured: u64,
    /// Samples the caller got as silence because nothing arrived in time.
    pub silence_filled: u64,
    /// Samples dropped to keep latency under `max_buffered`.
    pub dropped_for_latency: u64,
    /// Samples lost because the ring buffer was full.
    pub overrun: u64,
}

/// A running system-audio capture. Implements [`AudioSource`].
///
/// `read` blocks until a full frame is captured, or the frame is overdue and
/// gets filled with silence. Dropping the stream stops the backend.
pub struct CapturedStream {
    consumer: Consumer<Sample>,
    shared: Arc<BackendState>,
    sample_rate: u32,
    channels: u16,
    silence_after: Duration,
    max_buffered_samples: usize,
    /// Wall-clock anchor: at `.0`, `.1` frames had been read.
    anchor: Option<(Instant, u64)>,
    frames_read: u64,
    stats: CaptureStats,
    set_latency: Option<SetLatency>,
    /// Stops the backend thread when dropped. Declared last: dropped after the consumer.
    _guard: Box<dyn Send>,
}

impl CapturedStream {
    /// Creates the ring buffer. The backend gets the writer and, once
    /// started, hands back a guard that stops it on drop via [`Self::finish`].
    pub(crate) fn channel(config: &CaptureConfig) -> (CaptureWriter, PendingStream) {
        let (producer, consumer) = RingBuffer::new(config.ring_capacity());
        let shared = Arc::new(BackendState::default());
        let writer = CaptureWriter {
            producer,
            shared: shared.clone(),
        };
        let pending = PendingStream {
            consumer,
            shared,
            sample_rate: config.sample_rate,
            channels: config.channels,
            silence_after: config.silence_after,
            max_buffered_samples: (config.max_buffered.as_secs_f64() * config.sample_rate as f64)
                as usize
                * config.channels as usize,
        };
        (writer, pending)
    }

    pub fn stats(&self) -> CaptureStats {
        let ch = self.channels as u64;
        CaptureStats {
            overrun: self.shared.xrun_samples.load(Ordering::Relaxed) / ch,
            ..self.stats
        }
    }

    /// Audio currently waiting in the ring buffer.
    pub fn buffered(&self) -> Duration {
        let frames = self.consumer.slots() / self.channels as usize;
        Duration::from_secs_f64(frames as f64 / self.sample_rate as f64)
    }

    /// Whether [`Self::set_latency`] reaches the apps being captured.
    pub fn reports_latency(&self) -> bool {
        self.set_latency.is_some()
    }

    /// Tells the apps being captured how late their audio is heard, so that
    /// a video player can hold the picture back by as much. Each change
    /// makes players adjust: call it when the latency really moved.
    pub fn set_latency(&self, latency: Duration) {
        if let Some(set) = &self.set_latency {
            set(latency)
        }
    }

    /// Drops everything captured so far; the next read waits for new audio.
    /// For a consumer that was away: what is buffered is from before.
    pub fn discard(&mut self) {
        let n = self.consumer.slots();
        let n = n - n % self.channels as usize;
        if let Ok(chunk) = self.consumer.read_chunk(n) {
            chunk.commit_all();
        }
        self.stats.dropped_for_latency += (n / self.channels as usize) as u64;
        self.anchor = None;
    }

    fn check_backend(&self) -> std::io::Result<()> {
        match self.shared.error() {
            Some(msg) => Err(AudioError::Backend(msg).into()),
            None if self.consumer.is_abandoned() && self.consumer.is_empty() => {
                Err(AudioError::Backend("capture thread stopped".into()).into())
            }
            None => Ok(()),
        }
    }

    fn deadline(&self, frames_after_read: u64) -> Instant {
        let now = Instant::now();
        let (t0, f0) = *self.anchor.as_ref().unwrap_or(&(now, self.frames_read));
        let ahead = frames_after_read.saturating_sub(f0) as f64 / self.sample_rate as f64;
        t0 + Duration::from_secs_f64(ahead) + self.silence_after
    }

    fn take(&mut self, out: &mut [Sample]) -> usize {
        let n = out.len().min(self.consumer.slots());
        if let Ok(chunk) = self.consumer.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..n].copy_from_slice(b);
            chunk.commit_all();
        }
        n
    }
}

impl AudioSource for CapturedStream {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn read(&mut self, out: &mut [Sample]) -> std::io::Result<()> {
        let ch = self.channels as usize;
        assert!(
            out.len() % ch == 0,
            "read size must be a whole number of frames"
        );
        let frames = (out.len() / ch) as u64;
        let deadline = self.deadline(self.frames_read + frames);

        let got = loop {
            if self.consumer.slots() >= out.len() {
                let got = self.take(out);
                // Data arrived: follow the capture device's clock from here.
                self.anchor = Some((Instant::now(), self.frames_read + frames));
                break got;
            }
            self.check_backend()?;
            if Instant::now() >= deadline {
                // Overdue: use what is there and pad with silence. Keep the
                // anchor, so silence is produced at wall-clock pace.
                let got = self.take(out);
                out[got..].fill(0.0);
                self.anchor
                    .get_or_insert((Instant::now(), self.frames_read + frames));
                break got;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        self.frames_read += frames;
        self.stats.captured += (got / ch) as u64;
        self.stats.silence_filled += ((out.len() - got) / ch) as u64;

        // Bound latency: drop the oldest audio beyond the limit, in whole frames.
        let excess = self
            .consumer
            .slots()
            .saturating_sub(self.max_buffered_samples);
        let excess = excess - excess % ch;
        if excess > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(excess) {
                chunk.commit_all();
            }
            self.stats.dropped_for_latency += (excess / ch) as u64;
        }
        Ok(())
    }
}

/// Passes a latency on to the backend.
pub(crate) type SetLatency = Box<dyn Fn(Duration) + Send>;

/// A stream whose backend is not started yet.
pub(crate) struct PendingStream {
    consumer: Consumer<Sample>,
    shared: Arc<BackendState>,
    sample_rate: u32,
    channels: u16,
    silence_after: Duration,
    max_buffered_samples: usize,
}

impl PendingStream {
    pub fn finish(self, guard: Box<dyn Send>) -> CapturedStream {
        CapturedStream {
            consumer: self.consumer,
            shared: self.shared,
            sample_rate: self.sample_rate,
            channels: self.channels,
            silence_after: self.silence_after,
            max_buffered_samples: self.max_buffered_samples,
            anchor: None,
            frames_read: 0,
            stats: CaptureStats::default(),
            set_latency: None,
            _guard: guard,
        }
    }

    #[cfg(target_os = "linux")]
    pub fn finish_with_latency(
        self,
        guard: Box<dyn Send>,
        set_latency: SetLatency,
    ) -> CapturedStream {
        CapturedStream {
            set_latency: Some(set_latency),
            ..self.finish(guard)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> CaptureConfig {
        CaptureConfig {
            sample_rate: 1000,
            channels: 2,
            device: None,
            app: None,
            own_output: false,
            silence_after: Duration::from_millis(30),
            max_buffered: Duration::from_millis(100),
        }
    }

    #[test]
    fn reads_captured_samples_in_order() {
        let (mut w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        let input: Vec<f32> = (0..40).map(|i| i as f32).collect();
        w.push(&input);
        let mut out = [0.0; 20];
        s.read(&mut out).unwrap();
        assert_eq!(&out[..], &input[..20]);
        s.read(&mut out).unwrap();
        assert_eq!(&out[..], &input[20..]);
        assert_eq!(s.stats().captured, 20);
        assert_eq!(s.stats().silence_filled, 0);
    }

    #[test]
    fn a_feed_is_read_back_and_ends_the_stream() {
        let (mut feed, mut s) = open_pushed_capture(config());
        feed.push(&[0.25; 20]);
        let mut out = [0.0; 20];
        s.read(&mut out).unwrap();
        assert_eq!(out, [0.25; 20]);
        feed.fail("the user stopped sharing");
        let err = s.read(&mut out).unwrap_err();
        assert!(err.to_string().contains("stopped sharing"), "{err}");
    }

    #[test]
    fn fills_silence_when_nothing_plays() {
        let (mut w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        w.push(&[0.5; 4]); // 2 frames, then the source goes quiet
        let mut out = [1.0; 20]; // 10 frames = 10 ms at 1 kHz
        let t = Instant::now();
        s.read(&mut out).unwrap();
        let waited = t.elapsed();
        assert!(
            waited >= Duration::from_millis(30),
            "waited only {waited:?}"
        );
        assert_eq!(&out[..4], &[0.5; 4]);
        assert!(out[4..].iter().all(|&x| x == 0.0));
        assert_eq!(s.stats().captured, 2);
        assert_eq!(s.stats().silence_filled, 8);
    }

    #[test]
    fn silence_keeps_wall_clock_pace() {
        let (_w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        let mut out = [0.0; 20]; // 10 ms per read
        let t = Instant::now();
        for _ in 0..10 {
            s.read(&mut out).unwrap();
        }
        // 30 ms grace + 10 × 10 ms of silence, not 10 × 30 ms.
        let elapsed = t.elapsed();
        assert!(elapsed < Duration::from_millis(250), "took {elapsed:?}");
        assert!(elapsed >= Duration::from_millis(100), "took {elapsed:?}");
    }

    #[test]
    fn drops_audio_beyond_max_buffered() {
        let (mut w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        w.push(&vec![0.1; 2 * 500]); // 500 ms buffered, limit is 100 ms
        let mut out = [0.0; 20];
        s.read(&mut out).unwrap();
        assert_eq!(s.stats().dropped_for_latency, 390);
        assert_eq!(s.buffered(), Duration::from_millis(100));
    }

    #[test]
    fn discard_leaves_only_new_audio() {
        let (mut w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        w.push(&vec![0.1; 2 * 500]); // from before the consumer came back
        s.discard();
        assert_eq!(s.buffered(), Duration::ZERO);
        w.push(&[0.7; 20]);
        let mut out = [0.0; 20];
        s.read(&mut out).unwrap();
        assert_eq!(out, [0.7; 20]);
    }

    #[test]
    fn counts_overrun_when_ring_is_full() {
        let (mut w, p) = CapturedStream::channel(&config()); // capacity: 1 s = 2000 samples
        w.push(&vec![0.0; 2100]);
        let s = p.finish(Box::new(()));
        assert_eq!(s.stats().overrun, 50);
    }

    #[test]
    fn reports_backend_errors() {
        let (w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        w.shared.fail("device unplugged");
        let err = s.read(&mut [0.0; 20]).unwrap_err();
        assert!(err.to_string().contains("device unplugged"));
    }

    #[test]
    fn reports_stopped_backend() {
        let (w, p) = CapturedStream::channel(&config());
        let mut s = p.finish(Box::new(()));
        drop(w);
        assert!(s.read(&mut [0.0; 20]).is_err());
    }
}
