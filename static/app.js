"use strict";

const POLL_MS = 4000;
const ACTION_LABELS = { start: "Start", stop: "Stop", restart: "Restart", update: "Update", down: "Down", logs: "Logs", files: "Files" };
const ACTION_TITLES = {
  start: "up -d (create + start)",
  stop: "stop containers",
  restart: "restart containers (starts the stack if it is stopped)",
  update: "pull, then up -d --build (recreate changed)",
  down: "stop & remove containers (volumes kept) — asks to confirm",
};

/* Small inline icons for the action buttons (stroke = currentColor). */
const ACT_ICONS = {
  start: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 4 14 8-14 8Z"/></svg>',
  stop: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>',
  restart: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>',
  update: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M5 21h14"/></svg>',
  down: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M10 11v6M14 11v6"/></svg>',
  logs: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>',
  files: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/></svg>',
};

const SUN_SVG = '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>';
const MOON_SVG = '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/></svg>';

let stacks = [];
let lastUpdated = null;
let composeAvailable = null; // null = unknown yet
let composeVersion = null;   // full version string from /api/health
let apiFailed = false;       // last refresh could not reach the server at all
let loadedOnce = false;      // first refresh finished → drop the skeletons
let searchQuery = "";
const busy = new Set(); // "name|action"

let logsStack = null;
let logsService = null;
let logsEs = null;
let logLines = [];      // received log lines, capped (source for filter/re-render)
let logFollow = true;   // auto-scroll to the newest line
let logPendingNew = 0;  // lines received while not following

const $ = (id) => document.getElementById(id);

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[c]));
}

async function api(path, opts) {
  const headers = new Headers(opts && opts.headers);
  // Mutating endpoints require this custom header (CSRF protection);
  // cross-site forms can't set it.
  headers.set("x-dockrs", "1");
  const res = await fetch(path, Object.assign({}, opts, { headers }));
  const ct = res.headers.get("content-type") || "";
  const data = ct.includes("application/json") ? await res.json() : await res.text();
  return { status: res.status, data };
}

let refreshing = false;
async function refresh() {
  // Overlapping polls (slow response past the interval, or a visibility
  // change landing mid-request) would duplicate work and can render out of
  // order; skip instead of queueing.
  if (refreshing) return;
  refreshing = true;
  try {
    const [h, r] = await Promise.all([api("/api/health"), api("/api/stacks")]);
    composeAvailable = Boolean(h.data && h.data.compose);
    composeVersion = (h.data && h.data.compose) || null;
    stacks = Array.isArray(r.data) ? r.data : [];
    lastUpdated = new Date();
    apiFailed = false;
  } catch (e) {
    composeAvailable = false;
    composeVersion = null;
    stacks = [];
    lastUpdated = null;
    apiFailed = true;
  } finally {
    refreshing = false;
    loadedOnce = true;
  }
  render();
}

function ago(date) {
  const s = Math.max(0, Math.round((Date.now() - date.getTime()) / 1000));
  if (s < 5) return "just now";
  if (s < 60) return `${s}s ago`;
  return `${Math.floor(s / 60)}m ago`;
}

function render() {
  const grid = $("grid");
  const q = searchQuery.trim().toLowerCase();
  const visible = q ? stacks.filter((s) => s.name.toLowerCase().includes(q)) : stacks;
  grid.innerHTML = "";
  for (const s of visible) grid.appendChild(renderCard(s));
  $("empty").classList.toggle("hidden", stacks.length > 0);
  const noMatch = stacks.length > 0 && visible.length === 0;
  $("no-match").classList.toggle("hidden", !noMatch);
  if (noMatch) $("no-match-q").textContent = searchQuery.trim();
  $("search-wrap").classList.toggle("hidden", stacks.length === 0);
  updateBanner();
  updateChip();
  updateMeta();
}

/* Shimmering placeholder cards shown until the first refresh lands. */
function renderSkeletons() {
  $("grid").innerHTML = Array.from({ length: 3 }, () => `
    <div class="card skeleton" aria-hidden="true">
      <div class="sk sk-head"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-line short"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-btns"></div>
    </div>`).join("");
}

function updateBanner() {
  const b = $("no-docker");
  if (composeAvailable !== false) {
    b.classList.add("hidden");
    return;
  }
  b.classList.remove("hidden");
  // A network failure is not the same as a missing compose binary; say which.
  $("banner-text").innerHTML = apiFailed
    ? "<strong>can't reach the dockrs server</strong> — data couldn't be loaded. Retrying automatically…"
    : "<strong>docker compose not found</strong> — install Docker (with the compose plugin) on this host. Actions stay disabled until then; dockrs re-checks every 30 s.";
}

function updateChip() {
  const el = $("compose-chip");
  if (!composeVersion) {
    el.classList.add("hidden");
    return;
  }
  el.classList.remove("hidden");
  el.title = composeVersion;
  const m = composeVersion.match(/v?\d[\w.+-]*/);
  let v = m ? m[0] : composeVersion;
  if (!v.startsWith("v")) v = "v" + v;
  el.textContent = `compose ${v}`;
}

function updateMeta() {
  if (!lastUpdated) {
    $("meta").textContent = "loading…";
    return;
  }
  const running = stacks.filter((s) => s.state === "running").length;
  $("meta").textContent =
    `${stacks.length} stack${stacks.length === 1 ? "" : "s"} · ${running} running · updated ${ago(lastUpdated)}`;
}

function stackState(s) {
  if (s.state === "running") return { cls: "running", label: "running" };
  if (s.state === "partial") return { cls: "partial", label: `${s.running}/${s.containers} up` };
  if (s.state === "stopped") return { cls: "stopped", label: "stopped" };
  return { cls: "unknown", label: "unknown" };
}

function renderCard(s) {
  const el = document.createElement("section");
  el.className = "card";
  // Lets dialog focus management re-find the button that opened a dialog
  // after polling re-renders the grid.
  el.dataset.stack = s.name;
  const st = stackState(s);
  el.classList.add(`state-${st.cls}`);
  const services = s.services.length
    ? s.services.map(renderService).join("")
    : '<li class="svc"><span class="svc-name dim">no services discovered</span></li>';

  el.innerHTML = `
    <div class="card-head">
      <div class="stack-name" title="${esc(s.name)}">${esc(s.name)}</div>
      <span class="pill pill-${st.cls}">${st.label}</span>
    </div>
    <ul class="services">${services}</ul>
    <div class="card-actions">
      ${actionBtn(s, "start")}
      ${actionBtn(s, "stop")}
      ${actionBtn(s, "restart")}
      ${actionBtn(s, "update")}
      ${actionBtn(s, "logs")}
      ${actionBtn(s, "files")}
      ${actionBtn(s, "down")}
    </div>`;

  el.querySelectorAll("[data-act]").forEach((b) =>
    b.addEventListener("click", () => onAction(s.name, b.dataset.act))
  );
  return el;
}

function actionBtn(s, act) {
  const icon = ACT_ICONS[act] || "";
  if (act === "logs" || act === "files") {
    const title = act === "logs" ? "Live logs" : "Browse & edit stack files";
    return `<button class="btn" data-act="${act}" title="${title}">${icon}${ACTION_LABELS[act]}</button>`;
  }
  const key = s.name + "|" + act;
  let disabled = false;
  if (act === "start") disabled = s.state === "running";
  if (act === "stop") disabled = s.running === 0;
  // Restart is never disabled: the server falls back to `up -d` when there
  // is nothing running, so it also starts a stopped stack.
  if (act === "down") disabled = s.containers === 0;
  const cls = act === "start" ? "btn primary" : act === "down" ? "btn danger down-btn" : "btn";
  const spin = busy.has(key) ? '<span class="spin"></span>' : "";
  return `<button class="${cls}" data-act="${act}" ${disabled ? "disabled" : ""} title="${esc(ACTION_TITLES[act] || act)}">${spin}${icon}${ACTION_LABELS[act]}</button>`;
}

/* Status word colors for single-state services. */
const SVC_STATE_CLASS = {
  running: "st-ok", healthy: "st-ok",
  exited: "st-bad", dead: "st-bad", removed: "st-bad", unhealthy: "st-bad",
  paused: "st-warn", restarting: "st-warn", starting: "st-warn", removing: "st-warn", created: "st-warn",
};

function renderService(sv) {
  const states = sv.states.length ? sv.states : ["idle"];
  // A single state reads better as a word; mixed states fall back to one
  // dot per container.
  const uniq = [...new Set(states)];
  let mid;
  if (uniq.length === 1) {
    const cls = SVC_STATE_CLASS[uniq[0]] || "st-idle";
    mid = `<span class="svc-state ${cls}">${esc(uniq[0])}</span>`;
  } else {
    mid = `<span class="svc-dots">${states
      .map((st) => `<span class="dot dot-${esc(st)}" title="${esc(st)}"></span>`)
      .join("")}</span>`;
  }
  const count = sv.containers ? `${sv.running}/${sv.containers}` : "—";
  return `<li class="svc" title="${esc(states.join(", "))}">
    <span class="svc-name${sv.defined ? "" : " dim"}" title="${esc(sv.name)}">${esc(sv.name)}</span>
    ${mid}
    <span class="svc-count">${count}</span>
  </li>`;
}

async function onAction(name, act) {
  if (act === "logs") return openLogs(name);
  if (act === "files") return openFiles(name);
  const key = name + "|" + act;
  if (busy.has(key)) return;
  // Down removes containers: never do that on a single stray click.
  if (act === "down") {
    const ok = await askConfirm({
      title: `Take down “${name}”?`,
      body: "This stops and removes the stack's containers. Named volumes and data are kept.",
      okLabel: "Take it down",
    });
    if (!ok) return;
  }
  busy.add(key);
  render();
  const label = ACTION_LABELS[act] || act;
  try {
    const r = await api(`/api/stacks/${encodeURIComponent(name)}/${act}`, { method: "POST" });
    const d = r.data || {};
    if (r.status !== 202 || !d.id) {
      throw new Error(d.output || d.error || `HTTP ${r.status}`);
    }
    const job = await waitForJob(d.id);
    if (job.status === "ok") {
      toast(`${label} “${name}” — ok`, "ok");
    } else {
      toast(`${label} “${name}” failed`, "error", job.output || "action failed");
    }
  } catch (e) {
    toast(`${label} “${name}” failed`, "error", String(e.message || e));
  } finally {
    busy.delete(key);
    refresh();
  }
}

// Actions run as background jobs (they can take minutes); poll until done.
const JOB_POLL_MS = 700;
const JOB_TIMEOUT_MS = 35 * 60 * 1000;

async function waitForJob(id) {
  const deadline = Date.now() + JOB_TIMEOUT_MS;
  for (;;) {
    const r = await api(`/api/jobs/${id}`);
    const j = r.data;
    if (!j || !j.id) throw new Error(`job ${id} not found`);
    if (j.status === "ok" || j.status === "failed") return j;
    if (Date.now() > deadline) {
      throw new Error(
        `no result after ${Math.round(JOB_TIMEOUT_MS / 60000)} min — the action may still be running`
      );
    }
    await new Promise((res) => setTimeout(res, JOB_POLL_MS));
  }
}

function toast(title, kind, details) {
  const box = $("toasts");
  const dur = kind === "error" ? 14000 : 5000;
  const t = document.createElement("div");
  t.className = `toast ${kind}`;
  const d = details ? `<details><summary>output</summary><pre>${esc(details)}</pre></details>` : "";
  // The bar mirrors the dismiss timer (and pauses with it on hover).
  t.innerHTML = `<div class="toast-title">${esc(title)}</div>${d}<div class="toast-bar" style="animation-duration:${dur}ms"></div>`;
  let closed = false;
  let remain = dur;
  let enterTs = 0;
  const dismiss = () => {
    if (closed) return;
    closed = true;
    t.classList.add("out");
    setTimeout(() => t.remove(), 200);
  };
  let timer = setTimeout(dismiss, dur);
  t.addEventListener("click", (e) => { if (!e.target.closest("details")) dismiss(); });
  t.addEventListener("mouseenter", () => {
    if (closed) return;
    enterTs = Date.now();
    clearTimeout(timer);
  });
  t.addEventListener("mouseleave", () => {
    if (closed) return;
    remain = Math.max(600, remain - (Date.now() - enterTs));
    timer = setTimeout(dismiss, remain);
  });
  box.appendChild(t);
  while (box.children.length > 4) box.firstChild.remove();
}

/* ---------- confirm dialog (destructive actions) ---------- */

let confirmResolve = null;

function confirmOpen() {
  return !$("confirm-overlay").classList.contains("hidden");
}

function askConfirm(opts) {
  // A second click while a dialog is open must not orphan the first promise.
  if (confirmResolve) return Promise.resolve(false);
  return new Promise((resolve) => {
    confirmResolve = resolve;
    $("confirm-title").textContent = opts.title;
    $("confirm-body").textContent = opts.body;
    $("confirm-ok").textContent = opts.okLabel || "Confirm";
    $("confirm-overlay").classList.remove("hidden");
    rememberFocus();
    focusDialog("confirm-overlay");
    // Focus lands on Cancel: the safe default for a destructive action.
    $("confirm-cancel").focus();
  });
}

function closeConfirm(result) {
  if (!confirmResolve) return;
  $("confirm-overlay").classList.add("hidden");
  const resolve = confirmResolve;
  confirmResolve = null;
  restoreFocus(null, null);
  resolve(result);
}

/* ---------- live logs ---------- */

const MAX_LOG_LINES = 5000; // client-side cap; oldest lines are dropped

function openLogs(name) {
  const stack = stacks.find((s) => s.name === name);
  if (!stack) return;
  logsStack = name;
  logsService = null;
  logFilterText = "";
  $("logs-filter").value = "";
  $("logs-title").textContent = name;
  $("logs-service").innerHTML =
    '<option value="">all services</option>' +
    stack.services.map((sv) => `<option value="${esc(sv.name)}">${esc(sv.name)}</option>`).join("");
  $("logs-overlay").classList.remove("hidden");
  rememberFocus();
  focusDialog("logs-overlay");
  startLogStream();
}

function startLogStream() {
  stopLogStream();
  if (!logsStack) return;
  // A fresh stream tails from the start: don't mix old and new output.
  logLines = [];
  logFollow = true;
  logPendingNew = 0;
  $("logs-body").textContent = "";
  updateLogsCount();
  updateJumpBtn();
  const params = new URLSearchParams({ tail: $("logs-tail").value });
  if (logsService) params.set("service", logsService);
  const es = new EventSource(`/api/stacks/${encodeURIComponent(logsStack)}/logs?${params.toString()}`);
  logsEs = es;
  es.onopen = () => { setLive(true); };
  es.onmessage = (e) => appendLog(e.data);
  es.addEventListener("done", () => {
    // The server-side `logs -f` exited (e.g. stopped project). Close
    // explicitly, or EventSource would reconnect and respawn it forever.
    es.close();
    if (logsEs === es) logsEs = null;
    setLive(false);
    $("logs-status").textContent = "stream ended";
  });
  es.onerror = () => {
    setLive(es.readyState === EventSource.OPEN);
    $("logs-status").textContent = es.readyState === EventSource.OPEN ? "" : "reconnecting…";
  };
}

function setLive(on) {
  $("logs-live").classList.toggle("on", on);
  if (on) $("logs-status").textContent = "";
}

function stopLogStream() {
  if (logsEs) { logsEs.close(); logsEs = null; }
  logQueue = [];
  setLive(false);
}

function closeLogs() {
  const name = logsStack;
  logsStack = null;
  logsService = null;
  stopLogStream();
  $("logs-overlay").classList.add("hidden");
  restoreFocus(name, "logs");
}

// Log lines are queued and flushed once per animation frame: a chatty service
// would otherwise force a full textContent re-layout per line.
let logQueue = [];
let logFlushPending = false;

function appendLog(line) {
  logQueue.push(line);
  if (logFlushPending) return;
  logFlushPending = true;
  requestAnimationFrame(flushLogs);
}

function flushLogs() {
  logFlushPending = false;
  if (!logQueue.length) return;
  const lines = logQueue;
  logQueue = [];
  for (const ln of lines) logLines.push(ln);
  if (logLines.length > MAX_LOG_LINES) {
    logLines.splice(0, logLines.length - MAX_LOG_LINES);
  }
  const visible = lines.filter(matchesLogFilter);
  if (visible.length) {
    const body = $("logs-body");
    if (logFollow) {
      body.textContent += visible.join("\n") + "\n";
      body.scrollTop = body.scrollHeight;
    } else {
      // Paused: keep the DOM untouched so the reading position never jumps;
      // the jump button offers the accumulated count instead.
      logPendingNew += visible.length;
    }
  }
  updateLogsCount();
  updateJumpBtn();
}

/* ----- log line filter ----- */

let logFilterText = "";

function matchesLogFilter(line) {
  return !logFilterText || line.toLowerCase().includes(logFilterText);
}

/* Rebuild the visible text from the line buffer (filter change, or resuming
   the follow after a pause buffered new lines out of sight). */
function rerenderLogs() {
  const visible = logLines.filter(matchesLogFilter);
  const body = $("logs-body");
  body.textContent = visible.length ? visible.join("\n") + "\n" : "";
  if (logFollow) body.scrollTop = body.scrollHeight;
  updateLogsCount();
}

function updateLogsCount() {
  const n = logLines.length;
  $("logs-count").textContent = n ? `${n.toLocaleString()} line${n === 1 ? "" : "s"}` : "";
}

/* ----- log follow / jump-to-latest ----- */

function updateJumpBtn() {
  const btn = $("logs-jump");
  btn.classList.toggle("hidden", logFollow);
  if (!logFollow) {
    $("logs-jump-label").textContent = logPendingNew
      ? `Jump to latest · ${logPendingNew > 999 ? "999+" : logPendingNew} new`
      : "Jump to latest";
  }
}

function resumeLogFollow() {
  logFollow = true;
  logPendingNew = 0;
  rerenderLogs();
  updateJumpBtn();
}

/* ---------- file browser / editor ---------- */

const COMPOSE_NAMES = new Set(["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml"]);

let filesStack = null;
let currentFile = null; // { path, isText, size, mtimeMs, content }
let editing = false;
let dirty = false;
let fileLoadSeq = 0; // guards against out-of-order responses

function fmtSize(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function filesOpen() {
  return !$("files-overlay").classList.contains("hidden");
}

async function openFiles(name) {
  filesStack = name;
  currentFile = null;
  setEditing(false);
  setDirty(false);
  $("files-title").textContent = name;
  $("files-meta").textContent = "";
  $("files-overlay").classList.remove("hidden");
  rememberFocus();
  focusDialog("files-overlay");
  await loadFileList();
}

/* Per-type icon for the file list: compose files, dotenv files, and generic
   text/binary files get distinct glyphs so the sidebar is scannable. */
function fileIconHtml(name, isText) {
  const lower = name.toLowerCase();
  let cls = "ficon";
  let svg;
  if (COMPOSE_NAMES.has(lower)) {
    cls += " ficon-compose";
    svg = '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M4 6h16M4 12h16M4 18h10"/></svg>';
  } else if (lower === ".env" || lower.startsWith(".env.")) {
    cls += " ficon-env";
    svg = '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="7.5" cy="15.5" r="4.5"/><path d="m10.7 12.3 8.3-8.3"/><path d="m16.5 5.5 3 3"/></svg>';
  } else if (isText) {
    svg = '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M13 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9Z"/><path d="M13 2v7h7"/><path d="M9 13h6"/><path d="M9 17h6"/></svg>';
  } else {
    svg = '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M13 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9Z"/><path d="M13 2v7h7"/></svg>';
  }
  return `<span class="${cls}" aria-hidden="true">${svg}</span>`;
}

async function loadFileList() {
  const listEl = $("files-list");
  listEl.innerHTML = '<div class="file-item"><span class="file-path">loading…</span></div>';
  const r = await api(`/api/stacks/${encodeURIComponent(filesStack)}/files`);
  const d = r.data || {};
  if (!r.data || !d.ok || !Array.isArray(d.files)) {
    listEl.innerHTML = "";
    showNotice(d.error || `could not list files (HTTP ${r.status})`);
    return;
  }
  if (!d.files.length) {
    listEl.innerHTML = "";
    showNotice("This stack directory is empty.");
    return;
  }
  listEl.innerHTML = "";
  for (const f of d.files) {
    const base = f.path.split("/").pop();
    const dir = f.path.includes("/") ? f.path.slice(0, f.path.lastIndexOf("/") + 1) : "";
    const item = document.createElement("button");
    item.className = "file-item" + (f.is_text ? "" : " binary");
    item.dataset.path = f.path;
    item.title = f.is_text ? f.path : `${f.path} — does not look like a text file`;
    item.innerHTML =
      fileIconHtml(base, f.is_text) +
      `<span class="file-path">${dir ? `<span class="fdir">${esc(dir)}</span>` : ""}${esc(base)}</span>` +
      `<span class="file-size">${f.is_text ? fmtSize(f.size) : "binary"}</span>`;
    item.addEventListener("click", () => selectFile(f.path));
    listEl.appendChild(item);
  }
  markActiveFile();
  // Only pick a default selection when nothing is open (fresh open); after
  // e.g. a save the list is refreshed but the current file stays selected.
  if (currentFile && d.files.some((f) => f.path === currentFile.path)) return;
  // Default selection: the stack's compose file, else the first text file.
  const compose = d.files.find((f) => COMPOSE_NAMES.has(f.path.split("/").pop().toLowerCase()));
  const target = compose || d.files.find((f) => f.is_text);
  if (target) await selectFile(target.path);
  else showNotice("No text files found in this stack directory.");
}

function markActiveFile() {
  document.querySelectorAll("#files-list .file-item").forEach((el) => {
    el.classList.toggle("active", Boolean(currentFile) && el.dataset.path === currentFile.path);
  });
}

async function selectFile(path) {
  if (editing && dirty && !confirm("Discard unsaved changes?")) return;
  setEditing(false);
  setDirty(false);
  markActiveFileTemp(path);
  const seq = ++fileLoadSeq;
  const r = await api(`/api/stacks/${encodeURIComponent(filesStack)}/file?path=${encodeURIComponent(path)}`);
  if (seq !== fileLoadSeq || !filesOpen()) return; // superseded
  const d = r.data || {};
  if (!d.ok) {
    currentFile = null;
    markActiveFile();
    showNotice(d.error || `HTTP ${r.status}`);
    return;
  }
  $("files-title").textContent = `${filesStack} / ${path}`;
  if (!d.is_text) {
    currentFile = { path, isText: false, size: d.size, content: null };
    $("files-meta").textContent = fmtSize(d.size);
    $("files-edit").disabled = true;
    showNotice(`“${path}” does not look like a text file — nothing to preview or edit.`, "binary");
    return;
  }
  currentFile = { path, isText: true, size: d.size, mtimeMs: d.mtime_ms, content: d.content };
  $("files-meta").textContent = fmtSize(d.size);
  $("files-edit").disabled = false;
  hideNotice();
  renderEditor(d.content);
  setViewMode();
}

function markActiveFileTemp(path) {
  document.querySelectorAll("#files-list .file-item").forEach((el) => {
    el.classList.toggle("active", el.dataset.path === path);
  });
}

let highlightTimer = null;

function renderEditor(text) {
  clearTimeout(highlightTimer);
  const lang = DOCKRS_HL.langFor(currentFile ? currentFile.path : "");
  // Trailing newline keeps <pre> and <textarea> the same height when the
  // content ends with "\n".
  $("editor-hl").innerHTML = DOCKRS_HL.highlight(text, lang) + "\n";
  renderGutter(text);
  updateCurrentLine();
}

/* ----- editor line numbers ----- */

const GUTTER_MAX_LINES = 50000; // safety valve; bigger files skip numbers

function renderGutter(text) {
  const g = $("editor-gutter");
  const count = text.split("\n").length;
  if (count > GUTTER_MAX_LINES) {
    g.innerHTML = "";
    return;
  }
  let html = "";
  for (let i = 1; i <= count; i++) html += `<div class="ln">${i}</div>`;
  g.innerHTML = html;
}

/* Highlight the line the caret is on (edit mode only). */
function updateCurrentLine() {
  const g = $("editor-gutter");
  const prev = g.querySelector(".ln.cur");
  if (prev) prev.classList.remove("cur");
  if (!editing) return;
  const ta = $("editor-ta");
  const pos = ta.selectionStart || 0;
  let line = 1;
  for (let i = 0; i < pos; i++) if (ta.value.charCodeAt(i) === 10) line++;
  const el = g.children[line - 1];
  if (el) el.classList.add("cur");
}

// Re-highlighting the whole file on every keystroke stutters near the 1 MiB
// cap, so typing schedules a highlight pass shortly after input stops.
function scheduleHighlight(text) {
  clearTimeout(highlightTimer);
  highlightTimer = setTimeout(() => renderEditor(text), 150);
}

function showNotice(msg, kind) {
  const el = $("files-notice");
  const icon =
    kind === "binary"
      ? '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M12 9v4m0 4h.01"/><path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z"/></svg>'
      : '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M13 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9Z"/><path d="M13 2v7h7"/></svg>';
  el.innerHTML = `<div><div class="notice-icon">${icon}</div><div>${esc(msg)}</div></div>`;
  el.classList.remove("hidden");
  $("editor-host").classList.add("hidden");
}

function hideNotice() {
  $("files-notice").classList.add("hidden");
  $("editor-host").classList.remove("hidden");
}

/* ----- view / edit modes ----- */

function setViewMode() {
  editing = false;
  $("editor-host").classList.add("view");
  $("editor-ta").classList.add("hidden");
  $("files-edit").classList.remove("hidden");
  $("files-save").classList.add("hidden");
  $("files-cancel").classList.add("hidden");
  $("files-edit").disabled = !currentFile || !currentFile.isText;
  updateCurrentLine();
}

function setEditing(on) {
  editing = on;
  if (on) {
    $("editor-host").classList.remove("view");
    $("editor-ta").classList.remove("hidden");
    $("files-edit").classList.add("hidden");
    $("files-save").classList.remove("hidden");
    $("files-cancel").classList.remove("hidden");
    setTimeout(() => {
      $("editor-ta").focus();
      updateCurrentLine();
    }, 0);
  } else {
    setViewMode();
  }
}

function setDirty(d) {
  dirty = d;
  $("files-dirty").classList.toggle("hidden", !d);
}

async function saveCurrent() {
  if (!editing || !currentFile || !currentFile.isText) return;
  const content = $("editor-ta").value;
  const saveBtn = $("files-save");
  saveBtn.disabled = true;
  try {
    const r = await api(`/api/stacks/${encodeURIComponent(filesStack)}/file`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      // Send the mtime we loaded the file with: if it changed on disk since,
      // the server rejects the save instead of clobbering someone else's edit.
      body: JSON.stringify({ path: currentFile.path, content, mtime_ms: currentFile.mtimeMs }),
    });
    const d = r.data || {};
    if (r.status < 300 && d.ok) {
      toast(`Saved “${currentFile.path}”`, "ok");
      currentFile.content = content;
      currentFile.size = d.size || content.length;
      currentFile.mtimeMs = d.mtime_ms; // new baseline for the next save
      setDirty(false);
      setEditing(false);
      renderEditor(content);
      $("files-meta").textContent = fmtSize(currentFile.size);
      loadFileList(); // refresh sizes in the sidebar
    } else if (d.code === "mtime_conflict") {
      // Keep the edits in the textarea; the user decides what to do.
      toast(
        `“${currentFile.path}” changed on disk`,
        "error",
        "Reload the file to see the new version (your edits are still in the editor)."
      );
    } else {
      toast(`Save failed`, "error", d.error || `HTTP ${r.status}`);
    }
  } catch (e) {
    toast("Save failed", "error", String(e));
  } finally {
    saveBtn.disabled = false;
  }
}

function closeFiles() {
  if (editing && dirty && !confirm("Discard unsaved changes?")) return;
  const name = filesStack;
  filesStack = null;
  currentFile = null;
  setEditing(false);
  setDirty(false);
  fileLoadSeq++;
  $("files-overlay").classList.add("hidden");
  restoreFocus(name, "files");
}

/* ----- editor wiring ----- */

(function initEditor() {
  const ta = $("editor-ta");
  const hl = $("editor-hl");
  const gutter = $("editor-gutter");

  ta.addEventListener("input", () => {
    if (!currentFile) return;
    setDirty(ta.value !== currentFile.content);
    scheduleHighlight(ta.value);
    updateCurrentLine();
  });

  // Caret position changes (clicks, arrows, selection) move the line marker.
  ["click", "keyup", "focus", "select"].forEach((ev) =>
    ta.addEventListener(ev, updateCurrentLine)
  );

  ta.addEventListener("scroll", () => {
    hl.scrollTop = ta.scrollTop;
    hl.scrollLeft = ta.scrollLeft;
    gutter.scrollTop = ta.scrollTop;
  });

  // Read-only view: the <pre> owns the scrolling, so mirror it to the gutter.
  hl.addEventListener("scroll", () => {
    gutter.scrollTop = hl.scrollTop;
  });

  ta.addEventListener("keydown", (e) => {
    if (e.key === "Tab") {
      e.preventDefault();
      const { selectionStart: s, selectionEnd: en, value } = ta;
      ta.value = value.slice(0, s) + "  " + value.slice(en);
      ta.selectionStart = ta.selectionEnd = s + 2;
      ta.dispatchEvent(new Event("input"));
    } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      saveCurrent();
    }
  });

  $("files-edit").addEventListener("click", () => {
    if (currentFile && currentFile.isText) {
      ta.value = currentFile.content;
      setDirty(false);
      renderEditor(ta.value);
      setEditing(true);
    }
  });
  $("files-save").addEventListener("click", saveCurrent);
  $("files-cancel").addEventListener("click", () => {
    if (!currentFile) return;
    ta.value = currentFile.content;
    setDirty(false);
    renderEditor(ta.value);
    setEditing(false);
  });
  $("files-close").addEventListener("click", closeFiles);
  $("files-overlay").addEventListener("click", (e) => {
    if (e.target === e.currentTarget) closeFiles();
  });
})();

/* ---------- theme ---------- */

const THEME_KEY = "dockrs-theme";

function currentTheme() {
  return document.documentElement.dataset.theme === "light" ? "light" : "dark";
}

function applyTheme(theme, persist) {
  document.documentElement.dataset.theme = theme;
  const btn = $("theme-toggle");
  // Show the icon of the theme you'd switch *to*.
  const toDark = theme === "light";
  btn.innerHTML = toDark ? MOON_SVG : SUN_SVG;
  const label = toDark ? "Switch to dark theme" : "Switch to light theme";
  btn.title = label;
  btn.setAttribute("aria-label", label);
  if (persist) {
    try { localStorage.setItem(THEME_KEY, theme); } catch {}
  }
}

/* ---------- dialog focus management ---------- */

// Focusable elements inside a dialog. Queried on every Tab press so the trap
// follows the current view/edit mode (hidden elements are filtered below).
const DIALOG_FOCUSABLE =
  'button:not([disabled]), select, input, textarea, [tabindex]:not([tabindex="-1"])';

let lastFocus = null; // element that opened the dialog; restored on close

function logsOpen() {
  return !$("logs-overlay").classList.contains("hidden");
}

// The topmost open overlay — confirm sits above files, files above logs,
// matching the Escape order.
function openDialogOverlay() {
  if (confirmOpen()) return $("confirm-overlay");
  if (filesOpen()) return $("files-overlay");
  if (logsOpen()) return $("logs-overlay");
  return null;
}

function rememberFocus() {
  lastFocus = document.activeElement;
}

// Cards are re-rendered on every poll, so the button that opened a dialog is
// usually detached by close time; re-find the equivalent button instead.
function restoreFocus(stack, act) {
  let target =
    stack && act
      ? document.querySelector(
          `#grid [data-stack="${CSS.escape(stack)}"] [data-act="${act}"]`
        )
      : null;
  if (!target && lastFocus && lastFocus.isConnected) target = lastFocus;
  lastFocus = null;
  if (target && !target.disabled) target.focus();
}

function dialogPanel(overlay) {
  return overlay.querySelector('[role="dialog"], [role="alertdialog"]');
}

function focusDialog(overlayId) {
  const panel = dialogPanel($(overlayId));
  if (panel) panel.focus();
}

// Keep Tab inside the open dialog — aria-modal promises focus never escapes.
// The editor textarea owns Tab for indentation, so it is never trapped.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Tab") return;
  const overlay = openDialogOverlay();
  if (!overlay) return;
  if (document.activeElement === $("editor-ta")) return;
  const panel = dialogPanel(overlay);
  const items = Array.from(panel.querySelectorAll(DIALOG_FOCUSABLE)).filter(
    (el) => el.offsetParent !== null // display:none elements can't take focus
  );
  if (!items.length) return;
  const first = items[0];
  const last = items[items.length - 1];
  const active = document.activeElement;
  const escaped = !panel.contains(active);
  if (e.shiftKey ? active === first || escaped : active === last || escaped) {
    e.preventDefault();
    (e.shiftKey ? last : first).focus();
  }
});

/* ---------- global keys ---------- */

function isTyping() {
  const a = document.activeElement;
  return Boolean(
    a && (a.tagName === "INPUT" || a.tagName === "TEXTAREA" || a.tagName === "SELECT" || a.isContentEditable)
  );
}

document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    if (confirmOpen()) closeConfirm(false);
    else if (filesOpen()) closeFiles();
    else if (logsOpen()) closeLogs();
    return;
  }
  if (openDialogOverlay() || isTyping() || e.metaKey || e.ctrlKey || e.altKey) return;
  if (e.key === "/") {
    // Quick "filter the stacks" without reaching for the mouse.
    e.preventDefault();
    const s = $("search");
    s.focus();
    s.select();
  } else if (e.key.toLowerCase() === "r") {
    refresh();
  }
});

/* ---------- wiring ---------- */

$("refresh").addEventListener("click", refresh);
$("banner-retry").addEventListener("click", refresh);
$("theme-toggle").addEventListener("click", () =>
  applyTheme(currentTheme() === "light" ? "dark" : "light", true)
);

$("search").addEventListener("input", (e) => {
  searchQuery = e.target.value;
  render();
});
$("search").addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.target.value = "";
    searchQuery = "";
    render();
    e.target.blur();
  }
});

$("confirm-cancel").addEventListener("click", () => closeConfirm(false));
$("confirm-ok").addEventListener("click", () => closeConfirm(true));
$("confirm-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeConfirm(false);
});

$("logs-close").addEventListener("click", closeLogs);
$("logs-clear").addEventListener("click", () => {
  logLines = [];
  logQueue = [];
  logPendingNew = 0;
  $("logs-body").textContent = "";
  updateLogsCount();
  updateJumpBtn();
});
$("logs-copy").addEventListener("click", () => {
  navigator.clipboard
    .writeText($("logs-body").textContent)
    .then(
      () => toast("Log copied to clipboard", "ok"),
      (err) => toast("Copy failed", "error", String((err && err.message) || err))
    );
});
$("logs-filter").addEventListener("input", (e) => {
  logFilterText = e.target.value.trim().toLowerCase();
  rerenderLogs();
});
$("logs-wrap").addEventListener("click", () => {
  const body = $("logs-body");
  body.classList.toggle("nowrap");
  const wrapOn = !body.classList.contains("nowrap");
  const btn = $("logs-wrap");
  btn.classList.toggle("on", wrapOn);
  btn.setAttribute("aria-pressed", String(wrapOn));
});
$("logs-jump").addEventListener("click", resumeLogFollow);
// Scrolling to the bottom resumes following; scrolling away pauses it (and
// surfaces the jump button) so reading is never yanked back down.
$("logs-body").addEventListener("scroll", () => {
  const body = $("logs-body");
  const atBottom = body.scrollHeight - body.scrollTop - body.clientHeight < 40;
  if (atBottom && !logFollow) resumeLogFollow();
  else if (!atBottom && logFollow) {
    logFollow = false;
    updateJumpBtn();
  }
});
$("logs-tail").addEventListener("change", startLogStream);
$("logs-service").addEventListener("change", (e) => { logsService = e.target.value || null; startLogStream(); });
$("logs-overlay").addEventListener("click", (e) => { if (e.target === e.currentTarget) closeLogs(); });

/* ---------- init ---------- */

applyTheme(currentTheme(), false);
renderSkeletons();
refresh();
// Pause polling while the tab is hidden (browsers throttle its timers
// anyway) and catch up as soon as it becomes visible again.
setInterval(() => {
  if (!document.hidden) refresh();
}, POLL_MS);
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) refresh();
});
setInterval(updateMeta, 1000);