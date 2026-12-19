//! EchoSync's own output on PipeWire: an "EchoSync" sink that apps play to,
//! and what is routed to it.
//!
//! The sink is the capture stream itself ([`super::capture`]), so it goes
//! away with our connection. Two things can be routed to it:
//!
//! - **One app.** Its streams are moved the way pavucontrol and `wpctl` do
//!   it: a `target.object` entry for the stream in the session manager's
//!   `default` metadata, naming the sink. Streams the app opens later are
//!   moved too.
//! - **Everything.** The sink becomes the configured default output, as when
//!   the user picks it in the sound settings.
//!
//! On drop both are undone, and the session manager moves the streams back.

use crate::AudioApp;
use pipewire as pw;
use pw::metadata::{Metadata, MetadataListener};
use pw::registry::RegistryRc;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;
use std::cell::RefCell;
use std::rc::Rc;

/// `node.name` of the sink when everything is routed to it.
const SINK_NAME: &str = "echosync";
/// The same for one app. Another name, because WirePlumber remembers every
/// output that was once the configured default, and would pick it again.
const APP_SINK_NAME: &str = "echosync-app";

/// Whether a node is one of our sinks.
pub(crate) fn is_our_sink(name: &str) -> bool {
    name == SINK_NAME || name == APP_SINK_NAME
}

/// Metadata entry of the default output the user configured.
const DEFAULT_KEY: &str = "default.configured.audio.sink";

/// Metadata entry of the default output in use.
const EFFECTIVE_KEY: &str = "default.audio.sink";

/// Whether this is the stream of an EchoSync receiver on this machine.
fn is_our_playback(props: &DictRef) -> bool {
    props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio")
        && props.get(*pw::keys::APP_NAME) == Some("EchoSync")
}

/// What is played to the EchoSync sink.
pub(crate) enum Routed {
    /// This app ([`AudioApp::id`] or name).
    App(String),
    /// Everything that follows the default output.
    Everything,
}

impl Routed {
    pub(crate) fn sink_name(&self) -> &'static str {
        match self {
            Routed::App(_) => APP_SINK_NAME,
            Routed::Everything => SINK_NAME,
        }
    }
}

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

/// Routes audio to the sink for as long as it lives.
pub(crate) struct Router {
    _listener: pw::registry::Listener,
    _registry: RegistryRc,
    state: Rc<RefCell<State>>,
}

struct State {
    routed: Routed,
    /// The session manager's `default` metadata, once bound.
    metadata: Option<(Metadata, MetadataListener)>,
    /// The sink's `object.serial`, once it is announced.
    sink_serial: Option<String>,
    /// The app's streams, by global id, and whether they were moved.
    streams: Vec<(u32, bool)>,
    default: DefaultOutput,
    /// Streams of receivers here, and whether they were kept on the real
    /// output: following the default, they would feed back into the sink.
    receivers: Vec<(u32, bool)>,
    /// The output in use before ours, as the metadata has it.
    real_output: Option<String>,
}

/// The name in a metadata value like `{"name":"alsa_output.pci"}`.
fn node_name(value: &str) -> Option<&str> {
    let mut quoted = value.split('"').skip(1);
    while let Some(s) = quoted.next() {
        if s == "name" {
            return quoted.nth(1);
        }
    }
    None
}

/// The configured default output, as the metadata reports it.
#[derive(Debug, Default)]
struct DefaultOutput {
    /// We made the sink the default.
    set: bool,
    /// It already was when we came: left by a sender that was killed, so
    /// what the user had configured is not known.
    stale: bool,
    current: Option<String>,
    /// What to put back: the last one that was not ours.
    previous: Option<String>,
}

impl DefaultOutput {
    fn ours() -> String {
        format!("{{\"name\":\"{SINK_NAME}\"}}")
    }

    fn is_ours(value: &str) -> bool {
        node_name(value) == Some(SINK_NAME)
    }

    /// The entry changed, or its value was sent when we subscribed. The
    /// server sends the values it has before it handles our own change, so
    /// the one to put back always comes first.
    fn reported(&mut self, value: Option<&str>) {
        self.current = value.map(str::to_string);
        if value.is_some_and(Self::is_ours) {
            self.stale |= !self.set;
        } else {
            self.previous = self.current.clone();
        }
    }

    /// What to write when done: `None` to leave the entry alone, because
    /// the user picked another output meanwhile. `real`: the output in use
    /// before ours, which after a killed sender is the one the session
    /// manager fell back to, from those the user had configured.
    fn restore<'a>(&'a self, real: Option<&'a str>) -> Option<Option<&'a str>> {
        let previous = self.previous.as_deref();
        (self.set && self.current.as_deref().is_some_and(Self::is_ours))
            .then_some(previous.or(real.filter(|_| self.stale)))
    }
}

impl State {
    /// Routes what is not routed yet, once the metadata and the sink are
    /// known.
    fn apply(&mut self) {
        let (Some((md, _)), Some(serial)) = (&self.metadata, &self.sink_serial) else {
            return;
        };
        for (id, moved) in self.streams.iter_mut().filter(|(_, m)| !*m) {
            md.set_property(*id, "target.object", Some("Spa:Id"), Some(serial));
            *moved = true;
        }
        if !matches!(self.routed, Routed::Everything) {
            return;
        }
        if let Some(name) = self.real_output.as_deref().and_then(node_name) {
            for (id, moved) in self.receivers.iter_mut().filter(|(_, m)| !*m) {
                md.set_property(*id, "target.object", Some("Spa:String"), Some(name));
                *moved = true;
            }
        }
        if !self.default.set {
            let ours = DefaultOutput::ours();
            md.set_property(0, DEFAULT_KEY, Some("Spa:String:JSON"), Some(&ours));
            self.default.set = true;
        }
    }
}

impl Router {
    /// Starts routing to the sink, which may appear later.
    pub(crate) fn start(core: &pw::core::CoreRc, routed: Routed) -> Result<Self, String> {
        let registry = core.get_registry_rc().map_err(super::err("registry"))?;
        let state = Rc::new(RefCell::new(State {
            routed,
            metadata: None,
            sink_serial: None,
            streams: Vec::new(),
            default: DefaultOutput::default(),
            receivers: Vec::new(),
            real_output: None,
        }));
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
                            let st = Rc::downgrade(&st);
                            let listener = md
                                .add_listener_local()
                                .property(move |_, key, _, value| {
                                    let Some(st) = st.upgrade() else { return 0 };
                                    let mut s = st.borrow_mut();
                                    match (key, value) {
                                        (Some(DEFAULT_KEY), _) => s.default.reported(value),
                                        (Some(EFFECTIVE_KEY), Some(v))
                                            if !DefaultOutput::is_ours(v) =>
                                        {
                                            s.real_output = Some(v.to_string());
                                            s.apply();
                                        }
                                        _ => {}
                                    }
                                    0
                                })
                                .register();
                            s.metadata = Some((md, listener));
                        }
                    }
                    ObjectType::Node
                        if props.get(*pw::keys::NODE_NAME) == Some(s.routed.sink_name()) =>
                    {
                        s.sink_serial = props.get(*pw::keys::OBJECT_SERIAL).map(str::to_string);
                    }
                    ObjectType::Node if is_our_playback(props) => {
                        // One told where to play stays there anyway.
                        if props.get(*pw::keys::TARGET_OBJECT).is_none() {
                            s.receivers.push((g.id, false));
                        }
                    }
                    ObjectType::Node => match (stream_app(props), &s.routed) {
                        (Some(a), Routed::App(app)) if a.id == *app || a.name == *app => {
                            s.streams.push((g.id, false))
                        }
                        _ => return,
                    },
                    _ => return,
                }
                s.apply();
            })
            .global_remove(move |id| {
                let mut s = st2.borrow_mut();
                s.streams.retain(|(i, _)| *i != id);
                s.receivers.retain(|(i, _)| *i != id);
            })
            .register();
        Ok(Self {
            _listener: listener,
            _registry: registry,
            state,
        })
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let s = self.state.borrow();
        if let Some((md, _)) = &s.metadata {
            let moved = s.streams.iter().chain(&s.receivers);
            for (id, _) in moved.filter(|(_, moved)| *moved) {
                md.set_property(*id, "target.object", None, None);
            }
            if let Some(previous) = s.default.restore(s.real_output.as_deref()) {
                md.set_property(
                    0,
                    DEFAULT_KEY,
                    previous.map(|_| "Spa:String:JSON"),
                    previous,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_output_is_put_back() {
        let speakers = r#"{"name":"speakers"}"#;
        let mut d = DefaultOutput::default();
        d.reported(Some(speakers));
        assert_eq!(d.restore(None), None, "not changed by us");
        d.set = true;
        d.reported(Some(r#"{ "name": "echosync" }"#));
        assert_eq!(d.restore(Some("other")), Some(Some(speakers)));
        // The user picked another output while sending: theirs stays.
        d.reported(Some(r#"{"name":"headset"}"#));
        assert_eq!(d.restore(None), None);
    }

    #[test]
    fn a_default_left_by_a_killed_sender_is_replaced() {
        let speakers = r#"{"name":"speakers"}"#;
        let mut d = DefaultOutput::default();
        d.reported(Some(&DefaultOutput::ours()));
        d.set = true;
        d.reported(Some(&DefaultOutput::ours()));
        assert_eq!(d.restore(Some(speakers)), Some(Some(speakers)));
    }

    #[test]
    fn reads_the_node_name() {
        assert_eq!(node_name(r#"{ "name": "a.b" }"#), Some("a.b"));
        assert_eq!(node_name(r#"{"other":"name"}"#), None);
        assert_eq!(node_name(""), None);
    }

    #[test]
    fn no_default_output_configured_before() {
        let mut d = DefaultOutput {
            set: true,
            ..Default::default()
        };
        d.reported(Some(&DefaultOutput::ours()));
        assert_eq!(d.restore(Some("speakers")), Some(None));
    }
}
