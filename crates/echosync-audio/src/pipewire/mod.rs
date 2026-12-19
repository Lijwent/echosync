//! PipeWire backends (Linux).
//!
//! PipeWire objects are not `Send`, so each stream gets a dedicated thread
//! that owns its main loop. A `pipewire::channel` tells that loop to quit when
//! the stream handle is dropped.
//!
//! Both directions fix the stream format to F32LE at the requested rate and
//! channel count. PipeWire's adapter converts to and from the graph format,
//! so no resampling happens in EchoSync.

pub(crate) mod app;
pub(crate) mod capture;
pub(crate) mod playback;

use crate::backend::{self, AudioError, BackendState};
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::param::format::{MediaSubtype, MediaType};
use pw::spa::param::format_utils;
use pw::spa::pod::Pod;
use std::any::Any;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) use app::stream_app;

/// What a PipeWire thread is asked to do.
pub(crate) enum Msg {
    Quit,
    /// Tell the apps playing to our sink how late they are heard.
    Latency(Duration),
}

/// What [`start`]'s setup returns.
pub(crate) struct Running {
    /// Must stay alive while the thread runs.
    pub keep: Box<dyn Any>,
    /// Handles [`Msg::Latency`].
    pub set_latency: Option<Box<dyn Fn(Duration)>>,
}

/// Stops the PipeWire thread when dropped.
pub(crate) struct Guard {
    quit: Option<pw::channel::Sender<Msg>>,
    thread: Option<JoinHandle<()>>,
}

impl Guard {
    pub fn sender(&self) -> pw::channel::Sender<Msg> {
        self.quit.clone().expect("taken only on drop")
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(quit) = self.quit.take() {
            let _ = quit.send(Msg::Quit);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn err(what: &'static str) -> impl Fn(pw::Error) -> String {
    move |e| format!("{what}: {e}")
}

/// Starts a PipeWire thread. `setup` runs on that thread: it creates and
/// connects the stream, and returns whatever must stay alive while it runs.
pub(crate) fn start(
    thread_name: &str,
    state: Arc<BackendState>,
    setup: impl FnOnce(&pw::core::CoreRc) -> Result<Running, String> + Send + 'static,
) -> Result<Guard, AudioError> {
    let (quit_tx, quit_rx) = pw::channel::channel::<Msg>();
    let thread = backend::spawn(thread_name, state, move |ready| {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(err("main loop"))?;
        let context = pw::context::ContextRc::new(&mainloop, None).map_err(err("context"))?;
        let core = context.connect_rc(None).map_err(err(
            "cannot connect to the PipeWire daemon (is PipeWire running?)",
        ))?;
        let Running { keep, set_latency } = setup(&core)?;
        let ml = mainloop.clone();
        let quit = quit_rx.attach(mainloop.loop_(), move |msg| match msg {
            Msg::Quit => ml.quit(),
            Msg::Latency(d) => {
                if let Some(set) = &set_latency {
                    set(d)
                }
            }
        });
        let _ = ready.send(Ok(()));
        mainloop.run();
        drop(quit);
        // Dropping may send last requests (an app capture gives the app's
        // streams back): let them reach the daemon before disconnecting.
        drop(keep);
        roundtrip(&core, &mainloop);
        Ok(())
    })?;
    Ok(Guard {
        quit: Some(quit_tx),
        thread: Some(thread),
    })
}

/// Runs the main loop until the daemon has handled every request sent so
/// far, or for at most a second.
pub(crate) fn roundtrip(core: &pw::core::CoreRc, mainloop: &pw::main_loop::MainLoopRc) {
    let Ok(pending) = core.sync(0) else { return };
    let ml = mainloop.clone();
    let _done = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                ml.quit();
            }
        })
        .register();
    let ml = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml.quit());
    let _ = timer.update_timer(Some(std::time::Duration::from_secs(1)), None);
    mainloop.run();
}

/// Common stream properties; `role` is "Capture" or "Playback".
pub(crate) fn stream_props(
    category: &str,
    node_name: &str,
    sample_rate: u32,
    device: Option<&str>,
) -> pw::properties::PropertiesBox {
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => category,
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::APP_NAME => "EchoSync",
        *pw::keys::NODE_NAME => node_name,
        // Ask for a 10 ms quantum: lower latency and smaller bursts.
        *pw::keys::NODE_LATENCY => format!("{}/{}", sample_rate / 100, sample_rate),
    };
    if let Some(device) = device {
        props.insert(*pw::keys::TARGET_OBJECT, device);
    }
    props
}

/// Checks a negotiated `Format` param against what we asked for.
/// Returns `None` for params that are not a raw audio format.
pub(crate) fn negotiated_format(id: u32, param: Option<&Pod>) -> Option<(u32, u32)> {
    let param = param?;
    if id != spa::param::ParamType::Format.as_raw() {
        return None;
    }
    let Ok((MediaType::Audio, MediaSubtype::Raw)) = format_utils::parse_format(param) else {
        return None;
    };
    let mut info = AudioInfoRaw::default();
    info.parse(param).ok()?;
    Some((info.rate(), info.channels()))
}

/// Serializes an `EnumFormat` pod fixing F32LE / rate / channels.
pub(crate) fn format_param(rate: u32, channels: u16) -> Result<Vec<u8>, String> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(channels as u32);
    let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    match channels {
        1 => position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO,
        2 => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
        _ => {} // unpositioned: PipeWire maps channels in order
    }
    info.set_position(position);

    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("format pod: {e:?}"))
}

/// Serializes a `Latency` param: what plays into our sink is heard this
/// much later.
pub(crate) fn latency_param(latency: Duration) -> Result<Vec<u8>, String> {
    use spa::pod::{Property, Value};
    let ns = latency.as_nanos().min(i64::MAX as u128) as i64;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamLatency.as_raw(),
        id: spa::param::ParamType::Latency.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_LATENCY_direction,
                Value::Id(spa::utils::Id(spa::sys::SPA_DIRECTION_INPUT)),
            ),
            Property::new(spa::sys::SPA_PARAM_LATENCY_minNs, Value::Long(ns)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_maxNs, Value::Long(ns)),
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("latency pod: {e:?}"))
}

/// Connects `stream` with the fixed format and the usual flags.
/// `autoconnect`: the session manager links it; not for a sink.
pub(crate) fn connect(
    stream: &pw::stream::Stream,
    direction: spa::utils::Direction,
    rate: u32,
    channels: u16,
    autoconnect: bool,
) -> Result<(), String> {
    let format_pod = format_param(rate, channels)?;
    let mut flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    if autoconnect {
        flags |= pw::stream::StreamFlags::AUTOCONNECT;
    }
    let mut params = [Pod::from_bytes(&format_pod).ok_or("invalid format pod")?];
    stream
        .connect(direction, None, flags, &mut params)
        .map_err(err("stream connect"))
}
