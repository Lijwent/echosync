//! Linux playback: a PipeWire output stream, auto-connected to the default sink.

use super::{connect, err, negotiated_format, start, stream_props, Running};
use crate::backend::AudioError;
use crate::playback::PlaybackConfig;
use crate::playback_stream::{self, PlaybackReader, PlaybackStream};
use pipewire as pw;
use pw::spa;
use std::sync::atomic::Ordering;

struct UserData {
    reader: PlaybackReader,
    channels: usize,
    /// Scratch buffer, allocated once outside the real-time thread.
    tmp: Vec<f32>,
}

pub(crate) fn open(config: PlaybackConfig) -> Result<PlaybackStream, AudioError> {
    let (reader, pending) = playback_stream::channel(&config);
    let state = reader.state.clone();
    let guard = start("echosync-pw-playback", state, move |core| {
        let props = stream_props(
            "Playback",
            "echosync-playback",
            config.sample_rate,
            config.device.as_deref(),
        );
        let stream = pw::stream::StreamRc::new(core.clone(), "EchoSync playback", props)
            .map_err(err("stream"))?;

        let want = (config.sample_rate, config.channels as u32);
        let data = UserData {
            reader,
            channels: config.channels as usize,
            tmp: vec![0.0; 512 * config.channels as usize],
        };
        let listener = stream
            .add_local_listener_with_user_data(data)
            .param_changed(move |_, ud, id, param| {
                if let Some(got) = negotiated_format(id, param) {
                    if got != want {
                        ud.reader.state.fail(format!(
                            "PipeWire negotiated {} Hz / {} ch, expected {} Hz / {} ch",
                            got.0, got.1, want.0, want.1
                        ));
                    }
                }
            })
            .process(|stream, ud| {
                // Real-time thread: no allocation, no blocking.
                if let Ok(t) = stream.time() {
                    let rate = t.rate();
                    if rate.denom > 0 {
                        let us = t.delay().max(0) as u64 * rate.num as u64 * 1_000_000
                            / rate.denom as u64;
                        ud.reader.state.latency_us.store(us, Ordering::Relaxed);
                    }
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested() as usize;
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let stride = ud.channels * 4;
                let written = match data.data() {
                    Some(bytes) => {
                        let mut frames = bytes.len() / stride;
                        // Fill only what the graph asked for: more would just
                        // sit in PipeWire's queue and add latency.
                        if requested > 0 {
                            frames = frames.min(requested);
                        }
                        let bytes = &mut bytes[..frames * stride];
                        for out in bytes.chunks_mut(ud.tmp.len() * 4) {
                            let tmp = &mut ud.tmp[..out.len() / 4];
                            ud.reader.fill(tmp);
                            for (dst, s) in out.chunks_exact_mut(4).zip(tmp.iter()) {
                                dst.copy_from_slice(&s.to_le_bytes());
                            }
                        }
                        frames * stride
                    }
                    None => 0,
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = stride as i32;
                *chunk.size_mut() = written as u32;
            })
            .register()
            .map_err(err("stream listener"))?;

        connect(
            &stream,
            spa::utils::Direction::Output,
            config.sample_rate,
            config.channels,
            true,
        )?;
        Ok(Running {
            keep: Box::new((listener, stream)),
            set_latency: None,
        })
    })?;
    Ok(pending.finish(Box::new(guard)))
}
