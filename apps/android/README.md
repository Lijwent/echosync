# EchoSync for Android (milestone M4)

Kotlin + Jetpack Compose receiver app. The Rust core (`echosync-core`, `echosync-net`)
is built for `aarch64-linux-android` / `x86_64-linux-android` with `cargo-ndk`
and exposed through UniFFI (`crates/echosync-ffi`, not created yet).

Planned pieces:
- Foreground service that keeps the stream alive with the screen off
- `WifiLock(WIFI_MODE_FULL_LOW_LATENCY)` against Wi-Fi power-save bursts
- AAudio/Oboe low-latency output
- `NsdManager` discovery and QR-code pairing

## Development setup (WSL2, Linux)

Installed in user space, no Android Studio needed:

| Piece | Where / version |
|---|---|
| JDK | OpenJDK 21 (`apt install openjdk-21-jdk-headless`) |
| SDK command-line tools | `~/Android/Sdk/cmdline-tools/latest` (the `sdkmanager` there now forwards to the new `android sdk` CLI) |
| Platform, build tools | `platforms/android-36`, `build-tools/36.1.0`, `platform-tools` |
| NDK | `ndk/29.0.14206865` (r29) |
| Emulator + image | `emulator`, `system-images/android-36/google_apis/x86_64`, AVD `echosync36` (Pixel 7) |
| Rust | targets `aarch64-linux-android`, `x86_64-linux-android`; `cargo install cargo-ndk` |

Environment (per shell):

```bash
export ANDROID_HOME=$HOME/Android/Sdk
export ANDROID_NDK_HOME=$ANDROID_HOME/ndk/29.0.14206865
export PATH=$PATH:$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$ANDROID_HOME/cmdline-tools/latest/bin
```

Build the Rust side for Android. API level 26 or later is required: `getifaddrs`
(used by mDNS) only exists from API 24, and AAudio from 26.

```bash
cargo ndk -t arm64-v8a -t x86_64 -P 26 build --release -p echosync-cli
```

### Emulator under WSL2

The emulator runs with KVM (WSL2 nested virtualization; the user needs to be in
the `kvm` group) and shows its window through WSLg. Its sound goes to WSLg's
PulseAudio server, which plays on the Windows host's speakers. Headless:

```bash
emulator -avd echosync36 -no-window -no-snapshot -no-boot-anim -gpu swiftshader_indirect -no-metrics &
adb wait-for-device
```

Boots in about 25 s (Android 16, x86_64).

**Reaching a receiver inside the emulator.** The emulator sits behind its own
NAT (the host is `10.0.2.2` from inside). `adb forward` is TCP only, and
`adb emu redir add udp:…` forwards UDP into the guest but sends the guest's
replies from a random host port, which QUIC ignores, so the handshake never
completes. `tools/udp-relay.py` fixes the reply address:

```bash
adb emu redir add udp:47001:47000          # host 47001 -> emulator 47000
python3 apps/android/tools/udp-relay.py    # listens on 0.0.0.0:47000 -> 127.0.0.1:47001
echosync send 127.0.0.1:47000 --pin ...    # or the WSL address from another machine
```

Checked 2026-12-17 with the CLI built for x86_64 Android and run in the
emulator (`adb push` to `/data/local/tmp`): WSL → emulator streams Opus with
0 concealed frames, RTT 1–3 ms. Emulator → WSL works without the relay
(the emulator's outbound NAT is fine). mDNS does not cross the emulator's NAT;
pair by address and PIN.

**From the test VMs.** WSL2 in its default NAT mode is not reachable from the
Hyper-V VMs or the LAN (and Windows `netsh portproxy` cannot forward UDP).
This machine now runs WSL in mirrored mode (`networkingMode=mirrored` in
`%UserProfile%\.wslconfig`) with a Hyper-V firewall rule for inbound UDP 47000
(`New-NetFirewallHyperVRule ... -VMCreatorId '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}'
-Protocol UDP -LocalPorts 47000`). WSL then shares the host's LAN address
(192.168.1.137), and all three test VMs reach it. Checked 2026-12-17 with the
15 s test clip and `compare`:

| Sender → receiver | Result |
|---|---|
| Ubuntu / Windows / LAN VM → WSL (native) | Opus SNR ~25 dB, 0–2 underruns; raw SNR 48–54 dB |
| Ubuntu / Windows / LAN VM → emulator (via relay) | Opus SNR 23–25 dB, 1–5 underruns |

In mirrored mode a send can briefly fail with "Network is unreachable"; the
relay drops that datagram and carries on. mDNS cannot be checked from these
VMs: they are all behind NAT, which multicast does not cross. A phone on the
LAN will be the first real check of discovery.

### A physical phone

**adb under mirrored networking:** `adb start-server` can hang, because adb's
built-in mDNS discovery chokes on the LAN's mDNS traffic. Start it with mDNS
off: `ADB_MDNS=0 adb start-server`. Wireless-debugging discovery is lost, but
`adb connect IP:PORT` and USB still work.

**USB through usbipd-win:** the phone appears in WSL, but `adb devices` shows
"no permissions" until a udev rule gives the `plugdev` group access (the
test phone is a moto e22, USB vendor ID `0e8d`):

```bash
echo 'SUBSYSTEM=="usb", ATTR{idVendor}=="0e8d", MODE="0660", GROUP="plugdev"' | sudo tee /etc/udev/rules.d/51-android.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Then accept the "Allow USB debugging?" prompt on the phone.

Android 11+: Developer options → Wireless debugging, then
`adb pair IP:PORT` with the pairing code and `adb connect IP:PORT`. This works
from WSL without anything on the Windows side. USB would need `usbipd-win` on
Windows. The phone reaches a sender anywhere on the LAN directly; no relay is
needed.

**First phone checks (2026-12-18, moto e22, Android 12, arm64, Wi‑Fi).** After
one connection over USB, `adb tcpip 5555` + `adb connect 192.168.1.172:5555`
moves adb to Wi‑Fi (a large `adb push` over the usbipd passthrough stalled and
detached the device). The CLI, built with
`cargo ndk -t arm64-v8a -P 26 build --release -p echosync-cli` and pushed to
`/data/local/tmp`, runs as a receiver (`--output wav:` for checks; set
`ECHOSYNC_CONFIG_DIR`, the shell's home is read-only). 15 s test clip:

| Sender → phone | Result |
|---|---|
| WSL, Opus | SNR 25 dB, 0 underruns, 2 Opus-artifact flags |
| WSL, raw | SNR 43–49 dB, 2 underruns |
| Windows VM, Opus | SNR 25 dB; one 200 ms delay spike → 14 underruns, target to the 200 ms cap |
| LAN VM, Opus | SNR 25 dB, 1 underrun |

Not yet working from the shell: mDNS in either direction (the phone's Wi‑Fi
drops incoming multicast unless an app holds a `MulticastLock`; the app will
use one, or `NsdManager`). The first handshake takes 120–970 ms, likely Wi‑Fi
power saving waking up, the case the planned `WifiLock` is for. `gethostname`
returns `localhost` on Android, so the app must pass a name (the device model).
