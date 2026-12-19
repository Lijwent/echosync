// EchoSync window: shows the state the Rust side keeps (get_state), and its
// sender/receiver events. No build step: Tauri's global API (withGlobalTauri).
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let state = null;

function show(el, on) { el.hidden = !on; }

function log(text, cls) {
  const li = document.createElement("li");
  li.textContent = `${new Date().toLocaleTimeString()}  ${text}`;
  if (cls) li.className = cls;
  const list = $("log");
  list.append(li);
  while (list.children.length > 200) list.firstChild.remove();
  list.scrollTop = list.scrollHeight;
}

function error(text) {
  $("error").textContent = text;
  show($("error"), !!text);
  if (text) log(text, "error");
}

function stats(el, items) {
  el.replaceChildren(...items.filter(([, v]) => v !== null && v !== undefined).map(([k, v]) => {
    const d = document.createElement("div");
    const dt = document.createElement("dt");
    const dd = document.createElement("dd");
    dt.textContent = k;
    dd.textContent = v;
    d.append(dt, dd);
    return d;
  }));
  show(el, true);
}

// ---- state ---------------------------------------------------------------

async function refresh() {
  state = await invoke("get_state");
  render();
}

function render() {
  const s = state;
  $("device").textContent = `${s.name} · ${s.fingerprint}`;
  if (s.trustError) error(`Paired devices could not be read: ${s.trustError}`);

  // Send to: automatic, then paired and discovered receivers.
  const sel = $("target");
  const chosen = s.settings.receiver || "";
  const options = [["", "Automatic (a paired receiver nearby)"]];
  for (const r of s.receivers) {
    const notes = [r.paired ? null : "not paired", r.online ? null : "offline"].filter(Boolean);
    options.push([r.name, notes.length ? `${r.name} (${notes.join(", ")})` : r.name]);
  }
  if (chosen && !options.some(([v]) => v.toLowerCase() === chosen.toLowerCase())) {
    options.push([chosen, `${chosen} (not found)`]);
  }
  if (document.activeElement !== sel) {
    sel.replaceChildren(...options.map(([v, label]) => new Option(label, v)));
    sel.value = options.find(([v]) => v.toLowerCase() === chosen.toLowerCase())?.[0] ?? "";
  }

  for (const b of document.querySelectorAll("[data-mode]")) {
    b.setAttribute("role", "radio");
    b.setAttribute("aria-checked", String(b.dataset.mode === s.settings.mode));
  }

  const note = s.settings.mode === "auto" && s.sendingMode;
  $("mode-note").textContent = note === "media" ? "Media now: buffering more, no dropouts."
    : note === "live" ? "Live now: lowest latency." : "";
  show($("mode-note"), !!note);
  for (const el of document.querySelectorAll(".only-linux")) show(el, s.linux);
  for (const el of document.querySelectorAll(".only-windows")) show(el, !s.linux);

  const btn = $("send-toggle");
  btn.textContent = s.sending ? "Stop sending" : "Start sending";
  btn.classList.toggle("stop", s.sending);
  const pill = $("send-pill");
  pill.textContent = !s.sending ? "Off" : s.sendingTo ? "Sending" : "Connecting";
  pill.className = "pill" + (!s.sending ? "" : s.sendingTo ? " on" : " wait");
  if (!s.sending) show($("send-stats"), false);
  if (s.sending && s.sendingTo) {
    $("send-status").textContent = `Sending to ${s.sendingTo}.`;
  } else if (!s.sending && !$("send-status").dataset.sticky) {
    $("send-status").textContent = "";
  }

  $("receive-toggle").checked = s.receiving;
  $("receive-on-start").checked = s.settings.receive_on_start;
  if (document.activeElement !== $("port")) {
    $("port").value = s.settings.port;
    $("port-save").disabled = true;
  }
  show($("firewall"), s.receiving && !!s.firewall);
  $("firewall-text").textContent = s.firewall === "blocked"
    ? "The Windows firewall blocks EchoSync: other devices cannot send to this PC."
    : "The Windows firewall does not know EchoSync yet: other devices cannot send to this PC.";
  show($("invite-form"), s.receiving);
  if (!s.receiving) {
    showOwnPin(null);
    show($("receive-stats"), false);
    if (!$("receive-status").dataset.sticky) $("receive-status").textContent = "Off";
  } else {
    $("receive-status").textContent = s.playingFrom
      ? `Playing from ${s.playingFrom}.`
      : "Waiting for a sender.";
  }

  volume("volume", s.receiving ? s.settings.volume : null);
  volume("receiver-volume", s.sendingTo ? s.receiverVolume : null);
  show($("player"), !!s.player);
  if (s.player) {
    const p = s.player;
    $("player-title").textContent = p.title || p.app;
    $("player-artist").textContent = p.title ? p.artist || p.app : "";
    show($("player-play"), !p.playing);
    show($("player-pause"), p.playing);
    const can = { previous: p.canPrevious, next: p.canNext, play: p.canPlayPause, pause: p.canPlayPause };
    for (const b of document.querySelectorAll("[data-key]")) b.disabled = !can[b.dataset.key];
  }

  renderDevices(s.paired);
  renderOutputs();
}

/** Shows a volume slider at `percent` (null: hidden), unless it is held. */
function volume(id, percent) {
  show($(`${id}-field`), percent !== null);
  if (percent === null || $(id).dataset.held) return;
  $(id).value = percent;
  $(`${id}-value`).textContent = `${percent} %`;
}

// ---- audio outputs -------------------------------------------------------

let outputs = [];
let apps = [];

async function loadOutputs() {
  try {
    [outputs, apps] = await Promise.all([invoke("list_outputs"), invoke("list_apps")]);
  } catch (e) {
    log(`Could not list the audio outputs: ${e}`, "error");
  }
  if (state) renderOutputs();
}

/// The outputs after `first`, and a chosen one that is not there now.
function outputOptions(chosen, prefix, first) {
  const options = first;
  for (const o of outputs) options.push(new Option(o.name, prefix + o.id));
  if (chosen && !outputs.some((o) => o.id === chosen)) {
    options.push(new Option(`${chosen} (not connected)`, prefix + chosen));
  }
  return options;
}

function renderOutputs() {
  const s = state.settings;
  const play = $("playback-device");
  if (document.activeElement !== play) {
    play.replaceChildren(...outputOptions(s.playback_device, "", [new Option("Default output", "")]));
    play.value = s.playback_device || "";
  }
  // "From": everything, an output (out:ID), or only one app (app:ID). On
  // Linux, everything goes through EchoSync's own output, or is recorded
  // from the default one (shared).
  const from = $("capture-device");
  if (document.activeElement !== from) {
    const group = document.createElement("optgroup");
    group.label = "Only one app";
    for (const a of apps) group.append(new Option(a.name, "app:" + a.id));
    if (s.capture_app && !apps.some((a) => a.id === s.capture_app)) {
      group.append(new Option(`${s.capture_app} (not playing now)`, "app:" + s.capture_app));
    }
    if (!group.children.length) {
      const none = new Option("No app is playing audio", "");
      none.disabled = true;
      group.append(none);
    }
    const first = state.linux
      ? [new Option("Everything on this PC (silent here)", ""),
         new Option("Everything on this PC (heard here too)", "shared")]
      : [new Option("Default output", "")];
    from.replaceChildren(...outputOptions(s.capture_device, "out:", first), group);
    from.value = s.capture_app ? "app:" + s.capture_app
      : s.capture_device ? "out:" + s.capture_device
      : state.linux && s.capture_shared ? "shared" : "";
  }
}

function renderDevices(paired) {
  const list = $("devices");
  if (!paired.length) {
    const li = document.createElement("li");
    li.className = "muted";
    li.textContent = "None yet. \"Pair a device\" shows a code for the phone app to scan. "
      + "Paired once, sound can go either way.";
    list.replaceChildren(li);
    return;
  }
  list.replaceChildren(...paired.map((p) => {
    const li = document.createElement("li");
    // Only devices that are receiving advertise themselves.
    const dot = document.createElement("span");
    dot.className = "dot" + (p.online ? " online" : "");
    dot.title = p.online ? "Receiving: can be sent to" : "Not receiving now";
    const name = document.createElement("div");
    name.className = "name";
    const b = document.createElement("b");
    b.textContent = p.name;
    const small = document.createElement("span");
    small.className = "muted small";
    small.textContent = p.forgotUs ? "Not paired any more: it removed this PC"
      : p.sendingTo ? "Sending to it"
      : p.playingFrom ? "Playing from it" : p.short;
    if (p.forgotUs) li.className = "gone";
    name.append(b, small);
    // Also reverses the direction: the other side stops when this connects.
    const send = document.createElement("button");
    send.type = "button";
    send.textContent = p.forgotUs ? "Pair again" : "Send";
    send.title = p.forgotUs ? `Show a code for ${p.name} to scan`
      : p.online || p.sendingTo ? `Send this PC's audio to ${p.name}`
      : `${p.name} is not receiving now: start receiving there first`;
    send.disabled = p.sendingTo;
    send.addEventListener("click", () => {
      clearSendProblem();
      error("");
      if (p.forgotUs) invoke("start_pairing");
      else invoke("send_to", { name: p.name });
    });
    const forget = document.createElement("button");
    forget.type = "button";
    forget.textContent = "Forget";
    // Two clicks: the second within 4 s confirms.
    forget.addEventListener("click", async () => {
      if (!forget.classList.contains("sure")) {
        forget.classList.add("sure");
        forget.textContent = "Forget?";
        setTimeout(() => { forget.classList.remove("sure"); forget.textContent = "Forget"; }, 4000);
        return;
      }
      try {
        await invoke("forget", { fingerprint: p.fingerprint });
        log(`Forgot ${p.name}.`);
      } catch (e) {
        error(`Could not forget ${p.name}: ${e}`);
      }
      refresh();
    });
    li.append(dot, name, send, forget);
    return li;
  }));
}

// ---- pairing panel -------------------------------------------------------

function showOwnPin(pin) {
  $("receive-pin").textContent = pin ? `${pin.slice(0, 3)} ${pin.slice(3)}` : "";
  show($("own-pin"), !!pin);
  show($("no-own-pin"), !pin);
}

function closePairing() {
  show($("pairing"), false);
  show($("confirm"), false);
  show($("pin-message"), false);
  $("pin").value = "";
  $("other-computer").open = false;
  showOwnPin(null);
}

/** Why a sender needs pairing, for the instructions that follow. */
let notPaired = "";

/** Events of "Pair a device", and of a sender that needs pairing. */
function onPairing(e) {
  const panel = $("pairing");
  switch (e.kind) {
    case "code": {
      // A renewed code keeps the instructions of the first.
      if (!e.renewed) {
        $("pairing-text").textContent = e.receiver ? `${notPaired} ${e.text}` : e.text;
      }
      $("pairing-qr").innerHTML = e.qr;
      $("pairing-qr").title = e.link;
      $("pairing-note").textContent = `The code changes every ${e.minutes} minutes.`;
      const opening = panel.hidden;
      show(panel, true);
      if (opening) panel.scrollIntoView({ block: "start" });
      break;
    }
    case "pin-rejected":
      $("pin-message").textContent = e.text;
      show($("pin-message"), true);
      $("other-computer").open = true;
      $("pin").select();
      break;
    case "confirm":
      $("confirm-text").textContent =
        `${e.receiver} (${e.fingerprint}) scanned this PC's code. Pair with it?`;
      show($("confirm"), true);
      $("confirm-yes").focus();
      panel.scrollIntoView({ block: "start" });
      break;
  }
}

function onPairingRun(e) {
  if (e.text) log(e.text);
  onPairing(e);
  if (e.kind === "paired" || e.kind === "stopped") {
    closePairing();
    if (e.error) error(`Pairing failed: ${e.error}`);
    refresh();
  }
}

// ---- sender events -------------------------------------------------------

/** Why sending ended: once, under the button that starts it. */
function sendProblem(text, help) {
  $("send-status").textContent = text;
  $("send-status").dataset.sticky = "1";
  show($("send-help"), help);
  log(text, "error");
}

function clearSendProblem() {
  delete $("send-status").dataset.sticky;
  show($("send-help"), false);
}

function onSender(e) {
  if (e.text) log(e.text);
  onPairing(e);
  const status = $("send-status");
  switch (e.kind) {
    case "not-paired":
      notPaired = e.text;
      break;
    case "lost":
      show($("send-stats"), false);
      status.textContent = e.text;
      break;
    case "connecting":
      status.textContent = e.text;
      break;
    case "code":
      status.textContent = "Waiting for a device to pair.";
      break;
    case "connected":
      // A separate "Pair a device" may be open meanwhile: leave it.
      if (!state.pairing) closePairing();
      status.textContent = e.text;
      error("");
      break;
    case "stats": {
      const r = e.receiver;
      stats($("send-stats"), [
        ["Latency", e.latencyMs !== null ? `${e.latencyMs} ms` : "…"],
        ["Bitrate", `${e.kbps} kbps`],
        ["Round trip", `${e.rttMs} ms`],
        ["Receiver buffer", r ? `${r.levelMs} / ${r.targetMs} ms` : "…"],
        ["Jitter", r ? `${r.jitterMs.toFixed(1)} ms` : null],
        ["Dropouts", r ? String(r.underruns) : null],
        ["Loss", e.lossPct !== null ? `${e.lossPct.toFixed(1)} %` : null],
      ]);
      break;
    }
    case "stopped":
      if (!state.pairing) closePairing();
      show($("send-stats"), false);
      if (e.error) {
        sendProblem(e.error, e.help);
      } else {
        status.textContent = "";
        clearSendProblem();
      }
      refresh();
      break;
  }
}

// ---- receiver events -----------------------------------------------------

function onReceiver(e) {
  if (e.text && e.kind !== "ignore") log(e.text);
  switch (e.kind) {
    case "pairing":
      showOwnPin(e.pin);
      break;
    case "paired":
      refresh();
      break;
    case "status":
      stats($("receive-stats"), [
        ["Bitrate", `${e.kbps} kbps`],
        ["Buffer", `${e.levelMs} / ${e.targetMs} ms`],
        ["Jitter", `${e.jitterMs} ms`],
        ["Dropouts", String(e.underruns)],
        ["Drift", `${e.driftPpm} ppm`],
        ["Mode", e.mode],
      ]);
      break;
    case "disconnected":
      show($("receive-stats"), false);
      break;
    case "stopped": {
      showOwnPin(null);
      show($("receive-stats"), false);
      const st = $("receive-status");
      if (e.error) {
        st.textContent = e.error;
        st.dataset.sticky = "1";
        log(e.error, "error");
      } else {
        delete st.dataset.sticky;
      }
      refresh();
      break;
    }
  }
}

// ---- controls ------------------------------------------------------------

$("send-help").addEventListener("click", () => {
  $("help").open = true;
  $("help").scrollIntoView({ block: "start", behavior: "smooth" });
});

$("send-toggle").addEventListener("click", () => {
  clearSendProblem();
  error("");
  invoke(state.sending ? "stop_sending" : "start_sending");
});

$("target").addEventListener("change", (ev) => {
  invoke("set_receiver", { name: ev.target.value || null });
});

for (const b of document.querySelectorAll("[data-mode]")) {
  b.addEventListener("click", () => invoke("set_mode", { mode: b.dataset.mode }));
}

$("pin-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const pin = $("pin").value.replace(/\D/g, "");
  if (pin.length !== 6) {
    $("pin-message").textContent = "A PIN has 6 digits.";
    show($("pin-message"), true);
    return;
  }
  show($("pin-message"), false);
  invoke("enter_pin", { pin });
  $("pin").value = "";
});

$("confirm-yes").addEventListener("click", () => {
  show($("confirm"), false);
  invoke("confirm_pairing", { yes: true });
});
$("confirm-no").addEventListener("click", () => {
  show($("confirm"), false);
  log("Not paired; still waiting for a scan.");
  invoke("confirm_pairing", { yes: false });
});

$("receive-toggle").addEventListener("change", (ev) => {
  delete $("receive-status").dataset.sticky;
  error("");
  invoke(ev.target.checked ? "start_receiving" : "stop_receiving");
});

$("receive-on-start").addEventListener("change", (ev) => {
  invoke("set_receive_on_start", { on: ev.target.checked });
});

for (const [id, command] of [["volume", "set_volume"], ["receiver-volume", "set_receiver_volume"]]) {
  const el = $(id);
  el.addEventListener("input", () => {
    el.dataset.held = "1";
    $(`${id}-value`).textContent = `${el.value} %`;
    invoke(command, { percent: el.valueAsNumber, save: false });
  });
  // Let go: follow the state again (the other device may have rounded it).
  el.addEventListener("change", () => {
    delete el.dataset.held;
    invoke(command, { percent: el.valueAsNumber, save: true });
    setTimeout(refresh, 300);
  });
}

for (const b of document.querySelectorAll("[data-key]")) {
  b.addEventListener("click", () => invoke("media_key", { key: b.dataset.key }));
}

$("firewall-allow").addEventListener("click", async (ev) => {
  ev.target.disabled = true;
  try {
    await invoke("allow_firewall");
    log("The firewall lets EchoSync receive now.");
  } catch (e) {
    error(`The firewall was not changed: ${e}`);
  }
  ev.target.disabled = false;
});

invoke("get_autostart").then((on) => { $("autostart").checked = on; }, () => {});
$("autostart").addEventListener("change", async (ev) => {
  try {
    await invoke("set_autostart", { on: ev.target.checked });
  } catch (e) {
    error(`Could not change that: ${e}`);
    ev.target.checked = !ev.target.checked;
  }
});

$("port").addEventListener("input", () => {
  const port = $("port").valueAsNumber;
  $("port-save").disabled = !port || port === state.settings.port;
  show($("port-message"), false);
});
$("port-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  delete $("receive-status").dataset.sticky;
  $("port").blur();
  try {
    await invoke("set_port", { port: $("port").valueAsNumber });
    $("port-save").disabled = true;
  } catch (e) {
    $("port-message").textContent = e;
    show($("port-message"), true);
  }
});

$("start-pairing").addEventListener("click", () => {
  error("");
  invoke("start_pairing");
});
$("pairing-close").addEventListener("click", () => invoke("stop_pairing"));

$("invite-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const link = $("invite").value.trim();
  if (!link) return;
  try {
    const name = await invoke("accept_invite", { link });
    log(`Accepting a pairing from ${name}.`);
    $("invite").value = "";
  } catch (e) {
    error(`That code was not accepted: ${e}`);
  }
});

listen("state", refresh);
listen("sender", (ev) => onSender(ev.payload));
listen("receiver", (ev) => onReceiver(ev.payload));
listen("pairing", (ev) => onPairingRun(ev.payload));
listen("error", (ev) => error(ev.payload));
refresh();

$("capture-device").addEventListener("change", (ev) => {
  const v = ev.target.value;
  invoke("set_capture", {
    device: v.startsWith("out:") ? v.slice(4) : null,
    onlyApp: v.startsWith("app:") ? v.slice(4) : null,
    shared: v === "shared",
  });
});
$("playback-device").addEventListener("change", (ev) => {
  invoke("set_playback_device", { id: ev.target.value || null });
});
// Outputs come and go (headsets, docks): list them again each time the window
// comes to the front. Not when a list opens: new options would close it.
window.addEventListener("focus", loadOutputs);
loadOutputs();
