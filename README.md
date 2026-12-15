<img src="assets/icon.svg" width="64" height="64" alt="">

# EchoSync

Stream the audio your computer is playing to another device in real time.

- **Senders:** Linux (PipeWire/PulseAudio monitor), Windows (WASAPI loopback)
- **Receivers:** Linux, Windows, Android
- Low latency (≤ 60 ms target on LAN), encrypted, zero-config discovery

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design and roadmap.

## Status: M1 in progress

| Crate | Role |
|---|---|
| `echosync-proto` | Wire format: 16-byte audio header, stream config |
| `echosync-core` | `AudioSource`/`AudioSink`/`AudioCodec` traits, PCM codec with concealment, jitter buffer |
| `echosync-audio` | Capture of the system output (**WASAPI loopback** / **PipeWire sink monitor**) and playback (**WASAPI** / **PipeWire**) |
| `echosync-cli` | `echosync send` / `receive` / `capture` |

M1 checklist:
- [x] WASAPI loopback capture (compiles; not yet run on Windows hardware)
- [x] PipeWire monitor capture (tested against a local PipeWire 1.6 daemon)
- [x] Silence fill while nothing plays, latency cap on the capture buffer
- [x] Playback on the receiver: WASAPI (compiles; not yet run on Windows) and PipeWire (tested), paced by the device clock
- [ ] Opus codec

## Building

**Linux** needs the PipeWire headers and libclang (for bindgen):

```sh
sudo apt install pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev   # Debian/Ubuntu
sudo dnf install pkgconf clang-devel pipewire-devel                                 # Fedora
```

**Windows** needs only the Rust toolchain (MSVC or GNU).

## Usage

```sh
cargo test

# Receiver: plays on the default output (--output none: discard, for headless tests)
cargo run -p echosync-cli -- receive --bind 0.0.0.0:47000
cargo run -p echosync-cli -- receive --buffer-ms 60 --queue-ms 20 --device "Headphones"

# Sender: stream what this machine is playing
cargo run -p echosync-cli -- send 192.168.1.20:47000
cargo run -p echosync-cli -- send 192.168.1.20:47000 --device "Speakers (Realtek(R) Audio)"   # Windows: friendly name
cargo run -p echosync-cli -- send 192.168.1.20:47000 --device alsa_output.pci-0000_00_1f.3.analog-stereo   # PipeWire: node name

# Test tone instead of system audio, with 5% simulated loss
cargo run -p echosync-cli -- send 192.168.1.20:47000 --source tone --seconds 10 --loss 0.05

# Check capture locally: record 5 s of system output to a WAV file
cargo run -p echosync-cli -- capture out.wav --seconds 5
```
