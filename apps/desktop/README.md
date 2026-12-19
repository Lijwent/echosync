# EchoSync desktop app

A tray app (Tauri 2) that sends this PC's audio to a receiver, or receives
on this PC. It runs the same code as the CLI: `echosync-sender` and
`echosync-receiver`.

- **Tray menu:** start/stop sending, *Send to* (automatic or a receiver),
  *Mode* (auto/media/live), *Receive on this PC*, open the window, quit. A left
  click opens the window. Closing the window keeps the app in the tray.
- **Window:** the output (or the one app) to send from and the output to
  play to; paired devices (send, forget); live stats; an activity log.
- **Pairing:** "Pair a device" (window and tray) shows a QR code, always
  for the phone to scan, whatever runs and whichever way the sound will go.
  It opens by itself when sending or receiving starts with nothing paired.
  Another computer pairs by PIN: the one that receives shows it, under
  "With another computer".
- **Direction:** pairing works both ways. "Send" next to a paired device
  sends to it (it must be receiving). If this PC was playing from that
  device, it stops sending here: the direction is reversed. Leave "Receive
  on this PC" on at both ends to switch back and forth.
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
