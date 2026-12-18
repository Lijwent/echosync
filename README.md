<img src="assets/icon.svg" width="64" height="64" alt="">

# EchoSync

Stream the audio your computer is playing to another device in real time.

- **Senders:** Linux (PipeWire/PulseAudio monitor), Windows (WASAPI loopback), Android 10+ (playback capture)
- **Receivers:** Linux, Windows, Android
- Low latency (≤ 60 ms target on LAN), encrypted, zero-config discovery

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design and roadmap.

## Status: M4 (Android receiver) working, screen off included; M5 (desktop app) next

| Crate | Role |
|---|---|
| `echosync-proto` | Wire format: 16-byte audio header, control messages |
| `echosync-core` | `AudioSource`/`AudioSink`/`AudioCodec` traits, PCM codec with pitch-based concealment, jitter buffer, drift control, rate adaptation |
| `echosync-audio` | Capture of the system output (**WASAPI loopback** / **PipeWire sink monitor**) and playback (**WASAPI** / **PipeWire** / **AAudio**) |
| `echosync-net` | QUIC transport (audio datagrams + control stream), device identity, PIN pairing, mDNS discovery |
| `echosync-receiver` | The receive loop as a library (used by the CLI and the Android app) |
| `echosync-sender` | The send loop as a library: finding and pairing a receiver, capture, encoding, rate adaptation, reconnection (used by the CLI and the desktop app) |
| `echosync-ffi` | UniFFI bindings for the Android app (`apps/android`) |
| `echosync-cli` | `echosync send` / `receive` / `discover` / `devices` / `outputs` / `apps` / `capture` / `compare` / `testsignal` |

M1 checklist:
- [x] WASAPI loopback capture (tested in a Windows 11 VM: YouTube audio heard on the Linux receiver)
- [x] PipeWire monitor capture (tested against a local PipeWire 1.6 daemon)
- [x] Silence fill while nothing plays, latency cap on the capture buffer
- [x] Playback on the receiver: WASAPI and PipeWire (both tested), paced by the device clock
- [x] Raw mode (`--raw`, bit-exact f32) and 16-bit PCM (`--codec pcm`), sized to avoid IP fragmentation
- [x] Opus codec (libopus 1.6, 192 kbps default, ~50 dB SNR on a test tone; loss hidden by Opus concealment)

M3 checklist:
- [x] QUIC transport (`quinn`, TLS 1.3): audio in unreliable datagrams, control messages on a reliable stream
- [x] Per-device certificate; 6-digit PIN pairing (SPAKE2, bound to both certificates), then pinned fingerprints
- [x] mDNS discovery: `echosync send` with no address finds the receiver
- [x] Automatic reconnection when the receiver restarts or the network drops
- [x] Validation between two machines (Windows 11 VM ↔ Ubuntu 26.04 VM, both directions, with WASAPI capture and playback on the Windows side)
- [ ] Automatic firewall rule: planned for M5's installers (see the roadmap)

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

# Receiver: plays on the default output (--output none: discard, for headless tests).
# It is discoverable on the LAN and, until a device is paired (or with --pair),
# shows a 6-digit PIN and an echosync:// link for another computer.
cargo run -p echosync-cli -- receive
cargo run -p echosync-cli -- receive --name "Living room" --pair
cargo run -p echosync-cli -- receive --buffer-ms 60 --queue-ms 20 --device "Headphones"
# Jitter buffer adapts to the network by default (--min/--max-buffer-ms); clock drift is
# corrected by tiny resampling. --no-drift keeps --raw streams bit-exact.
cargo run -p echosync-cli -- receive --no-drift

# Sender: stream what this machine is playing. With no address it finds the
# receiver on the network; the first time, it asks for the receiver's PIN.
cargo run -p echosync-cli -- send
cargo run -p echosync-cli -- send "Living room"                  # by name, when there are several
cargo run -p echosync-cli -- send 192.168.1.20 --pin 123456      # by address (discovery blocked)
cargo run -p echosync-cli -- send 'echosync://192.168.1.20:47000?fp=…&pin=…'   # the receiver's link
cargo run -p echosync-cli -- send                              # no paired receiver: shows a code for the phone to scan
cargo run -p echosync-cli -- send --qr                         # same without a terminal (accepts the first scan)
cargo run -p echosync-cli -- outputs                           # the outputs --device takes
cargo run -p echosync-cli -- apps                              # the apps playing audio, for --app
cargo run -p echosync-cli -- send --app firefox.exe            # only that app (Linux: --app firefox)
cargo run -p echosync-cli -- send --device "Speakers (Realtek(R) Audio)"   # Windows: friendly name
cargo run -p echosync-cli -- send --device alsa_output.pci-0000_00_1f.3.analog-stereo   # PipeWire: node name

# Pair a phone without sending anything: it scans the code shown ("Pair a device"
# in the app). Pairing works both ways: either device may then send to the other.
cargo run -p echosync-cli -- pair

# Receivers on the network, and this device's paired devices
cargo run -p echosync-cli -- discover
cargo run -p echosync-cli -- devices
cargo run -p echosync-cli -- devices --forget "Living room"

# Codec: Opus by default (--bitrate in kbps)
cargo run -p echosync-cli -- send --bitrate 256
# Raw mode: no encoding, the captured 32-bit float samples bit for bit (~3.1 Mbps)
cargo run -p echosync-cli -- send --raw
# 16-bit PCM: no encoding, ~1.5 Mbps
cargo run -p echosync-cli -- send --codec pcm

# The receiver reports loss/jitter back each second; with Opus the sender adapts
# bitrate (down to --min-bitrate) and expected loss. --no-adapt keeps them fixed.
cargo run -p echosync-cli -- send --min-bitrate 96

# Test tone instead of system audio, with 5% simulated loss
cargo run -p echosync-cli -- send --source tone --seconds 10 --loss 0.05 --expected-loss 5

# Check capture locally: record 5 s of system output to a WAV file
cargo run -p echosync-cli -- capture out.wav --seconds 5

# Measure a whole path: send a known clip, record exactly what the receiver
# plays, and compare (latency, drift, glitches with timestamps, quality,
# bit-exactness for raw). Any 48 kHz WAV works as the clip, music included.
cargo run -p echosync-cli -- testsignal clip.wav --seconds 10
cargo run -p echosync-cli -- receive --output wav:out.wav --seconds 20
cargo run -p echosync-cli -- send --source file:clip.wav
cargo run -p echosync-cli -- compare clip.wav out.wav
# Or play the clip on the sender (e.g. `pw-play clip.wav`) and send the system
# audio as usual. A tone needs no reference:
cargo run -p echosync-cli -- compare --tone 440 out.wav --max-glitches 0
```

Identity and paired devices are stored in `~/.config/echosync` (Linux) or
`%APPDATA%\echosync` (Windows); `ECHOSYNC_CONFIG_DIR` overrides it, for example
to run a sender and a receiver with separate identities on one machine.

**Firewall:** the receiver listens on UDP 47000 (`--bind`), and discovery uses
mDNS (UDP 5353). On Windows, allow `echosync.exe` when asked. The prompt only
appears in a desktop session (not over SSH) and only for the current network's
profile: if the network is classed *Public*, either switch it to *Private* or add
a rule, e.g. in an admin PowerShell:
`New-NetFirewallRule -DisplayName echosync -Direction Inbound -Protocol UDP -Program "$PWD\echosync.exe" -Action Allow`.
Without it, senders report "no answer from ...".
Receivers accept only local-network addresses unless started with `--allow-any-address`.
