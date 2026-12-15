# EchoSync for Android (milestone M4)

Kotlin + Jetpack Compose receiver app. The Rust core (`echosync-core`, `echosync-net`)
is built for `aarch64-linux-android` / `x86_64-linux-android` with `cargo-ndk`
and exposed through UniFFI (`crates/echosync-ffi`, not created yet).

Planned pieces:
- Foreground service that keeps the stream alive with the screen off
- `WifiLock(WIFI_MODE_FULL_LOW_LATENCY)` against Wi-Fi power-save bursts
- AAudio/Oboe low-latency output
- `NsdManager` discovery and QR-code pairing
