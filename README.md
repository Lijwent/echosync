<img src="assets/icon.svg" width="64" height="64" alt="">

# EchoSync

Stream the audio your computer is playing to another device in real time.

- **Senders:** Linux (PipeWire/PulseAudio monitor), Windows (WASAPI loopback)
- **Receivers:** Linux, Windows, Android
- Low latency (≤ 60 ms target on LAN), encrypted, zero-config discovery

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design and roadmap.

## Status: M1 feature-complete (Windows side not yet run on real hardware)

| Crate | Role |
|---|---|
| `echosync-proto` | Wire format: 16-byte audio header, stream config |
| `echosync-core` | `AudioSource`/`AudioSink`/`AudioCodec` traits, PCM codec with pitch-based concealment, jitter buffer, drift control, rate adaptation |
| `echosync-audio` | Capture of the system output (**WASAPI loopback** / **PipeWire sink monitor**) and playback (**WASAPI** / **PipeWire**) |
| `echosync-cli` | `echosync send` / `receive` / `capture` |

M1 checklist:
- [x] WASAPI loopback capture (compiles; not yet run on Windows hardware)
- [x] PipeWire monitor capture (tested against a local PipeWire 1.6 daemon)
- [x] Silence fill while nothing plays, latency cap on the capture buffer
- [x] Playback on the receiver: WASAPI (compiles; not yet run on Windows) and PipeWire (tested), paced by the device clock
- [x] Raw mode (`--raw`, bit-exact f32) and 16-bit PCM (`--codec pcm`), sized to avoid IP fragmentation
- [x] Opus codec (libopus 1.6, 192 kbps default, ~50 dB SNR on a test tone; loss hidden by Opus concealment)

## Building

All platforms need **cmake** and a C compiler: the bundled libopus is built from source.

**Linux** also needs the PipeWire headers and libclang (for bindgen):

```sh
sudo apt install cmake pkg-config clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev   # Debian/Ubuntu
sudo dnf install cmake pkgconf clang-devel pipewire-devel                                 # Fedora
```

**Windows**: the Rust toolchain (MSVC or GNU), plus CMake (`winget install Kitware.CMake`).

**Cross-building `echosync.exe` from Linux**: install `mingw-w64`, `rustup target add x86_64-pc-windows-gnu`, then
`cargo build --release --target x86_64-pc-windows-gnu -p echosync-cli`. The result is a single file,
`target/x86_64-pc-windows-gnu/release/echosync.exe`, that depends only on DLLs shipped with Windows.

## Usage

```sh
cargo test

# Receiver: plays on the default output (--output none: discard, for headless tests)
cargo run -p echosync-cli -- receive --bind 0.0.0.0:47000
cargo run -p echosync-cli -- receive --buffer-ms 60 --queue-ms 20 --device "Headphones"
# Jitter buffer adapts to the network by default (--min/--max-buffer-ms); clock drift is
# corrected by tiny resampling. --no-drift keeps --raw streams bit-exact.
cargo run -p echosync-cli -- receive --no-drift

# Sender: stream what this machine is playing
cargo run -p echosync-cli -- send 192.168.1.20:47000
cargo run -p echosync-cli -- send 192.168.1.20:47000 --device "Speakers (Realtek(R) Audio)"   # Windows: friendly name
cargo run -p echosync-cli -- send 192.168.1.20:47000 --device alsa_output.pci-0000_00_1f.3.analog-stereo   # PipeWire: node name

# Codec: Opus by default (--bitrate in kbps)
cargo run -p echosync-cli -- send 192.168.1.20:47000 --bitrate 256
# Raw mode: no encoding, the captured 32-bit float samples bit for bit (~3.1 Mbps)
cargo run -p echosync-cli -- send 192.168.1.20:47000 --raw
# 16-bit PCM: no encoding, ~1.5 Mbps
cargo run -p echosync-cli -- send 192.168.1.20:47000 --codec pcm

# The receiver reports loss/jitter back each second; with Opus the sender adapts
# bitrate (down to --min-bitrate) and expected loss. --no-adapt keeps them fixed.
cargo run -p echosync-cli -- send 192.168.1.20:47000 --min-bitrate 96

# Test tone instead of system audio, with 5% simulated loss
cargo run -p echosync-cli -- send 192.168.1.20:47000 --source tone --seconds 10 --loss 0.05 --expected-loss 5

# Check capture locally: record 5 s of system output to a WAV file
cargo run -p echosync-cli -- capture out.wav --seconds 5
```
