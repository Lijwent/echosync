# Windows test/build VM as code

The Windows VM (`ssh vm-test-windows`) builds EchoSync natively with MSVC and
runs the Windows side of the tests. Its setup is declared here, so a new VM
(for example when the evaluation image expires, 90 days after it was created)
reaches the same state with two commands.

| File | What it does |
|---|---|
| `bootstrap.ps1` | Once, at the VM console: OpenSSH server, the dev machine's key, SSH firewall rule. |
| `configuration.winget` | WinGet Configuration (DSC): Git, CMake, Rustup, Android platform tools (adb), Visual Studio 2022 Community with the MSVC x64 tools and the Windows 11 SDK. |
| `setup.ps1` | Idempotent setup: applies the configuration, then Rust toolchain and the Tauri CLI, WebView2, sshd, administrator key ACL, firewall rules for the echosync binaries, no sleep on AC, `C:\dev` folders and the repository clone. `-Check` only reports drift. |
| `../../tools/vm-windows.sh` | From the dev machine: `provision [--check]`, `sync`, `build`, `test`, `ssh`. |

## New VM

1. Hyper-V Manager → Quick Create → *Windows 11 dev environment*. Start it and
   sign in at the console.
2. Copy `bootstrap.ps1` to the VM (paste it into Notepad, for example). Then,
   in PowerShell **as administrator**:
   ```powershell
   Set-ExecutionPolicy -Scope Process Bypass
   .\bootstrap.ps1 -PublicKey '<contents of ~/.ssh/id_ed25519.pub on the dev machine>'
   ```
   It prints the address to use.
3. On the dev machine, point the `vm-test-windows` alias in `~/.ssh/config` at
   that address (`User User`). Then:
   ```sh
   tools/vm-windows.sh provision --check   # what will change
   tools/vm-windows.sh provision           # change it (VS components take a while)
   tools/vm-windows.sh build               # sync the working tree, cargo build --release
   ```

The image already ships with most of this (Visual Studio, Git, winget,
OpenSSH client). Each step checks first and does nothing when the VM already
matches, so `provision` is also how to check an existing VM.

## Things the scripts cannot do

- **Audio needs a desktop session.** Over SSH, programs run in session 0 and
  have no audio devices. Audio tests run in the signed-in console session
  (Hyper-V's enhanced session redirects audio to the host), started there by
  hand or with a scheduled task that runs as the signed-in user.
- **Network category.** The VM's adapter is *Public*. The firewall rules allow
  all profiles, so this doesn't matter. Hyper-V's own firewall in front of WSL
  is configured on the host (see ARCHITECTURE.md, M5 firewall setup).
- **Licence.** `setup.ps1` prints the evaluation expiry date. After it, make a
  new VM; nothing on it needs to be kept (the source comes from this repo).

## Checkouts on the VM

- `C:\dev\echosync`: a normal clone of the GitHub repository (cloned by
  `setup.ps1` when missing, on branch `m5-desktop`; never touched again by
  the scripts). For working on the VM itself, e.g. with an agent running
  in the desktop session.
- `C:\dev\echosync-sync`: for building and testing from the Linux machine
  without committing. `tools/vm-windows.sh sync` snapshots the working tree
  (uncommitted and untracked files included) as a commit on top of `HEAD`,
  without touching the index, `HEAD` or the stash. It sends a git bundle of
  what the VM doesn't have yet and force-checks it out detached there, so
  that folder is overwritten at each sync. The local ref `refs/vm/windows`
  records the last snapshot sent.

The firewall rules cover `echosync.exe` and `echosync-desktop.exe` under
`target\release` and `target\debug` of both.
