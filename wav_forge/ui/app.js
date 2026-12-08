"use strict";

/* ---------- icons (inline, so the app works offline) ---------- */
const ICONS = {
  wave: '<path d="M3 12h3l2.5-7 4 14 3-10 2 3H21"/>',
  folderOpen: '<path d="M5 19l2.6-7.2A1.5 1.5 0 0 1 9 11h11a1 1 0 0 1 .9 1.3L18.5 19H5z"/><path d="M5 19a2 2 0 0 1-2-2V6a1 1 0 0 1 1-1h5l2 2h6a1 1 0 0 1 1 1v3"/>',
  play: '<path d="M7 4.5v15l12-7.5z"/>',
  stop: '<rect x="6" y="6" width="12" height="12" rx="1.5"/>',
  filePlus: '<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5M12 11v6M9 14h6"/>',
  folderPlus: '<path d="M4 5h5l2 2h8a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1z"/><path d="M12 10v6M9 13h6"/>',
  trash: '<path d="M4 7h16M10 11v6M14 11v6M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12M9 7V4h6v3"/>',
  sort: '<path d="M4 6h9M4 12h6M4 18h4M17 5v14M14 16l3 3 3-3"/>',
  clear: '<path d="M18 6L6 18M6 6l12 12"/>',
  up: '<path d="M12 19V5M6 11l6-6 6 6"/>',
  down: '<path d="M12 5v14M6 13l6 6 6-6"/>',
  grip: '<circle cx="9" cy="6" r="1"/><circle cx="15" cy="6" r="1"/><circle cx="9" cy="12" r="1"/><circle cx="15" cy="12" r="1"/><circle cx="9" cy="18" r="1"/><circle cx="15" cy="18" r="1"/>',
  dots: '<circle cx="6" cy="12" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="18" cy="12" r="1"/>',
  download: '<path d="M12 4v11M7 10l5 5 5-5M5 20h14"/>',
  chevronUp: '<path d="M6 15l6-6 6 6"/>',
  check: '<path d="M5 12l5 5 9-10"/>',
};
function icon(name) {
  const filled = name === "play" || name === "stop";
  return `<svg viewBox="0 0 24 24" fill="${filled ? "currentColor" : "none"}" stroke="currentColor" stroke-width="${filled ? 0 : 1.8}" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICONS[name]}</svg>`;
}
document.querySelectorAll("[data-icon]").forEach(el => { el.innerHTML = icon(el.dataset.icon); });

const $ = id => document.getElementById(id);
const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;

/* ---------- backend: Tauri when present, otherwise a demo so the page can be previewed ---------- */
const T = window.__TAURI__;
const api = T ? {
  invoke: (cmd, args) => T.core.invoke(cmd, args || {}),
  listen: (ev, fn) => T.event.listen(ev, e => fn(e.payload)),
} : makeDemo();

/* ---------- state ---------- */
let state = { files: [], count: 0, running: false, stage: "idle", progress: 0, m4bProgress: 0 };
let selected = new Set();     // file paths
let anchor = null;            // last clicked path, for shift-click ranges
let knownPaths = new Set();   // paths already shown, so only new rows animate in
let firstRender = true;
let lastStage = "idle";

/* ---------- settings (remembered between runs) ---------- */
const DEFAULTS = {
  sampleRate: 44100, bitDepth: 16, channels: 2, bitrate: 64,
  m4b: false, acx: true, autoConvert: true,
  normalizeMaster: false, headroom: -1,
  trimSilence: false, trimThreshold: -55,
  fadeIn: false, fadeInMs: 1000, fadeOut: false, fadeOutMs: 1000,
  gap: false, gapMs: 500, crossfade: false, crossfadeMs: 500,
  speed: 1, gain: 0,
};
const SWITCHES = ["m4b", "acx", "autoConvert", "normalizeMaster", "trimSilence", "fadeIn", "fadeOut", "gap", "crossfade"];
const NUMBERS = ["headroom", "trimThreshold", "fadeInMs", "fadeOutMs", "gapMs", "crossfadeMs", "speed", "gain"];
const SELECTS = ["sampleRate", "bitDepth", "channels", "bitrate"];
const PAIRED = { normalizeMaster: "headroom", trimSilence: "trimThreshold", fadeIn: "fadeInMs", fadeOut: "fadeOutMs", gap: "gapMs", crossfade: "crossfadeMs", m4b: "bitrate" };

[8000, 11025, 16000, 22050, 24000, 44100, 48000, 88200, 96000].forEach(v => $("sampleRate").add(new Option(`${(v / 1000).toLocaleString(undefined, { maximumFractionDigits: 3 })} kHz`, v)));
[8, 16, 24, 32].forEach(v => $("bitDepth").add(new Option(`${v}-bit`, v)));

function loadSettings() {
  let saved = {};
  try { saved = JSON.parse(localStorage.getItem("wavforge.settings") || "{}"); } catch (_) {}
  const s = { ...DEFAULTS, ...saved };
  SWITCHES.forEach(k => setSwitch(k, !!s[k]));
  NUMBERS.forEach(k => { $(k).value = s[k]; });
  SELECTS.forEach(k => { $(k).value = String(s[k]); });
  syncPaired();
}
function saveSettings() {
  const s = {};
  SWITCHES.forEach(k => { s[k] = $(k).getAttribute("aria-checked") === "true"; });
  NUMBERS.forEach(k => { s[k] = Number($(k).value); });
  SELECTS.forEach(k => { s[k] = Number($(k).value); });
  try { localStorage.setItem("wavforge.settings", JSON.stringify(s)); } catch (_) {}
}
function setSwitch(id, on) { $(id).setAttribute("aria-checked", on ? "true" : "false"); }
function isOn(id) { return $(id).getAttribute("aria-checked") === "true"; }
function syncPaired() {
  Object.entries(PAIRED).forEach(([sw, field]) => $(field).classList.toggle("off", !isOn(sw)));
}
function num(id, fallback) { const v = Number($(id).value); return Number.isFinite(v) ? v : fallback; }

function options() {
  return {
    sampleRate: Number($("sampleRate").value),
    channels: Number($("channels").value),
    bitDepth: Number($("bitDepth").value),
    speed: num("speed", 1),
    gain: num("gain", 0),
    autoConvert: isOn("autoConvert"),
    acx: isOn("acx"),
    m4b: isOn("m4b"),
    bitrate: Number($("bitrate").value),
    normalizeMaster: isOn("normalizeMaster"),
    trimSilence: isOn("trimSilence"),
    trimThreshold: num("trimThreshold", -55),
    headroom: num("headroom", -1),
    fadeInMs: isOn("fadeIn") ? Math.max(0, num("fadeInMs", 1000)) : 0,
    fadeOutMs: isOn("fadeOut") ? Math.max(0, num("fadeOutMs", 1000)) : 0,
    gapMs: isOn("gap") ? Math.max(0, num("gapMs", 500)) : 0,
    crossfadeMs: isOn("crossfade") ? Math.max(0, num("crossfadeMs", 500)) : 0,
  };
}

SWITCHES.forEach(id => {
  $(id).addEventListener("click", () => {
    const on = !isOn(id);
    setSwitch(id, on);
    // a gap and a crossfade can't both apply between chapters
    if (on && id === "gap") setSwitch("crossfade", false);
    if (on && id === "crossfade") setSwitch("gap", false);
    syncPaired();
    saveSettings();
  });
});
document.querySelectorAll(".label[data-for]").forEach(l => l.addEventListener("click", () => $(l.dataset.for).click()));
[...NUMBERS, ...SELECTS].forEach(id => $(id).addEventListener("change", saveSettings));

/* ---------- calls ---------- */
async function call(cmd, args) {
  try {
    const res = await api.invoke(cmd, args);
    const next = res && res.state ? res.state : res;
    if (next && next.files) render(next);
    if (res && res.message) toast(res.message);
    return res;
  } catch (err) {
    toast(String(err && err.message || err), "error");
    return null;
  }
}

/* ---------- rendering ---------- */
function formatShort(f) {
  const k = f.sampleRate % 1000 === 0 ? f.sampleRate / 1000 : (f.sampleRate / 1000).toFixed(1);
  return `${k}k ${f.channels === 1 ? "mono" : f.channels === 2 ? "stereo" : f.channels + "ch"} ${f.bits}`;
}

function render(next) {
  const prevPaths = knownPaths;
  state = next;
  const paths = state.files.map(f => f.path);
  const pathSet = new Set(paths);
  selected = new Set([...selected].filter(p => pathSet.has(p)));

  // stats line
  if (state.count) {
    $("stats").innerHTML = `<b>${state.count}</b> ${state.count === 1 ? "chapter" : "chapters"}<span class="sep">/</span><span class="mono">${state.duration}</span><span class="sep">/</span><span class="mono">${state.sizeText}</span>`;
  } else {
    $("stats").textContent = "No chapters yet";
  }

  // rows: keep existing elements so selection and hover don't flicker, animate only new ones
  const rows = $("rows");
  const existing = new Map([...rows.children].map(el => [el.dataset.path, el]));
  let newIndex = 0;
  const frag = document.createDocumentFragment();
  state.files.forEach((f, i) => {
    let el = existing.get(f.path);
    if (!el) {
      el = document.createElement("div");
      el.className = "row";
      el.dataset.path = f.path;
      el.innerHTML = `<span class="grip">${icon("grip")}</span><span class="num"></span><span class="name"></span><span class="len"></span><span class="chip"></span><span class="size r"></span>`;
      if (!firstRender && !prevPaths.has(f.path) && !reduceMotion) {
        el.classList.add("entering");
        el.style.animationDelay = `${Math.min(newIndex, 10) * 28}ms`;
        el.addEventListener("animationend", () => { el.classList.remove("entering"); el.style.animationDelay = ""; }, { once: true });
        newIndex++;
      }
    }
    existing.delete(f.path);
    el.querySelector(".num").textContent = i + 1;
    el.querySelector(".name").textContent = f.name;
    el.querySelector(".name").title = f.path;
    el.querySelector(".len").textContent = f.duration;
    const chip = el.querySelector(".chip");
    chip.textContent = formatShort(f);
    chip.classList.toggle("warn", !!f.mismatch);
    chip.title = f.mismatch ? "Doesn't match the first chapter's format" : "";
    el.querySelector(".size").textContent = f.sizeText;
    el.classList.toggle("selected", selected.has(f.path));
    el.setAttribute("aria-selected", selected.has(f.path));
    frag.appendChild(el);
  });
  existing.forEach(el => el.remove());
  rows.appendChild(frag);
  knownPaths = new Set(paths);
  firstRender = false;

  $("empty").classList.toggle("gone", state.count > 0);
  $("addMore").hidden = state.count === 0;

  // mismatched formats
  const mism = state.files.filter(f => f.mismatch).length;
  $("convHint").textContent = mism ? `${mism} ${mism === 1 ? "chapter doesn't" : "chapters don't"} match the first` : "Every chapter matches";

  // output
  if (document.activeElement !== $("output")) $("output").value = (state.outputName || "").replace(/\.wav$/i, "");
  const parts = (state.outputDir || "").split("/").filter(Boolean);
  $("where").textContent = parts.length ? `in ${parts.length > 2 ? "…/" : "/"}${parts.slice(-2).join("/")}` : "";
  $("where").title = state.output || "";

  renderSelection();
  renderProgress();
}

function renderSelection() {
  const n = selected.size;
  $("selInfo").textContent = n ? `${n} selected` : "";
  $("selTools").classList.toggle("hidden", n === 0);
  document.querySelectorAll(".row").forEach(el => {
    const on = selected.has(el.dataset.path);
    el.classList.toggle("selected", on);
    el.setAttribute("aria-selected", on);
  });
}

function fmtEta(s) {
  if (s == null || !isFinite(s)) return "";
  s = Math.max(0, Math.round(s));
  if (s < 60) return `${s} s left`;
  const m = Math.round(s / 60);
  return m < 60 ? `${m} min left` : `${Math.floor(m / 60)} h ${m % 60} min left`;
}

function setMergeLabel(text, iconName) {
  const label = $("mergeLabel");
  if ($("mergeText").textContent === text) return;
  if (reduceMotion) { label.innerHTML = `${icon(iconName)}<span id="mergeText">${text}</span>`; return; }
  label.classList.add("swapping");
  setTimeout(() => {
    label.innerHTML = `${icon(iconName)}<span id="mergeText">${text}</span>`;
    label.classList.remove("swapping");
  }, 120);
}

function renderProgress() {
  const s = state;
  const stage = s.stage || "idle";
  const m4bPlanned = s.running ? (stage === "m4b" || !!s.m4bPlanned || isOn("m4b")) : stage === "m4b";
  $("bars").classList.toggle("single", !m4bPlanned && stage !== "m4b");
  $("bars").classList.toggle("failed", stage === "error");
  const merge = stage === "done" || stage === "m4b" ? 100 : Math.max(0, Math.min(100, s.progress || 0));
  const m4b = stage === "done" ? 100 : Math.max(0, Math.min(100, s.m4bProgress || 0));
  $("barMerge").style.transform = `scaleX(${(stage === "idle" ? 0 : merge) / 100})`;
  $("barM4b").style.transform = `scaleX(${m4b / 100})`;

  const dot = $("dot");
  dot.className = "dot" + (s.running ? " live" : stage === "done" ? " ok" : stage === "error" ? " bad" : "");

  const titles = { idle: "Ready", merge: "Merging", m4b: "Making the M4B", done: "Done", error: "Merge failed", stopped: "Stopped" };
  $("stage").textContent = titles[stage] || s.status || "Ready";

  let detail = "";
  if (s.running) {
    const pct = stage === "m4b" ? m4b : merge;
    const bits = [`${Math.floor(pct)}%`];
    if (s.speed) bits.push(`${s.speed.toFixed(1)}× realtime`);
    const eta = fmtEta(s.etaSeconds);
    if (eta) bits.push(eta);
    detail = bits.join("   ");
  } else if (stage === "done") {
    detail = s.m4bOutput ? `${baseName(s.lastWav)} and ${baseName(s.m4bOutput)}` : baseName(s.lastWav || s.output);
  } else if (stage === "error" || stage === "stopped") {
    detail = s.status || "";
  } else if (!s.ffmpegFound && s.ffmpegFound !== undefined) {
    detail = "FFmpeg isn't installed, so merging won't work";
  }
  $("detail").textContent = detail;
  $("next").textContent = s.running && stage === "merge" && m4bPlanned ? "M4B next" : "";
  $("stopBtn").hidden = !s.running;

  // header actions
  $("mergeBtn").disabled = !s.running && state.count === 0;
  $("openBtn").disabled = !(s.lastWav || s.output);
  if (s.running) setMergeLabel(stage === "m4b" ? "Encoding" : "Merging", "stop");
  else setMergeLabel(stage === "done" ? "Merge again" : "Merge", "play");
  $("mergeFill").style.transform = `scaleX(${s.running ? (stage === "m4b" ? (50 + m4b / 2) : merge / (m4bPlanned ? 2 : 1)) / 100 : 0})`;

  // lock the settings while a merge runs
  document.querySelectorAll(".side input, .side select, .side .switch, #outBtn").forEach(el => { el.disabled = !!s.running; });
  ["addBtn", "folderBtn", "upBtn", "downBtn", "removeBtn", "emptyAdd", "emptyFolder"].forEach(id => { $(id).disabled = !!s.running; });
  ["sortBtn", "moreBtn"].forEach(id => { $(id).disabled = !!s.running || state.count < (id === "sortBtn" ? 2 : 1); });
  document.querySelector(".side").classList.toggle("locked", !!s.running);

  if (stage !== lastStage) {
    if (stage === "done") toast(s.m4bOutput ? "Audiobook and M4B saved" : "Audiobook saved");
    if (stage === "error") toast(s.status || "The merge failed. The activity log has the details.", "error");
    lastStage = stage;
  }
}

function baseName(p) { return p ? p.split("/").pop() : ""; }

/* ---------- selection and keyboard ---------- */
$("rows").addEventListener("mousedown", e => {
  const row = e.target.closest(".row");
  if (!row || e.target.closest(".grip")) return;
  const path = row.dataset.path;
  const paths = state.files.map(f => f.path);
  if (e.shiftKey && anchor) {
    const a = paths.indexOf(anchor), b = paths.indexOf(path);
    const [lo, hi] = a < b ? [a, b] : [b, a];
    if (!(e.ctrlKey || e.metaKey)) selected.clear();
    for (let i = lo; i <= hi; i++) selected.add(paths[i]);
  } else if (e.ctrlKey || e.metaKey) {
    selected.has(path) ? selected.delete(path) : selected.add(path);
    anchor = path;
  } else {
    selected = new Set([path]);
    anchor = path;
  }
  renderSelection();
  $("list").focus({ preventScroll: true });
});
$("list").addEventListener("mousedown", e => {
  if (!e.target.closest(".row") && !e.target.closest(".add-more")) { selected.clear(); renderSelection(); }
});

function selectedIndices() {
  return state.files.map((f, i) => selected.has(f.path) ? i : -1).filter(i => i >= 0);
}
async function removeSelected() {
  const idx = selectedIndices();
  if (!idx.length || state.running) return;
  const els = [...document.querySelectorAll(".row.selected")];
  if (!reduceMotion) {
    els.forEach(el => el.classList.add("leaving"));
    await new Promise(r => setTimeout(r, 150));
  }
  selected.clear();
  call("remove", { indices: idx });
}
async function moveSelected(delta, animate = true) {
  const idx = selectedIndices();
  if (!idx.length || state.running) return;
  const before = animate ? snapshotRows() : null;
  await call("move_items", { indices: idx, delta });
  if (before) flip(before);
  const first = document.querySelector(".row.selected");
  if (first) first.scrollIntoView({ block: "nearest" });
}

document.addEventListener("keydown", e => {
  if (e.target.matches("input, select")) return;
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a" && state.count) {
    e.preventDefault();
    selected = new Set(state.files.map(f => f.path));
    renderSelection();
  } else if ((e.key === "Delete" || e.key === "Backspace") && selected.size) {
    e.preventDefault();
    removeSelected();
  } else if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
    e.preventDefault();
    moveSelected(e.key === "ArrowUp" ? -1 : 1, false);   // keyboard moves are instant
  } else if (e.key === "Escape" && selected.size) {
    selected.clear();
    renderSelection();
  }
});

/* ---------- FLIP for list reorders started by the mouse ---------- */
function snapshotRows() {
  const m = new Map();
  document.querySelectorAll(".row").forEach(el => m.set(el.dataset.path, el.getBoundingClientRect().top));
  return m;
}
function flip(before) {
  if (reduceMotion) return;
  document.querySelectorAll(".row").forEach(el => {
    const was = before.get(el.dataset.path);
    if (was == null) return;
    const dy = was - el.getBoundingClientRect().top;
    if (!dy) return;
    el.classList.remove("shifting");
    el.style.transform = `translateY(${dy}px)`;
    requestAnimationFrame(() => {
      el.classList.add("shifting");
      el.style.transform = "";
      el.addEventListener("transitionend", () => el.classList.remove("shifting"), { once: true });
    });
  });
}

/* ---------- drag a row by its grip to reorder ---------- */
let drag = null;
$("rows").addEventListener("pointerdown", e => {
  const grip = e.target.closest(".grip");
  if (!grip || state.running || e.button !== 0) return;
  const row = grip.closest(".row");
  const rows = [...$("rows").children];
  const from = rows.indexOf(row);
  const h = row.getBoundingClientRect().height;
  drag = { row, rows, from, to: from, h, startY: e.clientY, pointerId: e.pointerId };
  row.setPointerCapture(e.pointerId);
  row.classList.add("lifted");
  document.body.classList.add("dragging-row");
  rows.forEach(r => { if (r !== row) r.classList.add("shifting"); });
  e.preventDefault();
});
$("rows").addEventListener("pointermove", e => {
  if (!drag || e.pointerId !== drag.pointerId) return;
  const dy = e.clientY - drag.startY;
  drag.row.style.transform = `translateY(${dy}px)`;
  const to = Math.max(0, Math.min(drag.rows.length - 1, drag.from + Math.round(dy / drag.h)));
  if (to !== drag.to) {
    drag.to = to;
    drag.rows.forEach((r, i) => {
      if (r === drag.row) return;
      let shift = 0;
      if (drag.from < to && i > drag.from && i <= to) shift = -drag.h;
      if (drag.from > to && i >= to && i < drag.from) shift = drag.h;
      r.style.transform = shift ? `translateY(${shift}px)` : "";
    });
  }
  // auto-scroll near the edges
  const list = $("list").getBoundingClientRect();
  if (e.clientY < list.top + 30) $("list").scrollTop -= 8;
  if (e.clientY > list.bottom - 30) $("list").scrollTop += 8;
});
async function endDrag(e) {
  if (!drag || (e && e.pointerId !== drag.pointerId)) return;
  const { row, rows, from, to, h } = drag;
  drag = null;
  document.body.classList.remove("dragging-row");
  // settle the lifted row into its slot, then commit the new order
  row.classList.add("shifting");
  row.style.transform = `translateY(${(to - from) * h}px)`;
  setTimeout(async () => {
    rows.forEach(r => { r.classList.remove("shifting", "lifted"); r.style.transform = ""; });
    if (to !== from) {
      await call("reorder", { from, to });
    }
  }, reduceMotion ? 0 : 160);
}
$("rows").addEventListener("pointerup", endDrag);
$("rows").addEventListener("pointercancel", endDrag);

/* ---------- buttons ---------- */
$("addBtn").onclick = $("emptyAdd").onclick = () => call("pick_files");
$("folderBtn").onclick = $("emptyFolder").onclick = () => call("pick_folder");
$("addMore").onclick = () => call("pick_files");
$("outBtn").onclick = () => call("pick_output");
$("removeBtn").onclick = removeSelected;
$("upBtn").onclick = () => moveSelected(-1);
$("downBtn").onclick = () => moveSelected(1);
$("sortBtn").onclick = async () => { const b = snapshotRows(); await call("sort"); flip(b); };
$("moreBtn").onclick = () => {
  if (!state.count) return;
  if (confirmClear()) { selected.clear(); call("clear"); }
};
let clearArmed = 0;
function confirmClear() {
  // a second click within 3 s clears; the first one says what will happen
  const now = Date.now();
  if (now - clearArmed < 3000) { clearArmed = 0; return true; }
  clearArmed = now;
  toast(`Click again to remove all ${state.count} chapters from the list`);
  return false;
}
$("openBtn").onclick = () => call("open_output");
$("stopBtn").onclick = () => call("stop");
// The typed name is only sent on change (blur/Enter); Merge sends it first so a
// click straight from the field can't start with the old name.
const shownOutput = () => (state.outputName || "").replace(/\.wav$/i, "");
const commitOutput = () => $("output").value === shownOutput() ? Promise.resolve() : call("set_output", { value: $("output").value });
$("mergeBtn").onclick = async () => {
  if (state.running) return call("stop");
  await commitOutput();
  return call("start", { options: options() });
};
$("output").addEventListener("change", commitOutput);
$("output").addEventListener("keydown", e => { if (e.key === "Enter") e.target.blur(); });

/* ---------- log ---------- */
const LOG_MAX = 600;
function addLog(entry) {
  const line = document.createElement("div");
  line.innerHTML = `<span class="t"></span><span></span>`;
  line.firstChild.textContent = entry.time || "";
  line.lastChild.textContent = entry.message;
  if (entry.tag) line.lastChild.className = entry.tag;
  const log = $("log");
  const stick = log.scrollHeight - log.scrollTop - log.clientHeight < 24;
  log.appendChild(line);
  while (log.childElementCount > LOG_MAX) log.firstChild.remove();
  if (stick) log.scrollTop = log.scrollHeight;
  $("lastLog").textContent = entry.message;
}
$("logToggle").onclick = () => {
  const open = $("footer").classList.toggle("open");
  $("logToggle").setAttribute("aria-expanded", open);
  if (open) $("log").scrollTop = $("log").scrollHeight;
};

/* ---------- toasts ---------- */
function toast(message, kind) {
  if (!message) return;
  const box = $("toasts");
  while (box.childElementCount > 2) box.firstChild.remove();
  const t = document.createElement("div");
  t.className = "toast" + (kind === "error" ? " error" : "");
  t.textContent = message;
  box.appendChild(t);
  let timer = null;
  const arm = () => { timer = setTimeout(() => { t.classList.add("hide"); setTimeout(() => t.remove(), 400); }, kind === "error" ? 6000 : 3200); };
  // pause while the window is hidden, like Sonner does
  if (document.hidden) document.addEventListener("visibilitychange", arm, { once: true }); else arm();
}

/* ---------- drop target (the backend sees the real paths) ---------- */
api.listen("drop-hover", on => $("drop").classList.toggle("on", !!on));
api.listen("dropped", p => { $("drop").classList.remove("on"); if (p && p.message) toast(p.message); });
api.listen("state", render);
api.listen("log", addLog);
// the page itself never handles file drops
["dragover", "drop"].forEach(t => window.addEventListener(t, e => e.preventDefault()));

loadSettings();
api.invoke("get_state").then(render).catch(err => toast(String(err), "error"));

/* ---------- demo backend for previewing without Tauri ---------- */
function makeDemo() {
  const listeners = {};
  const emit = (ev, p) => (listeners[ev] || []).forEach(fn => fn(p));
  const fmt = s => `${Math.floor(s / 3600)}:${String(Math.floor(s / 60) % 60).padStart(2, "0")}:${String(Math.floor(s % 60)).padStart(2, "0")}`;
  const lens = [2892, 3100, 2345, 2698, 2841, 2460, 3300, 3010, 2650, 2930, 2280, 3190];
  let files = lens.map((s, i) => ({ name: `${String(i + 1).padStart(3, "0")}.wav`, path: `/home/rex/Downloads/Full Cast Audiobooks/output/cry_or_better_yet_beg/${String(i + 1).padStart(3, "0")}.wav`, seconds: s, sampleRate: i === 3 ? 44100 : 24000, channels: i === 3 ? 2 : 1, bits: 16, size: s * 48000 }));
  let st = { running: false, stage: "idle", progress: 0, m4bProgress: 0, speed: 0, etaSeconds: null };
  let timer = null;
  const time = () => new Date().toTimeString().slice(0, 8);
  function snap() {
    const total = files.reduce((a, f) => a + f.seconds, 0), size = files.reduce((a, f) => a + f.size, 0);
    const f0 = files[0];
    return {
      files: files.map((f, i) => ({ ...f, index: i, duration: fmt(f.seconds), sizeText: `${(f.size / 1048576).toFixed(1)} MB`, mismatch: !!f0 && (f.sampleRate !== f0.sampleRate || f.channels !== f0.channels || f.bits !== f0.bits) })),
      count: files.length, duration: fmt(total), seconds: total, sizeBytes: size, sizeText: `${(size / 1073741824).toFixed(2)} GB`,
      output: files.length ? "/home/rex/Downloads/Full Cast Audiobooks/output/cry_or_better_yet_beg/merged_output.wav" : "",
      outputName: files.length ? "merged_output.wav" : "", outputDir: files.length ? "/home/rex/Downloads/Full Cast Audiobooks/output/cry_or_better_yet_beg" : "",
      ffmpegFound: true, lastWav: st.stage === "done" ? "/x/merged_output.wav" : "", m4bOutput: st.stage === "done" && st.m4b ? "/x/merged_output.m4b" : "", wavReady: st.stage === "m4b" || st.stage === "done",
      exitCode: null, status: "", ...st,
    };
  }
  const ret = () => Promise.resolve(snap());
  const handlers = {
    get_state: ret,
    pick_files: () => { const n = files.length; [0, 1, 2].forEach(j => files.push({ name: `${String(n + j + 1).padStart(3, "0")}.wav`, path: `/demo/${Date.now()}-${j}.wav`, seconds: 2400 + j * 300, sampleRate: 24000, channels: 1, bits: 16, size: (2400 + j * 300) * 48000 })); return Promise.resolve({ state: snap(), message: "Added 3 files." }); },
    pick_folder: () => handlers.pick_files(),
    pick_output: ret, set_output: ret, open_output: ret,
    remove: ({ indices }) => { files = files.filter((_, i) => !indices.includes(i)); return ret(); },
    move_items: ({ indices, delta }) => { const order = [...indices].sort((a, b) => delta < 0 ? a - b : b - a); order.forEach(i => { const j = i + delta; if (j >= 0 && j < files.length && !indices.includes(j)) [files[i], files[j]] = [files[j], files[i]]; }); return ret(); },
    reorder: ({ from, to }) => { const [f] = files.splice(from, 1); files.splice(to, 0, f); return ret(); },
    sort: () => { files.sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true })); return ret(); },
    shuffle: ret,
    clear: () => { files = []; return ret(); },
    stop: () => { clearInterval(timer); st = { ...st, running: false, stage: "stopped", status: "Stopped. Nothing was saved." }; emit("log", { time: time(), message: "Stopped by you.", tag: "warning" }); return ret(); },
    start: ({ options }) => {
      st = { running: true, stage: "merge", progress: 0, m4bProgress: 0, speed: 1.9, etaSeconds: 660, m4b: options.m4b, m4bPlanned: options.m4b };
      emit("log", { time: time(), message: `Merging ${files.length} chapters`, tag: "info" });
      timer = setInterval(() => {
        if (st.stage === "merge") { st.progress += 3.5; st.etaSeconds = Math.max(0, st.etaSeconds - 25); if (st.progress >= 100) { st.progress = 100; emit("log", { time: time(), message: "WAV saved", tag: "success" }); st.stage = st.m4b ? "m4b" : "done"; if (!st.m4b) { st.running = false; clearInterval(timer); } } }
        else if (st.stage === "m4b") { st.m4bProgress += 6; st.etaSeconds = Math.max(0, (100 - st.m4bProgress) * 3); if (st.m4bProgress >= 100) { st.m4bProgress = 100; st.stage = "done"; st.running = false; clearInterval(timer); emit("log", { time: time(), message: "M4B saved with chapters", tag: "success" }); } }
        emit("state", snap());
      }, 300);
      return ret();
    },
  };
  const q = new URLSearchParams(location.search).get("demo");
  if (q === "empty") files = [];
  if (q === "run" || q === "m4b") setTimeout(() => {
    handlers.start({ options: { m4b: q === "m4b" } });
    setTimeout(() => clearInterval(timer), q === "m4b" ? 9600 : 3600);
  }, 100);
  return {
    invoke: (cmd, args) => (handlers[cmd] || ret)(args || {}),
    listen: (ev, fn) => { (listeners[ev] = listeners[ev] || []).push(fn); return Promise.resolve(() => {}); },
  };
}
