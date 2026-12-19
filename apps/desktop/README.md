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
- **Remote control:** while receiving, the sender's media player shows in
  the window and in the system's own media controls, so this computer's
  media keys control it. Volumes: one slider for what is received here, one
  for the device sent to (the phone's volume keys move it too).
- **Language and appearance:** English and French; light and dark. Both
  follow the system unless chosen under Settings. The whole window and the
  tray menu change at once.
- **Settings:** `desktop.json` in the config directory, next to
  `paired.txt` (`ECHOSYNC_CONFIG_DIR` moves both).
- `--minimized` starts in the tray without the window. "Start EchoSync when
  you sign in" uses it.
- `--allow-firewall` / `--remove-firewall` (Windows, as administrator):
  change the firewall rule and exit. The installer runs them; so does
  "Allow EchoSync" in the window, through a UAC prompt, when a copy that was
  not installed has no rule.
- One instance: starting it again shows the running app's window.

## Interface texts and colours

- All texts are in `ui/lang/<code>.json`, used by the window and by the Rust
  side (`tr!`, tray, messages). English is the fallback.
- **Adding a language:** copy `en.json` to `ui/lang/<code>.json`, translate
  the values (keep the `{names}`), and add the file to `LANGUAGES` in
  `src/lang.rs`. The tests then check that no text is missing or left over.
  The phone's texts are in `apps/android/app/src/main/res/values*`.
- **Colours** are the variables at the top of `ui/style.css`, the same as the
  phone's (`Theme.kt`). A test computes the contrast of each pair in use:
  4.5:1 for text, 3:1 for the outlines of controls.
- **Accessibility:** every control has a name and works from the keyboard;
  state changes are announced (`role="status"`, errors `role="alert"`); Ctrl
  +/− zooms; Windows' contrast themes and "reduce motion" are followed.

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

`cargo tauri build` makes the installers in `target/release/bundle`: NSIS on
Windows; `.deb` and AppImage on Linux. `packaging/` has the Windows
installer's hooks, and the firewalld service, ufw profile and maintainer
scripts of the `.deb`. They open UDP 47000 only if that firewall is active.

Windows needs the WebView2 runtime (built into Windows 11). Linux needs,
besides what the workspace needs (`libpipewire-0.3-dev`, `clang`, `cmake`):
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev
libssl-dev`.

The icons in `icons/` are generated from `icons/icon.svg` with
`cargo tauri icon icons/icon.svg -o icons` (then delete the `android`,
`ios` and `Square*` outputs).
