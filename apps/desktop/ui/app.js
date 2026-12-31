// Surge desktop UI. Talks to the Rust engine through Tauri IPC; falls back to
// a demo backend when opened in a plain browser (for design previews).

const $ = (s) => document.querySelector(s);
const T = window.__TAURI__;
const api = T ? tauriBackend() : demoBackend();

const state = {
  peers: new Map(),       // id -> peer
  selected: null,         // target string (id or ip:port)
  items: new Map(),       // transfer id -> activity element
  offers: [],             // queued incoming offers
  viewer: null,           // active screen session
};

// ---------------------------------------------------------------- helpers --
const fmtBytes = (b) => {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (b >= 1000 && i < u.length - 1) { b /= 1000; i++; }
  return `${i ? b.toFixed(b < 10 ? 2 : 1) : b} ${u[i]}`;
};
const fmtRate = (bps) => `${fmtBytes(bps)}/s`;
const fmtEta = (s) => !isFinite(s) || s <= 0 ? "" : s < 60 ? `${Math.ceil(s)} s left` : `${Math.floor(s / 60)} min ${Math.ceil(s % 60)} s left`;
const initials = (name) => name.trim().split(/\s+/).slice(0, 2).map((w) => w[0]).join("").toUpperCase() || "?";
const platformLabel = (p) => ({ linux: "Linux", windows: "Windows", macos: "macOS", android: "Android", ios: "iOS", tvos: "Apple TV" })[p] || p;

// ---------------------------------------------------------------- devices --
function renderPeers() {
  const list = $("#device-list");
  const peers = [...state.peers.values()].sort((a, b) => (b.trusted - a.trusted) || a.name.localeCompare(b.name));
  $("#devices-empty").hidden = peers.length > 0;
  $("#devices-count").textContent = peers.length ? `${peers.length}` : "";
  list.replaceChildren(...peers.map((p) => {
    const li = $("#device-tpl").content.firstElementChild.cloneNode(true);
    li.dataset.id = p.id;
    li.classList.toggle("trusted", p.trusted);
    li.setAttribute("aria-selected", String(state.selected === p.id));
    li.querySelector(".avatar").textContent = initials(p.name);
    li.querySelector(".device-name").textContent = p.name;
    li.querySelector(".device-meta").textContent = `${platformLabel(p.platform)} · ${p.addrs[0] ?? ""}`;
    li.addEventListener("click", () => select(p.id, p.name));
    li.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(p.id, p.name); } });
    li.tabIndex = 0;
    return li;
  }));
}

function select(target, label) {
  state.selected = target;
  const ready = !!target;
  $("#drop").classList.toggle("ready", ready);
  for (const id of ["#pick-files", "#pick-folder", "#pick-cast"]) $(id).disabled = !ready;
  $("#drop-title").textContent = ready ? `Drop files to send to ${label}` : "Pick a device, then drop files here";
  renderPeers();
}

$("#manual-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const v = $("#manual-addr").value.trim();
  if (v) select(v, v);
});

// ---------------------------------------------------------------- sending --
async function send(paths) {
  if (!state.selected || !paths?.length) return;
  const target = state.selected;
  const label = state.peers.get(target)?.name ?? target;
  try {
    await api.send(target, paths);
  } catch (err) {
    toastItem(`Couldn't send to ${label}`, String(err), "failed");
  }
}

async function castFile() {
  const path = await api.pick({ multiple: false, filters: [{ name: "Media", extensions: ["mp4", "mkv", "webm", "mov", "avi", "m4v", "mp3", "flac", "m4a", "wav", "ogg", "opus"] }] });
  if (!path) return;
  const label = state.peers.get(state.selected)?.name ?? state.selected;
  const el = toastItem(`Casting to ${label}`, path.split(/[\\/]/).pop(), "cast");
  try { await api.cast(state.selected, path); finish(el, "Cast ended", "done"); }
  catch (err) { finish(el, String(err), "failed"); }
}

$("#pick-files").addEventListener("click", async () => send(await api.pick({ multiple: true })));
$("#pick-folder").addEventListener("click", async () => send(await api.pick({ directory: true, multiple: true })));
$("#pick-cast").addEventListener("click", castFile);

api.onDrop({
  over: (on) => $("#drop").classList.toggle("over", on && !!state.selected),
  drop: (paths) => { $("#drop").classList.remove("over"); send(paths); },
});

// --------------------------------------------------------------- activity --
function item(id, title, dir) {
  let el = state.items.get(id);
  if (!el) {
    el = $("#activity-tpl").content.firstElementChild.cloneNode(true);
    el.querySelector(".item-dir").textContent = dir === "receive" ? "↓" : dir === "cast" ? "▶" : "↑";
    el.querySelector(".item-title").textContent = title;
    el._t0 = performance.now();
    el._last = { t: performance.now(), done: 0, rate: 0 };
    state.items.set(id, el);
    $("#activity").prepend(el);
  }
  return el;
}
function toastItem(title, sub, kind) {
  const el = item(`t${Math.random()}`, title, kind === "cast" ? "cast" : "send");
  el.querySelector(".item-sub").textContent = sub;
  el.querySelector("progress").hidden = kind !== "cast";
  if (kind === "cast") el.querySelector("progress").removeAttribute("value");
  if (kind === "failed") el.classList.add("failed");
  return el;
}
function finish(el, sub, cls) {
  el.classList.add(cls);
  el.querySelector("progress").value = cls === "done" ? 1 : el.querySelector("progress").value || 0;
  el.querySelector(".item-sub").textContent = sub;
  el.querySelector(".item-speed").textContent = "";
}
function progress(el, done, total) {
  const now = performance.now();
  const dt = (now - el._last.t) / 1000;
  if (dt >= 0.2) {
    const inst = (done - el._last.done) / dt;
    el._last.rate = el._last.rate ? el._last.rate * 0.6 + inst * 0.4 : inst;
    el._last = { t: now, done, rate: el._last.rate };
  }
  const p = el.querySelector("progress");
  p.value = total ? done / total : 0;
  el.querySelector(".item-speed").textContent = el._last.rate > 0 ? fmtRate(el._last.rate) : "";
  el.querySelector(".item-sub").textContent =
    `${fmtBytes(done)} of ${fmtBytes(total)} · ${fmtEta((total - done) / el._last.rate)}`;
}

// ----------------------------------------------------------------- events --
api.onEvent((e) => {
  switch (e.type) {
    case "peer_found":
      state.peers.set(e.peer.id, e.peer);
      renderPeers();
      break;
    case "incoming_offer":
      state.offers.push(e);
      if (!$("#offer").open) nextOffer();
      break;
    case "transfer_started": {
      const el = item(e.transfer, e.direction === "receive" ? `From ${e.peer}` : `To ${state.peers.get(e.peer)?.name ?? e.peer}`, e.direction);
      el.querySelector(".item-sub").textContent = e.direction === "receive" ? fmtBytes(e.total_bytes) : "Connecting…";
      break;
    }
    case "connected": {
      const el = state.items.get(e.transfer);
      if (el && !e.trusted) {
        const sub = el.querySelector(".item-sub");
        sub.textContent = "Waiting for approval · pairing code ";
        const c = document.createElement("span");
        c.className = "code-inline";
        c.textContent = e.pairing_code;
        sub.append(c);
      }
      break;
    }
    case "transfer_progress": {
      const el = state.items.get(e.transfer);
      if (el && e.total) progress(el, e.done, e.total);
      break;
    }
    case "transfer_done": {
      const el = state.items.get(e.transfer);
      if (el) finish(el, `${e.files} file${e.files === 1 ? "" : "s"} · ${fmtBytes(e.bytes)} in ${(e.millis / 1000).toFixed(1)} s · ${e.mbps.toFixed(0)} MB/s`, "done");
      break;
    }
    case "transfer_failed": {
      const el = state.items.get(e.transfer);
      if (el) finish(el, `Paused — ${e.error}. It resumes when the devices reconnect.`, "failed");
      break;
    }
    case "media_session":
      openPlayer(e);
      break;
    case "screen_session":
      openViewer(e);
      break;
    case "session_ended":
      if (state.viewer?.session === e.session) closeViewer(false);
      if ($("#player").dataset.session == e.session) $("#player").close();
      break;
  }
});

// ----------------------------------------------------------------- offers --
function nextOffer() {
  const o = state.offers.shift();
  if (!o) return;
  const d = $("#offer");
  d.dataset.request = o.request;
  $("#offer-desc").textContent = `${o.from_name} wants to send ${o.files} file${o.files === 1 ? "" : "s"} (${fmtBytes(o.total_bytes)}).`;
  $("#offer-code").textContent = o.pairing_code;
  d.returnValue = "";
  d.showModal();
}
$("#offer").addEventListener("close", () => {
  const d = $("#offer");
  api.respond(Number(d.dataset.request), d.returnValue === "accept");
  d.returnValue = "";
  nextOffer();
});

// ---------------------------------------------------------- media player --
function openPlayer(e) {
  const d = $("#player");
  d.dataset.session = e.session;
  $("#player-title").textContent = `${e.name} — from ${e.peer}`;
  const v = $("#video");
  v.src = e.url;
  d.showModal();
  v.play().catch(() => {});
}
$("#player").addEventListener("close", () => {
  const d = $("#player"), v = $("#video");
  v.pause(); v.removeAttribute("src"); v.load();
  if (d.dataset.session) api.control(Number(d.dataset.session), "stop").catch(() => {});
  delete d.dataset.session;
  setFullscreen(d, false);
});
$("#player-close").addEventListener("click", () => $("#player").close());
$("#player-fs").addEventListener("click", () => toggleFullscreen($("#player")));

// ---------------------------------------------------------- screen viewer --
// Raw H.264/H.265 access units (Annex B) → WebCodecs (hardware decode) → canvas.
function openViewer(e) {
  if (state.viewer) closeViewer(true);
  const d = $("#viewer");
  const canvas = $("#screen");
  canvas.width = e.width; canvas.height = e.height;
  $("#viewer-title").textContent = `${e.name}`;
  $("#viewer-hint").hidden = false;
  $("#viewer-hint").textContent = "Waiting for the first frame…";
  $("#viewer-tools").querySelectorAll("[data-nav]").forEach((b) => (b.hidden = !e.controllable));
  const v = { ...e, frames: 0, dropped: 0, lastStats: performance.now(), pending: null, needKey: true };
  state.viewer = v;

  if (!("VideoDecoder" in window)) {
    $("#viewer-hint").textContent = "This system's web view lacks WebCodecs — use the CLI viewer (`surge listen`) instead.";
    d.showModal();
    return;
  }
  const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true });
  const codec = e.codec === "h265" ? "hvc1.1.6.L153.B0" : e.codec === "av1" ? "av01.0.08M.08" : "avc1.640034";
  v.decoder = new VideoDecoder({
    output: (frame) => {
      if (frame.displayWidth !== canvas.width || frame.displayHeight !== canvas.height) {
        canvas.width = frame.displayWidth; canvas.height = frame.displayHeight;
      }
      ctx.drawImage(frame, 0, 0);
      frame.close();
      v.frames++;
      $("#viewer-hint").hidden = true;
    },
    error: (err) => { console.warn("decoder", err); v.needKey = true; api.control(v.session, "keyframe").catch(() => {}); resetDecoder(v, codec); },
  });
  resetDecoder(v, codec);

  v.channel = api.watchScreen(e.session, (buf) => onFrame(v, buf));
  d.showModal();
  canvas.focus();
  v.stats = setInterval(() => {
    const now = performance.now(), dt = (now - v.lastStats) / 1000;
    $("#viewer-stats").textContent = `${e.width}×${e.height} · ${Math.round(v.frames / dt)} fps${v.dropped ? ` · ${v.dropped} skipped` : ""}`;
    v.frames = 0; v.lastStats = now;
  }, 1000);
}

function resetDecoder(v, codec) {
  try {
    if (v.decoder.state === "configured") v.decoder.reset();
    // No `description` → the decoder expects Annex B, which is what we receive.
    v.decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" });
  } catch (err) {
    $("#viewer-hint").hidden = false;
    $("#viewer-hint").textContent = `Can't decode ${v.codec}: ${err.message}`;
  }
}

function onFrame(v, buf) {
  const view = new DataView(buf);
  const pts = Number(view.getBigUint64(0, true));
  const flags = view.getUint8(8);
  const data = new Uint8Array(buf, 9);
  const key = !!(flags & 1), config = !!(flags & 2);
  if (config) { v.pending = data.slice(); return; } // SPS/PPS: glue onto the next keyframe
  if (v.decoder.state !== "configured") return;
  // Never queue behind the display: drop deltas and ask for a fresh keyframe.
  if (!key && (v.needKey || v.decoder.decodeQueueSize > 2)) {
    v.dropped++;
    if (!v.needKey) { v.needKey = true; api.control(v.session, "keyframe").catch(() => {}); }
    return;
  }
  let payload = data;
  if (key && v.pending) {
    payload = new Uint8Array(v.pending.length + data.length);
    payload.set(v.pending); payload.set(data, v.pending.length);
  }
  if (key) v.needKey = false;
  v.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: pts, data: payload }));
}

function closeViewer(sendStop) {
  const v = state.viewer;
  if (!v) return;
  state.viewer = null;
  clearInterval(v.stats);
  try { v.decoder?.close(); } catch {}
  if (sendStop) api.control(v.session, "stop").catch(() => {});
  const d = $("#viewer");
  setFullscreen(d, false);
  if (d.open) d.close();
}
$("#viewer").addEventListener("close", () => closeViewer(true));
$("#viewer-close").addEventListener("click", () => closeViewer(true));
$("#viewer-fs").addEventListener("click", () => toggleFullscreen($("#viewer")));
$("#viewer-tools").addEventListener("click", (e) => {
  const b = e.target.closest("[data-nav]");
  if (b && state.viewer) api.control(state.viewer.session, { Nav: b.dataset.nav });
});

// Remote control: pointer → normalized touch, wheel → scroll, keys → text/keys.
const screenEl = $("#screen");
function norm(e) {
  const r = screenEl.getBoundingClientRect();
  const s = Math.min(r.width / screenEl.width, r.height / screenEl.height);
  const w = screenEl.width * s, h = screenEl.height * s;
  const x = (e.clientX - r.left - (r.width - w) / 2) / w;
  const y = (e.clientY - r.top - (r.height - h) / 2) / h;
  return { x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)), inside: x >= 0 && x <= 1 && y >= 0 && y <= 1 };
}
let lastMove = 0;
function touch(action, e) {
  const v = state.viewer;
  if (!v?.controllable) return;
  const p = norm(e);
  if (action === "Down" && !p.inside) return;
  api.control(v.session, { Touch: { action, pointer: Math.min(e.pointerId ?? 0, 9) % 10, x: p.x, y: p.y } }).catch(() => {});
}
screenEl.addEventListener("pointerdown", (e) => {
  if (e.button === 2 && state.viewer) { api.control(state.viewer.session, { Nav: "Back" }); return; }
  if (e.button === 1 && state.viewer) { api.control(state.viewer.session, { Nav: "Home" }); return; }
  screenEl.setPointerCapture(e.pointerId);
  touch("Down", e);
});
screenEl.addEventListener("pointermove", (e) => {
  if (!screenEl.hasPointerCapture(e.pointerId)) return;
  const now = performance.now();
  if (now - lastMove < 8) return; // ~120 Hz is plenty
  lastMove = now;
  touch("Move", e);
});
screenEl.addEventListener("pointerup", (e) => { if (e.button === 0) touch("Up", e); });
screenEl.addEventListener("pointercancel", (e) => touch("Up", e));
screenEl.addEventListener("contextmenu", (e) => e.preventDefault());
screenEl.addEventListener("wheel", (e) => {
  const v = state.viewer;
  if (!v?.controllable) return;
  e.preventDefault();
  const p = norm(e);
  api.control(v.session, { Scroll: { x: p.x, y: p.y, dx: -e.deltaX / 100, dy: -e.deltaY / 100 } }).catch(() => {});
}, { passive: false });
screenEl.addEventListener("keydown", (e) => {
  const v = state.viewer;
  if (!v?.controllable) return;
  if (e.key === "F11") { e.preventDefault(); toggleFullscreen($("#viewer")); return; }
  if (e.key === "Escape") return; // let the dialog close
  e.preventDefault();
  if (e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) {
    api.control(v.session, { Text: e.key });
  } else {
    const mods = (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0);
    api.control(v.session, { Key: { code: e.keyCode, down: true, mods } });
  }
});
screenEl.addEventListener("keyup", (e) => {
  const v = state.viewer;
  if (!v?.controllable || e.key.length === 1 || e.key === "Escape" || e.key === "F11") return;
  const mods = (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0);
  api.control(v.session, { Key: { code: e.keyCode, down: false, mods } });
});
screenEl.addEventListener("paste", (e) => {
  const v = state.viewer, t = e.clipboardData?.getData("text");
  if (v?.controllable && t) api.control(v.session, { Clipboard: t });
});

// -------------------------------------------------------------- fullscreen --
async function setFullscreen(dialog, on) {
  dialog.classList.toggle("fs", on);
  await api.fullscreen(on).catch(() => {});
}
function toggleFullscreen(dialog) { setFullscreen(dialog, !dialog.classList.contains("fs")); }

// ------------------------------------------------------------------- boot --
(async function boot() {
  const me = await api.info();
  $("#me-name").textContent = me.name;
  $("#me-id").textContent = me.short ?? me.id.slice(0, 8);
  $("#save-dir").textContent = `Saving to ${me.download_dir}`;
  for (const p of await api.peers()) state.peers.set(p.id, p);
  renderPeers();
})();

// ============================================================== backends ==
function tauriBackend() {
  const { invoke, Channel } = T.core;
  return {
    info: () => invoke("info"),
    peers: () => invoke("peers"),
    send: (target, paths) => invoke("send", { target, paths }),
    respond: (request, accept) => invoke("respond", { request, accept }),
    cast: (target, path) => invoke("cast", { target, path }),
    control: (session, input) => invoke("control", { session, input }),
    watchScreen: (session, onData) => {
      const ch = new Channel();
      ch.onmessage = (m) => onData(m instanceof ArrayBuffer ? m : new Uint8Array(m).buffer);
      invoke("watch_screen", { session, frames: ch });
      return ch;
    },
    pick: (opts) => T.dialog.open(opts).then((r) => (r == null ? null : opts.multiple && !Array.isArray(r) ? [r] : r)),
    fullscreen: (on) => T.window.getCurrentWindow().setFullscreen(on),
    onEvent: (cb) => T.event.listen("surge", (e) => cb(e.payload)),
    onDrop: ({ over, drop }) => T.webview.getCurrentWebview().onDragDropEvent((e) => {
      const t = e.payload.type;
      if (t === "enter" || t === "over") over(true);
      else if (t === "leave") over(false);
      else if (t === "drop") drop(e.payload.paths);
    }),
  };
}

function demoBackend() {
  const listeners = [];
  const emit = (e) => listeners.forEach((cb) => cb(e));
  const peers = [
    { id: "a1f3c9d2e4b5a6c7", name: "Pixel 9 Pro", platform: "android", addrs: ["192.168.1.24:47800"], trusted: true },
    { id: "b7e2d1c3f4a5b6c7", name: "Living Room TV", platform: "android", addrs: ["192.168.1.31:47800"], trusted: true },
    { id: "c3d4e5f6a7b8c9d0", name: "MacBook Air", platform: "macos", addrs: ["192.168.1.40:47800"], trusted: false },
    { id: "d9c8b7a6f5e4d3c2", name: "Workstation", platform: "windows", addrs: ["192.168.1.12:47800"], trusted: false },
  ];
  let tid = 100;
  const fakeTransfer = (dir, peer, total, mbps) => {
    const id = tid++;
    emit({ type: "transfer_started", transfer: id, direction: dir, peer, total_bytes: total });
    let done = 0;
    const iv = setInterval(() => {
      done = Math.min(total, done + mbps * 1e6 * 0.25 * (0.85 + Math.random() * 0.3));
      emit({ type: "transfer_progress", transfer: id, done, total });
      if (done >= total) {
        clearInterval(iv);
        emit({ type: "transfer_done", transfer: id, files: 3, bytes: total, millis: total / mbps / 1e3, mbps });
      }
    }, 250);
  };
  setTimeout(() => peers.forEach((p, i) => setTimeout(() => emit({ type: "peer_found", peer: p }), 300 * i)), 400);
  setTimeout(() => fakeTransfer("receive", "Pixel 9 Pro", 4.2e9, 212), 1500);
  setTimeout(() => fakeTransfer("send", "b7e2d1c3f4a5b6c7", 1.1e9, 118), 2200);
  if (new URLSearchParams(location.search).has("offer")) {
    setTimeout(() => emit({ type: "incoming_offer", request: 1, from_id: "c3d4", from_name: "MacBook Air", files: 12, total_bytes: 734e6, pairing_code: "482 913", trusted: false }), 1200);
  }
  return {
    info: async () => ({ id: "f00dfacecafebeef", short: "f00dface", name: "This PC", platform: "linux", port: 47800, download_dir: "~/Downloads/Surge" }),
    peers: async () => [],
    send: async (target) => fakeTransfer("send", target, 2.5e9, 180),
    respond: () => true,
    cast: () => new Promise(() => {}),
    control: async () => {},
    watchScreen: () => null,
    pick: async () => ["/home/me/Videos/holiday.mkv"],
    fullscreen: async (on) => (on ? document.documentElement.requestFullscreen() : document.fullscreenElement && document.exitFullscreen()),
    onEvent: (cb) => listeners.push(cb),
    onDrop: () => {},
  };
}
