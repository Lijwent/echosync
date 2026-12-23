# EchoSync for Android (milestone M4)

Kotlin + Jetpack Compose app that plays a PC's sound, or sends the phone's.
The Rust loops (`crates/echosync-receiver`, `crates/echosync-sender`) are built for `aarch64-linux-android` /
`x86_64-linux-android` with `cargo-ndk` and exposed through UniFFI
(`crates/echosync-ffi`, Kotlin package `dev.echosync.ffi`).

Done:
- Foreground service (`mediaPlayback`) that keeps the stream alive with the
  screen off: partial wake lock, `WifiLock` (`FULL_LOW_LATENCY` on Android
  10+, `FULL_HIGH_PERF` before), `MulticastLock` so mDNS works
- AAudio low-latency output (`echosync-audio/src/aaudio.rs`)
- Compose UI: status, live stats, paired devices (forget)
- Pairing: "Pair a device" always opens the scanner (CameraX + ZXing, no
  Play services), for the code the desktop app's "Pair a device" or
  `echosync pair` / `send` shows. The PC asks to confirm who scanned it.
  Opening an `echosync://pair?…` link from another app (the system camera)
  asks for confirmation first. "Use a PIN instead" opens pairing by PIN;
  the phone no longer opens it by itself.

- Sending (Android 10+): "Send" next to a paired device sends what the phone
  plays. `SenderService` (foreground, `mediaProjection`) records other apps'
  playback and pushes it into the Rust sender. Android asks for the microphone
  permission once and for the capture each time. EchoSync's own playback is
  left out. It stops when the device it sends to starts sending here.
- Remote control (`RemoteControl.kt`): while a computer sends, its media
  player shows as a media session of the phone (notification, lock screen,
  headphone buttons) and as a card in the app. The phone's media volume is
  shown on the computer and can be set from there; while sending, the app
  has a slider for the other device's volume.
- Settings: language, appearance (light, dark), the UDP port to receive on,
  and "Start when the app opens" (receives, or sends to the same device,
  whichever was last).
- Texts are in `res/values/strings.xml` and `res/values-fr/`. To add a
  language: translate the file to `res/values-XX/`, then add XX to
  `Language.CODES` and `res/xml/locales.xml`. Android 13+ also lists the
  app's languages in its own settings; before, the app keeps the choice.
- Colours are in `Theme.kt`, the same as the desktop's; a test of the
  desktop app compares them.

Still to do:
- `NsdManager` discovery, if the Rust mDNS turns out unreliable on phones

## Building and running the app

```bash
cd apps/android
./gradlew assembleDebug          # builds the Rust .so (both ABIs), the bindings, the APK
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

`./gradlew lintDebug` must pass: it catches missing translations and calls
that older Android versions do not have.

Gradle runs `cargo ndk … -P 26 build --release -p echosync-ffi` into
`app/src/main/jniLibs/` (git-ignored), then generates the Kotlin bindings into
`app/build/generated/uniffi/`. It needs `cargo-ndk`, the Android Rust targets
and `local.properties` with `sdk.dir` (git-ignored; Android Studio writes it).

Debug builds accept test extras, so the receiver can be driven from adb:

```bash
adb shell am start -n dev.echosync.android/.MainActivity --ez start true
adb shell am start -n dev.echosync.android/.MainActivity --ez start true \
    --es record_wav /data/data/dev.echosync.android/files/out.wav   # also record the output
adb shell am start -n dev.echosync.android/.MainActivity --ez stop true
adb shell run-as dev.echosync.android cat files/out.wav > out.wav  # then `echosync compare`
# Pair without the camera: a waiting `send --qr` prints its link; open it, then tap Pair.
adb shell "am start -a android.intent.action.VIEW -d 'echosync://pair?fp=…&pin=…&name=…'"
```

Sending, over adb (then accept Android's capture dialog on the screen):

```bash
adb shell am start -n dev.echosync.android/.MainActivity --es send_to NAME      # or HOST:PORT
adb shell am start -n dev.echosync.android/.MainActivity --ez stop_sending true
```

**Next to the normal app.** An APK signed with another machine's debug key
cannot replace the installed one, and uninstalling it loses its pairings.
`./gradlew assembleDebug -PsideBySide` builds "EchoSync test"
(`dev.echosync.android.test`), with its own identity, pairings and receiver
port (47010). Its activity is
`dev.echosync.android.test/dev.echosync.android.MainActivity`.

On the test phone, logcat shows nothing from apps, not even `log -t`. Read the
screen with `adb shell uiautomator dump` instead, or the receiver reports that
the sender prints.

## Development setup

Since 2026-12-23 the app is built on the Windows dev VM (see "Building on
Windows" below and `infra/windows-vm/README.md`). The Linux setup below is
how it was built before, on WSL2; the results recorded further down were
measured there.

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

### Building on Windows

Checked on the Windows VM (2026-12-18): JDK 21, the same SDK packages plus
`cmake;4.1.2`, whose `bin` has the `ninja` that libopus needs. `sdkmanager.bat`
splits package names at `;`: list them in a file and pass `--package_file`.
The first build takes 6.5 min. On the VM they are in `C:\dev\android`
(`jdk`, `sdk`). From Git Bash:

```bash
export JAVA_HOME=... ANDROID_HOME=... CMAKE_GENERATOR=Ninja
export PATH="$ANDROID_HOME/cmake/4.1.2/bin:$PATH"
./gradlew.bat assembleDebug
```

The emulator does not run there: the VM has no nested virtualization, and with
`-accel off` it hung or crashed before the kernel started.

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
-Protocol UDP -LocalPorts 47000`). WSL then shares the host's LAN address,
and all three test VMs reach it. Checked 2026-12-17 with the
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
one connection over USB, `adb tcpip 5555` + `adb connect PHONE_IP:5555`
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

**The app on the phone (2026-12-18).** From WSL, `echosync discover` finds
"moto e22" once the app runs (its `MulticastLock` fixes the mDNS problem
above). `send "moto e22" --pin …` pairs, and later connections need no PIN.
Recorded output, 15 s Opus clip: SNR 25.5 / 24.6 dB, drift +67 ppm. Mid-stream
the UI showed buffer 53/44 ms, jitter 0.9 ms, RTT 8.5 ms.

**Screen off.** With the phone dozing, playback goes on (wake lock, Wi‑Fi lock,
foreground service), but two things came up:

- *Discovery fails*: a dozing phone answers no mDNS queries, even with the
  `MulticastLock` held (likely the Wi‑Fi packet filter Android applies with the
  screen off). `echosync send NAME` now falls back to the last address of a
  paired receiver with that name, with its fingerprint pinned, as `send` without
  a name already did.
- *Wi‑Fi stalls*: in the first 60 s run, one stall of a few hundred ms left
  426 ms buffered against the 200 ms cap, draining at only 2 ms/s. The
  receiver now trims an overfull buffer (see ARCHITECTURE §"Trimming"). A second
  run, 90 s of tone with the phone dozing throughout: no loss, nothing
  concealed. One delay spike raised the target to 200 ms, and the level then
  held at 197–222 ms.

**QR pairing (2026-12-18).** A fresh sender identity on WSL ran
`send "moto e22" --qr`. Its link, opened on the phone with `am start -a VIEW`,
showed the confirmation dialog. After tapping Pair, the sender printed
"moto e22 scanned the code; pairing..." and streamed. The camera scanner opens
and holds the camera, but decoding from the camera itself has not been tested
yet: it needs a person holding the phone up to the screen. The emulator's
virtual-scene camera showed only black in headless mode.

**Code first.** A fresh sender ran `send --qr` with no receiver named: it
showed its code straight away and watched the network. After the phone opened
the code and the dialog was confirmed, the sender reported "moto e22
(16c2-9f0a-…) scanned this device's code", paired and streamed.

**Direct report.** The code now carries the sender's address. After the scan,
the phone tells the sender itself, and the app says "Confirm on PC to finish
pairing", or "Waiting for PC to find this phone" when the report did not get
through. On WSL (mirrored), Windows dropped the report when it came before the
sender had checked the phone (paired by the next 5 s check, 1.3 s later). It
was let in when the sender had already checked the phone from that port:
paired 0.17 s after tapping Pair.
