"use strict";

const POLL_MS = 4000;
const ACTION_LABELS = { start: "Start", stop: "Stop", restart: "Restart", update: "Update", down: "Down" };
const ACTION_TITLES = {
  start: "up -d (create + start)",
  stop: "stop containers",
  restart: "restart containers",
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
  const res = await fetch(path, opts);
  const ct = res.headers.get("content-type") || "";
  const data = ct.includes("application/json") ? await res.json() : await res.text();
  return { status: res.status, data };
}

async function refresh() {
  try {
    const [h, r] = await Promise.all([api("/api/health"), api("/api/stacks")]);
    composeAvailable = Boolean(h.data && h.data.compose);
    stacks = Array.isArray(r.data) ? r.data : [];
    lastUpdated = new Date();
  } catch (e) {
    composeAvailable = false;
    stacks = [];
    lastUpdated = null;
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
  if (act === "stop" || act === "restart") disabled = s.running === 0;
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
  const key = name + "|" + act;
  if (busy.has(key)) return;
  busy.add(key);
  render();
  const label = ACTION_LABELS[act] || act;
  try {
    const r = await api(`/api/stacks/${encodeURIComponent(name)}/${act}`, { method: "POST" });
    const d = r.data || {};
    if (r.status < 300 && d.ok) {
      toast(`${label} “${name}” — ok`, "ok");
    } else {
      toast(`${label} “${name}” failed`, "error", d.output || `HTTP ${r.status}`);
    }
  } catch (e) {
    toast(`${label} “${name}” failed`, "error", String(e));
  } finally {
    busy.delete(key);
    refresh();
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
  startLogStream();
}

function startLogStream() {
  stopLogStream();
  if (!logsStack) return;
  const params = new URLSearchParams({ tail: $("logs-tail").value });
  if (logsService) params.set("service", logsService);
  const es = new EventSource(`/api/stacks/${encodeURIComponent(logsStack)}/logs?${params.toString()}`);
  logsEs = es;
  es.onopen = () => { setLive(true); };
  es.onmessage = (e) => appendLog(e.data);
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
  setLive(false);
}

function closeLogs() {
  logsStack = null;
  logsService = null;
  stopLogStream();
  $("logs-overlay").classList.add("hidden");
}

function appendLog(line) {
  const body = $("logs-body");
  logsAtBottom = body.scrollHeight - body.scrollTop - body.clientHeight < 60;
  body.textContent += line + "\n";
  if (body.textContent.length > 400000) body.textContent = body.textContent.slice(-400000);
  if (logsAtBottom) body.scrollTop = body.scrollHeight;
}

/* ---------- wiring ---------- */

$("refresh").addEventListener("click", refresh);
$("logs-close").addEventListener("click", closeLogs);
$("logs-clear").addEventListener("click", () => { $("logs-body").textContent = ""; });
$("logs-copy").addEventListener("click", () => navigator.clipboard.writeText($("logs-body").textContent));
$("logs-tail").addEventListener("change", startLogStream);
$("logs-service").addEventListener("change", (e) => { logsService = e.target.value || null; startLogStream(); });
$("logs-overlay").addEventListener("click", (e) => { if (e.target === e.currentTarget) closeLogs(); });
document.addEventListener("keydown", (e) => { if (e.key === "Escape") closeLogs(); });

refresh();
setInterval(refresh, POLL_MS);
setInterval(updateMeta, 1000);
