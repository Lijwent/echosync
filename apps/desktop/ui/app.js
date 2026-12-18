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

  const btn = $("send-toggle");
  btn.textContent = s.sending ? "Stop sending" : "Start sending";
  btn.classList.toggle("stop", s.sending);
  const pill = $("send-pill");
  pill.textContent = !s.sending ? "Off" : s.sendingTo ? "Sending" : "Connecting";
  pill.className = "pill" + (!s.sending ? "" : s.sendingTo ? " on" : " wait");
  if (!s.sending) {
    show($("send-stats"), false);
    show($("send-pairing"), false);
    show($("confirm"), false);
  }
  if (s.sending && s.sendingTo) {
    $("send-status").textContent = `Sending to ${s.sendingTo}.`;
  } else if (!s.sending && !$("send-status").dataset.sticky) {
    $("send-status").textContent = "";
  }

  $("receive-toggle").checked = s.receiving;
  $("receive-on-start").checked = s.settings.receive_on_start;
  show($("receive-actions"), s.receiving);
  if (!s.receiving) {
    show($("receive-pairing"), false);
    show($("receive-stats"), false);
    if (!$("receive-status").dataset.sticky) $("receive-status").textContent = "Off";
  } else {
    $("receive-status").textContent = s.playingFrom
      ? `Playing from ${s.playingFrom}.`
      : "Waiting for a sender.";
  }

  renderDevices(s.paired);
  renderOutputs();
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

/// "Default output", the outputs, and a chosen one that is not there now.
function outputOptions(chosen, prefix) {
  const options = [new Option("Default output", "")];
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
    play.replaceChildren(...outputOptions(s.playback_device, ""));
    play.value = s.playback_device || "";
  }
  // "From": an output (out:ID), or only one app (app:ID).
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
    from.replaceChildren(...outputOptions(s.capture_device, "out:"), group);
    from.value = s.capture_app ? "app:" + s.capture_app
      : s.capture_device ? "out:" + s.capture_device : "";
  }
}

function renderDevices(paired) {
  const list = $("devices");
  if (!paired.length) {
    const li = document.createElement("li");
    li.className = "muted";
    li.textContent = "None yet. Start sending to pair a receiver (the phone app scans this PC's code).";
    list.replaceChildren(li);
    return;
  }
  list.replaceChildren(...paired.map((p) => {
    const li = document.createElement("li");
    // Only receivers advertise themselves: a sender has no dot.
    const dot = document.createElement("span");
    dot.className = "dot" + (p.online ? " online" : "");
    dot.title = p.online ? "On the network" : "Not seen on the network";
    if (p.role !== "receiver") dot.style.visibility = "hidden";
    const name = document.createElement("div");
    name.className = "name";
    const b = document.createElement("b");
    b.textContent = p.name;
    const small = document.createElement("span");
    small.className = "muted small";
    small.textContent = `${p.role} · ${p.short}`;
    name.append(b, small);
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
    li.append(dot, name, forget);
    return li;
  }));
}

// ---- sender events -------------------------------------------------------

function onSender(e) {
  if (e.text) log(e.text);
  const status = $("send-status");
  switch (e.kind) {
    case "connecting":
    case "lost":
      status.textContent = e.text;
      break;
    case "code":
      $("send-pairing-text").textContent = e.text;
      $("send-qr").innerHTML = e.qr;
      $("send-qr").title = e.link;
      $("send-qr-note").textContent = `The code changes every ${e.minutes} minutes.`;
      show($("pin-message"), false);
      show($("send-pairing"), true);
      break;
    case "not-paired":
    case "pin-prompt":
      show($("send-pairing"), true);
      $("pin").focus();
      break;
    case "pin-rejected":
      $("pin-message").textContent = e.text;
      show($("pin-message"), true);
      $("pin").select();
      break;
    case "confirm":
      $("confirm-text").textContent =
        `${e.receiver} (${e.fingerprint}) scanned this PC's code. Pair with it?`;
      show($("confirm"), true);
      break;
    case "connected":
      show($("send-pairing"), false);
      show($("confirm"), false);
      status.textContent = e.text;
      error("");
      break;
    case "stats": {
      const r = e.receiver;
      stats($("send-stats"), [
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
      show($("send-pairing"), false);
      show($("confirm"), false);
      show($("send-stats"), false);
      if (e.error) {
        status.textContent = e.error;
        status.dataset.sticky = "1";
        error(e.error);
      } else {
        status.textContent = "";
        delete status.dataset.sticky;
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
      $("receive-pin").textContent = `${e.pin.slice(0, 3)} ${e.pin.slice(3)}`;
      $("receive-qr").innerHTML = e.qr || "";
      $("receive-link").textContent = e.link ? `echosync send '${e.link}'` : "";
      show($("receive-pairing"), true);
      break;
    case "paired":
      show($("receive-pairing"), false);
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
      show($("receive-pairing"), false);
      show($("receive-stats"), false);
      const st = $("receive-status");
      if (e.error) {
        st.textContent = e.error;
        st.dataset.sticky = "1";
        error(e.error);
      } else {
        delete st.dataset.sticky;
      }
      refresh();
      break;
    }
  }
}

// ---- controls ------------------------------------------------------------

$("send-toggle").addEventListener("click", () => {
  delete $("send-status").dataset.sticky;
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

$("open-pairing").addEventListener("click", () => invoke("open_pairing"));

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
listen("error", (ev) => error(ev.payload));
refresh();

$("capture-device").addEventListener("change", (ev) => {
  const v = ev.target.value;
  invoke("set_capture", {
    device: v.startsWith("out:") ? v.slice(4) : null,
    onlyApp: v.startsWith("app:") ? v.slice(4) : null,
  });
});
$("playback-device").addEventListener("change", (ev) => {
  invoke("set_playback_device", { id: ev.target.value || null });
});
// Outputs come and go (headsets, docks): list them again each time the window
// comes to the front. Not when a list opens: new options would close it.
window.addEventListener("focus", loadOutputs);
loadOutputs();
