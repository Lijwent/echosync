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

/// A running process.
pub(crate) struct Process {
    pub pid: u32,
    pub parent: u32,
    /// Executable file name, e.g. `firefox.exe`.
    pub exe: String,
}

/// A snapshot of the running processes.
pub(crate) fn processes() -> Result<Vec<Process>, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: plain Win32 calls on a snapshot handle we own and close; the
    // entry is sized as the API requires.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("process list: {e}"))?;
        let mut out = Vec::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snap, &mut entry).is_ok();
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            out.push(Process {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                exe: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
            more = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
        Ok(out)
    }
}

/// The top of `p`'s tree of processes with the same executable: browsers
/// play from a child of their main process. Process loopback captures a
/// whole tree from its top.
pub(crate) fn root_of<'a>(table: &'a [Process], p: &'a Process) -> &'a Process {
    let mut cur = p;
    // Bounded: parent ids can be stale and form a loop.
    for _ in 0..64 {
        match table
            .iter()
            .find(|q| q.pid == cur.parent && q.pid != cur.pid && q.exe.eq_ignore_ascii_case(&p.exe))
        {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    cur
}

/// The process whose tree plays `app` (an executable name).
pub(crate) fn app_process(app: &str) -> Result<u32, String> {
    let table = processes()?;
    table
        .iter()
        .filter(|p| p.exe.eq_ignore_ascii_case(app) && p.pid != std::process::id())
        .map(|p| root_of(&table, p).pid)
        .min()
        .ok_or_else(|| format!("{app} is not running"))
}

/// A process-loopback capture client on `pid`'s process tree (Windows 10
/// 2004 or later). Its buffer size is not known: the API reports nonsense.
pub(crate) fn open_app_client(
    pid: u32,
    sample_rate: u32,
    channels: u16,
) -> Result<OpenClient, String> {
    let mut client = AudioClient::new_application_loopback_client(pid, true)
        .map_err(|e| format!("app capture (needs Windows 10 2004 or later): {e}"))?;
    let format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        sample_rate as usize,
        channels as usize,
        None,
    );
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        // Ignored in this mode.
        buffer_duration_hns: 100_000,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|e| format!("init app capture: {e}"))?;
    let event = client.set_get_eventhandle().map_err(err("event handle"))?;
    Ok(OpenClient {
        client,
        event,
        buffer_frames: 0,
    })
}
