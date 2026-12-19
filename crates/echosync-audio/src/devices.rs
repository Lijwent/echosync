//! The machine's audio outputs: what a sender can capture (an output's
//! loopback or monitor) and where a receiver can play.

use crate::backend::AudioError;

/// An audio output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDevice {
    /// What [`CaptureConfig::device`] and [`PlaybackConfig::device`] take.
    /// Windows: the friendly name. PipeWire: the sink's `node.name`.
    ///
    /// [`CaptureConfig::device`]: crate::CaptureConfig::device
    /// [`PlaybackConfig::device`]: crate::PlaybackConfig::device
    pub id: String,
    /// What to show the user.
    pub name: String,
}

/// Lists the active audio outputs. Runs on its own thread, so it does not
/// depend on how the caller's thread set up COM (Windows) or on PipeWire
/// objects being `Send`.
pub fn list_outputs() -> Result<Vec<OutputDevice>, AudioError> {
    std::thread::Builder::new()
        .name("echosync-list-outputs".into())
        .spawn(list_here)
        .map_err(|e| AudioError::Backend(format!("cannot spawn a thread: {e}")))?
        .join()
        .map_err(|_| AudioError::Backend("listing the outputs panicked".into()))?
        .map_err(AudioError::Backend)
}

#[cfg(windows)]
fn list_here() -> Result<Vec<OutputDevice>, String> {
    use crate::wasapi::err;
    use wasapi::{initialize_mta, DeviceEnumerator, Direction};
    initialize_mta()
        .ok()
        .map_err(|e| format!("COM init: {e}"))?;
    let enumerator = DeviceEnumerator::new().map_err(err("device enumerator"))?;
    let devices = enumerator
        .get_device_collection(Direction::Render)
        .map_err(err("output devices"))?;
    let count = devices.get_nbr_devices().map_err(err("output devices"))?;
    let mut out = Vec::new();
    for i in 0..count {
        let name = devices
            .get_device_at_index(i)
            .and_then(|d| d.get_friendlyname())
            .map_err(err("output device"))?;
        out.push(OutputDevice {
            id: name.clone(),
            name,
        });
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn list_here() -> Result<Vec<OutputDevice>, String> {
    use crate::pipewire::err;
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

    let found: Rc<RefCell<Vec<OutputDevice>>> = Rc::default();
    let done = Rc::new(Cell::new(false));
    // Every global already known is announced before the answer to this
    // round trip.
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
            let Some(props) = g.props else { return };
            if props.get(*pw::keys::MEDIA_CLASS) != Some("Audio/Sink") {
                return;
            }
            let Some(id) = props.get(*pw::keys::NODE_NAME) else {
                return;
            };
            if crate::pipewire::app::is_our_sink(id) {
                return; // Ours, not an output of the machine.
            }
            let name = props
                .get(*pw::keys::NODE_DESCRIPTION)
                .or_else(|| props.get(*pw::keys::NODE_NICK))
                .unwrap_or(id);
            found2.borrow_mut().push(OutputDevice {
                id: id.to_string(),
                name: name.to_string(),
            });
        })
        .register();
    while !done.get() {
        mainloop.run();
    }
    let out = found.borrow().clone();
    Ok(out)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn list_here() -> Result<Vec<OutputDevice>, String> {
    Ok(Vec::new())
}
