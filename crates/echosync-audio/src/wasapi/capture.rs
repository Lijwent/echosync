//! Windows capture: WASAPI loopback on an output device.
//!
//! Opening a *render* device's client in the *capture* direction makes the
//! `wasapi` crate set `AUDCLNT_STREAMFLAGS_LOOPBACK`: we receive the mix the
//! device is playing.
//!
//! Loopback delivers **no packets while nothing plays**. The thread keeps
//! waiting, and [`CapturedStream`] fills the gap with silence.

use super::{err, open_client, start};
use crate::backend::AudioError;
use crate::capture::CaptureConfig;
use crate::capture_stream::CapturedStream;
use std::sync::atomic::Ordering;
use wasapi::{Direction, WasapiError};

/// Event wait timeout. Loopback event signalling is unreliable on some
/// Windows builds, so the wait doubles as a 5 ms polling fallback.
const WAIT_MS: u32 = 5;

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, AudioError> {
    let (mut writer, pending) = CapturedStream::channel(&config);
    let state = writer.shared.clone();
    let guard = start("echosync-wasapi-capture", state, move |stop, ready| {
        let c = open_client(
            config.device.as_deref(),
            Direction::Capture,
            config.sample_rate,
            config.channels,
        )?;
        let capture = c
            .client
            .get_audiocaptureclient()
            .map_err(err("capture client"))?;
        let channels = config.channels as usize;
        let mut bytes = vec![0u8; c.buffer_frames * channels * 4];
        let mut samples = vec![0f32; c.buffer_frames * channels];

        c.client.start_stream().map_err(err("start stream"))?;
        let _ = ready.send(Ok(()));

        let result = (|| {
            while !stop.load(Ordering::Relaxed) {
                // Drain every packet the engine has queued.
                while capture
                    .get_next_packet_size()
                    .map_err(err("packet size"))?
                    .unwrap_or(0)
                    > 0
                {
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
        result
    })?;
    Ok(pending.finish(Box::new(guard)))
}
