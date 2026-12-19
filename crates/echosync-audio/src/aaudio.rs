//! Android playback: an AAudio output stream in low-latency mode.
//!
//! AAudio pulls audio from a real-time callback, which reads the shared
//! [`PlaybackReader`] queue. The stream is owned by a backend thread. When
//! the output device changes (headphones plugged in, Bluetooth connecting),
//! AAudio disconnects the stream; the thread then opens a new one on the new
//! default device.

use crate::backend::{spawn, AudioError};
use crate::playback::PlaybackConfig;
use crate::playback_stream::{self, PlaybackReader, PlaybackStream};
use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError as NdkError, AudioFormat, AudioPerformanceMode,
    AudioSharingMode, AudioStream, AudioStreamBuilder, Clockid,
};
use std::cell::UnsafeCell;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// The queue reader, handed from one AAudio stream to the next.
///
/// Only one stream exists at a time: the previous one is closed (which waits
/// for its callback to return) before the next is opened, so the callback
/// never runs twice at once and the reader is never accessed concurrently.
struct SharedReader(Arc<UnsafeCell<PlaybackReader>>);

// SAFETY: see above; exactly one callback at a time touches the reader.
unsafe impl Send for SharedReader {}

impl SharedReader {
    fn clone_ref(&self) -> Self {
        Self(self.0.clone())
    }

    /// Called only from the current stream's data callback.
    fn fill(&self, out: &mut [f32]) {
        // SAFETY: see the type's documentation.
        unsafe { (*self.0.get()).fill(out) }
    }
}

enum Msg {
    /// The stream died (device change or error): open a new one.
    Reopen(NdkError),
}

/// Stops the backend thread (and closes the stream) when dropped: the thread
/// watches the token's weak count.
struct Guard(#[allow(dead_code)] Arc<()>);

pub(crate) fn open(config: PlaybackConfig) -> Result<PlaybackStream, AudioError> {
    let (reader, pending) = playback_stream::channel(&config);
    let state = reader.state.clone();
    let reader = SharedReader(Arc::new(UnsafeCell::new(reader)));
    let (err_tx, rx) = mpsc::channel::<Msg>();
    let alive = Arc::new(());
    let watch = Arc::downgrade(&alive);
    let thread_state = state.clone();
    spawn("echosync-aaudio", state, move |ready| {
        let mut stream = open_stream(&config, reader.clone_ref(), err_tx.clone())?;
        let _ = ready.send(Ok(()));
        // Until the guard is dropped. `err_tx` is ours too, so the channel
        // never closes by itself: wake up now and then to check.
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Msg::Reopen(e)) => {
                    drop(stream);
                    let mut attempt = 0;
                    stream = loop {
                        attempt += 1;
                        match open_stream(&config, reader.clone_ref(), err_tx.clone()) {
                            Ok(s) => break s,
                            Err(_) if attempt < 20 && watch.strong_count() > 0 => {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            Err(open_err) => {
                                thread_state.fail(format!(
                                    "AAudio stream lost ({e}) and could not be reopened: {open_err}"
                                ));
                                return Ok(());
                            }
                        }
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if watch.strong_count() == 0 {
                        return Ok(());
                    }
                    if let Some(l) = latency(&stream, config.sample_rate) {
                        thread_state
                            .latency_us
                            .store(l.as_micros() as u64, Ordering::Relaxed);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    })?;
    Ok(pending.finish(Box::new(Guard(alive))))
}

/// When the next frame written will be heard, from when an earlier one was
/// (AAudio's timestamp covers the mixer and the hardware, and Bluetooth if
/// the headset reports its delay). `None` until the device is running.
fn latency(stream: &AudioStream, sample_rate: u32) -> Option<Duration> {
    let t = stream.timestamp(Clockid::Monotonic).ok()?;
    let written = stream.frames_written();
    let now = monotonic_ns();
    let ahead = (written - t.frame_position) as f64 / sample_rate as f64;
    let secs = ahead - (now - t.time_nanoseconds) as f64 * 1e-9;
    // Several seconds would be a stale or broken timestamp.
    (0.0..5.0)
        .contains(&secs)
        .then(|| Duration::from_secs_f64(secs))
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
}

fn open_stream(
    config: &PlaybackConfig,
    reader: SharedReader,
    err_tx: mpsc::Sender<Msg>,
) -> Result<AudioStream, String> {
    let channels = config.channels as usize;
    let stream = AudioStreamBuilder::new()
        .map_err(|e| format!("AAudio builder: {e}"))?
        .direction(AudioDirection::Output)
        .format(AudioFormat::PCM_Float)
        .channel_count(config.channels as i32)
        .sample_rate(config.sample_rate as i32)
        .performance_mode(AudioPerformanceMode::LowLatency)
        .sharing_mode(AudioSharingMode::Shared)
        .data_callback(Box::new(move |_stream, data, frames| {
            // Real-time thread: no allocation, no locks.
            let n = frames.max(0) as usize * channels;
            // SAFETY: AAudio hands a buffer of `frames` frames in the format
            // we asked for (f32, `channels` per frame).
            let out = unsafe { std::slice::from_raw_parts_mut(data as *mut f32, n) };
            reader.fill(out);
            AudioCallbackResult::Continue
        }))
        .error_callback(Box::new(move |_stream, e| {
            // Must not reopen from here: hand it to the backend thread.
            let _ = err_tx.send(Msg::Reopen(e));
        }))
        .open_stream()
        .map_err(|e| format!("cannot open AAudio output: {e}"))?;
    if stream.format() != AudioFormat::PCM_Float
        || stream.channel_count() != config.channels as i32
        || stream.sample_rate() != config.sample_rate as i32
    {
        return Err(format!(
            "AAudio gave {:?} / {} ch / {} Hz, expected f32 / {} ch / {} Hz",
            stream.format(),
            stream.channel_count(),
            stream.sample_rate(),
            config.channels,
            config.sample_rate
        ));
    }
    // A couple of bursts of device buffering: low latency, but enough not to
    // glitch when the device's own scheduling jitters.
    let burst = stream.frames_per_burst();
    if burst > 0 {
        let _ = stream.set_buffer_size_in_frames(burst * 2);
    }
    stream
        .request_start()
        .map_err(|e| format!("cannot start AAudio output: {e}"))?;
    Ok(stream)
}
