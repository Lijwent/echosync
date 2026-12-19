//! Linux capture, in one of two ways:
//!
//! - **An output's monitor.** `stream.capture.sink = true` tells the session
//!   manager (WirePlumber) to link our input stream to the *monitor* ports of
//!   the default (or given) sink, so it records what is being played.
//! - **Our own output.** The stream is itself a sink that apps play to
//!   ([`super::app`]); nothing is heard here. It can tell them
//!   how late their audio is heard, which a video player uses to hold the
//!   picture back. (A `support.null-audio-sink` cannot: PipeWire 1.6.2
//!   ignores `latencyOffsetNsec` on it and refuses `ProcessLatency`.)

use super::app::{Routed, Router};
use super::{connect, err, latency_param, negotiated_format, start, stream_props, Running};
use crate::backend::AudioError;
use crate::capture::CaptureConfig;
use crate::capture_stream::CapturedStream;
use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;

/// Properties of the stream as a sink.
fn sink_props(config: &CaptureConfig, name: &str) -> pw::properties::PropertiesBox {
    pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::APP_NAME => "EchoSync",
        *pw::keys::NODE_NAME => name,
        *pw::keys::NODE_DESCRIPTION => "EchoSync",
        "audio.position" => if config.channels == 1 { "MONO" } else { "FL,FR" },
        "node.virtual" => "true",
        *pw::keys::NODE_LATENCY =>
            format!("{}/{}", config.sample_rate / 100, config.sample_rate),
        // Never the default output by itself: any real one wins over it.
        "priority.session" => "-1",
        "session.suspend-timeout-seconds" => "0",
    }
}

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, AudioError> {
    let (writer, pending) = CapturedStream::channel(&config);
    let state = writer.shared.clone();
    let routed = match &config.app {
        Some(app) => Some(Routed::App(app.clone())),
        None if config.own_output => Some(Routed::Everything),
        None => None,
    };
    let is_sink = routed.is_some();
    let guard = start("echosync-pw-capture", state, move |core| {
        let props = if let Some(r) = &routed {
            sink_props(&config, r.sink_name())
        } else {
            let mut props = stream_props(
                "Capture",
                "echosync-capture",
                config.sample_rate,
                config.device.as_deref(),
            );
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
            props
        };
        let stream = pw::stream::StreamRc::new(core.clone(), "EchoSync system capture", props)
            .map_err(err("stream"))?;

        let want = (config.sample_rate, config.channels as u32);
        let listener = stream
            .add_local_listener_with_user_data(writer)
            .param_changed(move |_, writer, id, param| {
                if let Some(got) = negotiated_format(id, param) {
                    if got != want {
                        writer.shared.fail(format!(
                            "PipeWire negotiated {} Hz / {} ch, expected {} Hz / {} ch",
                            got.0, got.1, want.0, want.1
                        ));
                    }
                }
            })
            .process(|stream, writer| {
                // Real-time thread: no allocation, no blocking.
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                let Some(bytes) = data.data() else { return };
                let Some(bytes) = bytes.get(offset..offset + size) else {
                    return;
                };
                // F32LE, but the mapped buffer is not guaranteed to be 4-byte aligned.
                let mut tmp = [0f32; 512];
                for chunk in bytes.chunks(tmp.len() * 4) {
                    let n = chunk.len() / 4;
                    for (dst, src) in tmp[..n].iter_mut().zip(chunk.chunks_exact(4)) {
                        *dst = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
                    }
                    writer.push(&tmp[..n]);
                }
            })
            .register()
            .map_err(err("stream listener"))?;

        let router = routed.map(|r| Router::start(core, r)).transpose()?;
        connect(
            &stream,
            spa::utils::Direction::Input,
            config.sample_rate,
            config.channels,
            !is_sink,
        )?;
        let sink = stream.clone();
        Ok(Running {
            set_latency: Some(Box::new(move |latency| {
                if let Ok(pod) = latency_param(latency) {
                    if let Some(pod) = Pod::from_bytes(&pod) {
                        // Failing leaves the previous value: nothing to do.
                        let _ = sink.update_params(&mut [pod]);
                    }
                }
            })),
            // Dropped in this order: what was routed goes back first.
            keep: Box::new((router, listener, stream)),
        })
    })?;
    if is_sink {
        let sender = guard.sender();
        return Ok(pending.finish_with_latency(
            Box::new(guard),
            Box::new(move |latency| {
                let _ = sender.send(super::Msg::Latency(latency));
            }),
        ));
    }
    Ok(pending.finish(Box::new(guard)))
}
