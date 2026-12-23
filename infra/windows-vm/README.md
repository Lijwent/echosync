# Windows dev VM as code

All EchoSync development happens on one Windows 11 VM: native MSVC builds,
the desktop app, the Android build and the phone over adb. Its setup is
declared here, so a new VM (for example when the evaluation image expires,
90 days after it was created) reaches the same state with one script.

| File | What it does |
|---|---|
| `configuration.winget` | WinGet Configuration (DSC): Git, CMake, Rustup, Android platform tools (adb), Visual Studio 2022 Community with the MSVC x64 tools and the Windows 11 SDK. |
| `setup.ps1` | Idempotent setup: applies the configuration, then Rust toolchain and the Tauri CLI, WebView2, the repository clone, firewall rules for the echosync binaries, no sleep on AC. `-Check` only reports drift. |

## New VM

1. Hyper-V Manager → Quick Create → *Windows 11 dev environment*. Start it and
   sign in at the console.
2. Copy this folder to the VM. Then, in PowerShell **as administrator**:
   ```powershell
   Set-ExecutionPolicy -Scope Process Bypass
   .\setup.ps1 -Check   # what will change
   .\setup.ps1          # change it (VS components take a while)
   ```
3. The Android build needs a JDK and the SDK, which `setup.ps1` does not
   install yet: see `apps/android/README.md`, "Building on Windows".

The image already ships with most of this (Visual Studio, Git, winget,
OpenSSH client). Each step checks first and does nothing when the VM already
matches, so `-Check` is also how to check an existing VM.

## Layout on the VM

- `%USERPROFILE%\echosync`: the clone everything is developed in (cloned by
  `setup.ps1` when missing, on branch `m5-desktop`; never touched again by
  the script).
- `C:\dev\<name>`: git worktrees of that clone, one per branch worked on at
  the same time (`git worktree add C:\dev\echosync-v2 v2-sync`). Re-run
  `setup.ps1` after adding one, for its firewall rules.
- `C:\dev\builds`: installers and apps kept by version, so that clearing a
  build folder (`cargo clean`) loses nothing.
- `C:\dev\android`: JDK, SDK and the APKs built for the phone.
- `C:\dev\es-test*`: `ECHOSYNC_CONFIG_DIR` folders for test identities.

## Other machines

- **Linux:** an Ubuntu VM with a desktop session and PipeWire, on another
  computer on the LAN, reached over SSH. Linux checks (fmt, clippy, tests)
  and Linux audio tests run there: copy the working tree over SSH and run
  cargo in it. Its address and SSH name are not recorded in the repository.
- **Phone:** reached with adb over Wi‑Fi (Developer options → Wireless
  debugging). Its port changes after a restart.

## Things the script cannot do

- **Audio needs a desktop session.** Programs started over SSH or as a
  service run in session 0 and have no audio devices. Audio tests run in
  the signed-in console session (Hyper-V's enhanced session redirects audio
  to the host).
- **Network category.** The VM's adapter is *Public*. The firewall rules allow
  all profiles, so this doesn't matter.
- **Licence.** `setup.ps1` prints the evaluation expiry date. After it, make a
  new VM; nothing on it needs to be kept (the source comes from this repo).
