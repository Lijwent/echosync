//! Apps playing audio, for capturing one of them ([`CaptureConfig::app`]).
//!
//! [`CaptureConfig::app`]: crate::CaptureConfig::app

use crate::backend::AudioError;

/// An app with an audio stream open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioApp {
    /// What [`CaptureConfig::app`] takes. Windows: the executable's file
    /// name (`firefox.exe`). PipeWire: the stream's
    /// `application.process.binary`, else its `application.name`.
    ///
    /// [`CaptureConfig::app`]: crate::CaptureConfig::app
    pub id: String,
    /// What to show the user.
    pub name: String,
}

/// Lists the apps that have an audio output stream open (playing or
/// paused), except EchoSync itself, sorted by name. Runs on its own thread,
/// like [`list_outputs`](crate::list_outputs).
pub fn list_apps() -> Result<Vec<AudioApp>, AudioError> {
    let mut apps = std::thread::Builder::new()
        .name("echosync-list-apps".into())
        .spawn(list_here)
        .map_err(|e| AudioError::Backend(format!("cannot spawn a thread: {e}")))?
        .join()
        .map_err(|_| AudioError::Backend("listing the apps panicked".into()))?
        .map_err(AudioError::Backend)?;
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps.dedup_by(|a, b| a.id == b.id);
    Ok(apps)
}

#[cfg(windows)]
fn list_here() -> Result<Vec<AudioApp>, String> {
    use crate::wasapi::{err, processes};
    use wasapi::{initialize_mta, DeviceEnumerator, Direction, SessionState};
    initialize_mta()
        .ok()
        .map_err(|e| format!("COM init: {e}"))?;
    let table = processes()?;
    let own = std::process::id();
    let enumerator = DeviceEnumerator::new().map_err(err("device enumerator"))?;
    let devices = enumerator
        .get_device_collection(Direction::Render)
        .map_err(err("output devices"))?;
    let mut out: Vec<AudioApp> = Vec::new();
    for device in &devices {
        let Ok(device) = device else { continue };
        let Ok(sessions) = device
            .get_iaudiosessionmanager()
            .and_then(|m| m.get_audiosessionenumerator())
        else {
            continue;
        };
        for session in &sessions {
            let Ok(session) = session else { continue };
            if session.get_state().ok() == Some(SessionState::Expired) {
                continue;
            }
            // 0: system sounds.
            let Ok(pid) = session.get_process_id() else {
                continue;
            };
            if pid == 0 || pid == own {
                continue;
            }
            let Some(p) = table.iter().find(|p| p.pid == pid) else {
                continue;
            };
            // A browser plays from a helper process: name the app after
            // the top of its tree, which process loopback captures whole.
            let root = crate::wasapi::root_of(&table, p);
            if out.iter().any(|a| a.id.eq_ignore_ascii_case(&root.exe)) {
                continue;
            }
            let name = root
                .exe
                .strip_suffix(".exe")
                .or_else(|| root.exe.strip_suffix(".EXE"))
                .unwrap_or(&root.exe)
                .to_string();
            out.push(AudioApp {
                id: root.exe.clone(),
                name,
            });
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn list_here() -> Result<Vec<AudioApp>, String> {
    use crate::pipewire::{err, stream_app};
    use pipewire as pw;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(err("main loop"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(err("context"))?;
    let core = context.connect_rc(None).map_err(err(
        "cannot connect to the PipeWire daemon (is PipeWire running?)",
    ))?;
    let registry = core.get_registry().map_err(err("registry"))?;

    let found: Rc<RefCell<Vec<AudioApp>>> = Rc::default();
    let done = Rc::new(Cell::new(false));
    let pending = core.sync(0).map_err(err("sync"))?;
    let (done2, ml) = (done.clone(), mainloop.clone());
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                done2.set(true);
                ml.quit();
            }
        })
        .register();
    let found2 = found.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |g| {
            if let Some(app) = g.props.and_then(stream_app) {
                found2.borrow_mut().push(app);
            }
        })
        .register();
    while !done.get() {
        mainloop.run();
    }
    let out = found.borrow().clone();
    Ok(out)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn list_here() -> Result<Vec<AudioApp>, String> {
    Ok(Vec::new())
}
