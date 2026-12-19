#!/usr/bin/env python3
"""Measures lip sync: is the sound heard when the picture shows it?

  lipsync.py make CLIP.webm           a clip: a white flash and a beep every 2 s
  lipsync.py measure [--seconds 20] [--sink NAME]

Play the clip full screen on $DISPLAY, sending with `--own-output` to a
receiver on this machine that plays to --sink. `measure` watches the middle of
the screen and that output, and prints how long after each flash its beep is
heard (negative: before). Without a sound card, make an output first (the
"dummy" one goes away as soon as EchoSync's appears):

  pw-cli create-node adapter '{ factory.name=support.null-audio-sink
    node.name=lipsync media.class=Audio/Sink audio.position=[FL FR]
    object.linger=true }'

Needs GStreamer (ximagesrc, vp8enc, opusenc) and pw-record; X11 only.
"""

import argparse
import array
import math
import os
import statistics
import subprocess
import tempfile
import threading
import time
import wave

RATE, FPS, W, H = 48000, 30, 320, 240
PERIOD, FLASH, LENGTH = 2.0, 0.1, 60


def make(clip):
    with tempfile.TemporaryDirectory() as tmp:
        y4m, wav = os.path.join(tmp, "v.y4m"), os.path.join(tmp, "a.wav")
        chroma = b"\x80" * (W * H // 2)
        with open(y4m, "wb") as f:
            f.write(b"YUV4MPEG2 W%d H%d F%d:1 Ip A1:1 C420\n" % (W, H, FPS))
            for n in range(LENGTH * FPS):
                t = n / FPS
                lit = t >= PERIOD and t % PERIOD < FLASH - 1e-6
                f.write(b"FRAME\n" + (b"\xeb" if lit else b"\x10") * (W * H) + chroma)
        samples = array.array("h", bytes(LENGTH * RATE * 4))
        for start in range(int(PERIOD * RATE), LENGTH * RATE, int(PERIOD * RATE)):
            for i in range(int(0.05 * RATE)):
                v = int(16000 * math.sin(2 * math.pi * 1000 * i / RATE))
                samples[2 * (start + i)] = samples[2 * (start + i) + 1] = v
        with wave.open(wav, "wb") as w:
            w.setnchannels(2), w.setsampwidth(2), w.setframerate(RATE)
            w.writeframes(samples.tobytes())
        subprocess.run(
            ["gst-launch-1.0", "-q", "webmmux", "name=m", "!", "filesink", f"location={clip}",
             "filesrc", f"location={y4m}", "!", "y4mdec", "!", "videoconvert", "!",
             "vp8enc", "deadline=1", "target-bitrate=1000000", "!", "queue", "!", "m.",
             "filesrc", f"location={wav}", "!", "wavparse", "!", "audioconvert", "!",
             "audioresample", "!", "opusenc", "!", "queue", "!", "m."],
            check=True)


def watch(cmd, size, level, threshold, quiet, out):
    """Notes when `level` of a `size`-byte chunk rises above the threshold."""
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE)
    last = 0.0

    def run():
        nonlocal last
        while chunk := p.stdout.read(size):
            now = time.monotonic()
            hit = level(chunk)
            if hit is not None and hit[0] > threshold:
                if now - last > quiet:
                    out.append(now - hit[1])
                last = now

    threading.Thread(target=run, daemon=True).start()
    return p


def screen_level(chunk):
    return sum(chunk[::7]) / len(chunk[::7]), 0.0


def audio_level(chunk):
    s = array.array("h", chunk)
    peak = max(map(abs, s))
    first = next((i for i, v in enumerate(s) if abs(v) > 1000), 0)
    # The chunk just ended: the beep began this long ago.
    return peak, (len(s) - first) / 2 / RATE


def screen_size():
    out = subprocess.run(["xdpyinfo"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        if "dimensions:" in line:
            return tuple(map(int, line.split()[1].split("x")))
    return 1920, 1080


def measure(seconds, sink):
    w, h = screen_size()
    x, y = w // 2 - 16, h // 2 - 16
    flashes, beeps = [], []
    procs = [
        watch(["gst-launch-1.0", "-q", "ximagesrc", "use-damage=false", "show-pointer=false",
               f"startx={x}", f"starty={y}", f"endx={x + 31}", f"endy={y + 31}", "!",
               "video/x-raw,framerate=60/1", "!", "videoconvert", "!",
               "video/x-raw,format=GRAY8", "!", "fdsink", "sync=false"],
              32 * 32, screen_level, 128, 0.5, flashes),
        watch(["pw-record", "--target", sink, "-P", "{ stream.capture.sink=true }",
               "--rate", str(RATE), "--channels", "2", "--format", "s16",
               "--latency", "10ms", "--raw", "-"],
              RATE // 200 * 4, audio_level, 1000, 0.5, beeps),
    ]
    time.sleep(seconds)
    for p in procs:
        p.terminate()
    offsets = []
    for f in flashes:
        near = [b - f for b in beeps if abs(b - f) < PERIOD / 2]
        if near:
            offsets.append(1000 * min(near, key=abs))
    print(f"{len(flashes)} flashes, {len(beeps)} beeps")
    if not offsets:
        raise SystemExit("nothing to compare")
    print("beep after flash, ms:", " ".join(f"{o:+.0f}" for o in offsets))
    print(f"median {statistics.median(offsets):+.0f} ms")


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("make").add_argument("clip")
    m = sub.add_parser("measure")
    m.add_argument("--seconds", type=float, default=20)
    m.add_argument("--sink", default="lipsync")
    a = p.parse_args()
    if a.cmd == "make":
        make(a.clip)
    else:
        measure(a.seconds, a.sink)


if __name__ == "__main__":
    main()
