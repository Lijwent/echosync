//! Plumbing shared by all backends: a thread that reports startup success or
//! failure, and state shared between the backend thread and the caller.

use std::fmt;
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Debug)]
pub enum AudioError {
    /// This OS has no backend for the operation (yet).
    Unsupported,
    /// The backend failed to start, or failed while running.
    Backend(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::Unsupported => write!(f, "not supported on this OS"),
            AudioError::Backend(msg) => write!(f, "audio backend error: {msg}"),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<AudioError> for std::io::Error {
    fn from(e: AudioError) -> Self {
        std::io::Error::other(e)
    }
}

/// State shared between a backend thread and the stream handle.
#[derive(Debug, Default)]
pub(crate) struct BackendState {
    /// Samples lost at the device boundary: capture overruns (ring full) or
    /// playback underruns (ring empty).
    pub xrun_samples: AtomicU64,
    /// Samples that went through the device callback.
    pub processed_samples: AtomicU64,
    /// Playback: time from the device callback taking a sample to its being
    /// heard, as the system estimates it, in microseconds.
    pub latency_us: AtomicU64,
    /// Set when the backend stops because of an error.
    pub error: Mutex<Option<String>>,
}

impl BackendState {
    pub fn fail(&self, msg: impl Into<String>) {
        let mut slot = self.error.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(msg.into());
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Sent by a backend body once its stream is running.
pub(crate) type Ready = mpsc::Sender<Result<(), String>>;

/// Runs `body` on a new thread and waits until it signals `ready` (or fails).
///
/// Errors before `ready` are returned from here; later errors are recorded in
/// `state`, where the stream handle picks them up.
pub(crate) fn spawn(
    name: &str,
    state: Arc<BackendState>,
    body: impl FnOnce(&Ready) -> Result<(), String> + Send + 'static,
) -> Result<JoinHandle<()>, AudioError> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if let Err(e) = body(&ready_tx) {
                if ready_tx.send(Err(e.clone())).is_err() {
                    state.fail(e);
                }
            }
        })
        .map_err(|e| AudioError::Backend(format!("cannot spawn {name} thread: {e}")))?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(AudioError::Backend(e))
        }
        Err(_) => Err(AudioError::Backend(format!(
            "{name} thread exited during startup"
        ))),
    }
}
