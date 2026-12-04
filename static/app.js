"use strict";

const POLL_MS = 4000;
const ACTION_LABELS = { start: "Start", stop: "Stop", restart: "Restart", update: "Update", down: "Down" };
const ACTION_TITLES = {
  start: "up -d (create + start)",
  stop: "stop containers",
  restart: "restart containers (starts the stack if it is stopped)",
  update: "pull, then up -d --build (recreate changed)",
  down: "stop & remove containers (volumes kept)",
};

let stacks = [];
let lastUpdated = null;
let composeAvailable = null; // null = unknown yet
const busy = new Set(); // "name|action"

let logsStack = null;
let logsService = null;
let logsEs = null;
let logsAtBottom = true;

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
    stacks = Array.isArray(r.data) ? r.data : [];
    lastUpdated = new Date();
  } catch (e) {
    composeAvailable = false;
    stacks = [];
    lastUpdated = null;
  } finally {
    refreshing = false;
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
  grid.innerHTML = "";
  for (const s of stacks) grid.appendChild(renderCard(s));
  $("empty").classList.toggle("hidden", stacks.length > 0);
  $("no-docker").classList.toggle("hidden", composeAvailable !== false);
  updateMeta();
}

function updateMeta() {
  $("meta").textContent = lastUpdated
    ? `${stacks.length} stack${stacks.length === 1 ? "" : "s"} · updated ${ago(lastUpdated)}`
    : "loading…";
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
  const services = s.services.length
    ? s.services.map(renderService).join("")
    : '<li class="svc"><span class="svc-name dim">no services discovered</span><span class="svc-dots"></span><span class="svc-count"></span></li>';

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
      ${actionBtn(s, "down")}
      <button class="btn logs-btn" data-act="logs" title="Live logs">
        <svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>
        Logs
      </button>
      <button class="btn" data-act="files" title="Browse & edit stack files">
        <svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/></svg>
        Files
      </button>
    </div>`;

  el.querySelectorAll("[data-act]").forEach((b) =>
    b.addEventListener("click", () => onAction(s.name, b.dataset.act))
  );
  return el;
}

function actionBtn(s, act) {
  const key = s.name + "|" + act;
  let disabled = false;
  if (act === "start") disabled = s.state === "running";
  if (act === "stop") disabled = s.running === 0;
  // Restart is never disabled: the server falls back to `up -d` when there
  // is nothing running, so it also starts a stopped stack.
  if (act === "down") disabled = s.containers === 0;
  const cls = act === "start" ? "btn primary" : act === "down" ? "btn danger" : "btn";
  const spin = busy.has(key) ? '<span class="spin"></span>' : "";
  return `<button class="${cls}" data-act="${act}" ${disabled ? "disabled" : ""} title="${esc(ACTION_TITLES[act] || act)}">${spin}${ACTION_LABELS[act]}</button>`;
}

function renderService(sv) {
  const dots = (sv.states.length ? sv.states : ["idle"]).map(
    (st) => `<span class="dot dot-${esc(st)}" title="${esc(st)}"></span>`
  ).join("");
  const count = sv.containers ? `${sv.running}/${sv.containers}` : "—";
  return `<li class="svc">
    <span class="svc-name${sv.defined ? "" : " dim"}" title="${esc(sv.name)}">${esc(sv.name)}</span>
    <span class="svc-dots">${dots}</span>
    <span class="svc-count">${count}</span>
  </li>`;
}

async function onAction(name, act) {
  if (act === "logs") return openLogs(name);
  if (act === "files") return openFiles(name);
  const key = name + "|" + act;
  if (busy.has(key)) return;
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
  const t = document.createElement("div");
  t.className = `toast ${kind}`;
  const d = details ? `<details><summary>output</summary><pre>${esc(details)}</pre></details>` : "";
  t.innerHTML = `<div class="toast-title">${esc(title)}</div>${d}`;
  let closed = false;
  const dismiss = () => {
    if (closed) return;
    closed = true;
    t.classList.add("out");
    setTimeout(() => t.remove(), 200);
  };
  t.addEventListener("click", (e) => { if (!e.target.closest("details")) dismiss(); });
  box.appendChild(t);
  while (box.children.length > 4) box.firstChild.remove();
  setTimeout(dismiss, kind === "error" ? 14000 : 5000);
}

/* ---------- live logs ---------- */

function openLogs(name) {
  const stack = stacks.find((s) => s.name === name);
  if (!stack) return;
  logsStack = name;
  logsService = null;
  $("logs-title").textContent = name;
  $("logs-service").innerHTML =
    '<option value="">all services</option>' +
    stack.services.map((sv) => `<option value="${esc(sv.name)}">${esc(sv.name)}</option>`).join("");
  $("logs-body").textContent = "";
  $("logs-overlay").classList.remove("hidden");
  rememberFocus();
  focusDialog("logs-overlay");
  startLogStream();
}

function startLogStream() {
  stopLogStream();
  if (!logsStack) return;
  // A fresh stream tails from the start: don't mix old and new output.
  $("logs-body").textContent = "";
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
  const body = $("logs-body");
  logsAtBottom = body.scrollHeight - body.scrollTop - body.clientHeight < 60;
  const text = logQueue.join("\n") + "\n";
  logQueue = [];
  body.textContent += text;
  if (body.textContent.length > 400000) body.textContent = body.textContent.slice(-400000);
  if (logsAtBottom) body.scrollTop = body.scrollHeight;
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
    const item = document.createElement("button");
    item.className = "file-item" + (f.is_text ? "" : " binary");
    item.dataset.path = f.path;
    item.title = f.is_text ? f.path : `${f.path} — does not look like a text file`;
    item.innerHTML =
      `<span class="file-path">${esc(base)}${COMPOSE_NAMES.has(base.toLowerCase()) ? " ★" : ""}</span>` +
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
}

function setEditing(on) {
  editing = on;
  if (on) {
    $("editor-host").classList.remove("view");
    $("editor-ta").classList.remove("hidden");
    $("files-edit").classList.add("hidden");
    $("files-save").classList.remove("hidden");
    $("files-cancel").classList.remove("hidden");
    setTimeout(() => $("editor-ta").focus(), 0);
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

  ta.addEventListener("input", () => {
    if (!currentFile) return;
    setDirty(ta.value !== currentFile.content);
    scheduleHighlight(ta.value);
  });

  ta.addEventListener("scroll", () => {
    hl.scrollTop = ta.scrollTop;
    hl.scrollLeft = ta.scrollLeft;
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

/* ---------- dialog focus management ---------- */

// Focusable elements inside a dialog. Queried on every Tab press so the trap
// follows the current view/edit mode (hidden elements are filtered below).
const DIALOG_FOCUSABLE =
  'button:not([disabled]), select, textarea, [tabindex]:not([tabindex="-1"])';

let lastFocus = null; // element that opened the dialog; restored on close

function logsOpen() {
  return !$("logs-overlay").classList.contains("hidden");
}

// The topmost open overlay — files sits above logs, matching Escape order.
function openDialogOverlay() {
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

function focusDialog(overlayId) {
  const panel = $(overlayId).querySelector('[role="dialog"]');
  if (panel) panel.focus();
}

// Keep Tab inside the open dialog — aria-modal promises focus never escapes.
// The editor textarea owns Tab for indentation, so it is never trapped.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Tab") return;
  const overlay = openDialogOverlay();
  if (!overlay) return;
  if (document.activeElement === $("editor-ta")) return;
  const panel = overlay.querySelector('[role="dialog"]');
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

/* ---------- wiring ---------- */

$("refresh").addEventListener("click", refresh);
$("logs-close").addEventListener("click", closeLogs);
$("logs-clear").addEventListener("click", () => { $("logs-body").textContent = ""; });
$("logs-copy").addEventListener("click", () => navigator.clipboard.writeText($("logs-body").textContent));
$("logs-tail").addEventListener("change", startLogStream);
$("logs-service").addEventListener("change", (e) => { logsService = e.target.value || null; startLogStream(); });
$("logs-overlay").addEventListener("click", (e) => { if (e.target === e.currentTarget) closeLogs(); });
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape") return;
  if (filesOpen()) closeFiles();
  else if (logsOpen()) closeLogs();
});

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
