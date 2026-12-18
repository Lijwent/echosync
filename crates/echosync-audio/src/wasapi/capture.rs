//! Windows capture: WASAPI loopback on an output device.
//!
//! Opening a *render* device's client in the *capture* direction makes the
//! `wasapi` crate set `AUDCLNT_STREAMFLAGS_LOOPBACK`: we receive the mix the
//! device is playing.
//!
//! Loopback delivers **no packets while nothing plays**: the stream stops at
//! the end of every sound and restarts with the next one. The receiver would
//! see a hole of [`CaptureConfig::silence_after`] (50 ms) each time, then a
//! burst, which is longer than its buffer: an audible stutter. So, like OBS,
//! we keep a **silent render stream** open on the same device. The engine then
//! processes the endpoint continuously and loopback delivers (silent) packets
//! at the device's own pace. [`CapturedStream`]'s silence fill remains as a
//! fallback if the keep-alive cannot be opened.

use super::{app_process, err, open_app_client, open_client, start, OpenClient};
use crate::backend::AudioError;
use crate::capture::CaptureConfig;
use crate::capture_stream::CapturedStream;
use std::sync::atomic::Ordering;
use wasapi::{AudioRenderClient, Direction, WasapiError};

/// Event wait timeout. Loopback event signalling is unreliable on some
/// Windows builds, so the wait doubles as a 5 ms polling fallback.
const WAIT_MS: u32 = 5;

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, AudioError> {
    let (mut writer, pending) = CapturedStream::channel(&config);
    let state = writer.shared.clone();
    let guard = start("echosync-wasapi-capture", state, move |stop, ready| {
        let c = match &config.app {
            Some(app) => open_app_client(app_process(app)?, config.sample_rate, config.channels)?,
            None => open_client(
                config.device.as_deref(),
                Direction::Capture,
                config.sample_rate,
                config.channels,
            )?,
        };
        let capture = c
            .client
            .get_audiocaptureclient()
            .map_err(err("capture client"))?;
        let channels = config.channels as usize;
        let mut bytes = vec![0u8; c.buffer_frames * channels * 4];
        let mut samples = vec![0f32; c.buffer_frames * channels];

        // Best effort: without it, capture still works, with gaps. An app
        // capture has no device of its own to keep running.
        let keep_alive = match config.app {
            Some(_) => None,
            None => match KeepAlive::open(&config) {
                Ok(k) => Some(k),
                Err(e) => {
                    eprintln!(
                        "warning: no silent keep-alive stream ({e}); expect gaps when audio pauses"
                    );
                    None
                }
            },
        };

        c.client.start_stream().map_err(err("start stream"))?;
        let _ = ready.send(Ok(()));

        let result = (|| {
            while !stop.load(Ordering::Relaxed) {
                if let Some(k) = &keep_alive {
                    k.top_up()?;
                }
                // Drain every packet the engine has queued.
                loop {
                    let frames = capture
                        .get_next_packet_size()
                        .map_err(err("packet size"))?
                        .unwrap_or(0) as usize;
                    if frames == 0 {
                        break;
                    }
                    // App capture: packet sizes are only known here.
                    if frames * channels > samples.len() {
                        samples.resize(frames * channels, 0.0);
                        bytes.resize(frames * channels * 4, 0);
                    }
                    // Silent packets come back zero-filled.
                    let (frames, _info) =
                        capture.read_from_device(&mut bytes).map_err(err("read"))?;
                    let n = frames as usize * channels;
                    for (dst, src) in samples[..n].iter_mut().zip(bytes.chunks_exact(4)) {
                        *dst = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
                    }
                    writer.push(&samples[..n]);
                }
                match c.event.wait_for_event(WAIT_MS) {
                    Ok(()) | Err(WasapiError::EventTimeout) => {}
                    Err(e) => return Err(format!("event wait: {e}")),
                }
            }
            Ok(())
        })();
        let _ = c.client.stop_stream();
        if let Some(k) = &keep_alive {
            let _ = k.open.client.stop_stream();
        }
        result
    })?;
    Ok(pending.finish(Box::new(guard)))
}

/// A render stream on the captured device that plays silence forever.
struct KeepAlive {
    open: OpenClient,
    render: AudioRenderClient,
    zeros: Vec<u8>,
}

impl KeepAlive {
    fn open(config: &CaptureConfig) -> Result<Self, String> {
        let open = open_client(
            config.device.as_deref(),
            Direction::Render,
            config.sample_rate,
            config.channels,
        )?;
        let render = open
            .client
            .get_audiorenderclient()
            .map_err(err("keep-alive render client"))?;
        let zeros = vec![0u8; open.buffer_frames * config.channels as usize * 4];
        render
            .write_to_device(&zeros, None)
            .map_err(err("keep-alive prefill"))?;
        open.client
            .start_stream()
            .map_err(err("keep-alive start"))?;
        Ok(Self {
            open,
            render,
            zeros,
        })
    }

    /// Refills the render buffer with silence. The capture loop wakes at
    /// least every 5 ms, well within the device buffer (~10–20 ms).
    fn top_up(&self) -> Result<(), String> {
        let frames = self
            .open
            .client
            .get_available_space_in_frames()
            .map_err(err("keep-alive space"))? as usize;
        if frames > 0 {
            let bytes = frames * self.zeros.len() / self.open.buffer_frames;
            self.render
                .write_to_device(&self.zeros[..bytes], None)
                .map_err(err("keep-alive write"))?;
        }
        Ok(())
    }
}
