//! Linux capture: a PipeWire input stream on the default sink's monitor.
//!
//! `stream.capture.sink = true` tells the session manager (WirePlumber) to link
//! the stream to the *monitor* ports of the default sink, so it records what is
//! being played. The format is fixed to F32LE at the requested rate and channel
//! count; PipeWire's adapter converts from the graph format.
//!
//! PipeWire objects are not `Send`, so the whole main loop lives on a
//! dedicated thread. A `pipewire::channel` tells it to quit.

use crate::capture::{CaptureConfig, CaptureError};
use crate::stream::{CaptureWriter, CapturedStream};
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::param::format::{MediaSubtype, MediaType};
use pw::spa::param::format_utils;
use pw::spa::pod::Pod;
use std::sync::mpsc;
use std::thread::JoinHandle;

/// Stops the PipeWire thread when dropped.
struct Guard {
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(quit) = self.quit.take() {
            let _ = quit.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn open(config: CaptureConfig) -> Result<CapturedStream, CaptureError> {
    let (writer, pending) = CapturedStream::channel(&config);
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let thread = std::thread::Builder::new()
        .name("echosync-pipewire".into())
        .spawn(move || {
            let shared = writer.shared.clone();
            if let Err(e) = run(config, writer, quit_rx, &ready_tx) {
                // Before the stream connected, this reaches `open`; after, `read`.
                if ready_tx.send(Err(e.clone())).is_err() {
                    shared.fail(e);
                }
            }
        })
        .map_err(|e| CaptureError::Backend(format!("cannot spawn PipeWire thread: {e}")))?;

    let guard = Guard {
        quit: Some(quit_tx),
        thread: Some(thread),
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(pending.finish(Box::new(guard))),
        Ok(Err(e)) => Err(CaptureError::Backend(e)),
        Err(_) => Err(CaptureError::Backend(
            "PipeWire thread exited during startup".into(),
        )),
    }
}

struct UserData {
    writer: CaptureWriter,
    channels: u32,
    rate: u32,
}

fn run(
    config: CaptureConfig,
    writer: CaptureWriter,
    quit_rx: pw::channel::Receiver<()>,
    ready: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    fn err(what: &'static str) -> impl Fn(pw::Error) -> String {
        move |e| format!("{what}: {e}")
    }
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(err("main loop"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(err("context"))?;
    let core = context.connect_rc(None).map_err(err(
        "cannot connect to the PipeWire daemon (is PipeWire running?)",
    ))?;

    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::APP_NAME => "EchoSync",
        *pw::keys::NODE_NAME => "echosync-capture",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        // Ask for a 10 ms quantum: lower latency and smaller bursts.
        *pw::keys::NODE_LATENCY => format!("{}/{}", config.sample_rate / 100, config.sample_rate),
    };
    if let Some(device) = &config.device {
        props.insert(*pw::keys::TARGET_OBJECT, device.as_str());
    }

    let stream = pw::stream::StreamBox::new(&core, "EchoSync system capture", props)
        .map_err(err("stream"))?;

    let data = UserData {
        writer,
        channels: config.channels as u32,
        rate: config.sample_rate,
    };
    let want = (config.sample_rate, config.channels as u32);
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(move |_, ud, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((MediaType::Audio, MediaSubtype::Raw)) = format_utils::parse_format(param)
            else {
                return;
            };
            let mut info = AudioInfoRaw::default();
            if info.parse(param).is_ok() {
                ud.rate = info.rate();
                ud.channels = info.channels();
                if (ud.rate, ud.channels) != want {
                    ud.writer.shared.fail(format!(
                        "PipeWire negotiated {} Hz / {} ch, expected {} Hz / {} ch",
                        ud.rate, ud.channels, want.0, want.1
                    ));
                }
            }
        })
        .process(|stream, ud| {
            // Real-time thread: no allocation, no blocking.
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset + size) else {
                return;
            };
            // Samples are F32LE; on all supported targets that is native f32,
            // but the buffer is not guaranteed to be 4-byte aligned.
            let mut tmp = [0f32; 512];
            for chunk in bytes.chunks(tmp.len() * 4) {
                let n = chunk.len() / 4;
                for (dst, src) in tmp[..n].iter_mut().zip(chunk.chunks_exact(4)) {
                    *dst = f32::from_le_bytes([src[0], src[1], src[2], src[3]]);
                }
                ud.writer.push(&tmp[..n]);
            }
        })
        .register()
        .map_err(err("stream listener"))?;

    let format_pod = format_param(config.sample_rate, config.channels)?;
    let mut params = [Pod::from_bytes(&format_pod).ok_or("invalid format pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(err("stream connect"))?;

    let ml = mainloop.clone();
    let _quit = quit_rx.attach(mainloop.loop_(), move |()| ml.quit());

    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

/// Serializes an `EnumFormat` pod fixing F32LE / rate / channels.
fn format_param(rate: u32, channels: u16) -> Result<Vec<u8>, String> {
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
