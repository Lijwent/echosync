# EchoSync — Architecture Proposal

EchoSync streams the audio a computer is playing (its *system output*) to another
device, which plays it in real time.

| Role         | Linux | Windows | Android |
|--------------|:-----:|:-------:|:-------:|
| **Sender**   | ✅ v1 | ✅ v1   | later (Android 10+ `AudioPlaybackCapture`) |
| **Receiver** | ✅ v1 | ✅ v1   | ✅ v1 |

## 1. Goals and non-goals

**Goals**
- Low latency on a LAN: target **≤ 60 ms** from the sender's speaker to the receiver's speaker, tunable from 20 to 200 ms.
- Stable playback on Wi‑Fi: absorb jitter and packet loss without audible clicks.
- No drift: the sender's and receiver's sound cards run on separate clocks, so the receiver must correct for the difference over time.
- Encrypted by default, with simple pairing (PIN or QR code), and no cloud account needed.
- One core codebase for every platform.

**Non-goals (v1)**
- Streaming over the internet or through NAT (LAN only, with manual IP as a fallback).
- Video or A/V sync. Multi-room sample-accurate sync is a v2 stretch goal.
- Being a DRM-compliant capture path (protected streams may come through silent; that is acceptable).

## 2. High-level view

```
 ┌───────────────────────── SENDER (Linux / Windows) ─────────────────────────┐
 │                                                                            │
 │  ┌──────────────┐   PCM f32   ┌───────────┐  frames  ┌──────────────────┐  │
 │  │ Capture      │───────────▶│ Resampler │────────▶│ Encoder          │  │
 │  │ backend      │  ring buf   │ → 48 kHz  │  10 ms   │ Opus / raw PCM   │  │
 │  │ WASAPI loop- │             └───────────┘          └────────┬─────────┘  │
 │  │ back / Pipe- │                                             │ packets    │
 │  │ Wire monitor │                                    ┌────────▼─────────┐  │
 │  └──────────────┘                                    │ Session / Trans- │  │
 │                                                      │ port (QUIC)      │  │
 │  ┌──────────────┐  control (reliable stream)         │ · datagrams=audio│  │
 │  │ Discovery    │◀──────────────────────────────────▶│ · stream=control │  │
 │  │ mDNS         │                                    └────────┬─────────┘  │
 └──┴──────────────┴─────────────────────────────────────────────┼────────────┘
                                                                 │ UDP / LAN
 ┌───────────────────── RECEIVER (Linux / Windows / Android) ────┼────────────┐
 │                                                      ┌────────▼─────────┐  │
 │                                                      │ Session/Transport│  │
 │                                                      └────────┬─────────┘  │
 │  ┌──────────────┐  PCM   ┌─────────────────┐  PCM   ┌────────▼─────────┐  │
 │  │ Playback     │◀──────│ Drift corrector │◀──────│ Jitter buffer +  │  │
 │  │ backend      │ ring   │ (adaptive       │        │ Decoder + PLC    │  │
 │  │ WASAPI/Pipe- │ buf    │  resampling)    │        └──────────────────┘  │
 │  │ Wire/AAudio  │        └─────────────────┘                              │
 │  └──────────────┘                                                         │
 └────────────────────────────────────────────────────────────────────────────┘
```

Each box is a separate component behind a trait, so a new platform only needs a
new capture or playback backend.

## 3. Technology choices

| Concern | Choice | Why |
|---|---|---|
| Core language | **Rust** | One codebase for Linux, Windows and Android (via NDK). No GC pauses on the audio path. Strong ecosystem: `cpal`, `opus`, `rubato`, `quinn`. |
| Codec | **Opus** (default, 128–256 kbps, 10 ms frames) + uncompressed **raw f32** (bit-exact, ~3.1 Mbps) / **PCM s16** (~1.5 Mbps) | Opus is the standard for low-latency audio and has built-in loss concealment (PLC) and FEC. Raw PCM (~1.5 Mbps stereo s16) is fine on wired LAN. |
| Transport | **QUIC** (`quinn`) with **unreliable datagrams** for audio and a **reliable stream** for control | One UDP port, TLS 1.3 encryption built in, congestion signals included, and no head-of-line blocking for audio. Plain UDP+RTP is the fallback if QUIC overhead ever shows up in measurements. |
| Discovery | **mDNS / DNS-SD** (`_echosync._udp.local`) | Zero configuration on the LAN. Android has `NsdManager`; desktop uses the `mdns-sd` crate. |
| Pairing / trust | Self-signed cert per device + **6-digit PIN or QR code** on first pair, then pinned fingerprint (TOFU) | Encrypted without a CA or cloud account; blocks a neighbor on the same Wi‑Fi from listening. |
| Resampling | `rubato` | High quality, and it supports changing the ratio continuously, which drift correction needs. |
| Desktop UI | **Tauri** (Rust backend + web UI) with a tray icon; a CLI first | Reuses the Rust core directly; small binaries. |
| Android app | **Kotlin + Jetpack Compose** UI; Rust core via **UniFFI** (JNI) | Native UX; audio and network logic stay shared. |

### Platform audio backends

| Platform | Capture (sender) | Playback (receiver) |
|---|---|---|
| **Windows** | **WASAPI loopback** on the default render endpoint (`AUDCLNT_STREAMFLAGS_LOOPBACK`, `wasapi` crate). On Win10 2004+, *process loopback* can capture one app only. | WASAPI shared mode, event-driven (`wasapi` crate) |
| **Linux** | **PipeWire** (`pipewire-rs`): capture the default sink's *monitor*. Fallback: PulseAudio `*.monitor` source through `libpulse`. Option: create a virtual "EchoSync" sink so the user picks which apps get streamed. | PipeWire output stream (`pipewire` crate); PulseAudio fallback later |
| **Android** | v2: `AudioPlaybackCapture` (Android 10+, needs MediaProjection consent; apps can opt out) | **AAudio / Oboe** in low-latency mode (`cpal` supports AAudio, or `oboe-rs`) |

> ⚠️ Windows loopback produces **no data while nothing is playing**, and a
> suspended PipeWire sink stops its monitor. On Windows, the capture thread
> therefore keeps a **silent render stream** open on the captured device (as
> OBS does), so the engine keeps processing the endpoint and loopback delivers
> silent packets at the device's pace. Without it, every pause in the audio
> (end of a track, a video buffering) made a 50 ms hole and then a burst at the
> receiver: an audible stutter, found in the first real Windows → Linux test.
> As a fallback, the shared capture buffer (`echosync-audio::CapturedStream`)
> fills frames that are overdue by more than 50 ms with silence, at wall-clock
> pace, and follows the device clock again as soon as data returns. It also
> drops audio buffered beyond 200 ms, so latency stays bounded.

**Why native APIs instead of `cpal` (decided in M1):** `cpal` reaches Linux through
ALSA, which adds a dependency and a conversion layer on PipeWire systems. It also
cannot ask the OS to resample, so EchoSync would need its own resampler whenever
the device does not run at 48 kHz. Talking to PipeWire and WASAPI directly
reuses the capture code and lets the OS convert formats. Android uses AAudio
directly too (M4, `echosync-audio/src/aaudio.rs` through the `ndk` crate):
f32, low-latency shared stream, a buffer of two bursts, reopened on a
disconnect (headphones unplugged, Bluetooth switched).

**Playback implementation (M1):** the receiver writes decoded PCM into a
lock-free queue (`echosync-audio::PlaybackStream`), and the device callback
drains it, padding with silence and counting underruns if it runs dry. The
**device clock paces playout:** the receive loop pulls one frame from the jitter
buffer whenever the queue drops below `--queue-ms` (default 20 ms). It does not
pull on a timer. Any rate mismatch between the sender's and receiver's clocks
therefore shows up as a slowly drifting jitter-buffer depth, which is exactly
the signal the M2 drift controller will act on.

**Capture implementation (M1):** both backends request **f32 / 48 kHz / stereo**
from the OS: PipeWire's adapter converts via `EnumFormat`, and WASAPI converts via
`AUTOCONVERTPCM`. That means no resampler is needed on the sender yet. Each
backend runs its own thread (the PipeWire main loop, or a WASAPI event loop
that waits up to 5 ms and so doubles as a polling fallback). The thread writes
to a lock-free `rtrb` ring buffer and never allocates in the real-time path.
PipeWire uses `stream.capture.sink = true` and asks for a 10 ms quantum through
`node.latency`.

**Opus settings (M1):** `Application::Audio`, 48 kHz stereo, 10 ms frames,
192 kbps VBR, built from the libopus 1.6 bundled with the `opus` crate (it
needs cmake). At music bitrates Opus runs in CELT mode, where **in-band FEC
does not apply**, so lost frames are hidden by Opus's own concealment (PLC).
`--expected-loss` makes CELT rely less on previous frames, which helps PLC
at a small cost in quality. In M2, receiver reports will set this
automatically; DRED/redundant frames can be evaluated there if PLC is not enough.
The receiver picks its decoder from the codec id in each packet header, so
senders can switch between Opus and PCM without any negotiation.

**Uncompressed modes (M1):** `--raw` sends the captured f32 samples bit for
bit (verified end to end through PipeWire), and `--codec pcm` sends 16-bit
integers. A 10 ms stereo frame would be 3.8 KB (raw) or 1.9 KB (PCM), larger
than one Ethernet frame. UDP would then be fragmented, and losing any
fragment loses the whole frame. So these modes default to **3 ms (raw,
1168 B)** and **5 ms (PCM, 976 B)** frames, each fitting one datagram;
`--frame-ms` overrides this. Since M3, QUIC refuses datagrams that do not fit
the path, so the sender rejects a frame size that is too large.
The receiver follows the sender's frame size, read from each payload, and
keeps the jitter-buffer depth constant in milliseconds.

Lost frames in these modes are hidden by **pitch-based waveform extension**
(`echosync-core/src/plc.rs`), in the style of ITU-T G.711 Appendix I:

- On the first lost frame, find the signal's period: the lag (100–1200 Hz)
  with the highest normalized autocorrelation over the last 5 ms.
- Repeat that period, so the waveform continues without a step or a level change.
- After 10 ms of continuous loss, fade to silence over 20 ms, because a
  repeated period sounds buzzy.
- When audio resumes, crossfade from the continued waveform into the real
  frame over 1.5 ms.

Measured on a 440 Hz tone with 5% random loss through PipeWire: raw mode
improves from 11.2 dB SNR (313 of 1221 3 ms blocks with an error above 10%,
when the previous frame was repeated with a fade) to **22.2 dB (35 blocks)**.
16-bit PCM reaches 27.0 dB (3 blocks), because 5 ms frames mean fewer losses.
Opus PLC still handles very lossy Wi‑Fi better: it models the spectrum, not
just one period.

## 4. Wire protocol

### 4.1 Audio datagram (one per encoded frame)

```
 0               1               2               3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+---------------+---------------+-------------------------------+
| version (=1)  | flags         | stream_id                     |
+---------------+---------------+-------------------------------+
| sequence number (u32, wraps)                                  |
+---------------------------------------------------------------+
| media timestamp, in samples at 48 kHz (u64)                   |
|                                                               |
+---------------------------------------------------------------+
| payload (Opus packet or interleaved PCM)  ...                 |
```

- 16-byte header, big-endian.
- `flags`: bit 0 = marker / discontinuity (stream restarted); bits 1–2 = codec hint.
- The **sequence number** detects loss and reordering; the **timestamp** places the frame on the playback timeline and drives drift estimation.
- The QUIC layer already encrypts and authenticates, so the header carries no MAC.

### 4.2 Control messages (reliable stream, length-prefixed frames)

Implemented in M3 (`echosync-proto::control`):

| Message | Direction | Purpose |
|---|---|---|
| `Hello { name, version, pake }` | S → R | Opens the session. `pake` carries the first SPAKE2 message when pairing |
| `PairChallenge { pake }` | R → S | The receiver's SPAKE2 message |
| `PairConfirm { mac }` | both | Key confirmation, bound to both certificate fingerprints (§7) |
| `Welcome { name, version }` | R → S | The sender is trusted; the stream may start |
| `Reject { reason }` | R → S | `NotPaired`, `PairingClosed`, `WrongPin`, `TooManyAttempts` or `VersionMismatch`; the receiver then closes |
| `StreamConfig { config, bitrate }` | S → R | Describes the stream that is about to start |
| `Report { … }` | R → S | Feedback every second (§5): cumulative packets received, frames played and concealed, jitter, buffer target and level, drift ppm. The sender adapts the Opus bitrate and expected loss |
| `Stop` | S → R | The sender ended the stream on purpose |

Planned: `Volume { gain }` / `Mute` (remote volume) and `Ping` / `Pong`
(clock offset for multi-room; RTT already comes from QUIC).

Each message is a big-endian `u32` length followed by the `postcard`
serialization (serde, compact binary); frames over 64 KB are refused.

## 5. Receiver: the hard part

Most of the quality comes from three receiver mechanisms.

1. **Adaptive jitter buffer**
   - Orders packets by sequence number and drops duplicates and late packets.
   - Target depth = one frame plus the larger of the average jitter margin and the recent **peak packet lateness**, between 20 and 200 ms. It grows at once after a delay spike, holds for a minute, then shrinks over the next few.
   - When a frame is missing at playout time, it asks the decoder for **PLC** (Opus) or extends the waveform by one pitch period (raw/PCM).
   - When the buffer is **empty** (the sender stalled, or a Wi‑Fi burst is late), the frame is concealed the same way and the timeline moves on: if the frame arrives afterwards, it is dropped as late. A stall therefore costs a few concealed frames and leaves no extra latency. Two alternatives were worse. Refilling the buffer with silence is an audible gap. Stretching (concealing without moving on) adds latency at each stall; the drift controller learned it as clock drift and saturated at ±2000 ppm. Only after `2 × target + 2` empty frames in a row does playout stop and rebuffer.
   - **Raising the level to a new target.** The target can rise well after playout starts, for example from 20 to 72 ms once a bursty sender shows up (Linux system capture with a 2048-sample PipeWire quantum delivers 34–42 ms bursts). Drift correction alone adds only 2 ms per second, so the buffer used to stay short for 25 s. In the first ~12 s of that time it ran dry hundreds of times, dropping each late packet, which sounded very bad; drift showed −2000 ppm for longer. Now, while the controller's smoothed level is more than half a frame below target, (a) an empty buffer holds the timeline: it conceals and waits for the late frame instead of dropping it, and (b) between 250 ms and 2 s after an underrun, if the buffer's instantaneous level is short too, the receiver inserts one concealed frame at most every 50 ms (`stretched=` in the status line). Both extra checks come from tests over a real network (§7): in a delay spike, holding already adds the spike's length and the late packets then land in one burst, while the 1 s smoothed level still looks short; stretching then overfilled the buffer. The level reaches target within about a second and ends within half a frame of it, so drift stays near zero. Both only apply *while short*, which keeps the earlier problem away: a stall with the level already at target still conceals and moves on. Stretching also waits for an underrun: a target that rose without the buffer running dry (one scheduling hiccup) is left to drift correction, which is inaudible, rather than patched with concealed frames. Reproduced on the Ubuntu VM over loopback, Opus, 15 s clip: before, 417 underruns, segmental SNR 6–10 dB, 118 glitches in `compare`, drift −2000 ppm throughout; after, 8 underruns, 5 stretches, SNR 25–26 dB, no glitches, drift within ±150 ppm from the first second at the new target.
   - **Trimming an overfull buffer.** Holding the timeline through a stall keeps every concealed frame, so a long stall leaves that much extra latency once the late packets land. The first screen-off test on the phone (M4) had a Wi‑Fi stall that left 426 ms buffered against the 200 ms cap; drift correction drains 2 ms per second, so that would have taken nearly two minutes. Now, when the smoothed level is above target by more than a quarter of the target (at least 30 ms), at least 250 ms after the last underrun, the receiver drops one decoded frame at most every 50 ms (`trimmed=` in the status line), the mirror of stretching. It stops as soon as the instantaneous level would fall below target plus one frame, so the 1 s lag of the smoothed level cannot overshoot. A trim also resets a positive drift integral: the excess was not clock drift. Reproduced over loopback by pausing the sender for 900 ms: the level went from 850 ms to 250 ms in about 3 s (59 frames), drift correction then took the rest.
   - **A phone with its screen off (M4).** Screen-off is how the phone is used, so it has to work. The first 1-hour soak failed with 131 underruns in 20 minutes. Timers in the report (control v2: the longest gap between datagrams on the network thread and in the receive loop, the longest receive-loop pass, and the sender's own longest gap between sends) put every stall in the same place. The sender sent every 10 ms, and the receive loop never stalled. The datagrams themselves stopped for 207–216 ms every 20–60 s (once 305 ms), then arrived in a burst. A 5 Hz ping from the PC was held up by the same ~210 ms at the same moments, so it is the phone's Wi‑Fi dozing (the access point keeps the packets until it wakes), not the app. With the screen on, the longest gap was 68 ms. The app already holds high-performance and low-latency Wi‑Fi locks and a wake lock. Raising the network thread to audio priority changed nothing. Android applies its Wi‑Fi "suspend optimizations" at screen-off and ignores the old setting that turned them off. The receiver therefore covers the hole. The phone app's buffer starts at 250 ms instead of 20 ms, so the first hole is not a glitch before the estimator has seen one, and may grow to 500 ms. The jitter estimator holds a spike for a minute, and these holes recur within that time, so they stay covered. The cost is about 250 ms of latency on a phone. A 30-minute screen-off soak with it (the run hit a tool time limit there) had 12 underruns, down from 131 in 20 minutes. They came in two events, where packets queued behind a doze arrived ~310–330 ms late. It also had 98 ms of device underrun, from receive-loop passes of up to 68 ms with the screen off. Hence the playback modes (protocol v3, `Control::Mode`; `send --mode media|live`, media by default). The receiver has buffer limits per mode, and a sender that says nothing gets media. On the phone: *media* 350–500 ms (700 since 2026-12-19) with a 100 ms device queue (covering the late packets and the screen-off loop stalls), *live* 40–150 ms with a 40 ms queue (a doze is then a short dropout, and the cap stops it from raising the latency for minutes). Desktop receivers use the same LAN limits for both modes, unless `--media-min-buffer-ms`/`--media-max-buffer-ms`/`--media-queue-ms` are given. A switch mid-stream moves the buffer within seconds: up by stretching (one concealed frame per 50 ms, and in the first 3 s a concealed frame whenever the larger device queue empties the jitter buffer, counted as stretched, not as an underrun), down by trimming. Lowering the jitter target used to shrink its "far ahead" limit below what was already buffered, so the next packet reset the buffer: a 280 ms jump. The limit now never drops below twice the current depth. Tested over loopback (`echosync-receiver/tests/mode.rs`). The first media-mode hour on the phone (quiet network) had no underruns and no device underrun. Drift correction still swung to its limit for 1–2 s after each doze, because the dip in the level looked like a slow sender clock. Since then, a hole in the arrivals (no packet for 80 ms) pauses drift control until 300 ms after packets resume, and the timeline is held through the hole. A test reproduces it: a 250 ms pause under a 300 ms floor used to swing to 2000 ppm and now stays under 500. Waking the phone's screen once added ~50 ms to the buffer with no network gap (the output seems to pause). Drift correction drained that in 20 s at 2000 ppm, which is intended. Video stays in sync at media latency where the player can be told about it (see M5, latency reporting).
2. **Clock drift compensation**
   - The sender's and receiver's sound cards differ by about 10–100 ppm, which is roughly 3–4 seconds per day. Without correction, the buffer slowly underflows or overflows.
   - A PI controller watches the buffer fill level and nudges a `rubato` resampling ratio by ±0.1 %. This is inaudible, and there are no clicks from dropping or duplicating samples.
3. **Real-time-safe playback callback**
   - The audio device callback only reads from a lock-free SPSC ring buffer (`rtrb`). It never allocates, locks or does I/O.
   - Decoding and resampling run on a separate high-priority thread (MMCSS "Pro Audio" on Windows, `SCHED_FIFO`/rtkit on Linux, `AudioAttributes` performance mode on Android).

**Implementation (M2, in progress):** `echosync-core::drift`.
- `JitterEstimator` tracks two things:
  - RFC 3550 interarrival jitter, with a peak that rises at once and decays over about 10 s.
  - **Peak lateness**: how much later than the fastest recent packet each packet arrives (transit time minus a running minimum, which may creep up 1000 ppm to follow a slow sender clock). Reordered packets count too, since they are often the late ones. The peak is held for 60 s (10 min in media mode, where latency matters less and the long holes of a busy Wi‑Fi network come minutes apart), and a spike of at least 75 % of it restarts the hold; then it decays with a 60 s time constant.

  The target is one frame plus the larger of 4× peak jitter and the peak lateness, clamped to `--min-buffer-ms`/`--max-buffer-ms` (20–200 ms). `--buffer-ms N` fixes the target instead. The lateness term was added after the first Windows → Linux LAN test: average jitter was 1–2 ms, but about every 30 s a few packets arrived ~35 ms late. The average barely moved, so the 21 ms buffer ran dry each time (0.5 % of frames concealed). Now the first spike raises the target to ~45 ms and the following ones are covered. The playout simulation (`echosync-core/tests/playout_sim.rs`) checks this, along with clock skew and sender stalls.
- `DriftController`: a PI controller (KP 0.09, KI 0.0025, damping ≈ 0.9, settles in ≈ 90 s, ±2000 ppm at most) on the **total** buffered audio (jitter buffer + device queue). The total moves smoothly, while each part jumps by whole frames.
- **Playout start:** the jitter buffer starts at its target in frames, but
  the controller holds the *average* total (jitter buffer + device queue),
  and that average depends on when packets arrive (or a burst) and on when
  the device drains its queue. Left alone, the buffer started 10 ms short
  on average with Opus, and the controller played up to 900 ppm slow for
  10+ s to fill it. Now, at the first frame, nothing of the stream has
  been heard yet, so the receiver sets the level outright: it predicts
  the average from the current depth, the phase of the last arrival
  (`depth + ½ + phase` frames), the device queue, and the device's drain
  period (measured from the queue's drops) and the time since its last
  drain, then puts silence in front of the first frame if short or drops
  the stream's first samples if over. Measured: within −2 to +0.5 ms of
  the target, the controller under ±250 ppm after 1 s instead of about
  −900 ppm, and −55 to +64 ppm average drift over 15 s by `compare`
  (+795 before), also with WASAPI output on the Windows VM.
- `Resampler`: 6-point Lagrange interpolation, error < −70 dB up to 5 kHz, bit-exact at ratio 1.0. `--no-drift` bypasses it, keeping raw streams bit-exact at the cost of slow latency creep.
- Measured, 2-minute runs with a skewed sender clock: +500 ppm was estimated at +509 ppm and −300 ppm at −302 ppm. The buffer stayed within ±5 ms of target, with no resets or underruns. Without correction, the +500 ppm stream's buffer grew by 50 ms.

**Receiver reports (M2):** once a second the receiver sends a
`ReceiverReport`: cumulative counters (packets received, frames played and
concealed), jitter, buffer target and level, and drift ppm. In M2 this was a
28-byte datagram on the audio socket; since M3 it is a `Report` message on the
reliable control stream. The counters stay cumulative, so the sender only
works with differences.
`echosync-core::RateAdapter` turns the deltas into smoothed loss and:
- sets Opus `expected_loss_pct` to 1.5× the smoothed loss, capped at 25 %
- cuts the bitrate by 15 % per report while loss > 5 %, down to `--min-bitrate` (64 kbps)
- raises the bitrate by 10 % after 5 clean reports, back to `--bitrate`

`--no-adapt` turns this off. Measured on loopback with 10 % simulated loss:
loss estimated at 7–9 %, expected loss set to 11–13 %, bitrate 192 → 64 kbps
in 7 steps. On a clean link, no change.

### Measuring the output (M2)

Listening is not a reliable check (on the test VMs the audio is forwarded
again before it reaches a speaker), and a pure tone shows only some
faults. The receiver can therefore record exactly what it plays
(`--output wav:FILE`: no device, real-time pace), the sender can stream a
WAV file (`--source file:WAV`, paced like the tone, so runs repeat), and
`echosync compare REF.wav OUT.wav` checks one against the other
(`echosync-core::analysis`, no dependencies):

- **Alignment:** the loudest 1 s of the reference is found in the output by
  FFT cross-correlation, then 0.2 s blocks every 0.1 s are tracked near the
  previous offset. Offset jumps over 1 ms (or 2500 ppm) are **timing jumps**
  (skipped or repeated audio); between them a line is fitted, then refined
  three times by resampling the output along it and re-measuring each
  block. Knots on top of the line follow a rate that changes over time,
  such as the drift controller settling. Reported: the offset at the start,
  the drift (mean slope, ppm) and the wander (largest departure from the
  line). On a synthetic 500 ppm stretch it measures 499.99 ppm, with the
  offset within 0.001 sample.
- **Comparison:** the output is resampled along the alignment (Lanczos,
  a = 8), or copied when the offset is a whole number of samples, which also
  gives a bit-exactness check. Per channel and 10 ms window: a **dropout**
  or **distortion** when the error is above −6 dB of the window's energy (Opus's own noise in a quiet passage reaches about −12 dB)
  (or a quarter of a louder neighbour's, so that a codec's pre-echo before
  an attack does not count), and **noise in silence** when the output
  exceeds −40 dBFS where the reference is silent for ±20 ms. Neighbouring
  events merge, across channels too. Swapped channels are detected.
- **Quality:** segmental SNR (median and 5th percentile over non-silent
  windows) and a log-spectral distance in third-octave bands, which stays
  meaningful for Opus, whose waveform is not preserved.
- **Tone mode:** `compare --tone 440 OUT.wav` needs no reference: per 5 ms
  window, a least-squares sine fit flags amplitude dips, phase jumps and
  residual spikes. `--max-glitches N` makes either mode fail a script.
- **Test clip:** `echosync testsignal OUT.wav` writes a deterministic stereo
  clip: melody (left) and chords (right) with harmonics, kick, snare and
  hi-hat, silence at both ends, a 0.4 s gap and a left-only stretch. Its
  noise is low-passed, since no practical resampler keeps energy near
  Nyquist and that would read as distortion.
- **Automated:** `echosync-cli/tests/e2e.rs` runs the real binary over
  loopback, pairing and QUIC included, in about 15 s: raw without drift
  correction is bit-exact (a packet delivered late under load is allowed
  as one glitch); Opus has no glitches, a segmental SNR above 15 dB and a
  spectral distance below 3 dB; 5 % loss shows up as glitches in proportion
  to the dropped packets; raw with a +500 ppm sender clock stays clean.
- **Soak (`tools/soak.sh`):** streams a WAV (`--wav`, or `--mp3` through
  ffmpeg) to a paired receiver for `--minutes` (60 by default). The
  receiver's report, once a second in the sender's log, now carries
  underruns and device underruns too (control protocol v2). With
  `--adb SERIAL` it also starts the phone app's receiver, keeps the screen
  off, logs power state and battery each minute, and reads the app's stats
  20 s before the end. `tools/soak_report.py` writes `seconds.csv` and a
  report: totals, drift and buffer figures after the first minute, a table
  per 10 minutes, the worst seconds, and the M2 verdict: no underruns,
  and drift never stuck at the ±2000 ppm limit. "Stuck" means that the
  level got less than 30 ms closer to its target in 60 s; otherwise drift
  correction is catching up at its fastest inaudible rate, 2 ms per second,
  and the report lists each stretch with its likely cause (a hole in the arrivals, or the buffer growing with no hole). The gap timers (sender,
  phone network thread, receive loop, loop pass) show where each stall
  happened. `--screen on` is the control run, with the screen kept on
  while charging.

Measured: Opus at 192 kbps on the clip, 25–26 dB segmental SNR, 0.6–1.3 dB
spectral distance, no glitches, both on loopback and from the Ubuntu VM
(clip played with `pw-play`, captured from the system output) to the
Windows VM. A raw loopback run was bit-exact except for one packet that
arrived late (`underrun=1 late=1`), which `compare` located to the
millisecond. The runs also showed that playback started with the buffer
at about half its target (10 of 20 ms): the drift controller then played
600–900 ppm slow for the first ten seconds or so to fill it, inaudibly
(about 1.5 cents) but with less jitter margin until then. Fixed by
setting the level at playout start (below).

### Latency budget (LAN, Opus, 10 ms frames)

| Stage | Typical |
|---|---|
| Capture buffer (WASAPI/PipeWire period) | 10 ms |
| Encoder frame | 10 ms |
| Network (Wi‑Fi) | 2–10 ms |
| Jitter buffer target | 20–40 ms |
| Playback buffer (AAudio low-latency / WASAPI) | 5–20 ms |
| **Total** | **≈ 50–90 ms** (wired + PCM: ≈ 30 ms) |

## 6. Code layout

```
echosync/
├── Cargo.toml                    # workspace
├── crates/
│   ├── echosync-proto/           # wire formats: audio header, control messages (no I/O)
│   ├── echosync-core/            # traits AudioSource/AudioSink/Codec, jitter buffer,
│   │                             # drift controller, sender/receiver pipelines,
│   │                             # WAV files and offline output analysis
│   ├── echosync-net/             # QUIC transport, identity, pairing, mDNS discovery
│   ├── echosync-audio/           # platform capture/playback backends (cfg per OS)
│   ├── echosync-receiver/        # the receive loop (network → jitter buffer →
│   │                             # drift → output) as a library, with events
│   ├── echosync-sender/          # the send loop (pairing → capture → encode →
│   │                             # rate adaptation → session) as a library
│   ├── echosync-cli/             # `echosync send` / `echosync receive`
│   └── echosync-ffi/             # UniFFI bindings for the Android app
├── apps/
│   ├── desktop/                  # Tauri tray app                                (later)
│   └── android/                  # Kotlin/Compose app + Rust core .so
└── docs/
```

Rules:
- `proto` and `core` stay pure and need no OS features, so they are unit tested on every CI runner.
- Everything platform-specific lives in `echosync-audio` behind `#[cfg(target_os)]` and implements the `AudioSource` / `AudioSink` traits.
- The CLI and both apps are thin shells around the same `Sender` / `Receiver` pipeline objects.

## 7. Security model

- Each device creates an Ed25519 key and a self-signed certificate on first launch.
- **Pairing:** with a phone, the phone always scans a QR code the PC shows. Between two computers, the receiving one shows a 6-digit PIN to type on the other. Both prove they know the code's PIN through a PAKE (SPAKE2), then pin each other's certificate fingerprint. Pairing is mutual: either device may then send to the other.
- Unpaired devices may be listed by discovery, but they cannot open a stream.
- By default the receiver only accepts LAN-local source addresses.

**Implementation (M3):** `echosync-net`.

- **Transport:** `quinn` 0.11 with rustls 0.23 on the `ring` provider, TLS 1.3
  only, ALPN `echosync/1`. aws-lc-rs would add post-quantum key exchange, but it
  needs cmake and NASM for the MinGW cross-build, so ring is used for now.
  - Audio packets (§4.1, unchanged) travel as QUIC **unreliable datagrams**.
    QUIC never fragments, so a frame must fit the path's datagram size.
    `initial_mtu` is 1280, which carries a 3 ms raw f32 frame (1168 B) from the
    first packet; MTU discovery raises it on Ethernet. The sender refuses a
    `--frame-ms` that does not fit, and says which one would.
  - Datagrams are congestion-controlled. When the congestion controller holds
    them back, they wait in quinn's send queue, and past its size quinn drops
    the oldest, so a congested link loses stale audio at the sender instead
    of delivering it after the receiver's jitter buffer has given up on it
    (200 ms). The sender sizes that queue from its stream when it connects
    (`audio_send_buffer`): about 50 ms of packets, headers included, but at
    least one largest datagram (1484 B, as quinn counts it), since quinn
    refuses a datagram larger than the queue. That gives about 50 ms for raw
    f32 and 16-bit PCM, 52 ms for Opus at 192 kbps with 10 ms frames, and up
    to about 140 ms for Opus at 64 kbps with 20 ms frames, where the floor
    dominates. quinn fixes the size for the connection, so after rate
    adaptation lowers the Opus bitrate the same bytes hold proportionally
    more time (at most about 120 ms at 64 kbps with 10 ms frames). Receivers,
    which send no audio, keep 32 KB. (Before this, every stream used 32 KB:
    80 ms of raw audio but about 1.3 s of Opus.)
  - In front of that queue, audio waits as long as the receiver can still
    play it: up to twice the buffer target it reports
    (`Session::set_patience`). A phone that dozes acknowledges nothing, the
    congestion window fills (8 KB is about 320 ms of Opus), and with the
    50 ms queue alone the rest was thrown away: 19 frames were lost in a
    570 ms hole that the phone's 600 ms buffer covered.
  - The sender's status line shows the path's congestion state: congestion
    window, lost QUIC packets, congestion events, and `unsent`, the
    datagrams handed to quinn but not sent (still queued or dropped as
    stale). On a clear link `lost` and `congestion` stay at 0 and `unsent`
    at 0 or 1 (the frame just queued), so growing values in the two-PC
    Wi‑Fi test mean QUIC throttled the stream.
  - Control messages travel on one bidirectional stream.
  - Keep-alive is 1 s and the idle timeout 10 s. An intentional close reaches
    the peer at once, because the client flushes its endpoint on drop.
- **Synchronous API:** a global single-worker tokio runtime runs the
  network. `Session::send_audio` calls quinn directly, without blocking.
  Received datagrams and control messages go through std channels that the
  audio loops poll with `try_recv_*`. The global runtime also means a runtime
  is never dropped inside one of its own tasks.
- **Identity:** an Ed25519 key and a self-signed certificate (`rcgen`), in
  `identity.crt` / `identity.key` (mode 0600) under the config directory
  (`~/.config/echosync`, `%APPDATA%\echosync`, or `$ECHOSYNC_CONFIG_DIR`).
  Peers are known by the SHA-256 of the certificate, shown as
  `2ec5-619c-9177-30b7`. Both sides present certificates (mutual TLS). The
  verifiers check only the handshake signature; trust is decided afterwards,
  by fingerprint.
- **Trust store:** `paired.txt`, one line per paired device: fingerprint,
  last address, name. A sender reconnects to a paired receiver without a
  PIN; a receiver accepts paired devices only. `echosync devices --forget`
  unpairs.
  - **No direction** (since M5): the file used to say whether a peer was a
    sender or a receiver, so reversing the sound meant pairing again. Old
    files load, and their devices become paired both ways. An older build
    cannot read a file written by this one.
  - **Automatic choice:** with no receiver chosen, a sender prefers paired
    devices it has sent to before (they have an address), then any other
    paired one that is receiving.
  - **Several users of the file:** in the desktop app, a sender, a receiver
    and a pairing each hold a store. Each reads the file again before
    checking or changing it. Before, the last one to save undid the others'
    changes, and a forgotten sender was accepted until the receiver
    restarted.
- **Pairing:**
  - `echosync receive` opens a pairing window when no device is paired yet, or
    with `--pair`. It shows a 6-digit PIN and a link with the same data,
    `echosync://IP:PORT?fp=<fingerprint>&pin=<PIN>`, for another computer.
    There is no QR code of it: the phone app cannot read that link. The apps
    open this window only when asked.
  - The sender runs SPAKE2 (Ed25519 group) on the PIN.
  - Both then exchange HMAC-SHA256 confirmations over `label ‖
    sender_fp ‖ receiver_fp`, keyed with the SPAKE2 key.
  - An eavesdropper learns nothing it could brute-force offline. An active
    attacker gets one guess per connection. After 5 wrong PINs the receiver
    picks a new PIN. A relay in the middle fails even with the right PIN,
    because each leg sees a different certificate.
  - The link's fingerprint is checked before pairing starts.
  - The window closes after one successful pairing.
  - **The other way round: the receiver scans the sender's code (M4).** A
    PC has no camera to scan a receiver's code, but a phone does. The sender
    shows *its own* code,
    `echosync://pair?fp=<sender fingerprint>&pin=<PIN>&name=<name>`:
    - **When:** `echosync send` with no receiver named and none paired on the
      network shows it right away, before any receiver is found
      (`pair_by_code`). Without a terminal, `send --qr` does the same and
      waits up to 10 minutes. `send NAME` to an unpaired receiver shows it
      next to the PIN prompt.
    - **Without sending (M5):** "Pair a device" in the desktop app (and
      `echosync pair`) shows the same code at any time
      (`echosync_sender::pair`). The PC connects, pairs and leaves without
      a word. A receiver therefore takes a connection as its new sender only
      once something arrives on it (`Session::active`): pairing, or a check
      for a scan, does not interrupt what is playing.
    - **Refresh:** the PIN changes every 5 minutes, so a photo of the code
      soon stops working. The previous PIN still pairs for one more period,
      in case the code was scanned just before it changed.
    - **The receiver:** scanning the code in the app lets that one
      fingerprint pair with that PIN for 5 minutes, whether or not the
      pairing window is open (`Listener::accept_invite`;
      `echosync receive --invite LINK` on a PC). Opening the link from
      another app (the system camera) is confirmed first, since any app or
      web page could send it. Other senders still face the window's own
      PIN. Two wrong PINs spend the invite (the sender tries its current PIN,
      then the previous one).
    - **The receiver reports the scan:** while the code is shown, the sender
      listens on a free UDP port (`listen_for_scans`), and the code carries
      that address (`&at=IP:PORT`). After a scan, the receiver connects
      there *from its own endpoint* (port 47000) and sends
      `Control::Scanned { name }`; the sender answers `Welcome`
      (`Listener::announce_scan`). Both sides check certificates: the
      receiver only reports to the fingerprint in the code. The report also
      tells the sender where the receiver listens: it is the connection's
      source address. Measured over Wi-Fi: paired 0.1–0.2 s after the scan.
    - **Fallback, checking:** the sender keeps an mDNS browser open and,
      every 5 s, sends every receiver it sees a `Hello` without a PIN
      (`ConnectOptions::probe`). A receiver that did not scan the code
      answers `NotPaired`; that costs no PIN attempt, and the receiver logs
      the same refusal at most once every 30 s. A receiver that did answers
      `Reject(InviteReady)`. A paired receiver that comes online meanwhile
      is connected to directly. On a terminal, a typed PIN pairs with the
      only unpaired receiver around.
    - **Firewalls:** these checks go out from the same endpoint the sender
      listens on. A stateful host firewall (Windows) drops a report from a
      receiver it has never seen, but lets it in as a reply once the sender
      has sent a check to that receiver's port. With WSL in mirrored mode,
      a report sent before the sender's first check to the phone was
      dropped, and the next check paired them 1.3 s later. A report sent
      after a check arrived at once. This is not a way around a firewall the
      user configured: it is the firewall's ordinary rule for replies to
      outgoing traffic. A receiver the sender cannot discover (another
      subnet, a VM behind NAT) needs the sender's port open, which the M5
      installer's rule for the program covers.
    - **Confirmation:** a receiver that answers `InviteReady` proves nothing
      yet. Anyone who saw the code could have scanned it, and pairing means
      the sender's audio goes to that receiver. So the sender asks "moto e22
      (16c2-9f0a-…) scanned this device's code. Pair with it? [Y/n]". With
      `--qr` and no terminal it accepts and says which receiver it was. A
      receiver turned down is not asked about again until the code changes.
    - **Then pairing as usual:** SPAKE2 with the code's PIN, so both sides
      prove knowledge of the PIN and pin each other's certificates.
- **Discovery:** the receiver advertises `_echosync._udp.local.` with
  `mdns-sd` (TXT: `fp`, `v`, `name`), skipping loopback interfaces. A bare
  `echosync send` browses for up to 3 s and stops early on a paired receiver.
  It picks a paired receiver, else the last known address of a paired
  receiver (for when discovery is blocked). Otherwise it shows its pairing
  code and waits for a scan (see Pairing). Without a terminal or `--qr`, it
  takes the only receiver found. It tries each
  advertised address in turn. The TXT fingerprint only helps choose; TLS
  checks the real certificate.
- **Reconnection:** when the connection drops, the sender keeps its capture
  running, rediscovers the receiver every second and reconnects without a PIN.
  Each session is a new stream: sequence 0 with the marker flag, a fresh
  encoder and rate adapter. The receiver rebuilds its jitter buffer,
  estimator and drift controller for each new sender. A newer sender replaces
  the current one.
- **Tests:** `echosync-net/tests/session.rs` covers, over loopback:
  - pairing, then a pinned reconnect
  - a wrong PIN, a closed pairing window, and an unpaired sender
  - a new PIN after 5 failures
  - a fingerprint mismatch
  - datagrams and control messages in both directions

  The CLI was also run end to end on one machine with two identities. Opus
  and raw streams through QUIC showed 0 concealed frames and an RTT of
  0.1–0.5 ms. With 10 % simulated loss, the bitrate adapted from 192 to
  117 kbps over the control stream. After the receiver restarted, the sender
  reconnected within about 1 s, with no PIN and no resets.

  Between a Windows 11 VM and an Ubuntu 26.04 VM (Hyper-V, same subnet), in
  both directions: discovery, PIN pairing by name, a 440 Hz tone over Opus
  with 0 concealed frames and 0 loss, an RTT of 0.4–2.6 ms, and a later
  reconnect without a PIN. Rerun after the send-queue change: Opus and raw
  f32 to the Windows VM, and Windows loopback capture of a system sound to
  Ubuntu (peak 0.35 at the receiver), all with 0 concealed frames, 0 device
  underruns, and the link stats at `lost=0 congestion=0 unsent=1`. By ear,
  the Opus tone had a few faint glitches on the Windows VM. Recorded and
  checked per 5 ms window (amplitude, phase, residual), they were absent from
  the receiver's own output (`--output wav:FILE`) over the same VM network,
  and from Windows' mix of the output device (loopback capture while
  playing), so they most likely come from the Hyper-V session's audio
  redirection to the host rather than from echosync. Run from
  the Windows desktop session, WASAPI
  loopback captured and WASAPI playback played with 0 device underruns. (The
  VM has no sound card: its audio device is the Hyper-V Enhanced Session's
  "Remote Audio", which exists only in the logged-in desktop session, so
  audio fails from an SSH session.) Both VMs run on the same host, so these
  RTT and jitter figures are best case; real Wi‑Fi and Ethernet numbers are
  still to be measured (M2's 1-hour Wi‑Fi test).
- **Across a real network (2026-12-17):** a third Ubuntu VM on another
  machine on the same LAN, reached through its host's port forward
  (host LAN address, port 47000 → VM). RTT 4–10 ms; jitter 1–2 ms, but every minute
  or two packets arrive 25–145 ms late at once. Results, 15 s test clip
  checked with `compare`:
  - Ubuntu → remote, Opus: SNR 25–26 dB, 1–6 glitches per run (the first
    spike above the 20 ms starting buffer). Raw: SNR 42–56 dB.
  - Windows → remote: Opus SNR 25 dB, one 80 ms dropout at a 30 ms spike;
    raw SNR 47–54 dB, no glitches.
  - 5-minute Opus soak: 8 underruns, no rebuffers, at spikes of 84 and
    128 ms; the target followed them (to 137 ms) and back down. These runs
    found that stretching on a smoothed level overfilled the buffer after a
    spike (40 ms over target, drift at +2000 ppm for ~20 s); with the
    instantaneous-level check and the 250 ms settle delay, drift exceeded
    ±1500 ppm for 5 s out of 300.

  The remote VM's UFW firewall had to allow UDP 47000 (`ufw allow 47000/udp`).
- **Firewall:** the receiver needs inbound UDP on its port (47000). Windows
  already allows inbound mDNS (built-in "mDNS (UDP-In)" rule), so discovery
  works without a rule, but QUIC does not. Windows prompts "allow this app"
  only in a desktop session, and only for the current network profile; on a
  *Public* network, or when started over SSH, the packets are dropped
  silently. The sender then reports "no answer from ...", naming the
  firewall. The README gives the manual rule; M5's installers add it
  automatically (§8).

## 8. Roadmap

| Milestone | Content | Done when |
|---|---|---|
| **M0 – Skeleton** ✅ | Workspace, protocol, jitter buffer, PCM codec, UDP test-tone CLI | `cargo test` passes; test tone is sent and received over UDP |
| **M1 – Desktop MVP** ✅ | WASAPI loopback + PipeWire capture ✅, WASAPI + PipeWire playback ✅, Opus ✅, plain UDP ✅, validated in a Windows 11 VM ✅ | Music from a Windows PC plays on a Linux PC with < 100 ms latency |
| **M2 – Robustness** 🚧 | Adaptive jitter buffer ✅, drift PI controller ✅, receiver reports + sender adaptation ✅, pitch-based raw/PCM concealment ✅, end-to-end output comparison (`compare`, e2e tests) ✅ | 1-hour Wi‑Fi session with no underruns and drift corrected |
| **M3 – Secure & discoverable** ✅ | QUIC transport ✅, mDNS ✅, PIN/QR pairing ✅, reconnection ✅, tested between Windows and Linux VMs ✅ | Zero-config pairing between two PCs |
| **M4 – Android receiver** 🚧 | UniFFI bindings ✅, AAudio sink ✅, Compose UI ✅, foreground service ✅, QR pairing (phone scans the sender's code) ✅, `NsdManager` not needed (the Rust mDNS works with a `MulticastLock`), screen-off Wi‑Fi dozes located and covered ✅, media/live playback modes ✅, 1-hour screen-off soak in media mode ✅ (quiet network), holes longer than the 350 ms floor covered from the second one on ✅ (see "Long Wi‑Fi holes" below) | Phone plays PC audio with the screen off (90 s tone with the phone dozing: no loss) |
| **M5 – Desktop app** | Tauri tray app, device picker, per-app capture (Win process loopback / PipeWire virtual sink), latency reporting so players keep video in sync (Linux), media/live playback modes, installers that open the firewall (see below) | Non-technical user can set it up in under a minute |
| **v2** | Android as a sender ✅ (done early, see "Pairing made simpler" in the M5 notes), multiple receivers with synchronized playback, latency calibration | — |
| **Later: rooms** | Every sender connected to every receiver, a coordinator choosing where each sound plays (see below) | Music follows you between rooms with no re-pairing |

**Long Wi‑Fi holes (M4, 2026-12-19).** A busy evening network had holes of
475–547 ms, each a glitch, because the raised buffer target was forgotten
after a minute. Now, in media mode, it is held for 10 minutes and may reach
700 ms on the phone, and the sender keeps audio waiting as long as the
receiver can still play it (§7, transport).

- *Holes made on purpose* (sender frozen for 0.55 s, 60 s and 300 s into the
  stream; moto e22, screen off): the first gave 22 underruns and raised the
  target from 350 to 573 ms. The second, of 570 ms, gave none, and nothing
  was concealed. With the 50 ms queue alone, it had cost 19 frames.
- *An hour with video* (mpv on the Ubuntu VM, EchoSync's own output, media
  mode, screen off; before the waiting queue): nothing concealed, no device
  underrun, no reconnection. One event, at 7 min: 8 underruns at a 235 ms
  hole. RTT median 5 ms, 192 seconds with a gap of 100 ms or more. Drift was
  at its limit for 44 s once, while the target fell from 440 to 350 ms,
  which is it catching up, not stuck. By the M2 criterion (no underruns at
  all) that hour fails, by that one event.
- *The same hour with the waiting queue* (2026-12-19, 04:48): passes. No
  underrun, nothing concealed, no device underrun, no reconnection. RTT
  median 5 ms, 33 ms at most; the target stayed at 350 ms and drift never
  reached its limit. The network was quiet, so this hour says little about
  long holes; the ones made on purpose do.

**M5 plan (desktop app).** Windows builds are native (MSVC) on the Windows
VM, not cross-compiled from WSL: WebView2, the NSIS installer and the audio
APIs are tested where they run. The VM is declared in `infra/windows-vm/`:
a WinGet Configuration file for the toolchain, an idempotent `setup.ps1`
(SSH, firewall rules, power, folders) and a one-time `bootstrap.ps1` for SSH
on a fresh VM. `tools/vm-windows.sh` provisions it (`provision --check`
reports drift), sends the working tree as a git bundle and builds or tests
there. A new evaluation VM (they expire after 90 days) is two commands
away. (Since 2026-12-23 all development happens on that VM, so the SSH
part, `bootstrap.ps1` and `tools/vm-windows.sh` are gone; see
`infra/windows-vm/README.md`.) In order:

1. **`echosync-sender` crate:** the send loop (capture → encode → rate
   adaptation → session, reconnection, pairing by code) moves out of the CLI
   into a library with events and controls, as `echosync-receiver` did for
   the phone app. The CLI keeps its output. ✅ `echosync_sender::run` takes
   a `Host` (events; typed PINs and the confirmation of a scan, which the
   CLI reads from the terminal and the app will take from its window) and
   `Controls` (stop, playback mode mid-stream). Errors that need a hint
   (no receiver, PIN needed, frame too large) are a typed `SendError`; the
   CLI adds the flags to type. Checked on the Windows VM: the e2e tests,
   pairing by link and a reconnect to a restarted receiver over loopback,
   with the same lines as before (`tools/soak_report.py` parses them).
   `cargo test --workspace` also passes on Linux (Ubuntu VM).
2. **Tray app (`apps/desktop`, Tauri 2):** one process that can send and
   receive. Tray menu: start/stop sending, pick the receiver, receive on this
   PC. A small window: paired devices (forget), the pairing code and PIN,
   live stats. Plain HTML/JS frontend with Tauri's global API, so the
   build needs no Node toolchain. Settings in the config directory next to
   `paired.txt`. ✅ `apps/desktop` (binary `echosync-desktop`), its own
   Cargo workspace so the library crates and the CLI build without
   WebKitGTK on Linux; builds land in the root `target/`. The window and
   the tray drive `echosync-sender` and `echosync-receiver` on threads;
   the sender's `Host` takes PINs and scan confirmations from the window.
   Settings in `desktop.json`. Checked on the Windows VM's desktop session,
   by clicking through it: the app paired with an unpaired CLI receiver by
   its PIN and streamed (stats in the window from the receiver's reports);
   Media→Live mid-stream reached the receiver; stop sent `Stop`; receiving
   in the app showed its PIN and QR code, a CLI sender paired with it and
   a 4 s tone played with no concealed frames or underruns; tray menu
   (send to, receive, quit) and forget work. A receiver killed without an
   mDNS goodbye was still listed as online a minute later: browsers keep
   its PTR/TXT records for their TTL, 75 minutes by default. Receivers now
   advertise them with 120 s, and a killed one went offline in the app
   within 2.5 minutes. A second start of the app shows the running one's
   window. Not done yet: autostart (step 6).
   On Linux (Ubuntu VM, Xvfb), the window renders the same. Started over
   SSH by a user without its own desktop session, GTK hangs in
   `g_application_register` waiting on D-Bus; `dbus-run-session` fixes
   that. Receiving there from a Windows CLI sender across the LAN (through
   a NAT port forward, rtt ~5 ms): paired by the window's PIN, 5 s tone,
   no concealed frames or underruns. That user's PipeWire output is a
   dummy sink pulling 1024 frames (21 ms) at a time, more than the 20 ms
   device queue: the level stayed 18–41 ms over target with drift at
   +2000 ppm, and the device played silence for ~5 ms/s. Sizing the
   queue to the device period is for step 3 (real outputs). The pairing
   link of a receiver behind NAT carries its internal address,
   useless to a phone; it worked here only because the sender was given
   the forwarded address.
3. **Device picker:** capture from a chosen output (already in the CLI:
   `--device`), play to a chosen output. ✅ `echosync_audio::list_outputs`
   lists the outputs: WASAPI render endpoints by friendly name on Windows,
   PipeWire `Audio/Sink` nodes on Linux (id `node.name`, shown by
   `node.description`). `echosync outputs` prints them. The window has
   "From" (send card) and "Play to" (receive card), saved in
   `desktop.json`; an output that is gone stays listed as "not
   connected". Changing one restarts the running sender or receiver. The
   new receiver could not bind its port: dropping a `Listener` closed the
   QUIC endpoint without waiting, and the socket stayed bound until the
   connection drained (`os error 10048` on Windows). Dropping it now waits
   for the endpoint to go idle (at most 1 s). Checked on the Windows VM's
   desktop session: receiving from a CLI sender, three output switches
   mid-stream, each followed by a reconnect within a few seconds; sending
   from "Remote Audio" to a CLI receiver, 0 concealed, 0 underruns, and a
   switch back to the default output mid-stream resumed the stream.
   The receiver's device queue is now at least one measured device period
   plus 5 ms (period counted up to 100 ms). On the Ubuntu VM's dummy sink
   (1024-frame pulls), a CLI receiver playing a 15 s tone from Windows:
   the queue settled at 26–33 ms, the buffer level tracked its target
   (e.g. 23/22 ms), drift stayed within ±460 ppm, and the device's
   underrun total stayed at its 16 ms from startup (it grew ~5 ms/s
   before). One underrun, at a jitter spike.
   On that VM, `switching_modes_moves_the_buffer_quickly` (receiver
   tests) failed 6 runs out of 6, at a different check each time, with
   the previous commit too. Its sender paces frames with sleeps, and a
   10 ms sleep there overshot by ~6 ms (median) and by up to 530 ms; no
   steal time is reported. The test passes on the Windows VM. The cause
   is the VM's environment, not EchoSync: only vCPUs 0–2 woke late
   (p99 390–630 ms); vCPU 3 stayed within 9 ms, and a busy loop saw no
   gap over 0.1 ms. Pinned to vCPU 3 (`taskset -c 3`), both mode tests
   passed 3 runs out of 3. The host (VirtualBox on a Linux laptop, plugged
   in, top performance profile, no sleep) is slow to wake an idle vCPU.
   A real Linux machine where this happens would make playback through
   EchoSync stutter too, so it is worth checking on other machines.
4. **Per-app capture:** Windows process loopback
   (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, Windows 10 2004+,
   include or exclude a process tree); PipeWire: an "EchoSync" virtual sink
   whose monitor is captured, with chosen apps' streams moved to it.
   ✅ One app at a time, included (excluding one is not done).
   `CaptureConfig::app` names it by program, not process id, so the
   choice survives a restart of the app: `firefox.exe` on Windows, the
   stream's `application.process.binary` on PipeWire. `list_apps` lists
   the apps with an output stream open; `echosync apps` prints them,
   `--app` on `send` and `capture` takes one, and the window's "From" list
   has an "Only one app" group.
   - **Windows:** the app's sessions on every output, named after the top
     of their tree of same-named processes (a browser plays from a child
     of its main process). Process loopback captures that whole tree. The
     app keeps playing on this PC. It delivers packets with nothing
     playing too, so no keep-alive is needed. Checked on the Windows VM
     with a renamed CLI receiver playing a 440 Hz tone: capturing that app
     gave peak 0.261 and SNR 51.6 dB with no glitches; capturing
     `explorer.exe` gave peak 0.000. Sent by the desktop app to a CLI
     receiver writing a WAV: 9.1 s analysed, SNR 50.0 dB, no glitches. An
     app that is not running is an error ("X is not running"), shown in
     the window. If the app exits mid-stream, silence follows; a restarted
     app has a new process and is not followed until sending restarts.
   - **PipeWire:** a `support.null-audio-sink` node, "EchoSync (app
     capture)", owned by our connection. Each of the app's output streams
     gets a `target.object` entry in the `default` metadata naming the
     sink's serial (as pavucontrol and `wpctl` move streams); streams it
     opens later are moved too. On stop the entries are removed and the
     streams go back to the default output. The app is then heard only
     on the receiver. The sink has `priority.session = -1`: at equal
     priority WirePlumber made it the default output, and other apps
     followed. Checked on the Ubuntu VM (WirePlumber 0.5.13) with
     `pw-play` (440 Hz) and `pw-cat` (880 Hz) on a test sink: capturing
     `pw-play` gave the 440 Hz tone alone, SNR 83.9 dB, no glitches;
     `pw-cat` stayed on the test sink; both were back on it afterwards
     with no metadata left. A `pw-cat` started 2 s into a capture of
     `pw-cat` was moved: silence, then the tone. On that VM the only sink
     is PipeWire's "Dummy Output", which exists only while no other sink
     does: once the EchoSync sink appears, every stream moves to it. Real
     outputs do not do that. Not pinned to vCPU 3, 1.3 s of 4 s were
     silence-filled (the VM's late wake-ups; the sink runs on a timer).
   **Pairing made simpler** (between steps 4 and 5). ✅ "Pair a device" in
   the desktop app always shows a code for the phone to scan; "Pair a
   device" in the phone app always scans. Before, "Pair a new sender" on
   the PC showed a QR code the phone app could not read. Pairing has no
   direction any more (§7), so the sound can be reversed without pairing
   again. "Send" next to a paired device sends to it, and a PC that gets
   sound from the device it was sending to stops sending. Tested on
   Windows with the app's window driven by script and the CLI in the
   phone's place (`receive --invite`, the same code as a scan): paired
   without a stream starting, PC → "phone", reversed (8 s tone: 0 concealed,
   0 underruns), and reversed back, on one pairing. A forgotten device that
   still trusted this PC was not paired again by 7 s of checks. A PIN
   stopped working when its panel was closed. Limit: both PCs must have
   "Receive" on to be reversed from either side.
   **The phone sends too** (2026-12-18). ✅ "Send" next to a paired device
   in the phone app sends what the phone plays (Android 10+). Only Java code
   can capture it (`AudioRecord` with a media projection), so the app pushes
   the samples into `echosync-sender` (`open_pushed_capture`). Android asks
   for the microphone permission once and for the capture each time. Tested
   on the moto e22 (Android 12) over Wi‑Fi, to the CLI on the Ubuntu VM,
   with a separate app playing the 15 s clip:
   - What Android captures is clean: 48 kHz, no drift, SNR 68–70 dB, no
     glitch. The level does not follow the phone's volume (peak 0.48 at 4 of
     15). It comes in 20 ms bursts, which the receiver sees as 9–10 ms of
     jitter.
   - At the receiver: SNR 25 dB, 0–1 glitches, no device underrun, buffer
     about 50 ms. This needs the receiver pinned to vCPU 3. Unpinned, the
     VM's late wake-ups gave 142 ms of device underruns, 23 glitches and a
     drift correction stuck at +2000 ppm. A sender with 10 ms packets did
     not show this.
   - Screen off, 110 s: nothing concealed, no underrun, SNR 25–27 dB, no
     glitch except the player's own loop points. Reconnected 1.1 s after the
     receiver restarted, still dozing.
   - Reversal: when the device it sends to starts sending, the phone stops
     capturing and plays (0 glitches, SNR 25–26 dB).
   - Pairing: the code's link opened on the phone, confirmed on both sides,
     paired and streamed. With a PC behind NAT, neither mDNS nor the
     phone's report gets through: `pair` waits, `send HOST:PORT --qr` works.
   Limits: the phone keeps playing the sound itself; apps can opt out of
   capture. Not tried: scanning with the camera, Android 14+ (Android 15+
   is said to end the capture when the phone locks), sending to the desktop
   app's window.
   **Fixes from the first real use** (2026-12-19), Windows 11 → moto e22. ✅
   - *A forgotten device kept playing.* Trust was only checked when a sender
     connected. The listener now checks connected senders every 300 ms and
     closes with its own code, so the sender can say why.
   - *The PC still listed a phone that had removed it.* It now shows "Not
     paired any more: it removed this PC", with "Pair again".
   - *Old sound after pairing again.* While the sender waited to be paired,
     its capture ring filled with the second of sound after the cut and kept
     it. It is now emptied when a session starts. Checked with 440 Hz before
     the cut and 880 Hz after: the phone played only 880 Hz.
   - *Static when sending stops.* The phone's buffer ran dry, and the codec
     made up frames as for packet loss. The receiver now plays what is
     buffered and fades its last frame (10 ms). Streams also fade in, and the
     output gets 60 ms of silence before it is closed.
   - *Errors.* "X is not receiving" when it is not on the network, "does not
     answer" when it says it is; shown once. The firewall is in "Help".
   - *The phone was tried at its IPv6 address, which failed; the next click
     worked.* Receivers listen on IPv4 only but advertised IPv6 too. Asked
     over IPv6, mDNS answers with the IPv6 addresses only, and the sender
     took the first answer. Receivers now advertise IPv4 only, and senders
     ignore IPv6 answers (phones with the older app still send them). Found
     by reading the code, as the dev VM has no usable IPv6; covered by a unit
     test, and the failure did not come back in real use afterwards.
   - *New settings.* The port to receive on (phone and desktop); on the phone,
     "Start when the app opens": receives, or sends to the same device,
     whichever was last. Android still asks before each sending.
   Not tried: a paired device finding a changed port by itself (it relies on
   mDNS, which does not reach the test VMs).
5. **Latency reporting and playback modes.** ✅ Video players keep lip sync
   the same way they do with Bluetooth headphones: the audio is the clock.
   The player asks the audio system how late its samples are heard and holds
   each frame back by that much. Bluetooth headsets report their delay (A2DP
   delay reporting), and the OS adds it to the latency apps read. EchoSync
   does the same:
   - **Measure it.** End-to-end latency = network one way (~RTT/2) + the
     receiver's buffer level + its output latency (AAudio timestamps on
     Android, the device latency on desktop). A new `ReceiverReport` field
     carries the receiver's part once a second. The sender smooths it and
     shows it.
   - **Linux: report it to players.** The PipeWire virtual sink from step 4
     ("EchoSync") becomes the default output while sending. The sender sets
     its latency offset (`latency.offset.nsec` on the sink node; it accepts
     the value) to the measured latency, and updates it only when it moves
     by more than ~20 ms, so players don't resync all the time. First check
     on the Ubuntu VM's desktop session that native PipeWire and Pulse
     clients (mpv, Firefox, Chromium) include it in the latency they see;
     in WSL that could not be confirmed. If they don't, fall back to the
     `ProcessLatency` param of the node.
   - **Playback modes.** *Media* (anything a player can sync: films, video,
     music): a buffer floor of ~350 ms on a phone with its screen off, no
     dropouts. *Live* (games, calls, desktop sounds, which can't hold the
     picture back): the smallest buffer, accepting a short dropout when a
     phone's Wi‑Fi dozes. The sender picks the mode from the app (per-app
     rules, the Windows media session, MPRIS on Linux), with a manual
     Media/Live/Auto switch in the tray. The receiver follows a new control
     message (done in M4, with `--mode` on the CLI). Switching to media
     stretches within ~3 s; switching to live trims the extra audio over
     ~2 s, best at a pause or track change.
   - **Windows: not planned.** Players only see the latency of the device
     they play to. Reporting EchoSync's own would need a virtual audio
     device, which on Windows is a kernel-mode driver that Microsoft must
     sign (a separate project, out of scope). On Windows the tray app shows
     the latency, to type into a player's audio-delay setting (VLC, mpv,
     MPC-HC have one), and *media* mode is the default only for music apps.
   - **macOS (no app yet): easy when there is one.** A virtual device is a
     user-space Core Audio plug-in (`AudioServerPlugIn`, like BlackHole; no
     kernel extension), installed into `/Library/Audio/Plug-Ins/HAL`. It
     reports `kAudioDevicePropertyLatency`, which AVFoundation and players
     compensate for.

   **Step 5, as built** (2026-12-19). ✅
   - *Control protocol v4.* `ReceiverReport` gained `playout_ms` (arrival to
     being heard) and `device_ms` (the output device's part: AAudio
     timestamps, WASAPI's buffer and stream latency, PipeWire's delay). Both
     ends need this version.
   - *The sender adds it up:* capture buffer + one frame + Opus's 6.5 ms +
     RTT/2 + playout. On Windows → moto e22 in media mode: 487–496 ms, of
     which the phone's output is 19–24 ms. Not checked with a microphone.
   - *Players are told when it has moved by more than 20 ms* and three
     reports in a row agree, so a mode switch makes them adjust once.
   - *The null sink cannot report a latency.* On PipeWire 1.6.2,
     `latencyOffsetNsec` is accepted and ignored, and `ProcessLatency` is
     refused. EchoSync's output is now the capture stream itself
     (`media.class = Audio/Sink`), which publishes a `Latency` param. With
     300 ms set, clients see exactly 14,400 samples more. It replaced the
     null sink of step 4 too, so one app's video is in sync as well.
   - *It is the default output while sending*, and the one before is put
     back after, unless the user picked another meanwhile. Nothing is heard
     on the PC, like with Bluetooth headphones. "Heard here too" in the app
     (no `--own-output` in the CLI) records the real output as before, with
     no lip sync.
   - *WirePlumber remembers every configured default output.* A sender that
     is killed leaves EchoSync's as the configured one; the session manager
     falls back to the user's own, and the next sender puts that back. The
     sink for one app has its own name, `echosync-app`: with the same name
     it became the default after such a kill, and recorded everything.
   - *A receiver on the same PC is kept on the real output.* Following the
     default, it played into EchoSync's own output: a feedback loop.
   - *Lip sync measured* with `tools/lipsync.py` on the Ubuntu VM (a clip
     that flashes and beeps at once; beep heard after the flash, median of
     10–12): mpv +6 ms (PipeWire) and +10 ms (Pulse) at 124 ms of latency;
     with a 350 ms buffer (400 ms of latency), mpv +1 ms and Firefox 154
     +16 ms. Single beeps are within ±40 ms.
   - *Auto mode* (`echosync-media` crate: Windows media sessions, MPRIS):
     media while a player plays that is told the latency (Linux), or that
     only plays music (Windows); live otherwise, after 10 s without one. It
     is the default for new installs of the desktop app.
   - *Windows* shows the latency while sending, and the Help section says
     where to type it in VLC and mpv.
6. **Installers:** NSIS on Windows with the firewall rule (below), `.deb`
   and AppImage on Linux with the firewalld/ufw profiles. Autostart option.

   **Step 6, as built** (2026-12-19; packages built, not yet installed).
   - *One place decides about the Windows firewall*
     (`echosync_net::firewall`, the COM API `INetFwPolicy2`). `check` reads
     the rules for this program, its port and the current network profiles:
     allowed, no rule, or blocked by one. Reading needs no rights. It is
     what Windows' own prompt leaves behind that blocks: "Cancel" there
     creates two block rules, and a block rule wins. `allow` removes those
     and adds the rule.
   - *Three ways to the same rule:* the installer runs
     `echosync-desktop.exe --allow-firewall`; the app's window says when the
     firewall is in the way and "Allow EchoSync" asks through one UAC prompt;
     the CLI has `echosync firewall [--allow]` and warns at `receive`.
   - *Windows installer* (NSIS, for all users, English and French, 3.5 MB):
     the uninstaller removes the rule and the autostart entry.
   - *`.deb`* (6.8 MB): firewalld service and ufw profile, enabled by the
     post-install script only where that firewall is active. Tried with
     stand-ins for both programs: an upgrade leaves the rules alone, a
     removal takes them out.
   - *AppImage* (88 MB): starts, listens and plays through the system's
     PipeWire (its library is not bundled, which is right). Where the
     desktop portal does not answer (a login without a desktop), GTK waits
     about 30 s for it before any window opens.
   - *"Start EchoSync when you sign in"* starts it in the tray.
   - *Left for a person* (administrator prompt, root): running the
     installers. See `docs/OPEN-QUESTIONS.md`.
7. **Exit test:** on a fresh Windows VM, install, pair the phone by scanning
   the code, and play, in under a minute. On the Ubuntu VM, a video in mpv
   and in Firefox stays in lip sync on the phone with its screen off, in
   media mode (by eye, or with a clap/flash test clip).

**Remote control, as built** (2026-12-19). What a pair of Bluetooth
headphones can do, between two devices:

- *Protocol (still v4):* `NowPlaying` (sender → receiver: app, title,
  artist, playing, which keys work), `Player` (receiver → sender: play,
  pause, toggle, next, previous) and `Volume` (the receiver's, in percent:
  it reports it, the sender may set it).
- *Sender:* a thread asks the players once a second (`echosync-media`) and
  right after a key. It keeps to the player shown last until another one
  plays, so one paused from the phone can be resumed from it. With "only one
  app", only that app's player counts. "Play" to a playing player does
  nothing: the keys are not toggles unless the key is.
- *Phone as receiver:* a `MediaSession` shows the PC's player as one of the
  phone's own: lock screen, notification, headphone buttons, the app's
  screen. Unplugging headphones pauses the PC's player. The volume is the
  phone's media volume.
- *Computer as receiver:* EchoSync registers as a player there
  (`echosync_media::Session`: system media transport controls, MPRIS), so
  the keyboard's media keys reach the sender. It has its own volume, kept in
  the settings: cubic curve, ramped over a frame, samples untouched at 100 %.
- *Measured:* Windows with a page playing in Edge → moto e22, keys sent as
  the system sends headphone buttons: the player reacts in 30–80 ms (420 ms
  for the single headset button: Android waits for a double press), the new
  title is on the phone 0.5 s later. Same with the screen off. The phone's
  volume key shows on the PC after 65 ms. Also checked: Windows → Windows
  and Windows → Ubuntu. Not tried: real Bluetooth headphones.

**One interface, as built** (2026-12-19). The window and the phone app have
the same parts, words and colours:

- *Languages:* English and French, following the system unless chosen in the
  app. The desktop keeps its texts in one JSON file per language, for the
  window and for Rust; the phone in Android's own resources. What an event
  means is decided in Rust (`SendProblem`), its words in the app. Adding a
  language is one file and one line on each (see the two READMEs).
- *Appearance:* light and dark, with one palette. A desktop test computes the
  contrast of the colours used together (4.5:1 for text, 3:1 for outlines of
  controls) and checks that the phone has the same ones. The phone no longer
  takes its colours from the wallpaper.
- *Accessibility:* names for every control, headings, state changes read out,
  full keyboard use on the desktop, 200 % text on both. Checked by reading
  the trees and screenshots, not with a screen reader.
- *Found on the way:* the Kotlin bindings called methods that Android 8 does
  not have, so the app would have crashed there. Two lines in `uniffi.toml`
  fix it, and `./gradlew lintDebug` now passes (it found this). Not run on an
  Android 8 device.

The tray app is also where the coordinator of the rooms idea would live
later, using the control stream described there.

**M5 firewall setup:** a receiver should work on the first try, without the
user finding the firewall settings. The app runs unelevated, so the rule is
added by whatever already runs with admin rights, and only when missing:

- **Windows installer** (MSI/NSIS, elevated): adds an inbound UDP allow rule
  for `echosync.exe`, on all profiles, so *Public* networks work too. It
  skips this if a rule for that program already exists, and removes it on
  uninstall. No mDNS rule is needed (built in).
- **Portable exe / CLI:** at receiver start, check the firewall (`INetFwPolicy2`)
  for a rule allowing the program. If none matches the current profile, the
  tray app offers to add it through one UAC prompt; the CLI prints the
  command. Nothing is done if the firewall is off or a rule is present.
- **Linux packages:** ship a firewalld service (`echosync.xml`: UDP 47000 and
  mDNS) and a ufw application profile. They are installed but not enabled;
  the post-install step enables them only if that firewall is active,
  because most desktops have none.

**Later: many senders, many receivers (rooms).** The idea is a home system:
every sender stays connected to every receiver, a coordinator decides which
receivers play which sender, and senders stream audio only to the receivers
actually playing. Several receivers may play one sender at once. What this
asks of the current design:

- **Idle connections:** a QUIC connection with no audio costs a keep-alive
  per second, so N×M of them is cheap on a LAN. "Paused" would be a control
  message: stop sending datagrams, keep the session and its pinned trust.
- **Receivers with several sessions:** a receiver now keeps one session, and
  a newer sender replaces the current one. Rooms need several open
  sessions, with the coordinator choosing which one plays (or a mix).
- **Fan-out:** one sender to several receivers is per-receiver unicast
  datagrams (multicast is unreliable on Wi-Fi), with rate adaptation per
  receiver or for the weakest one.
- **Synchronized playback:** rooms within earshot of each other must play in
  sync to within a few ms. Today each receiver holds its own buffer level.
  Instead, all receivers of a stream would play each frame at a shared
  playout time: sender timestamps mapped to a common clock (clock sync over
  the control stream, NTP/PTP-style), with drift control aiming at that
  time.
- **Pairing N×M devices:** pairing each pair by hand does not scale. A
  coordinator (or a "household" key) that every device pairs with once,
  and that vouches for the others, would let a new receiver join every
  sender at once. The pinned-fingerprint trust store and the invite codes
  carry over to that.
- **The coordinator:** first a role in the desktop app (M5); it needs a
  control protocol to every device (play/pause/route, volume), and a UI.

## 9. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Wi‑Fi power saving on Android causes bursty delivery | Hold a `WifiLock` (`WIFI_MODE_FULL_LOW_LATENCY`), use a foreground service, and let the jitter buffer adapt |
| Linux has PipeWire, PulseAudio and ALSA | Use PipeWire first and the Pulse monitor as fallback; detect at runtime |
| Windows loopback is silent while idle | Play a silent render stream on the captured device; silence fill as fallback (see §3) |
| The sample rate of the capture device changes (for example, a USB DAC is plugged in) | Listen for device-change events, restart capture, and send a `marker` flag plus a new `StreamConfig` |
| Bluetooth headphones on the receiver add 150–250 ms | Show the device latency in the UI; offer a latency offset setting |
