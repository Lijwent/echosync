// EchoSync window: shows the state the Rust side keeps (get_state), and its
// sender/receiver events. No build step: Tauri's global API (withGlobalTauri).
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let state = null;

// ---- texts and theme -----------------------------------------------------

let texts = {};

/** The text of `key`, with each {name} replaced by its value. */
function t(key, values = {}) {
  return (texts[key] ?? key).replace(/\{(\w+)\}/g, (_, name) => values[name] ?? "");
}

const ms = (n) => t("unit.ms", { n });
const kbps = (n) => t("unit.kbps", { n });
const percent = (n) => t("unit.percent", { n });

/** Loads the language in use and fills in the page's fixed texts. */
async function loadTexts() {
  const got = await invoke("get_texts");
  texts = got.texts;
  document.documentElement.lang = got.code;
  for (const el of document.querySelectorAll("[data-t]")) el.textContent = t(el.dataset.t);
  for (const el of document.querySelectorAll("[data-t-label]")) el.setAttribute("aria-label", t(el.dataset.tLabel));
  for (const el of document.querySelectorAll("[data-t-title]")) el.title = t(el.dataset.tTitle);
  for (const el of document.querySelectorAll("[data-t-placeholder]")) el.placeholder = t(el.dataset.tPlaceholder);
  $("language").replaceChildren(
    new Option(t("settings.system"), ""),
    ...got.languages.map((l) => {
      const o = new Option(l.name, l.code);
      o.lang = l.code;
      return o;
    }),
  );
}

const systemDark = matchMedia("(prefers-color-scheme: dark)");

function applyTheme() {
  const chosen = state?.settings.theme;
  document.documentElement.dataset.theme = chosen || (systemDark.matches ? "dark" : "light");
}
systemDark.addEventListener("change", applyTheme);
applyTheme();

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
  const got = await invoke("get_state");
  if (!state || got.settings.language !== state.settings.language) await loadTexts();
  state = got;
  render();
}

/** Sets a status line, unless it says so already: it is read out. */
function say(el, text) {
  if (el.textContent !== text) el.textContent = text;
}

function render() {
  const s = state;
  applyTheme();
  $("device").textContent = `${s.name} · ${s.fingerprint} · v${s.version}`;
  if (s.trustError) error(t("devices.unreadable", { why: s.trustError }));
  $("language").value = s.settings.language;
  $("theme").value = s.settings.theme;

  // Send to: automatic, then paired and discovered receivers.
  const sel = $("target");
  const chosen = s.settings.receiver || "";
  const options = [["", t("send.automatic")]];
  for (const r of s.receivers) {
    const notes = [r.paired ? null : t("send.not_paired"), r.online ? null : t("send.offline")].filter(Boolean);
    options.push([r.name, notes.length ? `${r.name} (${notes.join(", ")})` : r.name]);
  }
  if (chosen && !options.some(([v]) => v.toLowerCase() === chosen.toLowerCase())) {
    options.push([chosen, `${chosen} (${t("send.not_found")})`]);
  }
  if (document.activeElement !== sel) {
    sel.replaceChildren(...options.map(([v, label]) => new Option(label, v)));
    sel.value = options.find(([v]) => v.toLowerCase() === chosen.toLowerCase())?.[0] ?? "";
  }

  for (const r of document.querySelectorAll("[name=mode]")) r.checked = r.value === s.settings.mode;

  const note = s.settings.mode === "auto" && s.sendingMode;
  $("mode-note").textContent = note === "media" ? t("mode.media_now")
    : note === "live" ? t("mode.live_now") : "";
  show($("mode-note"), !!note);
  for (const el of document.querySelectorAll(".only-linux")) show(el, s.linux);
  for (const el of document.querySelectorAll(".only-windows")) show(el, !s.linux);

  const btn = $("send-toggle");
  btn.textContent = s.sending ? t("send.stop") : t("send.start");
  btn.classList.toggle("stop", s.sending);
  const pill = $("send-pill");
  pill.textContent = !s.sending ? t("send.off") : s.sendingTo ? t("send.on") : t("send.connecting");
  pill.className = "pill" + (!s.sending ? "" : s.sendingTo ? " on" : " wait");
  if (!s.sending) show($("send-stats"), false);
  if (s.sending && s.sendingTo) {
    say($("send-status"), t("send.sending_to", { name: s.sendingTo }));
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
  $("firewall-text").textContent = s.firewall === "blocked" ? t("firewall.blocked") : t("firewall.unknown");
  show($("invite-form"), s.receiving);
  if (!s.receiving) {
    showOwnPin(null);
    show($("receive-stats"), false);
    if (!$("receive-status").dataset.sticky) say($("receive-status"), t("receive.off"));
  } else {
    say($("receive-status"), s.playingFrom
      ? t("receive.playing_from", { name: s.playingFrom })
      : t("receive.waiting"));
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

/** Shows a volume slider at `value` percent (null: hidden), unless it is held. */
function volume(id, value) {
  show($(`${id}-field`), value !== null);
  if (value === null || $(id).dataset.held) return;
  $(id).value = value;
  $(`${id}-value`).textContent = percent(value);
}

// ---- audio outputs -------------------------------------------------------

let outputs = [];
let apps = [];

async function loadOutputs() {
  try {
    [outputs, apps] = await Promise.all([invoke("list_outputs"), invoke("list_apps")]);
  } catch (e) {
    log(t("problem.outputs", { why: e }), "error");
  }
  if (state) renderOutputs();
}

/// The outputs after `first`, and a chosen one that is not there now.
function outputOptions(chosen, prefix, first) {
  const options = first;
  for (const o of outputs) options.push(new Option(o.name, prefix + o.id));
  if (chosen && !outputs.some((o) => o.id === chosen)) {
    options.push(new Option(t("from.gone", { name: chosen }), prefix + chosen));
  }
  return options;
}

function renderOutputs() {
  const s = state.settings;
  const play = $("playback-device");
  if (document.activeElement !== play) {
    play.replaceChildren(...outputOptions(s.playback_device, "", [new Option(t("from.default"), "")]));
    play.value = s.playback_device || "";
  }
  // "From": everything, an output (out:ID), or only one app (app:ID). On
  // Linux, everything goes through EchoSync's own output, or is recorded
  // from the default one (shared).
  const from = $("capture-device");
  if (document.activeElement !== from) {
    const group = document.createElement("optgroup");
    group.label = t("from.one_app");
    for (const a of apps) group.append(new Option(a.name, "app:" + a.id));
    if (s.capture_app && !apps.some((a) => a.id === s.capture_app)) {
      group.append(new Option(t("from.app_silent", { name: s.capture_app }), "app:" + s.capture_app));
    }
    if (!group.children.length) {
      const none = new Option(t("from.no_app"), "");
      none.disabled = true;
      group.append(none);
    }
    const first = state.linux
      ? [new Option(t("from.all_silent"), ""), new Option(t("from.all_shared"), "shared")]
      : [new Option(t("from.default"), "")];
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
    li.textContent = t("devices.none");
    list.replaceChildren(li);
    return;
  }
  // The buttons are made anew: the keyboard stays where it was.
  const focused = document.activeElement?.dataset.focus;
  list.replaceChildren(...paired.map((p) => {
    const li = document.createElement("li");
    // Only devices that are receiving advertise themselves.
    const dot = document.createElement("span");
    dot.className = "dot" + (p.online ? " online" : "");
    dot.title = p.online ? t("devices.online") : t("devices.offline");
    dot.setAttribute("role", "img");
    dot.setAttribute("aria-label", dot.title);
    const name = document.createElement("div");
    name.className = "name";
    const b = document.createElement("b");
    b.textContent = p.name;
    const small = document.createElement("span");
    small.className = "muted small";
    small.textContent = p.forgotUs ? t("devices.forgot_us")
      : p.sendingTo ? t("devices.sending")
      : p.playingFrom ? t("devices.playing") : p.short;
    if (p.forgotUs) li.className = "gone";
    name.append(b, small);
    // Also reverses the direction: the other side stops when this connects.
    const send = document.createElement("button");
    send.type = "button";
    send.dataset.focus = `send ${p.fingerprint}`;
    send.textContent = p.forgotUs ? t("devices.pair_again") : t("devices.send");
    const { name: who } = p;
    send.title = p.forgotUs ? t("devices.pair_again_hint", { name: who })
      : p.online || p.sendingTo ? t("devices.send_hint", { name: who })
      : t("devices.send_offline_hint", { name: who });
    send.setAttribute("aria-label", send.title);
    send.disabled = p.sendingTo;
    send.addEventListener("click", () => {
      clearSendProblem();
      error("");
      if (p.forgotUs) invoke("start_pairing");
      else invoke("send_to", { name: p.name });
    });
    const forget = document.createElement("button");
    forget.type = "button";
    forget.dataset.focus = `forget ${p.fingerprint}`;
    forget.textContent = t("devices.forget");
    forget.setAttribute("aria-label", t("devices.forget_hint", { name: p.name }));
    // Two clicks: the second within 4 s confirms.
    forget.addEventListener("click", async () => {
      if (!forget.classList.contains("sure")) {
        forget.classList.add("sure");
        forget.textContent = t("devices.forget_sure");
        forget.removeAttribute("aria-label");
        setTimeout(() => { forget.classList.remove("sure"); forget.textContent = t("devices.forget"); }, 4000);
        return;
      }
      try {
        await invoke("forget", { fingerprint: p.fingerprint });
        log(t("devices.forgot", { name: p.name }));
      } catch (e) {
        error(t("devices.forget_failed", { name: p.name, why: e }));
      }
      refresh();
    });
    li.append(dot, name, send, forget);
    return li;
  }));
  if (focused) list.querySelector(`[data-focus="${focused}"]`)?.focus();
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
      $("pairing-note").textContent = t("pair.changes", { n: e.minutes });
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
      $("confirm-text").textContent = t("pair.confirm", { name: e.receiver, id: e.fingerprint });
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
    if (e.error) error(t("pair.failed", { why: e.error }));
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
      status.textContent = t("send.waiting_pair");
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
        [t("stat.latency"), e.latencyMs !== null ? ms(e.latencyMs) : "…"],
        [t("stat.bitrate"), kbps(e.kbps)],
        [t("stat.round_trip"), ms(e.rttMs)],
        [t("stat.receiver_buffer"), r ? ms(`${r.levelMs} / ${r.targetMs}`) : "…"],
        [t("stat.jitter"), r ? ms(r.jitterMs.toFixed(1)) : null],
        [t("stat.dropouts"), r ? String(r.underruns) : null],
        [t("stat.loss"), e.lossPct !== null ? percent(e.lossPct.toFixed(1)) : null],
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
        [t("stat.bitrate"), kbps(e.kbps)],
        [t("stat.buffer"), ms(`${e.levelMs} / ${e.targetMs}`)],
        [t("stat.jitter"), ms(e.jitterMs)],
        [t("stat.dropouts"), String(e.underruns)],
        [t("stat.drift"), t("unit.ppm", { n: e.driftPpm })],
        [t("stat.mode"), e.mode],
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

for (const r of document.querySelectorAll("[name=mode]")) {
  r.addEventListener("change", () => invoke("set_mode", { mode: r.value }));
}

$("pin-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const pin = $("pin").value.replace(/\D/g, "");
  if (pin.length !== 6) {
    $("pin-message").textContent = t("pair.six_digits");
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
  log(t("pair.declined"));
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
    $(`${id}-value`).textContent = percent(el.value);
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
    log(t("firewall.allowed"));
  } catch (e) {
    error(t("firewall.failed", { why: e }));
  }
  ev.target.disabled = false;
});

$("language").addEventListener("change", (ev) => invoke("set_language", { language: ev.target.value }));
$("theme").addEventListener("change", (ev) => invoke("set_theme", { theme: ev.target.value }));

invoke("get_autostart").then((on) => { $("autostart").checked = on; }, () => {});
$("autostart").addEventListener("change", async (ev) => {
  try {
    await invoke("set_autostart", { on: ev.target.checked });
  } catch (e) {
    error(t("settings.failed", { why: e }));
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
    log(t("pair.accepting", { name }));
    $("invite").value = "";
  } catch (e) {
    error(t("pair.bad_link", { why: e }));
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
