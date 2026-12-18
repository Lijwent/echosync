# EchoSync desktop app

A tray app (Tauri 2) that sends this PC's audio to a receiver, or receives
on this PC. It runs the same code as the CLI: `echosync-sender` and
`echosync-receiver`.

- **Tray menu:** start/stop sending, *Send to* (automatic or a receiver),
  *Mode* (media/live), *Receive on this PC*, open the window, quit. A left
  click opens the window. Closing the window keeps the app in the tray.
- **Window:** the pairing code (a QR code for the phone app to scan) and a
  PIN field when a receiver is not paired yet; the receiving side's PIN and
  code; the output (or the one app) to send from and the output to play
  to; paired devices (forget); live stats; an activity log.
- **Settings:** `desktop.json` in the config directory, next to
  `paired.txt` (`ECHOSYNC_CONFIG_DIR` moves both).
- `--minimized` starts in the tray without the window (for autostart).
- One instance: starting it again shows the running app's window.

## Build

The frontend is plain HTML/JS in `ui/` with Tauri's global API, so there is
no Node toolchain. This directory is its own Cargo workspace (Tauri needs
WebKitGTK on Linux, which the rest does not); builds still land in the
repository's `target/`.

```sh
cd apps/desktop
cargo build                 # target/debug/echosync-desktop(.exe)
cargo tauri build           # release build and installer (NSIS on Windows)
cargo fmt; cargo clippy --all-targets -- -D warnings; cargo test
```

Windows needs the WebView2 runtime (built into Windows 11). Linux needs,
besides what the workspace needs (`libpipewire-0.3-dev`, `clang`, `cmake`):
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev
libssl-dev`.

The icons in `icons/` are generated from `icons/icon.svg` with
`cargo tauri icon icons/icon.svg -o icons` (then delete the `android`,
`ios` and `Square*` outputs).
