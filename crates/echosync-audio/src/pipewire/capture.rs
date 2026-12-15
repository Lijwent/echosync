//! Linux capture: a PipeWire input stream on the default sink's monitor.
//!
//! `stream.capture.sink = true` tells the session manager (WirePlumber) to link
//! the stream to the *monitor* ports of the default sink, so it records what is
//! being played.

use super::{connect, err, negotiated_format, start, stream_props};
use crate::backend::AudioError;
use crate::capture::CaptureConfig;
use crate::capture_stream::CapturedStream;
use pipewire as pw;
use pw::spa;

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, AudioError> {
    let (writer, pending) = CapturedStream::channel(&config);
    let state = writer.shared.clone();
    let guard = start("echosync-pw-capture", state, move |core| {
        let mut props = stream_props(
            "Capture",
            "echosync-capture",
            config.sample_rate,
            config.device.as_deref(),
        );
        props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        let stream = pw::stream::StreamRc::new(core, "EchoSync system capture", props)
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

        connect(
            &stream,
            spa::utils::Direction::Input,
            config.sample_rate,
            config.channels,
        )?;
        Ok(Box::new((stream, listener)))
    })?;
    Ok(pending.finish(Box::new(guard)))
}
