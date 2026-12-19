//! Windows playback: WASAPI shared-mode render on an output device.

use super::{err, open_client, start};
use crate::backend::AudioError;
use crate::playback::PlaybackConfig;
use crate::playback_stream::{self, PlaybackStream};
use std::sync::atomic::Ordering;
use wasapi::{Direction, WasapiError};

/// Render events arrive every device period (~10 ms). The timeout only
/// bounds how long a stop request can wait.
const WAIT_MS: u32 = 100;

pub(crate) fn open(config: PlaybackConfig) -> Result<PlaybackStream, AudioError> {
    let (mut reader, pending) = playback_stream::channel(&config);
    let state = reader.state.clone();
    let guard = start("echosync-wasapi-playback", state, move |stop, ready| {
        let c = open_client(
            config.device.as_deref(),
            Direction::Render,
            config.sample_rate,
            config.channels,
        )?;
        let render = c
            .client
            .get_audiorenderclient()
            .map_err(err("render client"))?;
        let channels = config.channels as usize;
        let mut samples = vec![0f32; c.buffer_frames * channels];
        let mut bytes = vec![0u8; c.buffer_frames * channels * 4];

        // Start from a full buffer of silence, as WASAPI recommends, so the
        // first period does not glitch.
        render
            .write_to_device(&bytes, None)
            .map_err(err("prefill"))?;
        // What follows the buffer, in 100 ns units.
        let after_us = c.client.get_stream_latency().unwrap_or(0).max(0) as u64 / 10;
        c.client.start_stream().map_err(err("start stream"))?;
        let _ = ready.send(Ok(()));

        let result = (|| {
            while !stop.load(Ordering::Relaxed) {
                match c.event.wait_for_event(WAIT_MS) {
                    Ok(()) | Err(WasapiError::EventTimeout) => {}
                    Err(e) => return Err(format!("event wait: {e}")),
                }
                let frames = c
                    .client
                    .get_available_space_in_frames()
                    .map_err(err("available space"))? as usize;
                if frames == 0 {
                    continue;
                }
                // These samples go behind the ones still in the buffer, the
                // middle one after half of `frames` more.
                let ahead = c.buffer_frames.saturating_sub(frames) + frames / 2;
                let us = ahead as u64 * 1_000_000 / config.sample_rate as u64 + after_us;
                reader.state.latency_us.store(us, Ordering::Relaxed);
                let n = frames * channels;
                reader.fill(&mut samples[..n]);
                for (dst, s) in bytes.chunks_exact_mut(4).zip(&samples[..n]) {
                    dst.copy_from_slice(&s.to_le_bytes());
                }
                render
                    .write_to_device(&bytes[..n * 4], None)
                    .map_err(err("write"))?;
            }
            Ok(())
        })();
        let _ = c.client.stop_stream();
        result
    })?;
    Ok(pending.finish(Box::new(guard)))
}
