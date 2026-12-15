//! Windows capture: WASAPI loopback on a render (output) device.
//!
//! Initializing a *render* device's audio client in the *capture* direction
//! makes the `wasapi` crate set `AUDCLNT_STREAMFLAGS_LOOPBACK`: we receive the
//! mix the device is playing. With `autoconvert` (`AUTOCONVERTPCM`), the audio
//! engine converts it to the requested f32 rate and channel count.
//!
//! Loopback delivers **no packets while nothing plays**. The thread just keeps
//! waiting, and [`CapturedStream`] fills the gap with silence.
//!
//! Known limitation (M1): the stream stays on the device that was default at
//! start. Following default-device changes is part of M2 robustness.

use crate::capture::{CaptureConfig, CaptureError};
use crate::stream::{CaptureWriter, CapturedStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use wasapi::{
    initialize_mta, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
};

/// Event wait timeout. Loopback event signalling is unreliable on some
/// Windows builds, so the wait doubles as a 5 ms polling fallback.
const WAIT_MS: u32 = 5;

struct Guard {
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

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, CaptureError> {
    let (writer, pending) = CapturedStream::channel(&config);
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let thread_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name("echosync-wasapi".into())
        .spawn(move || {
            let shared = writer.shared.clone();
            if let Err(e) = run(&config, writer, &thread_stop, &ready_tx) {
                if ready_tx.send(Err(e.clone())).is_err() {
                    shared.fail(e);
                }
            }
        })
        .map_err(|e| CaptureError::Backend(format!("cannot spawn WASAPI thread: {e}")))?;

    let guard = Guard {
        stop,
        thread: Some(thread),
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(pending.finish(Box::new(guard))),
        Ok(Err(e)) => Err(CaptureError::Backend(e)),
        Err(_) => Err(CaptureError::Backend(
            "WASAPI thread exited during startup".into(),
        )),
    }
}

fn run(
    config: &CaptureConfig,
    mut writer: CaptureWriter,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    fn err(what: &'static str) -> impl Fn(WasapiError) -> String {
        move |e| format!("{what}: {e}")
    }

    // S_FALSE (already initialized) is fine; a different apartment is not our problem
    // since this thread is ours alone.
    initialize_mta()
        .ok()
        .map_err(|e| format!("COM init: {e}"))?;

    let enumerator = DeviceEnumerator::new().map_err(err("device enumerator"))?;
    let device = match &config.device {
        None => enumerator
            .get_default_device(Direction::Render)
            .map_err(err("default output device"))?,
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
        config.sample_rate as usize,
        config.channels as usize,
        None,
    );
    let block_align = format.get_blockalign() as usize;
    let (default_period, _min_period) = client.get_device_period().map_err(err("device period"))?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: default_period,
    };
    // Render device + Capture direction = loopback.
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|e| format!("loopback init on \"{device_name}\": {e}"))?;
    let event = client.set_get_eventhandle().map_err(err("event handle"))?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(err("capture client"))?;
    let buffer_frames = client.get_buffer_size().map_err(err("buffer size"))? as usize;

    let mut bytes = vec![0u8; buffer_frames * block_align];
    let mut samples = vec![0f32; buffer_frames * config.channels as usize];

    client.start_stream().map_err(err("start stream"))?;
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
                let (frames, _info) = capture.read_from_device(&mut bytes).map_err(err("read"))?;
                let n = frames as usize * config.channels as usize;
                for (dst, src) in samples[..n].iter_mut().zip(bytes.chunks_exact(4)) {
                    *dst = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
                }
                writer.push(&samples[..n]);
            }
            match event.wait_for_event(WAIT_MS) {
                Ok(()) | Err(WasapiError::EventTimeout) => {}
                Err(e) => return Err(format!("event wait: {e}")),
            }
        }
        Ok(())
    })();
    let _ = client.stop_stream();
    result
}
