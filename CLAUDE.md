# EchoSync: notes for agents working on this repository

Streams the audio a computer plays to another device (desktop or Android
phone) in real time. The design, the roadmap and everything learned so far
are in `docs/ARCHITECTURE.md`. Read its section 8 (roadmap and the M5 plan)
before starting milestone work. Results of past tests are recorded there
too; add new ones the same way.

## Conventions

- **One branch per roadmap milestone:** `m<N>-<topic>` (`m4-android`,
  `m5-desktop`), started from the previous one. When a milestone is
  finished, `main` is fast-forwarded to it and the finished branch is
  deleted, here and on GitHub.
- **Commit and push only when the user asks.** End commit messages with the
  attribution line the session gives. The remote is
  `https://github.com/Lijwent/echosync.git` (public, SHA-1). Pushing needs a
  token, which the user provides.
- **No personal names** of the user or anyone else in code, tests or
  docs (example names: "Living room", "Café PC & co").
- Before a commit: `cargo fmt`, `cargo clippy --workspace --all-targets --
  -D warnings`, `cargo test --workspace`. Tests must pass on Linux and on
  Windows. For `apps/desktop` (its own workspace), the same three from
  that directory. For `apps/android`, `./gradlew lintDebug`.
- **Versions follow SemVer**, one for both apps, in the root `Cargo.toml`
  (`apps/desktop/Cargo.toml` repeats it; the Android build reads it). Before
  1.0: the minor is the milestone (M5 → 0.5.0) and goes up too when the
  devices stop understanding older ones (`CONTROL_VERSION`); the patch is
  for fixes. Work not finished yet has a pre-release tag (`0.6.0-alpha.1`).
  The apps show it after this device's id.
- **Texts the user sees** exist in every language: `apps/desktop/ui/lang/`
  and `apps/android/app/src/main/res/values*`, with the same wording in both
  apps. Tests and lint fail when one is missing.
- Don't commit `apps/android/local.properties` or
  `apps/android/app/src/main/jniLibs` (machine-specific / built).
- Prose (docs, comments, commit messages): plain, concrete, short sentences.
  Record what was measured, not just what was changed.

## Layout

| Path | What |
|---|---|
| `crates/echosync-proto` | Wire format: audio header, control messages (`CONTROL_VERSION`; bump it when `Control` or `ReceiverReport` change) |
| `crates/echosync-core` | Codecs, jitter buffer, jitter estimator, drift control, rate adaptation |
| `crates/echosync-audio` | Capture (WASAPI loopback, PipeWire monitor; one app: process loopback; on Linux EchoSync's own output, which tells players their latency) and playback (WASAPI, PipeWire, AAudio); lists outputs and apps |
| `crates/echosync-net` | QUIC sessions (quinn), identity, PIN pairing (SPAKE2), pairing codes, mDNS |
| `crates/echosync-receiver` | The receive loop as a library (CLI and Android app) |
| `crates/echosync-sender` | The send loop as a library (CLI and desktop app): finding/pairing a receiver, capture, encoding, rate adaptation, reconnection |
| `crates/echosync-media` | Media players: those running here (Windows media sessions, MPRIS): what plays, play/pause/next/previous; and EchoSync shown as one, for media keys at a receiver |
| `crates/echosync-ffi` | UniFFI bindings for the Android app; the phone's buffer limits |
| `crates/echosync-cli` | `echosync send / receive / pair / discover / devices / capture / compare / testsignal` |
| `apps/android` | Android receiver app (Kotlin, Compose); see its README |
| `apps/desktop` | M5: Tauri 2 tray app (`echosync-desktop`), its own Cargo workspace; see its README |
| `infra/windows-vm` | The Windows VM's setup as code (WinGet configuration + `setup.ps1`) |
| `tools/` | `soak.sh` + `soak_report.py` (long runs to a phone), `lipsync.py` (picture against sound, Linux), `vm-windows.sh` |

## Development machines

- **Linux (WSL2, Ubuntu 26.04):** the main checkout. `cargo` works as is.
  Android builds (`apps/android`, `./gradlew assembleDebug`) and the phone
  (adb over Wi‑Fi) are driven from here. A PipeWire user session runs with
  no audible output; never kill it.
- **Windows 11 VM** (Hyper-V, evaluation image): native MSVC builds and
  the Windows side of tests. Set up by `infra/windows-vm` (see its README).
  - `C:\dev\echosync`: a normal clone of the repository, for working on
    the VM (M5's desktop app).
  - `C:\dev\echosync-sync`: driven from Linux by `tools/vm-windows.sh`.
    It is overwritten at each sync, so never work there.
  - Programs started over SSH run in session 0 and see **no audio
    devices**. Audio capture and playback only work in the signed-in
    desktop session (Hyper-V's enhanced session redirects audio to the
    host).
  - Firewall: inbound UDP is allowed per program, for `echosync.exe` and
    `echosync-desktop.exe` under both checkouts' `target\{release,debug}`.
    A binary elsewhere, or with another name, needs a rule: add it to
    `setup.ps1` and re-run it (elevated).
  - Use `ECHOSYNC_CONFIG_DIR` (e.g. `C:\dev\es-test`) for test identities,
    so the user's own paired devices in the default config dir are left
    alone.
- **Test phone:** Android 12 (moto e22) on the LAN. The app is
  `dev.echosync.android`. Pairing is by QR code: the phone scans the
  sender's code (`echosync send --qr`). Real use is with the screen off;
  its Wi‑Fi then dozes (see ARCHITECTURE.md, "A phone with its screen off").
- Other machines exist for network tests: Linux VMs on the same Hyper-V
  host, and an Ubuntu VM with a desktop session and PipeWire on another
  machine on the LAN (for the M5 lip-sync test). Their SSH names, addresses
  and port forwards are not recorded here: if they are not already known
  in the session, ask the user for them.

## Where things stand (2026-12-19)

- M0–M3 done. M4 (Android receiver) works, with the screen off too, and
  covers long Wi‑Fi holes from the second one on.
- M5 (desktop app), on branch `m5-desktop`: steps 1–6 are built, plus remote
  control (media keys, titles, volume) and one interface for both apps
  (languages, light and dark). What is left is the exit test (step 7), which
  needs a person.
- Decisions and checks waiting for the user: `docs/OPEN-QUESTIONS.md`. Add
  to it instead of stopping when something needs them.
