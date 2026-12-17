//! WASAPI backends (Windows).
//!
//! Both directions open a *render* (output) device in shared, event-driven
//! mode with `autoconvert` (`AUTOCONVERTPCM`), so the audio engine converts
//! between our f32 stream format and the device mix format.
//!
//! Known limitation (M1): a stream stays on the device that was the default
//! when it started. Following default-device changes is part of M2.

pub(crate) mod capture;
pub(crate) mod playback;

use crate::backend::{self, AudioError, BackendState, Ready};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use wasapi::{
    initialize_mta, AudioClient, DeviceEnumerator, Direction, Handle, SampleType, StreamMode,
    WasapiError, WaveFormat,
};

/// Stops the WASAPI thread when dropped.
pub(crate) struct Guard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn err(what: &'static str) -> impl Fn(WasapiError) -> String {
    move |e| format!("{what}: {e}")
}

/// Runs `body` on a new COM (MTA) thread; it must poll the stop flag.
pub(crate) fn start(
    thread_name: &str,
    state: Arc<BackendState>,
    body: impl FnOnce(&AtomicBool, &Ready) -> Result<(), String> + Send + 'static,
) -> Result<Guard, AudioError> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = backend::spawn(thread_name, state, move |ready| {
        // This thread is ours alone, so the MTA is always the right choice.
        initialize_mta()
            .ok()
            .map_err(|e| format!("COM init: {e}"))?;
        body(&thread_stop, ready)
    })?;
    Ok(Guard {
        stop,
        thread: Some(thread),
    })
}

/// An initialized client on an output device, opened in `direction`:
/// `Capture` means loopback, `Render` means normal playback.
pub(crate) struct OpenClient {
    pub client: AudioClient,
    pub event: Handle,
    pub buffer_frames: usize,
}

pub(crate) fn open_client(
    device: Option<&str>,
    direction: Direction,
    sample_rate: u32,
    channels: u16,
) -> Result<OpenClient, String> {
    let enumerator = DeviceEnumerator::new().map_err(err("device enumerator"))?;
    let device = match device {
        None => enumerator
            .get_default_device(Direction::Render)
            // Loopback capture also needs an output device to tap.
            .map_err(|e| {
                format!(
                    "no default audio output device (is a sound device enabled, and is this \
                     running in the desktop session rather than over SSH? \
                     `--source tone` / `--output none` work without one): {e}"
                )
            })?,
        Some(name) => enumerator
            .get_device_collection(Direction::Render)
            .and_then(|c| c.get_device_with_name(name))
            .map_err(err("output device"))?,
    };
    let device_name = device.get_friendlyname().unwrap_or_else(|_| "?".into());

    let mut client = device.get_iaudioclient().map_err(err("audio client"))?;
    let format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        sample_rate as usize,
        channels as usize,
        None,
    );
    let (default_period, _min_period) = client.get_device_period().map_err(err("device period"))?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: default_period,
    };
    // Render device + Capture direction = loopback.
    client
        .initialize_client(&format, direction, mode, None)
        .map_err(|e| format!("init {direction:?} on \"{device_name}\": {e}"))?;
    let event = client.set_get_eventhandle().map_err(err("event handle"))?;
    let buffer_frames = client.get_buffer_size().map_err(err("buffer size"))? as usize;
    Ok(OpenClient {
        client,
        event,
        buffer_frames,
    })
}
