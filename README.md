<img src="assets/icon.svg" width="64" height="64" alt="">

# EchoSync

Stream the audio your computer is playing to another device in real time.

- **Senders:** Linux (PipeWire/PulseAudio monitor), Windows (WASAPI loopback)
- **Receivers:** Linux, Windows, Android
- Low latency (≤ 60 ms target on LAN), encrypted, zero-config discovery

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design and roadmap.

## Status: M0 (skeleton)

| Crate | Role |
|---|---|
| `echosync-proto` | Wire format: 16-byte audio header, stream config |
| `echosync-core` | `AudioSource`/`AudioSink`/`AudioCodec` traits, PCM codec with concealment, jitter buffer |
| `echosync-cli` | `echosync send` / `echosync receive` (test tone over UDP for now) |

```sh
cargo test
cargo run -p echosync-cli -- receive --bind 0.0.0.0:47000
cargo run -p echosync-cli -- send 192.168.1.20:47000 --seconds 10 --loss 0.05
```

Next up (M1): real capture (WASAPI loopback, PipeWire) and playback (`cpal`), plus Opus.
