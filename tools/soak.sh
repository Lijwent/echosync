#!/usr/bin/env bash
# Streaming soak test (M2 exit criterion: "1-hour Wi-Fi session with no
# underruns and drift corrected"). Runs `echosync send` from a WAV file to a
# receiver for N minutes, keeping the receiver's once-a-second report from
# the sender's log, then writes a report (tools/soak_report.py).
#
# The sender must already be paired with the receiver: the script never
# pairs. Use the same ECHOSYNC_CONFIG_DIR as when pairing.
#
# With --adb SERIAL (a phone running the EchoSync app), it also starts the
# app's receiver, turns the screen off for the whole run, logs the phone's
# power state and battery every minute, and reads the app's stats at the end.
#
#   tools/soak.sh --receiver "moto e22" --wav music.wav --adb 192.168.1.172:5555
#   tools/soak.sh --receiver 192.168.1.20 --mp3 song.mp3 --minutes 10
set -euo pipefail

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'
    cat <<'EOF'
Options:
  --receiver NAME|ADDR  receiver to stream to (required)
  --wav FILE            48 kHz WAV source, at least --minutes long
  --mp3 FILE            or an MP3, converted with ffmpeg first
  --minutes N           duration (default 60)
  --codec opus|pcm|raw  (default opus)
  --out DIR             results (default target/soak/YYYYmmdd-HHMMSS)
  --adb SERIAL          phone running the app (see above)
  --screen off|on       phone screen during the run (default off, the real use;
                        on is the control run: kept on while charging)
  --bin PATH            echosync binary (default target/release/echosync)
EOF
    exit "${1:-0}"
}

root=$(cd "$(dirname "$0")/.." && pwd)
receiver="" wav="" mp3="" minutes=60 codec=opus out="" serial="" bin="$root/target/release/echosync" screen=off
while [ $# -gt 0 ]; do
    case "$1" in
        --receiver) receiver=$2; shift 2 ;;
        --wav) wav=$2; shift 2 ;;
        --mp3) mp3=$2; shift 2 ;;
        --minutes) minutes=$2; shift 2 ;;
        --codec) codec=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --adb) serial=$2; shift 2 ;;
        --screen) screen=$2; shift 2 ;;
        --bin) bin=$2; shift 2 ;;
        -h|--help) usage ;;
        *) echo "unknown option $1" >&2; usage 2 ;;
    esac
done
[ -n "$receiver" ] || { echo "--receiver is required" >&2; usage 2; }
[ -x "$bin" ] || { echo "$bin not found: cargo build --release -p echosync-cli" >&2; exit 1; }
out=${out:-$root/target/soak/$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out"
seconds=$((minutes * 60))

if [ -z "$wav" ]; then
    [ -n "$mp3" ] || { echo "give --wav or --mp3" >&2; exit 2; }
    command -v ffmpeg >/dev/null || { echo "--mp3 needs ffmpeg (or convert it yourself)" >&2; exit 1; }
    wav="$out/source.wav"
    ffmpeg -loglevel error -i "$mp3" -t $((seconds + 30)) -ar 48000 -ac 2 -c:a pcm_s16le "$wav"
fi

adb_() { adb -s "$serial" "$@"; }
log() { echo "$(date +%T) $*" | tee -a "$out/run.log"; }

{
    echo "receiver: $receiver"
    echo "source: $wav"
    echo "minutes: $minutes"
    echo "codec: $codec"
    echo "started: $(date -Is)"
    echo "commit: $(git -C "$root" rev-parse --short HEAD 2>/dev/null || echo unknown)"
    [ -n "$serial" ] && echo "screen: $screen"
    [ -n "$serial" ] && echo "phone: $serial ($(adb_ shell getprop ro.product.model | tr -d '\r'))"
} > "$out/info.txt"

phone_pid=""
if [ -n "$serial" ]; then
    log "starting the app's receiver, screen $screen"
    adb_ shell input keyevent KEYCODE_WAKEUP
    adb_ shell wm dismiss-keyguard || true
    adb_ shell am start -n dev.echosync.android/.MainActivity --ez start true >/dev/null
    sleep 4
    if [ "$screen" = on ]; then
        adb_ shell svc power stayon true
        trap 'adb_ shell svc power stayon false' EXIT
    else
        adb_ shell input keyevent KEYCODE_SLEEP
    fi
    # Every minute: power state and battery, without waking the phone.
    (
        echo "time,wakefulness,battery_pct,temperature_dC"
        while true; do
            power=$(adb_ shell dumpsys power 2>/dev/null | sed -n 's/.*mWakefulness=\([A-Za-z]*\).*/\1/p' | head -1)
            batt=$(adb_ shell dumpsys battery 2>/dev/null | tr -d '\r')
            level=$(echo "$batt" | sed -n 's/^ *level: //p' | head -1)
            temp=$(echo "$batt" | sed -n 's/^ *temperature: //p' | head -1)
            echo "$(date +%T),$power,$level,$temp"
            sleep 60
        done
    ) > "$out/phone.csv" 2>/dev/null &
    phone_pid=$!
    sleep 5
fi

# The app shows its stats only while a sender is connected: read them
# 20 s before the end (the screen is on for those last seconds only).
ui_pid=""
if [ -n "$serial" ]; then
    (
        sleep $((seconds > 60 ? seconds - 20 : seconds / 2))
        adb_ shell input keyevent KEYCODE_WAKEUP
        adb_ shell wm dismiss-keyguard || true
        adb_ shell am start -n dev.echosync.android/.MainActivity >/dev/null
        sleep 3
        adb_ shell uiautomator dump /sdcard/echosync-ui.xml >/dev/null 2>&1
        adb_ shell cat /sdcard/echosync-ui.xml | grep -o 'text="[^"]*"' \
            | sed 's/^text="//; s/"$//' > "$out/phone-ui.txt"
        adb_ exec-out screencap -p > "$out/phone-screen.png"
    ) 2>/dev/null &
    ui_pid=$!
fi

log "streaming $minutes min to $receiver"
status=0
"$bin" send "$receiver" --source "file:$wav" --codec "$codec" --seconds "$seconds" \
    < /dev/null > "$out/sender.log" 2>&1 || status=$?
log "sender exited with status $status"

if [ -n "$phone_pid" ]; then
    kill "$phone_pid" 2>/dev/null || true
    wait "$ui_pid" 2>/dev/null || true
fi

python3 "$root/tools/soak_report.py" "$out" | tee "$out/report.md"
log "done: $out"
exit "$status"
