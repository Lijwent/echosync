#!/usr/bin/env python3
"""Report for a soak run (tools/soak.sh): reads OUT/sender.log, where the
sender prints the receiver's report once a second, and writes OUT/seconds.csv
plus a Markdown summary on stdout.

Counters (concealed, underruns, device underrun) are per session: a
reconnection starts them again, so totals add up the increases.
"""
import csv
import re
import statistics
import sys
from pathlib import Path

LINE = re.compile(
    r"sent=(?P<sent>\d+) rate=(?P<rate>\d+)kbps(?: send-gap=(?P<send_gap>\d+)ms)? rtt=(?P<rtt>[\d.]+)ms"
    r" \| link: cwnd=(?P<cwnd>\d+)KB lost=(?P<lost>\d+) congestion=(?P<congestion>\d+)"
    r" unsent=(?P<unsent>\d+)(?: \| capture: [^|]*)?"
    r" \| receiver: concealed=(?P<concealed>\d+) underrun=(?P<underrun>\d+)"
    r" dev-underrun=(?P<dev_underrun>\d+)ms jitter=(?P<jitter>[\d.]+)ms"
    r" buffer=(?P<level>\d+)/(?P<target>\d+)ms drift=(?P<drift>[-+]\d+)ppm"
    r"(?: gaps=(?P<gap_net>\d+)/(?P<gap_loop>\d+)/(?P<loop>\d+)ms)?"
    r"(?: loss=(?P<loss>[\d.]+)%)?"
)
# Settling time excluded from the "steady state" figures.
SETTLE_S = 60
# Drift correction at its limit is it doing its job while the level gets
# closer to the target: catching up after the buffer moved (a phone's screen
# waking, a burst after a hole) at the fastest inaudible rate, 2 ms per
# second, so 200 ms take 100 s. It is stuck when the level got less than
# STUCK_MS closer in STUCK_S seconds: a clock difference beyond 2000 ppm, or
# a level it never reaches.
STUCK_S = 60
STUCK_MS = 30


def pct(values, p):
    s = sorted(values)
    return s[min(len(s) - 1, int(p / 100 * len(s)))] if s else 0


def stuck_seconds(rows, start, end) -> int:
    """Longest time within rows[start..end] (drift at its limit) in which the
    level did not get closer to the target. Averages over 5 s: the level of
    one second moves by a frame or two."""
    def error(i):
        near = rows[max(start, i - 2):min(end, i + 2) + 1]
        return abs(statistics.mean(r["level"] - r["target"] for r in near))

    worst = run = 0
    for i in range(start, end + 1 - STUCK_S):
        run = run + 1 if error(i) - error(i + STUCK_S) < STUCK_MS else 0
        if run:
            worst = max(worst, run + STUCK_S)
    return worst


def main(out: Path) -> None:
    log = (out / "sender.log").read_text(errors="replace").splitlines()
    rows, events = [], []
    for line in log:
        m = LINE.search(line)
        if m:
            d = m.groupdict()
            rows.append({k: float(v) if v is not None else 0.0 for k, v in d.items()})
        elif line.strip() and not line.startswith(("sent=", " ", "█")):
            events.append((len(rows), line.strip()))
    if not rows:
        print(f"# Soak report\n\nNo receiver reports in {out / 'sender.log'}.")
        return

    # Per-second increases of the per-session counters.
    totals = {"concealed": 0, "underrun": 0, "dev_underrun": 0}
    bad_seconds = []
    prev = None
    for i, r in enumerate(rows):
        r["t"] = i + 1
        for k in totals:
            inc = r[k] - prev[k] if prev and r[k] >= prev[k] else (r[k] if prev else r[k])
            r[f"d_{k}"] = inc
            totals[k] += inc
        if r["d_concealed"] or r["d_underrun"] or r["d_dev_underrun"]:
            bad_seconds.append(r)
        prev = r

    with open(out / "seconds.csv", "w", newline="") as f:
        cols = ["t", "level", "target", "drift", "jitter", "rtt", "rate", "loss", "unsent",
                "d_concealed", "d_underrun", "d_dev_underrun", "send_gap", "gap_net", "gap_loop",
                "loop"]
        w = csv.writer(f)
        w.writerow(cols)
        for r in rows:
            w.writerow([r[c] for c in cols])

    steady = rows[SETTLE_S:] or rows
    has_gaps = any(r["gap_net"] or r["send_gap"] for r in rows)
    drift = [r["drift"] for r in steady]
    level = [r["level"] for r in steady]
    target = [r["target"] for r in steady]
    rtt = [r["rtt"] for r in steady]
    saturated = sum(1 for d in drift if abs(d) >= 2000)
    # Stretches at the limit (steady state), with what started them.
    episodes = []
    for i, r in enumerate(rows[SETTLE_S:], start=SETTLE_S):
        if abs(r["drift"]) < 1999:
            continue
        if episodes and i - episodes[-1]["end"] <= 1:
            episodes[-1]["end"] = i
            continue
        near = rows[max(0, i - 2):i + 1]
        gap = max(x["gap_net"] for x in near)
        jump = r["level"] - rows[max(0, i - 2)]["level"]
        if gap >= 100:
            cause = f"a {gap:.0f} ms hole in the arrivals"
        elif jump >= 20:
            cause = f"the buffer grew by {jump:.0f} ms with no hole (output paused?)"
        elif jump <= -20:
            cause = f"the buffer dropped by {-jump:.0f} ms"
        else:
            cause = "no visible cause"
        episodes.append({"start": i, "end": i, "cause": cause, "sign": r["drift"]})
    for e in episodes:
        e["stuck"] = stuck_seconds(rows, e["start"], e["end"])
    longest = max((e["end"] - e["start"] + 1 for e in episodes), default=0)
    stuck = max((e["stuck"] for e in episodes), default=0)
    last5 = [r["drift"] for r in rows[-300:]]
    reconnects = sum(1 for _, e in events if e.startswith("reconnecting"))
    info = (out / "info.txt").read_text() if (out / "info.txt").exists() else ""

    p = print
    p("# Soak report\n")
    p("```\n" + info.strip() + "\n```\n")
    p(f"- Reports: {len(rows)} s ({len(rows) / 60:.1f} min), reconnections: {reconnects}")
    p(f"- Underruns (buffer ran dry): **{totals['underrun']:.0f}**; "
      f"concealed frames: **{totals['concealed']:.0f}**; "
      f"device underrun: **{totals['dev_underrun']:.0f} ms**")
    p(f"- Seconds with any of those: {len(bad_seconds)}")
    p(f"- Drift after {SETTLE_S} s: median {statistics.median(drift):+.0f} ppm, "
      f"range {min(drift):+.0f}..{max(drift):+.0f}, last {len(last5) / 60:.0f} min "
      f"{min(last5):+.0f}..{max(last5):+.0f}; at the ±2000 ppm limit for {saturated} s")
    p(f"- Buffer level: median {statistics.median(level):.0f} ms, p99 {pct(level, 99):.0f}, "
      f"max {max(level):.0f}; target median {statistics.median(target):.0f} ms, "
      f"max {max(target):.0f}")
    p(f"- RTT: median {statistics.median(rtt):.1f} ms, p99 {pct(rtt, 99):.1f}, max {max(rtt):.1f}")
    verdict = totals["underrun"] == 0 and stuck == 0
    p(f"- Drift at its limit: {len(episodes)} stretch(es), the longest {longest} s; "
      f"stuck (level not getting closer to the target) for {stuck} s")
    p(f"- M2 criterion (no underruns, drift never stuck at its limit): "
      f"**{'PASS' if verdict else 'FAIL'}**\n")
    if episodes:
        p("Drift at its ±2000 ppm limit:\n")
        for e in episodes[:20]:
            p(f"- t={rows[e['start']]['t']:.0f}: {e['end'] - e['start'] + 1} s at "
              f"{e['sign']:+.0f} ppm, after {e['cause']}"
              + (f"; **stuck for {e['stuck']} s**" if e["stuck"] else ""))
        p("")

    p("| Minutes | Underruns | Concealed | Dev. underrun ms | Drift ppm (min..max) "
      "| Level ms (max) | Target ms (max) | RTT p99 ms |")
    p("|---|---|---|---|---|---|---|---|")
    for start in range(0, len(rows), 600):
        b = rows[start:start + 600]
        p(f"| {start // 60}–{(start + len(b)) // 60} "
          f"| {sum(r['d_underrun'] for r in b):.0f} "
          f"| {sum(r['d_concealed'] for r in b):.0f} "
          f"| {sum(r['d_dev_underrun'] for r in b):.0f} "
          f"| {min(r['drift'] for r in b):+.0f}..{max(r['drift'] for r in b):+.0f} "
          f"| {max(r['level'] for r in b):.0f} "
          f"| {max(r['target'] for r in b):.0f} "
          f"| {pct([r['rtt'] for r in b], 99):.1f} |")

    if bad_seconds:
        p("\nWorst seconds (t = seconds since the stream started):\n")
        worst = sorted(bad_seconds, key=lambda r: -(r["d_underrun"] + r["d_concealed"]))[:15]
        for r in sorted(worst, key=lambda r: r["t"]):
            p(f"- t={r['t']:.0f}: underruns +{r['d_underrun']:.0f}, concealed "
              f"+{r['d_concealed']:.0f}, device +{r['d_dev_underrun']:.0f} ms; "
              f"buffer {r['level']:.0f}/{r['target']:.0f} ms, rtt {r['rtt']:.1f} ms, "
              f"unsent {r['unsent']:.0f}"
              + (f"; gaps send {r['send_gap']:.0f} / net {r['gap_net']:.0f} / "
                 f"loop {r['gap_loop']:.0f} / pass {r['loop']:.0f} ms" if has_gaps else ""))
        if has_gaps:
            p("\nWhere the stalls are: the longest gap around each bad second "
              "(the report and the sender's own second can be one apart), "
              "counted by stage (send = sender, net = phone network thread, "
              "loop = phone receive loop, pass = one receive-loop pass):\n")
            stage_counts = {"send": 0, "net": 0, "loop": 0, "pass": 0, "none": 0}
            for r in bad_seconds:
                i = int(r["t"]) - 1
                near = rows[max(0, i - 1):i + 2]
                g = {k: max(x[c] for x in near) for k, c in
                     (("send", "send_gap"), ("net", "gap_net"), ("loop", "gap_loop"),
                      ("pass", "loop"))}
                # The earliest stage over 100 ms is where the audio stopped.
                stage = next((k for k in ("send", "net", "loop", "pass") if g[k] >= 100),
                             "none")
                stage_counts[stage] += 1
            for k, v in stage_counts.items():
                p(f"- {k}: {v}")
            for name, col in (("send", "send_gap"), ("net", "gap_net"),
                              ("loop", "gap_loop"), ("pass", "loop")):
                v = [r[col] for r in steady]
                p(f"- {name} gap all seconds: median {statistics.median(v):.0f} ms, "
                  f"p99 {pct(v, 99):.0f}, max {max(v):.0f}, "
                  f"seconds ≥ 100 ms: {sum(1 for x in v if x >= 100)}")
    if events:
        p("\nSender messages:\n")
        for t, e in events[:40]:
            p(f"- t≈{t}: {e}")

    phone = out / "phone.csv"
    if phone.exists():
        prow = list(csv.DictReader(phone.open()))
        prow = [r for r in prow if r.get("battery_pct")]
        if prow:
            states = sorted({r["wakefulness"] for r in prow})
            b0, b1 = int(prow[0]["battery_pct"]), int(prow[-1]["battery_pct"])
            hours = max(len(prow) - 1, 1) / 60
            p(f"\nPhone: power states seen {', '.join(states)}; battery {b0}% → {b1}% "
              f"({(b0 - b1) / hours:.1f} %/h over {len(prow)} samples)")
    ui = out / "phone-ui.txt"
    if ui.exists() and ui.read_text().strip():
        p("\nApp screen 20 s before the end:\n\n```\n" + ui.read_text().strip() + "\n```")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
