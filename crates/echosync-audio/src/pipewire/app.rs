//! Capturing one app on PipeWire: an "EchoSync" virtual sink, and the app's
//! output streams moved to it.
//!
//! The sink is a `support.null-audio-sink` node owned by our connection, so
//! it goes away with it. Streams are moved the way pavucontrol and
//! `wpctl` do it: a `target.object` entry for the stream in the session
//! manager's `default` metadata, naming the sink. Streams the app opens
//! later are moved too. On drop the entries are removed, so the session
//! manager moves the streams back to the default output.

use crate::AudioApp;
use pipewire as pw;
use pw::metadata::Metadata;
use pw::registry::RegistryRc;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;
use std::cell::RefCell;
use std::rc::Rc;

/// `node.name` of the virtual sink.
pub(crate) const SINK_NAME: &str = "echosync-app-capture";

/// The app an output stream belongs to, `None` for other nodes and for
/// EchoSync's own streams.
pub(crate) fn stream_app(props: &DictRef) -> Option<AudioApp> {
    if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
        return None;
    }
    let name = props.get(*pw::keys::APP_NAME);
    if name == Some("EchoSync") {
        return None;
    }
    let binary = props.get(*pw::keys::APP_PROCESS_BINARY);
    let id = binary.or(name)?;
    Some(AudioApp {
        id: id.to_string(),
        name: name.unwrap_or(id).to_string(),
    })
}

/// The virtual sink, and the watch that moves the app's streams to it.
pub(crate) struct AppMover {
    _sink: pw::node::Node,
    _listener: pw::registry::Listener,
    _registry: RegistryRc,
    state: Rc<RefCell<State>>,
}

#[derive(Default)]
struct State {
    /// The session manager's `default` metadata, once bound.
    metadata: Option<Metadata>,
    /// The sink's `object.serial`, once it is announced.
    sink_serial: Option<String>,
    /// The app's streams, by global id, and whether they were moved.
    streams: Vec<(u32, bool)>,
}

impl State {
    /// Moves the streams not moved yet, once the metadata and the sink are
    /// known.
    fn apply(&mut self) {
        let (Some(md), Some(serial)) = (&self.metadata, &self.sink_serial) else {
            return;
        };
        for (id, moved) in self.streams.iter_mut().filter(|(_, m)| !*m) {
            md.set_property(*id, "target.object", Some("Spa:Id"), Some(serial));
            *moved = true;
        }
    }
}

impl AppMover {
    /// Creates the sink and starts moving `app`'s streams (an
    /// [`AudioApp::id`] or name). The sink exists on the server once the
    /// next round trip completes.
    pub(crate) fn start(
        core: &pw::core::CoreRc,
        app: &str,
        sample_rate: u32,
        channels: u16,
    ) -> Result<Self, String> {
        use super::err;
        let props = pw::properties::properties! {
            "factory.name" => "support.null-audio-sink",
            *pw::keys::NODE_NAME => SINK_NAME,
            *pw::keys::NODE_DESCRIPTION => "EchoSync (app capture)",
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            "audio.position" => if channels == 1 { "MONO" } else { "FL,FR" },
            "audio.rate" => sample_rate.to_string(),
            "node.virtual" => "true",
            // Never the default output: any real output wins over it.
            "priority.session" => "-1",
            "object.linger" => "false",
        };
        let sink: pw::node::Node = core
            .create_object("adapter", &props)
            .map_err(err("create the EchoSync sink"))?;

        let registry = core.get_registry_rc().map_err(err("registry"))?;
        let state: Rc<RefCell<State>> = Rc::default();
        let app = app.to_string();
        let (st, reg) = (state.clone(), registry.downgrade());
        let st2 = state.clone();
        let listener = registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                let mut s = st.borrow_mut();
                match g.type_ {
                    ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                        if let Some(md) = reg.upgrade().and_then(|r| r.bind::<Metadata, _>(g).ok())
                        {
                            s.metadata = Some(md);
                        }
                    }
                    ObjectType::Node if props.get(*pw::keys::NODE_NAME) == Some(SINK_NAME) => {
                        s.sink_serial = props.get(*pw::keys::OBJECT_SERIAL).map(str::to_string);
                    }
                    ObjectType::Node => match stream_app(props) {
                        Some(a) if a.id == app || a.name == app => s.streams.push((g.id, false)),
                        _ => return,
                    },
                    _ => return,
                }
                s.apply();
            })
            .global_remove(move |id| st2.borrow_mut().streams.retain(|(s, _)| *s != id))
            .register();
        Ok(Self {
            _sink: sink,
            _listener: listener,
            _registry: registry,
            state,
        })
    }
}

impl Drop for AppMover {
    fn drop(&mut self) {
        let s = self.state.borrow();
        if let Some(md) = &s.metadata {
            for (id, _) in s.streams.iter().filter(|(_, moved)| *moved) {
                md.set_property(*id, "target.object", None, None);
            }
        }
    }
}
