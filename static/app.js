"use strict";

// The status/usage endpoints answer from the server's background collectors
// (memory reads, ~1 ms), and the grid renders keyed with in-place updates, so
// polling is cheap: run at the collector's own 2 s cadence for fresher state.
const POLL_MS = 2000;
// Health (compose presence + version) changes about as often as a Docker
// install does — it gets its own slow timer, not every stack poll.
const HEALTH_POLL_MS = 30000;
const ACTION_LABELS = { start: "Start", stop: "Stop", restart: "Restart", update: "Update", build: "Build", down: "Down", logs: "Logs", files: "Files", term: "Terminal" };
const ACTION_TITLES = {
  start: "up -d (create + start)",
  stop: "stop containers",
  restart: "restart containers (starts it if stopped)",
  update: "pull, then up -d --build (recreate changed) — pull-only when stopped",
  build: "build images (docker compose build)",
  down: "stop & remove containers (volumes kept)",
};

/* Per-service actions: the same verbs as the stack-level buttons, scoped
   to one service (the server never touches dependencies or the rest of
   the stack). Rendered as small ghost icon buttons inside each detail-page
   service chip and on hover over the overview cards' service rows. */
const SVC_ACTIONS = ["start", "stop", "restart"];
const SVC_ACTION_TITLES = {
  start: "start this service (dependencies untouched)",
  stop: "stop this service",
  restart: "restart this service (starts it if stopped)",
};

/* The hammer, shared by the Build action button and the small marker on
   buildable service rows (same icon, two sizes). */
const HAMMER_PATHS = '<path d="m15 12-8.373 8.373a1 1 0 1 1-3-3L12 9"/><path d="m18 15 4-4"/><path d="m21.5 11.5-1.914-1.914A2 2 0 0 1 19 8.172V7l-2.26-2.26a6 6 0 0 0-4.202-1.756L9 2.96l.92.82A6.18 6.18 0 0 1 12 8.4V10l2 2h1.172a2 2 0 0 1 1.414.586L18.5 14.5"/>';

/* Small inline icons for the action buttons (stroke = currentColor). */
const ACT_ICONS = {
  start: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 4 14 8-14 8Z"/></svg>',
  stop: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>',
  restart: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>',
  update: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M5 21h14"/></svg>',
  build: `<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${HAMMER_PATHS}</svg>`,
  down: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M10 11v6M14 11v6"/></svg>',
  logs: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>',
  files: '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/></svg>',
};

/* The buildable marker for service rows — same hammer, smaller and faint. */
const SVC_BUILD_SVG = `<svg viewBox="0 0 24 24" width="10" height="10" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${HAMMER_PATHS}</svg>`;

/* The terminal's prompt glyph (❯ over its cursor), for the service chip's
   attach button. */
const TERM_ICON = '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m5 8 4 4-4 4"/><path d="M13 16h6"/></svg>';

const SUN_SVG = '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>';
const MOON_SVG = '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/></svg>';

/* Tiny icons for the card's usage row (stroke = currentColor). */
const CPU_ICON = '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><rect x="5" y="5" width="14" height="14" rx="2"/><rect x="9.5" y="9.5" width="5" height="5"/><path d="M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3"/></svg>';
const MEM_ICON = '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><rect x="3" y="7" width="18" height="10" rx="1.5"/><path d="M7 17v3M12 17v3M17 17v3M7 7V4M12 7V4M17 7V4"/></svg>';

let stacks = [];
let lastUpdated = null;
let composeAvailable = null; // null = unknown yet
let composeVersion = null;   // full version string from /api/health
// Where dockrs itself runs (from /api/health): the stack and service of the
// container dockrs is running in, null when it runs outside a container or
// that can't be resolved. Drives the "this takes dockrs offline" warnings
// and the self-update flow (see onAction).
let selfStack = null;
let selfService = null;
let apiFailed = false;       // last refresh could not reach the server at all
let statusUnavailable = false; // server reachable but the status list is a 503: the Docker daemon or compose is down
let loadedOnce = false;      // first refresh finished → drop the skeletons
let searchQuery = "";
const busy = new Set(); // "name|action"

let logsStack = null;
let logsService = null;
let logsEs = null;
// Received log entries, capped (source for filter/re-render). Each is
// { action, text }: action true marks a line of stack-action output
// (docker compose progress) rendered as a styled inline entry, false a
// container log line. Both kinds share one stream, interleaved in
// arrival order — the action's output reads where it happened.
let logEntries = [];
let logFollow = true;   // auto-scroll to the newest line
let logPendingNew = 0;  // lines received while not following
// idle | waiting | streaming — see startLogStream / renderDetail.
// "waiting" means the hash names a stack that isn't in the poll data yet;
// the stream starts once it appears (and never spins against a 404).
// The stream never ends server-side (action output flows even with no
// containers running), so there is no "ended" phase.
let logsPhase = "idle";
// Manual reconnect backoff for when the EventSource reaches CLOSED — a
// terminal failure the browser will not retry on its own (see startLogStream).
// logRetryTimer is null while no retry is pending.
let logRetryTimer = null;
let logRetryDelay = 1000;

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

/* ---------- routing (hash-based; the server keeps serving static files) ---------- */

// "#/" is the overview grid, "#/stack/<name>" the stack's detail page. An
// optional "?svc=<name>" deep-links the detail page's log filter to one
// service — where the overview's row menu points its "Logs of …" item.
const route = { view: "overview", stack: null, svc: null };

function parseHash() {
  // The disk page is a plain hash route; anything else under "#/stack/" is
  // a stack (a stack named "disk" lives at "#/stack/disk", never here).
  if (location.hash === "#/disk") return { view: "disk", stack: null, svc: null };
  const m = location.hash.match(/^#\/stack\/([^?]+)(?:\?(.*))?$/);
  if (!m) return { view: "overview", stack: null, svc: null };
  // URLSearchParams does the percent-decoding; links always encode the
  // stack name, so a literal "?" in the hash is always our own separator.
  const svc = new URLSearchParams(m[2] || "").get("svc") || null;
  try {
    return { view: "detail", stack: decodeURIComponent(m[1]), svc };
  } catch {
    return { view: "detail", stack: m[1], svc }; // malformed percent-encoding
  }
}

function stackHref(name) {
  return `#/stack/${encodeURIComponent(name)}`;
}

function stackLogsHref(name, svc) {
  return `${stackHref(name)}?svc=${encodeURIComponent(svc)}`;
}

function navigateStack(name) {
  location.hash = stackHref(name);
}

function applyRoute() {
  const next = parseHash();
  const prevView = route.view;
  const prevStack = route.stack;
  const prevSvc = route.svc;
  route.view = next.view;
  route.stack = next.stack;
  route.svc = next.svc;
  // Any navigation ends an open overview row menu (the back button and the
  // menu's own "Logs of …" item both land here).
  closeSvcMenu(false);
  document.body.classList.toggle("detail-mode", route.view === "detail");
  $("overview-view").classList.toggle("hidden", route.view !== "overview");
  $("detail-view").classList.toggle("hidden", route.view !== "detail");
  $("disk-view").classList.toggle("hidden", route.view !== "disk");
  $("disk-link").classList.toggle("on", route.view === "disk");
  // Leaving the detail page — for the overview or the cleanup page — stops
  // its log stream and usage polling and resets its panes (leaveDetail).
  // Staying on the same stack's detail never lands here; enterDetail owns
  // the reset when the stack changes underneath us.
  if (prevView === "detail" && route.view !== "detail") leaveDetail();
  if (route.view === "detail") {
    document.title = `${route.stack} — dockrs`;
    if (prevView !== "detail" || prevStack !== route.stack) enterDetail(route.stack, route.svc);
    else if (route.svc !== prevSvc) retargetLogService(route.svc);
  } else if (route.view === "disk") {
    document.title = "cleanup — dockrs";
    // Load on entry: the snapshot is one expensive daemon call, so it is
    // fetched when the page is opened (and by hand after that) — never
    // polled (see loadDisk).
    if (prevView !== "disk") loadDisk();
  } else {
    document.title = "dockrs — compose stack manager";
  }
  render();
}

/* The browser's own back/forward — and a phone's swipe-back gesture —
   changes the hash without passing guardNav, and a same-document hash
   change never fires beforeunload: unsaved editor edits would vanish
   without a word. This is the guard's second line of defence. When the
   hash moves away from a dirty detail page without an authorized discard,
   the hash goes back where the edits live and the discard dialog asks;
   the re-push holds the gesture until the dialog is answered. Every
   confirmed exit from the detail page sets navAuthorized just before it
   navigates, so those pass through untouched. */
let navAuthorized = false;

window.addEventListener("hashchange", () => {
  const authorized = navAuthorized;
  navAuthorized = false;
  const next = parseHash();
  // Navigating within the dirty stack's detail (a ?svc= deep link) never
  // touches the editor — only leaving the page does (applyRoute's own
  // reset conditions: leaveDetail, or enterDetail on a stack change).
  const stays =
    route.view === "detail" && next.view === "detail" && route.stack === next.stack;
  if (editing && dirty && !authorized && !stays) {
    const dest = location.hash;
    location.hash = route.svc
      ? stackLogsHref(route.stack, route.svc)
      : stackHref(route.stack);
    confirmLeaveDetail().then((ok) => {
      if (ok) {
        navAuthorized = true;
        location.hash = dest;
      }
    });
    return; // the route must not move until the dialog is answered
  }
  applyRoute();
});

/* Entering the detail page (re)targets every pane at the new stack. `svc`
   is the optional "?svc=" deep link: the log filter starts on that one
   service instead of all of them (an unknown one is dropped by
   syncLogsServiceOptions once the stack's services are known). */
function enterDetail(name, svc) {
  filesStack = name;
  logsStack = name;
  logsService = svc || null;
  logFilterText = "";
  $("logs-filter").value = "";
  const sel = $("logs-service");
  sel.innerHTML = '<option value="">all services</option>';
  sel.dataset.names = "";
  stopLogStream();
  // Fresh log view for the new stack — never mix two stacks' output.
  logEntries = [];
  logQueue = [];
  logPendingNew = 0;
  clearLogsDom();
  updateLogsCount();
  updateJumpBtn();
  resetEditor();
  // Fresh detail page: back to the logs tab, no usage samples from another
  // stack (colors are assigned per stack, so they reset too).
  resetUsage();
  setDetailTab("logs");
  if (stacks.some((s) => s.name === name)) {
    loadFileList();
    startLogStream(); // sets logsPhase = "streaming"
  } else {
    // Not in the poll data (yet): wait instead of hammering the logs/files
    // endpoints with requests that would just fail and reconnect.
    logsPhase = "waiting";
    filesPending = true;
    showNotice("Waiting for the server…");
  }
}

function leaveDetail() {
  stopLogStream();
  stopUsagePolling();
  logsStack = null;
  logsPhase = "idle";
  filesStack = null;
  filesPending = false;
  resetEditor();
  // A terminal session belongs to this page's service — never carry one
  // across stacks. (The overlay blocks navigation while it's open; this
  // is the belt to those suspenders.)
  if (termSvcOpen()) closeTermSvcPicker();
  if (termOpen()) closeTerm();
}

function resetEditor() {
  currentFile = null;
  fileLoadSeq++;
  expandedDirs.clear();
  fileListSeq++; // drop any in-flight directory fetches from the old pane
  dirListings.clear();
  setEditing(false);
  setDirty(false);
  $("files-rename").disabled = true;
  $("files-delete").disabled = true;
  $("files-title").textContent = "";
  $("files-meta").textContent = "";
  $("files-list").innerHTML = "";
  $("editor-hl").innerHTML = "";
  $("editor-gutter").innerHTML = "";
  $("editor-ta").value = "";
}

/* Unsaved-editor guard for anything that leaves the detail page (sidebar,
   back links, Esc) or swaps the open file. Uses the app's styled dialog
   instead of the native confirm(): the native one blocks the page, can't
   be themed, and looks broken inside an SPA. Resolves false while the
   dialog is up (a second prompt must not orphan the first). */
function confirmLeaveDetail() {
  if (!editing || !dirty) return Promise.resolve(true);
  return askConfirm({
    title: "Discard unsaved changes?",
    body: currentFile
      ? `“${currentFile.path}” has unsaved edits.`
      : "The open file has unsaved edits.",
    okLabel: "Discard",
  });
}

window.addEventListener("beforeunload", (e) => {
  if (editing && dirty) {
    e.preventDefault();
    e.returnValue = "";
  }
});

let refreshing = false;
async function refresh() {
  // Overlapping polls (slow response past the interval, or a visibility
  // change landing mid-request) would duplicate work and can render out of
  // order; skip instead of queueing.
  if (refreshing) return;
  refreshing = true;
  try {
    const r = await api("/api/stacks");
    // A 503 means the server is up but cannot serve status (the Docker
    // daemon or compose is down): keep the last known stacks and say so —
    // presenting that as "no stacks found" would be a lie.
    statusUnavailable = r.status === 503;
    if (!statusUnavailable) {
      stacks = Array.isArray(r.data) ? r.data : [];
      lastUpdated = new Date();
    }
    apiFailed = false;
  } catch (e) {
    // Keep the last known stacks: a transient server hiccup shouldn't blank
    // the grid or the detail page — the banner says it all.
    apiFailed = true;
  } finally {
    refreshing = false;
    loadedOnce = true;
  }
  render();
}

/* Whether the compose binary exists (and its version) changes about as
   often as a Docker install does, so health gets its own slow timer —
   the interval the banner already promises — instead of riding every
   stack poll. A failure keeps the last known answer: only a confirmed
   reply flips the chip or the banner, and an unreachable server is
   already reported by the stack poll's apiFailed. */
async function refreshHealth() {
  try {
    const r = await api("/api/health");
    // Only a 200 answers the question this timer asks. The one non-200 that
    // matters: 503 while a self-update is in flight — the instance serving
    // it is the one about to be replaced, and its "compose" field says
    // nothing yet. Keep the last known state (waitForDockrsReturn drives
    // the wait itself).
    if (r.status !== 200) return;
    const h = r.data || {};
    composeAvailable = Boolean(h.compose);
    composeVersion = h.compose || null;
    // Where dockrs runs is fixed for the process's lifetime, so a null here
    // means "couldn't resolve right now" (an engine blip), not "not in a
    // container" — keep the last known placement instead of flashing the
    // offline-action warnings off until the next successful poll.
    if (h.self_stack) selfStack = h.self_stack;
    if (h.self_service) selfService = h.self_service;
  } catch (e) {
    // keep the last known state
  }
  render();
}

function ago(date) {
  const s = Math.max(0, Math.round((Date.now() - date.getTime()) / 1000));
  if (s < 5) return "just now";
  if (s < 60) return `${s}s ago`;
  return `${Math.floor(s / 60)}m ago`;
}function render() {
  if (route.view === "detail") renderDetail();
  else if (route.view === "disk") renderDisk();
  else renderOverview();
  // The filter input belongs to the overview grid; on the disk page it has
  // nothing to filter.
  $("search-wrap").classList.toggle("hidden", stacks.length === 0 || route.view === "disk");
  updateBanner();
  updateChip();
  updateMeta();
  updateSwipeFades();
}

function renderOverview() {
  // First paint: shimmering placeholders until the first refresh lands.
  if (!loadedOnce) return renderSkeletons();
  // A poll may have taken the menu's card away (the stack went missing or
  // got filtered out): the popover would float over nothing.
  if (svcMenuOpen() && (!svcMenuCard || !svcMenuCard.isConnected)) closeSvcMenu(false);
  const grid = $("grid");
  // Real cards take over from the skeletons on the first populated paint.
  const first = grid.firstElementChild;
  if (first && first.classList.contains("skeleton")) grid.textContent = "";
  const q = searchQuery.trim().toLowerCase();
  const visible = q ? stacks.filter((s) => s.name.toLowerCase().includes(q)) : stacks;

  // Keyed reconciliation: cards live on across polls and are updated in
  // place (see updateCard), so an unchanged card costs nothing and a
  // changed one disturbs only the part that changed — hover, text
  // selection, and focus survive the poll.
  const existing = new Map();
  for (const el of grid.children) existing.set(el.dataset.stack, el);
  let prev = null;
  for (const s of visible) {
    let el = existing.get(s.name);
    existing.delete(s.name);
    if (!el) el = createCard(s);
    updateCard(el, s);
    if ((prev ? prev.nextSibling : grid.firstChild) !== el) {
      grid.insertBefore(el, prev ? prev.nextSibling : grid.firstChild);
    }
    prev = el;
  }
  // Stacks that disappeared (or got filtered out) lose their cards.
  for (const el of existing.values()) el.remove();

  // "No stacks found" is only honest when the server actually answered with
  // an empty list — a 503 (daemon down) gets its own explanation instead.
  const showUnavailable = statusUnavailable && stacks.length === 0;
  $("empty").classList.toggle("hidden", stacks.length > 0 || showUnavailable);
  $("empty-unavailable").classList.toggle("hidden", !showUnavailable);
  const noMatch = stacks.length > 0 && visible.length === 0;
  $("no-match").classList.toggle("hidden", !noMatch);
  if (noMatch) $("no-match-q").textContent = searchQuery.trim();
}

/* Shimmering placeholder cards shown until the first refresh lands: head,
   stats row, three service rows, buttons — the real card's shape. */
function renderSkeletons() {
  $("grid").innerHTML = Array.from({ length: 3 }, () => `
    <div class="card skeleton" aria-hidden="true">
      <div class="sk sk-head"></div>
      <div class="sk sk-line short"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-btns"></div>
    </div>`).join("");
}

/* Which failure is in effect, most fundamental first: the server itself is
   unreachable, compose is confirmed missing, or the server is up but the
   Docker daemon is not answering (the status list is a 503). null = all
   well. The banner and the meta line both derive their wording from this,
   so they can never disagree about the cause. */
function statusKind() {
  if (apiFailed) return "server";
  if (composeAvailable === false) return "compose";
  if (statusUnavailable) return "daemon";
  return null;
}

function updateBanner() {
  const b = $("no-docker");
  const kind = statusKind();
  if (!kind) {
    b.classList.add("hidden");
    return;
  }
  b.classList.remove("hidden");
  // Each failure says which it is — a network failure is not a missing
  // compose binary, and neither is an unanswered daemon.
  $("banner-text").innerHTML =
    kind === "server"
      ? "<strong>can't reach the dockrs server</strong> — retrying automatically…"
      : kind === "compose"
        ? "<strong>docker compose not found</strong> — install Docker with the compose plugin. Actions stay disabled until then; dockrs re-checks every 30 s."
        : "<strong>Docker daemon unreachable</strong> — stack status and usage are unavailable. dockrs keeps retrying; your stacks are untouched.";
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
    // No data yet: say whether that is still loading or one of the known
    // failures (the banner carries the full explanation).
    const kind = statusKind();
    $("meta").textContent =
      kind === "daemon"
        ? "status unavailable — the Docker daemon is not answering"
        : kind === "compose"
          ? "status unavailable — docker compose not found"
          : "loading…";
    return;
  }
  const running = stacks.filter((s) => s.state === "running").length;
  $("meta").textContent =
    `${stacks.length} stack${stacks.length === 1 ? "" : "s"} · ${running} running · updated ${ago(lastUpdated)}`;
}

function stackState(s) {
  if (s.state === "running") return { cls: "running", label: "running" };
  if (s.state === "partial") return { cls: "partial", label: `${s.running}/${s.containers} up` };
  if (s.state === "starting") return { cls: "starting", label: "starting" };
  if (s.state === "stopped") return { cls: "stopped", label: "stopped" };
  return { cls: "unknown", label: "unknown" };
}

/* Cards are keyed by stack name and updated in place: each part's markup
   is only rewritten when it changes, so a poll that changes nothing (the
   common case) touches no DOM at all, and a poll that changes only the
   usage row leaves buttons, hover state, and text selection undisturbed.
   Clicks are delegated on the grid (see wiring), so updates never drop
   listeners either. */
const cardSigs = new WeakMap(); // card element → the last markup of each part

function createCard(s) {
  const el = document.createElement("section");
  el.className = "card";
  // Reconciliation key, and what restoreFocus searches through to find
  // the card's action button after a dialog closes.
  el.dataset.stack = s.name;
  el.innerHTML = `
    <div class="card-head"></div>
    <div class="card-stats"></div>
    <ul class="services"></ul>
    <div class="card-actions"></div>`;
  return el;
}

function updateCard(el, s) {
  const st = stackState(s);
  // The card's pill is its at-a-glance health readout: how many containers
  // are up ("2/3 up") while any are running, colored by state. A fully
  // stopped stack ("0/0 up") reads as noise, so it falls back to the state
  // word instead. (The detail page's pill keeps the full state words.)
  const upLabel =
    s.running > 0 ? `${s.running}/${s.containers} up` : st.label;
  const parts = {
    cls: `state-${st.cls}`,
    head:
      `<a class="stack-name" href="${stackHref(s.name)}" title="${esc(s.name)}">${esc(s.name)}</a>` +
      `<span class="pill pill-${st.cls}">${upLabel}</span>`,
    stats: renderCardStats(s),
    services: s.services.length
      ? s.services.map((sv) => renderService(s, sv)).join("")
      : '<li class="svc"><span class="svc-name dim">no services discovered</span></li>',
    actions: ["start", "stop", "restart", "update", "logs", "files", "down"]
      .map((a) => actionBtn(s, a))
      .join(""),
  };
  const prev = cardSigs.get(el);
  if (prev) {
    let changed = false;
    for (const k in parts) {
      if (prev[k] !== parts[k]) { changed = true; break; }
    }
    if (!changed) return; // nothing moved: keep the card exactly as it is
  }
  cardSigs.set(el, parts);
  if (!prev || prev.cls !== parts.cls) {
    el.classList.remove("state-running", "state-partial", "state-starting", "state-stopped", "state-unknown");
    el.classList.add(parts.cls);
  }
  const head = el.querySelector(".card-head");
  if (!prev || prev.head !== parts.head) keepingFocus(head, () => { head.innerHTML = parts.head; });
  // The stats row is always shown (placeholder when there's nothing to
  // report), so every card keeps the same height.
  const stats = el.querySelector(".card-stats");
  if (!prev || prev.stats !== parts.stats) keepingFocus(stats, () => { stats.innerHTML = parts.stats; });
  const services = el.querySelector(".services");
  if (!prev || prev.services !== parts.services) keepingFocus(services, () => { services.innerHTML = parts.services; });
  const actions = el.querySelector(".card-actions");
  if (!prev || prev.actions !== parts.actions) keepingFocus(actions, () => { actions.innerHTML = parts.actions; });
}

/* Overview-card usage row: CPU and memory totals across the stack's
   running containers. When the server sent no stats (nothing running, or a
   compose too old for `stats --format json`) the row keeps its space with a
   quiet placeholder, so every card is the same height. */
function renderCardStats(s) {
  const st = s.stats;
  if (!Array.isArray(st) || !st.length) {
    return '<span class="cstat stat-none">no live stats</span>';
  }
  const cpu = st.reduce((a, c) => a + (c.cpu_pct || 0), 0);
  const used = st.reduce((a, c) => a + (c.mem_used || 0), 0);
  const limit = st.reduce((a, c) => a + (c.mem_limit || 0), 0);
  const memTitle = limit > 0 ? `of ${fmtBytes(limit)} limit` : "";
  return `<div class="card-stats" title="Live totals — docker compose stats">
      <span class="cstat">${CPU_ICON}${fmtCpu(cpu)}</span>
      <span class="cstat">${MEM_ICON}${fmtBytes(used)}<span class="cstat-dim">${memTitle}</span></span>
    </div>`;
}

/* Human-readable bytes with docker's own units (KiB/MiB/GiB, base 1024). */
function fmtBytes(n) {
  if (n == null) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  const s = v >= 100 || i === 0 ? String(Math.round(v)) : v.toFixed(1);
  return `${s} ${units[i]}`;
}

/* CPU percent: one decimal while small, whole numbers above 100 (multi-core). */
function fmtCpu(pct) {
  return pct >= 100 ? `${Math.round(pct)}%` : `${pct.toFixed(1)}%`;
}

function actionBtn(s, act) {
  const icon = ACT_ICONS[act] || "";
  if (act === "logs" || act === "files") {
    // Both panes live on the detail page now; the card buttons open it.
    const title = act === "logs" ? "Open the detail page (live logs)" : "Open the detail page (files)";
    return `<button class="btn" data-act="${act}" title="${title}">${icon}<span class="btn-label">${ACTION_LABELS[act]}</span></button>`;
  }
  const key = s.name + "|" + act;
  let disabled = false;
  // Start is pointless when every container of the stack is up — including
  // the still-starting/unhealthy ones (gated on `up`, not the healthy-only
  // `running`); stop works whenever anything is up.
  if (act === "start") disabled = s.containers > 0 && s.up === s.containers;
  if (act === "stop") disabled = s.up === 0;
  // Restart is never disabled: the server falls back to `up -d` when there
  // is nothing running, so it also starts a stopped stack.
  if (act === "down") disabled = s.containers === 0;
  // With compose confirmed missing or the server unreachable these actions
  // can't run — disable them instead of letting a click end in a failure
  // toast (the banner explains why). `composeAvailable` stays null until
  // the health check answers; unknown must not read as unavailable.
  if (composeAvailable === false || apiFailed) disabled = true;
  const cls = act === "start" ? "btn primary" : act === "down" ? "btn danger down-btn" : "btn";
  const spin = busy.has(key) ? '<span class="spin"></span>' : "";
  // The label rides in a span so the phone's thumb bar can render the
  // same button icon-only (see .thumb-actions .btn-label).
  return `<button class="${cls}" data-act="${act}" ${disabled ? "disabled" : ""} title="${esc(ACTION_TITLES[act] || act)}">${spin}${icon}<span class="btn-label">${ACTION_LABELS[act]}</span></button>`;
}

/* Shared gating for the per-service action buttons — the detail page's
   chips, the overview rows' hover icons, and the row menu all disable by
   the same rules: start is pointless when every container of the service
   is up, stop when none is up, restart always works (the server
   brings a service up when it has no containers), services the compose
   file doesn't define can't act — and nothing can act while compose is
   confirmed missing or the server is unreachable. */
function svcActDisabled(sv, act) {
  if (!sv.defined || composeAvailable === false || apiFailed) return true;
  // `up` counts the still-starting/unhealthy containers too, so neither
  // action is gated out while a service is up but not yet healthy.
  if (act === "start") return sv.containers > 0 && sv.up === sv.containers;
  if (act === "stop") return sv.up === 0;
  return false;
}

/* The terminal is the one per-service action that needs no compose CLI
   (the server execs over the Docker API) — a missing compose doesn't gate
   it; an up container does (and, like the other actions, the service
   must be defined). */
function svcTermDisabled(sv) {
  return !(sv.up > 0 && sv.defined && !apiFailed);
}

/* One per-service action button — the detail page's chips and the
   overview rows' hover icons share it: ghost icon-only (the row is the
   subject; the buttons stay quiet until hover). The busy spinner replaces
   the icon: the button is 20 px wide and has no room for both. */
function svcActBtn(s, sv, act) {
  const key = `${s.name}|${sv.name}|${act}`;
  const disabled = svcActDisabled(sv, act);
  const glyph = busy.has(key) ? '<span class="spin"></span>' : ACT_ICONS[act] || "";
  const title = `${SVC_ACTION_TITLES[act] || act} — ${sv.name}`;
  return `<button class="svc-act" data-sact="${act}" data-svc="${esc(sv.name)}" ${disabled ? "disabled" : ""} title="${esc(title)}">${glyph}</button>`;
}

function svcTermBtn(s, sv) {
  const disabled = svcTermDisabled(sv);
  const title = `open a terminal in ${sv.name}'s container`;
  return `<button class="svc-act" data-sact="term" data-svc="${esc(sv.name)}" ${disabled ? "disabled" : ""} title="${esc(title)}">${TERM_ICON}</button>`;
}

/* The detail page's stack-level Terminal button — the discoverable way
   into the terminal. Not a compose action (no job, no compose CLI): it
   opens the terminal flow, which asks which service when the stack has a
   choice and goes straight in when there is exactly one. Services count
   exactly as they do on the chips (defined, something up). */
function detailTermBtn(s) {
  const svc = attachableServices(s);
  const disabled = apiFailed || svc.length === 0;
  const title =
    svc.length === 1
      ? `open a terminal in ${svc[0].name}'s container`
      : svc.length > 1
        ? "open a terminal in a running container"
        : "no running containers";
  return `<button class="btn" data-act="term" ${disabled ? "disabled" : ""} title="${esc(title)}">${TERM_ICON}<span class="btn-label">${ACTION_LABELS.term}</span></button>`;
}

/* Status word colors for single-state services. */
const SVC_STATE_CLASS = {
  running: "st-ok", healthy: "st-ok",
  exited: "st-bad", dead: "st-bad", removed: "st-bad", unhealthy: "st-bad",
  paused: "st-warn", restarting: "st-warn", starting: "st-warn", removing: "st-warn", created: "st-warn",
};

/* Inner markup shared by the card's service rows and the detail page's
   service chips (same info, different shell). */
function serviceInner(sv) {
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
  return {
    title: esc(states.join(", ")),
    html:
      `<span class="svc-name${sv.defined ? "" : " dim"}" title="${esc(sv.name)}">${esc(sv.name)}</span>` +
      (sv.builds
        ? `<span class="svc-build" title="builds from a Dockerfile">${SVC_BUILD_SVG}</span>`
        : "") +
      mid,
  };
}

/* The overview card's service row: the name/state area is a button —
   clicking it opens the row's menu (per-service controls plus a deep link
   to this service's logs) — and the per-service action icons ride at the
   row's end, the same set the detail page's chips carry. */
function renderService(s, sv) {
  const inner = serviceInner(sv);
  const acts =
    SVC_ACTIONS.map((a) => svcActBtn(s, sv, a)).join("") + svcTermBtn(s, sv);
  return (
    `<li class="svc" title="${inner.title}">` +
    `<button type="button" class="svc-hit" data-svc="${esc(sv.name)}" aria-haspopup="menu">${inner.html}</button>` +
    `<span class="svc-hover-acts">${acts}</span></li>`
  );
}

/* ---------- the overview row menu ----------

   Clicking a card's service row (not its icons) opens this small menu:
   the per-service controls plus a deep link to the stack's detail page
   filtered to that service's logs. A popover, not a dialog: no overlay,
   no scroll lock — it closes on any click outside, on Esc, on
   scroll/resize, and on navigation. */

let svcMenuStack = null;  // stack the open menu belongs to
let svcMenuSvc = null;    // service the open menu belongs to
let svcMenuCard = null;   // the card element (liveness across poll rewrites)
let svcMenuAnchor = null; // the row's button (focus-restore target)

function svcMenuOpen() {
  return !$("svc-menu").classList.contains("hidden");
}

function openSvcMenu(anchor, card, stack, svcName) {
  const s = stacks.find((x) => x.name === stack);
  const sv = s && s.services.find((x) => x.name === svcName);
  if (!sv) return; // the row vanished from the poll data; nothing to menu
  closeSvcMenu(false);
  svcMenuStack = stack;
  svcMenuSvc = svcName;
  svcMenuCard = card;
  svcMenuAnchor = anchor;
  const menu = $("svc-menu");
  const item = (act, icon, label, disabled) =>
    `<button type="button" role="menuitem" data-mact="${act}"${disabled ? " disabled" : ""}>${icon}<span>${esc(label)}</span></button>`;
  menu.innerHTML =
    SVC_ACTIONS.map((a) => item(a, ACT_ICONS[a], ACTION_LABELS[a], svcActDisabled(sv, a))).join("") +
    item("term", TERM_ICON, ACTION_LABELS.term, svcTermDisabled(sv)) +
    '<div class="svc-menu-sep" role="separator"></div>' +
    item("logs", ACT_ICONS.logs, `Logs of ${svcName}`, false);
  menu.classList.remove("hidden");
  // Anchored under the row, flipped above when it would overflow the
  // viewport, clamped horizontally.
  const r = anchor.getBoundingClientRect();
  const mw = menu.offsetWidth;
  const mh = menu.offsetHeight;
  let x = r.left;
  let y = r.bottom + 4;
  if (y + mh > window.innerHeight - 8) y = Math.max(8, r.top - mh - 4);
  if (x + mw > window.innerWidth - 8) x = Math.max(8, window.innerWidth - mw - 8);
  menu.style.left = `${x}px`;
  menu.style.top = `${y}px`;
  const first = menu.querySelector("button:not([disabled])");
  if (first) first.focus();
}

/* `restore` puts focus back on the row — Esc and the action items want
   that (the keyboard keeps its place, and the terminal dialog's
   rememberFocus then restores focus to the row when it closes); an
   outside click or a navigation has already moved it somewhere
   deliberate. */
function closeSvcMenu(restore) {
  if (!svcMenuOpen()) return;
  svcMenuStack = null;
  svcMenuSvc = null;
  svcMenuCard = null;
  const anchor = svcMenuAnchor;
  svcMenuAnchor = null;
  $("svc-menu").classList.add("hidden");
  if (restore && anchor && anchor.isConnected) anchor.focus();
}

/* Service chip for the detail page's strip above the panes: the card's row
   condensed, plus the per-service action buttons (the same set the card's
   hover icons carry — the chips keep them always visible). The name/state
   area is a button: clicking it filters the log stream to (or off) this
   service — the strip doubles as the log filter's shortcut surface. */
function renderDetailService(s, sv) {
  const inner = serviceInner(sv);
  const acts =
    SVC_ACTIONS.map((a) => svcActBtn(s, sv, a)).join("") + svcTermBtn(s, sv);
  const on = logsService === sv.name;
  const tip = on
    ? "clear the log filter"
    : `filter the logs to ${sv.name}`;
  return (
    `<span class="svc-chip${on ? " on" : ""}" title="${inner.title}">` +
    `<button type="button" class="svc-chip-hit" data-svc="${esc(sv.name)}" ` +
    `aria-pressed="${on}" title="${esc(tip)}">${inner.html}</button>` +
    `<span class="svc-acts">${acts}</span></span>`
  );
}

let detailServicesSig = null; // last markup of the detail service chips

function renderDetailServices(s) {
  const html = s.services.length
    ? s.services.map((sv) => renderDetailService(s, sv)).join("")
    : '<span class="svc-none">no services discovered</span>';
  if (detailServicesSig === html) return;
  detailServicesSig = html;
  const box = $("detail-services");
  keepingFocus(box, () => { box.innerHTML = html; });
}

/* Rebuild the log service picker only when the service list actually
   changes, keeping the user's selection across polls. */
function syncLogsServiceOptions(s) {
  const sel = $("logs-service");
  const names = s.services.map((sv) => sv.name).join("\u0000");
  if (sel.dataset.names === names) return;
  const prev = sel.value;
  sel.innerHTML =
    '<option value="">all services</option>' +
    s.services.map((sv) => `<option value="${esc(sv.name)}">${esc(sv.name)}</option>`).join("");
  sel.dataset.names = names;
  if (prev && s.services.some((sv) => sv.name === prev)) {
    sel.value = prev;
  } else if (logsService && s.services.some((sv) => sv.name === logsService)) {
    // A deep-linked service (or a selection that arrived with the first
    // poll): keep it — enterDetail already pointed the stream at it.
    sel.value = logsService;
  } else {
    sel.value = "";
    if (logsService) {
      // The selected service is gone; restart against "all services".
      logsService = null;
      startLogStream();
    }
  }
}

/* Same stack, different deep-linked service (back/forward between
   #/stack/x and #/stack/x?svc=y): retarget the log filter without
   rebuilding the page. A running stream restarts on the new filter; the
   waiting path picks it up when the stream respawns. */
function retargetLogService(svc) {
  const sel = $("logs-service");
  logsService = svc || null;
  const built = sel.dataset.names !== "";
  if (built && logsService && !Array.from(sel.options).some((o) => o.value === logsService)) {
    logsService = null; // the deep link names a service this stack doesn't have
  }
  sel.value = built ? logsService || "" : "";
  if (logsEs) startLogStream();
}

/* The one entry point for changing the log service filter from the
   page itself (chip tap, the head's dropdown). retargetLogService owns
   the dropdown and the stream; the chip strip is redrawn so its .on /
   aria-pressed state follows — the sig is cleared first because the
   markup now carries the filter state. */
function setLogsServiceFilter(svc) {
  retargetLogService(svc);
  const s = stacks.find((x) => x.name === route.stack);
  if (!s || route.view !== "detail") return;
  detailServicesSig = null; // force the rebuild that paints the new .on state
  renderDetailServices(s);
}

/* The detail page's left sidebar: status dot + name per stack. The list is
   rebuilt only when its markup actually changes; clicks are delegated on
   the container (see wiring), so the rebuild never drops listeners. */
let sidebarSig = null;

function renderSidebar() {
  const list = $("stack-list");
  const q = searchQuery.trim().toLowerCase();
  const visible = q ? stacks.filter((s) => s.name.toLowerCase().includes(q)) : stacks;
  let html;
  if (!visible.length) {
    html = `<div class="side-note">${
      !loadedOnce ? "loading…" : stacks.length ? "no matching stacks" : "no stacks yet"
    }</div>`;
  } else {
    html = visible
      .map((s) => {
        const st = stackState(s);
        const active = s.name === route.stack ? " active" : "";
        return (
          `<button class="stack-item${active}" data-stack="${esc(s.name)}" title="${esc(s.name)}">` +
          `<span class="sdot sdot-${st.cls}"></span><span class="sname">${esc(s.name)}</span></button>`
        );
      })
      .join("");
  }
  if (sidebarSig === html) return;
  sidebarSig = html;
  keepingFocus(list, () => { list.innerHTML = html; });
}

const DETAIL_ACTIONS = ["start", "stop", "restart", "update", "build", "down"];
let actionsSig = null; // last markup of the detail action buttons
let thumbActionsSig = null; // …and of the thumb bar's copy (phones)

function renderDetail() {
  renderSidebar();
  const name = route.stack;
  const s = stacks.find((x) => x.name === name);
  const note = $("detail-note");
  const content = $("detail-content");
  // The thumb bar belongs to the detail content: with the stack missing
  // (or the server unreachable) the note stands alone and an empty bar
  // over it would be dead chrome (see the CSS gate on this class).
  document.body.classList.toggle("detail-has-content", Boolean(s));

  if (s) {
    note.classList.add("hidden");
    content.classList.remove("hidden");
    $("detail-name").textContent = s.name;
    const st = stackState(s);
    const pill = $("detail-pill");
    pill.className = `pill pill-${st.cls}`;
    pill.textContent = st.label;
    const actions = $("detail-actions");
    // What restoreFocus searches through to find the detail button.
    actions.dataset.stack = s.name;
    // Rewritten only when the buttons' markup changes (state, busy
    // spinner). Clicks are delegated on the container and the handler
    // reads route.stack, so the buttons never need rebuilding to follow
    // the current stack. Build only makes sense on a stack that actually
    // defines a `build:` section — an image-only stack's Build would be a
    // compose no-op, so the button is left off entirely. The Terminal
    // button rides along at the end: same bar, but not a compose action —
    // it opens the terminal flow (see openTermFlow).
    const actionsHtml =
      DETAIL_ACTIONS.filter((a) => a !== "build" || s.buildable)
        .map((a) => actionBtn(s, a))
        .join("") + detailTermBtn(s);
    if (actionsSig !== actionsHtml) {
      actionsSig = actionsHtml;
      keepingFocus(actions, () => { actions.innerHTML = actionsHtml; });
    }
    // The phone's thumb bar carries the same buttons down at thumb
    // height (the head's bar hides there): same markup, same sig-gated
    // rewrite, same delegation — one render, two surfaces.
    const thumb = $("thumb-actions");
    thumb.dataset.stack = s.name;
    if (thumbActionsSig !== actionsHtml) {
      thumbActionsSig = actionsHtml;
      keepingFocus(thumb, () => { thumb.innerHTML = actionsHtml; });
    }
    renderDetailServices(s);
    syncLogsServiceOptions(s);
    // The stream may have been waiting for this stack to show up in polls.
    if (logsPhase === "waiting") startLogStream();
    // Same for usage polling stopped while the stack was unknown.
    if (detailTab === "usage" && !usageTimer) startUsagePolling();
    if (filesPending) {
      filesPending = false;
      loadFileList();
    }
    return;
  }

  content.classList.add("hidden");
  note.classList.remove("hidden");
  // The stack is gone (or never existed): don't keep its log stream or
  // usage polling running. Staying in "waiting" lets everything resume
  // if the stack reappears. Unconditional: a manual reconnect may be
  // pending with logsEs already null.
  stopLogStream();
  logsPhase = "waiting";
  stopUsagePolling();
  // The thumb bar rides outside #detail-content, so it needs clearing
  // here too — no stale actions for a stack that's gone.
  $("thumb-actions").innerHTML = "";
  thumbActionsSig = null;
  filesPending = true;
  const waiting = !loadedOnce || apiFailed;
  $("detail-note-back").classList.toggle("hidden", waiting);
  $("detail-note-title").textContent = waiting
    ? "Waiting for the server…"
    : `Stack “${name}” not found`;
  $("detail-note-body").textContent = waiting
    ? apiFailed
      ? "Can't reach the dockrs server — retrying automatically."
      : "Fetching the stack list."
    : "It may have been removed, or its directory has no compose file.";
}

async function onAction(name, act, svc) {
  // The card's Logs/Files buttons just open the stack's detail page —
  // both panes live there now.
  if (act === "logs" || act === "files") return navigateStack(name);
  // Busy keys: per-service actions carry the service so a stack-level and
  // a per-service action on the same stack spin independently.
  const key = svc ? `${name}|${svc}|${act}` : `${name}|${act}`;
  if (busy.has(key)) return;
  // dockrs running inside this stack (the health poll reports where it
  // runs): actions that take it offline confirm first — a stray click
  // shouldn't be able to switch dockrs off. Update is deliberately not
  // one of them: it restarts dockrs on purpose, through the handoff flow
  // below, which survives the restart.
  const isSelf = selfStack === name;
  const selfSvcHit = Boolean(isSelf && svc && svc === selfService);
  // Stack-level actions on the self stack take dockrs offline; per-service
  // ones only when they name the service dockrs runs in (stopping another
  // service of the same stack leaves dockrs alone).
  if ((act === "stop" || act === "restart") && (svc ? selfSvcHit : isSelf)) {
    const what = selfSvcHit ? `“${svc}”` : `“${name}”`;
    const body = selfSvcHit
      ? `dockrs is running in this service's container — ${
          act === "stop"
            ? "stopping it takes dockrs offline until the service is started again"
            : "it will go offline for a few seconds while the container restarts"
        }.`
      : act === "stop"
        ? "dockrs is running inside this stack — stopping it takes dockrs offline until the stack is started again."
        : "dockrs is running inside this stack — it will go offline for a few seconds while it restarts.";
    const ok = await askConfirm({
      title: `${act === "stop" ? "Stop" : "Restart"} ${what}?`,
      body,
      okLabel: act === "stop" ? "Stop it" : "Restart it",
      focus: { stack: name, act },
    });
    if (!ok) return;
  }
  // Down removes containers: never do that on a single stray click.
  // (Down is stack-only; per-service actions never confirm.)
  if (act === "down") {
    const ok = await askConfirm({
      title: `Take down “${name}”?`,
      body: isSelf
        ? "Stops and removes the containers — including dockrs itself. Named volumes and data are kept, but dockrs stays offline until the stack is started again."
        : "Stops and removes the containers. Named volumes and data are kept.",
      okLabel: "Take it down",
      focus: { stack: name, act: "down" },
    });
    if (!ok) return;
  }
  busy.add(key);
  render();
  const label = ACTION_LABELS[act] || act;
  // Per-service actions name the service in toasts and errors: the user
  // clicked a chip, and the stack is the page they're already on.
  const subject = svc || name;
  const url = svc
    ? `/api/stacks/${encodeURIComponent(name)}/services/${encodeURIComponent(svc)}/${act}`
    : `/api/stacks/${encodeURIComponent(name)}/${act}`;
  try {
    const r = await api(url, { method: "POST" });
    const d = r.data || {};
    if (r.status !== 202 || !d.id) {
      throw new Error(d.output || d.error || `HTTP ${r.status}`);
    }
    // Updates always take the detach-aware path — even when this page
    // believes dockrs runs elsewhere: the server decides the self-update
    // path from its own detection, which may differ from this page's
    // (stale or failed) health info. When the backend hands the recreate
    // to a chaperone the job goes "detached" and dockrs restarts itself;
    // when it ran a regular update the job ends ok/failed like any other.
    if (act === "update") {
      const res = await watchDetach(d.id);
      if (res.handedOff) {
        await waitForDockrsReturn();
        return;
      }
      if (res.job.status === "ok") {
        toast(`${label} “${subject}” — ok`, "ok");
      } else {
        toast(`${label} “${subject}” failed`, "error");
      }
      return;
    }
    // The action's output streamed into the log pane as it ran — the toast
    // only reports the outcome (a failure's detail is a couple of clicks
    // away in the stream, not worth a second copy in a toast).
    const job = await waitForJob(d.id);
    if (job.status === "ok") {
      toast(`${label} “${subject}” — ok`, "ok");
    } else {
      toast(`${label} “${subject}” failed`, "error");
    }
  } catch (e) {
    // The request itself failed (transport, not the action): its message
    // exists nowhere else, so it rides along.
    toast(`${label} “${subject}” failed`, "error", String(e.message || e));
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
    // "detached" is terminal (a self-update handed its work to a chaperone);
    // updates route through watchDetach instead, but returning here keeps
    // this helper honest for any caller.
    if (j.status === "ok" || j.status === "failed" || j.status === "detached") return j;
    if (Date.now() > deadline) {
      throw new Error(
        `no result after ${Math.round(JOB_TIMEOUT_MS / 60000)} min — the action may still be running`
      );
    }
    await new Promise((res) => setTimeout(res, JOB_POLL_MS));
  }
}

/* Watches a self-update job until it hands off. The job goes "detached"
   once the chaperone is running — from that moment dockrs lives on the
   chaperone's schedule: it may vanish while we poll (the chaperone is
   about to recreate it), so a vanished job or an unreachable server also
   counts as a handoff. Resolves { handedOff: true }, or
   { handedOff: false, job } when the backend ran a regular update after
   all (self detection raced with a change on the server) — the job object
   carries the result either way. */
async function watchDetach(id) {
  const deadline = Date.now() + JOB_TIMEOUT_MS;
  let misses = 0;
  for (;;) {
    let r;
    try {
      r = await api(`/api/jobs/${id}`);
      misses = 0;
    } catch {
      // Transport failure: a blip, or dockrs restarting right now. Three
      // consecutive misses (~2 s of polling) mean the latter.
      if (++misses >= 3) return { handedOff: true };
      await new Promise((res) => setTimeout(res, JOB_POLL_MS));
      continue;
    }
    if (r.status === 404) return { handedOff: true }; // job died with the old instance
    const j = r.data || {};
    if (j.status === "detached") return { handedOff: true };
    if (j.status === "ok" || j.status === "failed") return { handedOff: false, job: j };
    if (Date.now() > deadline) {
      // The server is alive but the job never moved — it is queued behind
      // another long action on this stack. Not a handoff (nothing left the
      // process); report it like any other stalled job.
      throw new Error(
        `no result after ${Math.round(JOB_TIMEOUT_MS / 60000)} min — the update may still be queued or running`
      );
    }
    await new Promise((res) => setTimeout(res, JOB_POLL_MS));
  }
}

/* After a self-update handoff: wait for dockrs to come back. The old
   instance answers /api/health with 503 while the update is in flight (a
   client must not mistake it for the post-update one), the recreating
   daemon refuses connections for a moment, and the fresh instance answers
   200. Everything else keeps us waiting; the cap only reports. */
const SELF_RETURN_TIMEOUT_MS = 5 * 60 * 1000;

async function waitForDockrsReturn() {
  toast("updating dockrs — waiting for it to come back…", "info");
  const deadline = Date.now() + SELF_RETURN_TIMEOUT_MS;
  for (;;) {
    let up = false;
    try {
      const r = await api("/api/health");
      up = r.status === 200;
    } catch {
      up = false; // restarting, or the old instance is already gone
    }
    if (up) {
      // Deliberately not "update finished": dockrs answering again only
      // proves the container is back — the chaperone may still be
      // health-gating the new version, and a rollback would follow. The
      // definitive outcome lives in the chaperone's own logs
      // (`docker logs dockrs-selfupdate-*`); the log pane carries the
      // no-op/failure verdicts when dockrs never went away.
      toast("dockrs is back", "ok");
      refreshHealth();
      refresh();
      return;
    }
    if (Date.now() > deadline) {
      toast(
        "dockrs hasn't come back after 5 minutes — it may still be building or starting, or the update may have rolled back to the previous image. Check `docker ps` and the logs of the `dockrs-selfupdate-*` container.",
        "error"
      );
      return;
    }
    await new Promise((res) => setTimeout(res, 1000));
  }
}

/* Copy button for compose output inside a toast's <summary> — build logs
   are meant to be copied out for debugging. The label swap is the feedback
   (a toast would compete with the output being read), and preventDefault
   keeps the click from toggling the details.
   Browsers without the async clipboard API (plain-http origins other than
   localhost) report the failure through the same label swap. */
function outputCopyButton(text) {
  const btn = document.createElement("button");
  btn.className = "copy-btn";
  btn.type = "button";
  btn.textContent = "copy";
  btn.addEventListener("click", (e) => {
    e.preventDefault();
    const swap = (label) => {
      btn.textContent = label;
      setTimeout(() => { btn.textContent = "copy"; }, 1500);
    };
    if (!navigator.clipboard) return swap("copy failed");
    navigator.clipboard
      .writeText(text)
      .then(() => swap("copied"), () => swap("copy failed"));
  });
  return btn;
}

/* Toasts carry optional compose output (a build log, an error's stderr) in
   an expandable <details> with a copy button. Built with DOM nodes rather
   than innerHTML: the output is arbitrary text that must never be parsed
   as markup, and the copy button needs a real element anyway. */
function toast(title, kind, details) {
  const box = $("toasts");
  // A toast with output is meant to be read (and maybe copied), so it
  // stays longer; a bare ok-flash keeps the quick 5 s. "info" (the
  // self-update's "waiting for dockrs to come back") also lingers — the
  // wait it announces can outlast a flash.
  const dur = kind === "error" ? 14000 : details || kind === "info" ? 12000 : 5000;
  const t = document.createElement("div");
  t.className = `toast ${kind}`;
  const head = document.createElement("div");
  head.className = "toast-title";
  head.textContent = title;
  t.appendChild(head);
  if (details) {
    const det = document.createElement("details");
    const sum = document.createElement("summary");
    sum.append("output", outputCopyButton(details));
    const pre = document.createElement("pre");
    pre.textContent = details;
    det.append(sum, pre);
    t.appendChild(det);
  }
  // The bar mirrors the dismiss timer (and pauses with it on hover).
  const bar = document.createElement("div");
  bar.className = "toast-bar";
  bar.style.animationDuration = `${dur}ms`;
  t.appendChild(bar);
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
let confirmFocus = null; // where to restore focus after the dialog closes

function confirmOpen() {
  return !$("confirm-overlay").classList.contains("hidden");
}

/* Any open dialog locks the page behind it (body.modal-open). Dialogs
   don't stack today, but the OR keeps the lock honest if they ever do. */
function syncModalScroll() {
  document.body.classList.toggle(
    "modal-open",
    confirmOpen() || addOpen() || helpOpen() || termSvcOpen() || termOpen()
  );
}

function askConfirm(opts) {
  // A second click while a dialog is open must not orphan the first promise.
  if (confirmResolve) return Promise.resolve(false);
  return new Promise((resolve) => {
    confirmResolve = resolve;
    confirmFocus = opts.focus || null;
    $("confirm-title").textContent = opts.title;
    $("confirm-body").textContent = opts.body;
    $("confirm-ok").textContent = opts.okLabel || "Confirm";
    $("confirm-overlay").classList.remove("hidden");
    syncModalScroll();
    rememberFocus();
    focusDialog("confirm-overlay");
    // Focus lands on Cancel: the safe default for a destructive action.
    $("confirm-cancel").focus();
  });
}

function closeConfirm(result) {
  if (!confirmResolve) return;
  $("confirm-overlay").classList.add("hidden");
  syncModalScroll();
  const resolve = confirmResolve;
  confirmResolve = null;
  const f = confirmFocus;
  confirmFocus = null;
  restoreFocus(f ? f.stack : null, f ? f.act : null);
  resolve(result);
}

/* ---------- new-stack dialog ---------- */

// Mirrors the server's rule (stacks::check_new_stack_name): trimmed, at
// most 64 chars, alphanumeric first, then [A-Za-z0-9._-]. The server is
// the source of truth — this only gives immediate feedback; a name that
// passes here can still collide with an existing stack (409).
const ADD_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;

let adding = false; // a creation request is in flight

function addOpen() {
  return !$("add-overlay").classList.contains("hidden");
}

function openAddDialog() {
  if (addOpen()) return;
  $("add-name").value = "";
  clearAddError();
  $("add-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("add-overlay");
  // Focus lands on the name field — the dialog's whole purpose.
  $("add-name").focus();
}

function closeAddDialog() {
  if (!addOpen()) return;
  $("add-overlay").classList.add("hidden");
  syncModalScroll();
  clearAddError();
  restoreFocus(null, null);
}

function showAddError(msg) {
  $("add-error").textContent = msg;
  $("add-error").classList.remove("hidden");
  $("add-name").classList.add("invalid");
}

function clearAddError() {
  $("add-error").textContent = "";
  $("add-error").classList.add("hidden");
  $("add-name").classList.remove("invalid");
}

async function submitAddStack() {
  if (adding) return;
  const name = $("add-name").value.trim();
  if (!name) {
    showAddError("Enter a stack name.");
    return;
  }
  if (!ADD_NAME_RE.test(name)) {
    showAddError("Letters, digits, dots, underscores and dashes only; must start with a letter or digit.");
    return;
  }
  clearAddError();
  adding = true;
  const btn = $("add-create");
  btn.disabled = true;
  let res;
  try {
    res = await api("/api/stacks", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name }),
    });
  } catch (e) {
    adding = false;
    btn.disabled = false;
    showAddError(`Request failed: ${(e && e.message) || e}`);
    return;
  }
  adding = false;
  btn.disabled = false;

  if (res.status === 201 && res.data && res.data.ok) {
    closeAddDialog();
    toast(`Stack “${res.data.name}” created`, "ok");
    // Poll first so the detail page opens with data instead of the
    // waiting state. If a poll was already in flight this returns at
    // once; the detail view's pending state covers that race.
    await refresh();
    // Creating from the detail page navigates away from it — guard the
    // editor like every other navigation. Cancelling keeps the user
    // where they are; the new stack is in the list either way.
    if (!(await confirmLeaveDetail())) return;
    navAuthorized = true; // the hashchange guard lets this through
    navigateStack(res.data.name);
    return;
  }
  showAddError((res.data && res.data.error) || `creation failed (HTTP ${res.status})`);
}

/* ---------- new-file dialog ----------
 * Creates a file — or a directory when the name ends in `/` — inside the
 * current stack's directory; parent directories are made as needed. The
 * server is the source of truth for what stays inside the stack (it
 * rejects `..`, absolute paths, and symlink escapes); this mirrors the
 * new-stack dialog: styled overlay, inline errors, focus in/out. */

let creatingFile = false; // a creation request is in flight

function newFileOpen() {
  return !$("newfile-overlay").classList.contains("hidden");
}

function openNewFileDialog() {
  if (newFileOpen()) return;
  $("newfile-name").value = "";
  clearNewFileError();
  $("newfile-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("newfile-overlay");
  // Focus lands on the name field — the dialog's whole purpose.
  $("newfile-name").focus();
}

function closeNewFileDialog() {
  if (!newFileOpen()) return;
  $("newfile-overlay").classList.add("hidden");
  syncModalScroll();
  clearNewFileError();
  restoreFocus(null, null);
}

function showNewFileError(msg) {
  $("newfile-error").textContent = msg;
  $("newfile-error").classList.remove("hidden");
  $("newfile-name").classList.add("invalid");
}

function clearNewFileError() {
  $("newfile-error").textContent = "";
  $("newfile-error").classList.add("hidden");
  $("newfile-name").classList.remove("invalid");
}

async function submitNewFile() {
  if (creatingFile) return;
  const name = $("newfile-name").value.trim();
  if (!name) {
    showNewFileError("Enter a file or directory name.");
    return;
  }
  // Captured before the request: if the user navigates to another stack
  // while it's in flight, the refresh below must not land on the wrong
  // list (the file itself was created server-side either way).
  const stack = filesStack;
  clearNewFileError();
  creatingFile = true;
  const btn = $("newfile-create");
  btn.disabled = true;
  let res;
  try {
    res = await api(`/api/stacks/${encodeURIComponent(stack)}/files`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name }),
    });
  } catch (e) {
    creatingFile = false;
    btn.disabled = false;
    showNewFileError(`Request failed: ${(e && e.message) || e}`);
    return;
  }
  creatingFile = false;
  btn.disabled = false;

  if (res.status === 201 && res.data && res.data.ok) {
    closeNewFileDialog();
    const path = res.data.path;
    toast(res.data.is_dir ? `Directory “${path}” created` : `File “${path}” created`, "ok");
    if (stack === filesStack && route.view === "detail") {
      await loadFileList();
      // A new file opens in the editor, ready to type into — selectFile
      // runs the unsaved-changes guard like any list click. A directory
      // has nothing to open: the list shows files (with their directory
      // as a prefix), so the new directory surfaces once it holds one.
      if (!res.data.is_dir) await selectFile(path);
    }
    return;
  }
  showNewFileError((res.data && res.data.error) || `creation failed (HTTP ${res.status})`);
}

/* ---------- rename dialog ----------
 * Moves the open file to a new path inside the stack's directory; parent
 * directories are made as needed and an existing path is never overwritten
 * (the server enforces both). Mirrors the new-file dialog. Renaming keeps
 * the file's content and mtime, so unsaved edits and the save's optimistic
 * locking survive the move — the editor is repointed in place, not
 * re-selected. */

let renamingFile = false; // a rename request is in flight

function renameOpen() {
  return !$("rename-overlay").classList.contains("hidden");
}

function openRenameDialog() {
  if (renameOpen() || !currentFile) return;
  const path = currentFile.path;
  $("rename-path").value = path;
  clearRenameError();
  $("rename-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("rename-overlay");
  // Focus lands on the field with the base name selected, so typing
  // replaces the name and keeps the directory.
  const el = $("rename-path");
  el.focus();
  el.setSelectionRange(path.lastIndexOf("/") + 1, path.length);
}

function closeRenameDialog() {
  if (!renameOpen()) return;
  $("rename-overlay").classList.add("hidden");
  syncModalScroll();
  clearRenameError();
  restoreFocus(null, null);
}

function showRenameError(msg) {
  $("rename-error").textContent = msg;
  $("rename-error").classList.remove("hidden");
  $("rename-path").classList.add("invalid");
}

function clearRenameError() {
  $("rename-error").textContent = "";
  $("rename-error").classList.add("hidden");
  $("rename-path").classList.remove("invalid");
}

async function submitRename() {
  if (renamingFile || !currentFile) return;
  const from = currentFile.path;
  const to = $("rename-path").value.trim();
  if (!to) {
    showRenameError("Enter a new path.");
    return;
  }
  if (to === from) {
    closeRenameDialog();
    return;
  }
  // Captured before the request, like the new-file dialog: a mid-flight
  // navigation must not refresh the wrong list.
  const stack = filesStack;
  clearRenameError();
  renamingFile = true;
  const btn = $("rename-ok");
  btn.disabled = true;
  let res;
  try {
    res = await api(`/api/stacks/${encodeURIComponent(stack)}/files`, {
      method: "PATCH",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ from, to }),
    });
  } catch (e) {
    renamingFile = false;
    btn.disabled = false;
    showRenameError(`Request failed: ${(e && e.message) || e}`);
    return;
  }
  renamingFile = false;
  btn.disabled = false;

  if (res.status === 200 && res.data && res.data.ok) {
    closeRenameDialog();
    toast(`Renamed “${res.data.from}” → “${res.data.to}”`, "ok");
    if (
      stack === filesStack &&
      route.view === "detail" &&
      currentFile &&
      currentFile.path === from
    ) {
      currentFile.path = res.data.to;
      $("files-title").textContent = res.data.to;
      await loadFileList();
    }
    return;
  }
  showRenameError((res.data && res.data.error) || `rename failed (HTTP ${res.status})`);
}

/* ---------- delete the open file ----------
 * Asks through the app's styled dialog (never the native confirm()) and
 * then deletes via the API. Unsaved edits are called out in the prompt;
 * the server refuses non-empty directories, so nothing recursive ever
 * happens from here. Errors surface as a toast — the dialog is already
 * gone by the time the response lands. */

let deletingFile = false; // a delete request is in flight

async function deleteCurrentFile() {
  if (!currentFile || deletingFile) return;
  const stack = filesStack;
  const path = currentFile.path;
  const ok = await askConfirm({
    title: "Delete file",
    body: `“${path}” will be deleted` +
      (dirty ? ", including its unsaved changes" : "") +
      ". This cannot be undone.",
    okLabel: "Delete",
  });
  // The selection may have moved while the dialog was up (a refresh, a
  // navigation): only delete what was confirmed.
  if (!ok || !currentFile || currentFile.path !== path) return;
  deletingFile = true;
  const btn = $("files-delete");
  btn.disabled = true;
  let res;
  try {
    res = await api(
      `/api/stacks/${encodeURIComponent(stack)}/files?path=${encodeURIComponent(path)}`,
      { method: "DELETE" }
    );
  } catch (e) {
    deletingFile = false;
    btn.disabled = false;
    toast(`Delete failed: ${(e && e.message) || e}`, "error");
    return;
  }
  deletingFile = false;
  btn.disabled = false;

  if (res.status === 200 && res.data && res.data.ok) {
    toast(`“${path}” deleted`, "ok");
    if (stack === filesStack && route.view === "detail") {
      if (currentFile && currentFile.path === path) {
        // The open file is gone: clear the editor, then let the list
        // refresh pick a default selection (the compose file).
        currentFile = null;
        setEditing(false);
        setDirty(false);
        $("files-title").textContent = "";
        $("files-meta").textContent = "";
        $("files-rename").disabled = true;
        $("files-delete").disabled = true;
      }
      await loadFileList();
    }
    return;
  }
  toast((res.data && res.data.error) || `delete failed (HTTP ${res.status})`, "error");
}

/* ---------- keyboard shortcuts dialog ---------- */

// Mirrors the new-stack dialog: focus in, Tab trapped, focus restored.
// The list itself is static markup — this only opens and closes it.

function helpOpen() {
  return !$("help-overlay").classList.contains("hidden");
}

function openHelp() {
  if (helpOpen()) return;
  $("help-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("help-overlay");
  // Focus lands on Close — the panel's only control and its safe exit.
  // It sits at the panel's end, though: on a short screen that scrolls
  // the overlay down and clips the title, so the view goes back to the
  // top (the trap still starts from Close).
  $("help-close").focus();
  $("help-overlay").scrollTop = 0;
}

function closeHelp() {
  if (!helpOpen()) return;
  $("help-overlay").classList.add("hidden");
  syncModalScroll();
  restoreFocus(null, null);
}

/* ---------- interactive terminal ---------- */

/* One dialog, two stages: "pick" asks which shell to run — the server
   probes the running container and offers the shells that exist there,
   while the field always accepts a manual path — and "run" hosts the
   xterm.js terminal wired to the server's WebSocket exec bridge: binary
   frames carry raw terminal bytes in both directions, text frames are
   JSON control (resize from the client; exit/error from the server).
   xterm and its fit addon are lazy-loaded from /vendor on the first
   open — most sessions never touch the terminal, and the page shouldn't
   pay for it (provenance: static/vendor/VENDOR.md). */

const TERM_DEFAULT_SHELL = "/bin/sh";
let termStack = null;       // stack the open dialog belongs to
let termService = null;     // service inside it
let term = null;            // xterm Terminal while the run stage is live
let termFit = null;         // its FitAddon
let termWs = null;          // the exec bridge's WebSocket
let termRO = null;          // keeps the terminal fitted to its host
let termVV = null;          // visualViewport refit handler (on-screen keyboard)
let termVVPending = false;  // its refit is scheduled (one rAF in flight)
let termAccCtrl = false;    // sticky Ctrl: applies to the next key typed (touch accessory row)
let termAccAlt = false;     // sticky Alt: ESC-prefixes the next key typed
let termAccKey = null;      // capture-phase keydown filter on the terminal host
let termExited = false;     // exit seen → stdin is dead, scrollback stays
let termConnecting = false; // session start in flight (assets loading)
let termSessionSeq = 0;     // connect generation: closes invalidate in-flight starts

function termOpen() {
  return !$("term-overlay").classList.contains("hidden");
}

// The run stage owns the keyboard completely (Tab is shell completion,
// Esc belongs to whatever runs inside), so the global handlers treat it
// differently from the pick stage.
function termRunning() {
  return termOpen() && !$("term-stage-run").classList.contains("hidden");
}

/* ----- lazy vendor loading ----- */

function loadTermTag(tag, attrs, what) {
  return new Promise((resolve, reject) => {
    const el = document.createElement(tag);
    for (const k in attrs) el[k] = attrs[k];
    el.onload = resolve;
    el.onerror = () => reject(new Error(`could not load ${what}`));
    document.head.appendChild(el);
  });
}

let termAssetsPromise = null;

function loadTermAssets() {
  if (window.Terminal && window.FitAddon) return Promise.resolve();
  if (!termAssetsPromise) {
    termAssetsPromise = (async () => {
      await loadTermTag(
        "link",
        { rel: "stylesheet", href: "/vendor/xterm/xterm.css" },
        "the terminal stylesheet"
      );
      // Both are UMD builds: xterm.js exposes the global `Terminal`, the
      // fit addon exposes `FitAddon` (whose class is `FitAddon.FitAddon`).
      await loadTermTag("script", { src: "/vendor/xterm/xterm.js" }, "xterm.js");
      await loadTermTag(
        "script",
        { src: "/vendor/addon-fit/addon-fit.js" },
        "the xterm fit addon"
      );
    })().catch((e) => {
      termAssetsPromise = null; // a failed load may be retried
      throw e;
    });
  }
  return termAssetsPromise;
}

/* ----- theming ----- */

/* Fixed ANSI palettes per theme; the neutrals (background, foreground,
   cursor, selection) come from the page's own tokens, so the terminal
   sits inside the UI instead of pasted on top of it. */
const TERM_ANSI_DARK = {
  black: "#393e4a",
  red: "#e06c75",
  green: "#98c379",
  yellow: "#e5c07b",
  blue: "#61afef",
  magenta: "#c678dd",
  cyan: "#56b6c2",
  white: "#d7dae0",
  brightBlack: "#6b7180",
  brightRed: "#e06c75",
  brightGreen: "#98c379",
  brightYellow: "#e5c07b",
  brightBlue: "#61afef",
  brightMagenta: "#c678dd",
  brightCyan: "#56b6c2",
  brightWhite: "#ffffff",
};

const TERM_ANSI_LIGHT = {
  black: "#24292f",
  red: "#cf222e",
  green: "#1a7f37",
  yellow: "#9a6700",
  blue: "#0969da",
  magenta: "#8250df",
  cyan: "#1b7c83",
  white: "#57606a",
  brightBlack: "#6e7781",
  brightRed: "#a40e26",
  brightGreen: "#116329",
  brightYellow: "#7d4e00",
  brightBlue: "#0550ae",
  brightMagenta: "#6639ba",
  brightCyan: "#145c63",
  brightWhite: "#8c959f",
};

function termTheme() {
  const cs = getComputedStyle(document.documentElement);
  const v = (name, fallback) => cs.getPropertyValue(name).trim() || fallback;
  return {
    background: v("--panel", "#0c0c0e"),
    foreground: v("--code-text", "#c9c9ce"),
    cursor: v("--accent", "#4f8cff"),
    cursorAccent: v("--panel", "#0c0c0e"),
    selectionBackground: v("--selection", "rgba(79, 140, 255, 0.35)"),
    ...(currentTheme() === "light" ? TERM_ANSI_LIGHT : TERM_ANSI_DARK),
  };
}

// Re-skin a running terminal after a theme toggle (no-op otherwise).
function retintTerminal() {
  if (term) term.options.theme = termTheme();
}

/* ----- stack-level entry: which service? ----- */

/* Services of `s` whose container can be attached to — the same gating as
   the chip's terminal button: defined in compose and something up (the
   server execs into Docker-running containers, starting or not).
   (Server reachability is the callers' concern: the button disables on
   apiFailed, the dialog reports a probe failure inline.) */
function attachableServices(s) {
  return (s && s.services ? s.services : []).filter((sv) => sv.up > 0 && sv.defined);
}

function termSvcOpen() {
  return !$("term-svc-overlay").classList.contains("hidden");
}

let termSvcStack = null; // stack the open picker belongs to

/* The detail page's Terminal button: one attachable service short-circuits
   straight into the terminal dialog; several opens the picker; none (a
   stale click on a just-disabled button) reports instead of opening a
   dialog that has nothing to attach to. */
function openTermFlow(stack) {
  const svc = attachableServices(stacks.find((x) => x.name === stack));
  if (svc.length === 0) {
    toast(`No running containers in “${stack}”`, "error");
    return;
  }
  if (svc.length === 1) return openTermDialog(stack, svc[0].name);
  openTermSvcPicker(stack);
}

/* The one dispatch for every action button in the UI (grid cards, service
   rows' hover icons, the row menu, the detail header and chips). `term`
   is not an action: with a service named it opens that service's terminal
   directly; without one it opens the flow that decides (picker when the
   stack has a choice, the dialog when it has exactly one). Everything
   else runs through onAction — stack-level when `svc` is null,
   per-service when it names one. */
function dispatchAction(stack, act, svc) {
  if (!stack || !act) return;
  if (act === "term") {
    if (svc) openTermDialog(stack, svc);
    else openTermFlow(stack);
    return;
  }
  onAction(stack, act, svc || null);
}

function openTermSvcPicker(stack) {
  const svc = attachableServices(stacks.find((x) => x.name === stack));
  // The state may have moved between the render and the click: re-check
  // and take the short-circuit path if the choice has disappeared.
  if (svc.length === 0) {
    toast(`No running containers in “${stack}”`, "error");
    return;
  }
  if (svc.length === 1) return openTermDialog(stack, svc[0].name);
  termSvcStack = stack;
  $("term-svc-title").textContent = `Terminal — ${stack}`;
  // One card per service: the name, plus the image it resolves to — the
  // hint that makes an opaque service name recognisable (services whose
  // config carried no image simply show the name alone).
  $("term-svc-list").innerHTML = svc
    .map((sv) => {
      const hint = sv.image
        ? `<span class="term-svc-image">${esc(sv.image)}</span>`
        : "";
      return (
        `<button type="button" class="term-svc-card" data-tsvc="${esc(sv.name)}">` +
        `<span class="term-svc-name">${esc(sv.name)}</span>${hint}</button>`
      );
    })
    .join("");
  $("term-svc-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("term-svc-overlay");
}

function closeTermSvcPicker() {
  if (!termSvcOpen()) return;
  termSvcStack = null;
  $("term-svc-overlay").classList.add("hidden");
  syncModalScroll();
  restoreFocus(null, null);
}

/* ----- pick stage ----- */

function openTermDialog(stack, svc) {
  if (termOpen()) return;
  termStack = stack;
  termService = svc;
  termExited = false;
  $("term-title").textContent = `Terminal — ${stack} · ${svc}`;
  // The title already names the stack and service; the hint only has to
  // say what the field wants.
  $("term-pick-hint").textContent = "Pick a shell or type any path.";
  $("term-shell").value = TERM_DEFAULT_SHELL;
  $("term-shell").classList.remove("invalid");
  clearTermPickError();
  $("term-suggest").innerHTML = "";
  $("term-suggest").classList.add("hidden");
  $("term-note").textContent = "";
  $("term-note").classList.add("hidden");
  $("term-overlay").classList.remove("hidden");
  syncModalScroll();
  rememberFocus();
  focusDialog("term-overlay");
  // Focus lands on the shell field — the dialog's whole purpose.
  $("term-shell").focus();
  probeTermShells(stack, svc);
}

function closeTerm() {
  if (!termOpen()) return;
  // An in-flight session start must not resurrect a closed dialog: the
  // asset-load continuation checks its generation token below — bumped
  // here, so a close (and any reopen) retires every pending start.
  termSessionSeq++;
  termConnecting = false;
  teardownTermSession();
  $("term-overlay").classList.add("hidden");
  $("term-overlay").classList.remove("term-running");
  $("term-stage-run").classList.add("hidden");
  $("term-stage-pick").classList.remove("hidden");
  setTermStatus("", "");
  syncModalScroll();
  restoreFocus(null, null);
}

function showTermPickError(msg) {
  $("term-pick-error").textContent = msg;
  $("term-pick-error").classList.remove("hidden");
  $("term-shell").classList.add("invalid");
}

function clearTermPickError() {
  $("term-pick-error").textContent = "";
  $("term-pick-error").classList.add("hidden");
  $("term-shell").classList.remove("invalid");
}

/* Asks the server which shells the running container actually has. The
   probe degrades gracefully (a 200 with an empty list and a note when
   nothing could be found), so the only hard failures are the dialog's
   own: a service that lost its container, or an unreachable server. */
async function probeTermShells(stack, svc) {
  let res;
  try {
    res = await api(
      `/api/stacks/${encodeURIComponent(stack)}/services/${encodeURIComponent(svc)}/shells`
    );
  } catch (e) {
    if (termOpen() && termStack === stack && !termRunning()) {
      showTermPickError(`Could not probe the container: ${(e && e.message) || e}`);
    }
    return;
  }
  // The dialog may have closed (or moved on to the run stage) meanwhile.
  if (!termOpen() || termStack !== stack || termRunning()) return;
  if (res.status !== 200) {
    showTermPickError(
      (res.data && res.data.error) || `probe failed (HTTP ${res.status})`
    );
    return;
  }
  const shells = Array.isArray(res.data.shells) ? res.data.shells : [];
  const note = typeof res.data.note === "string" ? res.data.note : "";
  const box = $("term-suggest");
  box.innerHTML = shells
    .map(
      (sh) =>
        `<button type="button" class="term-chip" data-shell="${esc(sh)}">${esc(sh)}</button>`
    )
    .join("");
  box.classList.toggle("hidden", shells.length === 0);
  if (note) {
    $("term-note").textContent = note;
    $("term-note").classList.remove("hidden");
  }
  // Prefill with the first found shell — unless the user already typed.
  const field = $("term-shell");
  if (shells.length && field.value === TERM_DEFAULT_SHELL) field.value = shells[0];
  markTermCurrentChip();
}

// Highlights the chip matching what's in the field (visual confirmation
// that a suggestion is what Connect would run).
function markTermCurrentChip() {
  const val = $("term-shell").value.trim();
  for (const chip of $("term-suggest").children) {
    chip.classList.toggle("current", chip.dataset.shell === val);
  }
}

/* ----- connect + run stage ----- */

function setTermStatus(text, kind) {
  const el = $("term-status");
  el.textContent = text;
  el.className = "term-status" + (kind ? ` ${kind}` : "");
}

async function connectTerm() {
  if (termConnecting || termRunning()) return;
  const shell = $("term-shell").value.trim();
  if (!shell) {
    showTermPickError("Enter a shell path, or pick a suggestion.");
    return;
  }
  clearTermPickError();
  termConnecting = true;
  // Generation token for this start: any close (or a newer connect) bumps
  // termSessionSeq, and the continuation below retires on a mismatch —
  // otherwise closing mid-load and reopening could start a session whose
  // pick stage the user already left (or cross two sessions' wiring).
  const gen = termSessionSeq;
  // Switch to the run stage right away: the terminal assets load into it,
  // and Close is already there if the user changes their mind.
  $("term-stage-pick").classList.add("hidden");
  $("term-stage-run").classList.remove("hidden");
  $("term-overlay").classList.add("term-running");
  setTermStatus("loading terminal…", "");
  try {
    await loadTermAssets();
  } catch (e) {
    if (gen !== termSessionSeq) return; // superseded or closed — stay out
    termConnecting = false;
    // Back to the pick stage with the error inline — Connect retries.
    $("term-stage-run").classList.add("hidden");
    $("term-stage-pick").classList.remove("hidden");
    $("term-overlay").classList.remove("term-running");
    showTermPickError(
      `${(e && e.message) || "could not load the terminal"} — try again.`
    );
    return;
  }
  // Close may have been hit while the assets were loading; a newer connect
  // owns the state entirely. Neither may this start continue into.
  if (gen !== termSessionSeq) return;
  if (!termOpen()) {
    termConnecting = false;
    return;
  }
  startTermSession(shell);
}

function startTermSession(shell) {
  const host = $("term-host");
  host.innerHTML = "";
  term = new window.Terminal({
    fontFamily:
      getComputedStyle(document.documentElement).getPropertyValue("--mono").trim() ||
      "monospace",
    fontSize: 13,
    cursorBlink: true,
    scrollback: 4000,
    theme: termTheme(),
  });
  termFit = new window.FitAddon.FitAddon();
  term.loadAddon(termFit);
  term.open(host);
  // Fit once the host has its final box; the observer keeps it fitted
  // afterwards (window resizes, the panel's own transitions).
  fitTerm();
  if (!termRO) termRO = new ResizeObserver(fitTerm);
  termRO.observe(host);
  // The on-screen keyboard changes the visual viewport without every
  // browser firing a window resize — refit when it does. One rAF at a
  // time coalesces the keyboard's burst of resize events into a single
  // fit per frame. interactive-widget=resizes-content handles the layout
  // side; this catches the rest.
  if (!termVV && window.visualViewport) {
    termVV = () => {
      if (termVVPending) return;
      termVVPending = true;
      requestAnimationFrame(() => {
        termVVPending = false;
        fitTerm();
      });
    };
    window.visualViewport.addEventListener("resize", termVV);
  }

  // Accessory keys (touch devices only): the on-screen keyboard has no
  // Esc/Tab/modifiers/arrows. The row's buttons send their sequences
  // down the stdin path; this capture-phase filter applies the sticky
  // Ctrl/Alt to whatever gets typed next. The host element survives
  // across sessions, so the listener is attached once.
  if (!termAccKey) {
    termAccKey = (e) => {
      if (!termAccCtrl && !termAccAlt) return;
      // Native modifier combos are the hardware keyboard's business.
      if (e.ctrlKey || e.altKey || e.metaKey) return;
      // The sticky modifiers behave like holding the key down: they are
      // consumed by the keystroke they actually combine with. Named keys
      // (Enter, Backspace, arrows) and characters with no Ctrl mapping
      // (digits) pass through untouched and leave the arm in place.
      if (e.key.length !== 1) return; // xterm's business
      const ctrl = termAccCtrl;
      const alt = termAccAlt;
      let out = e.key;
      if (ctrl) {
        out = termAccCtrlByte(e.key);
        if (out === null) return; // no standard Ctrl mapping: let it through
      }
      if (alt) out = "\x1b" + out;
      setTermAccMods(false, false); // this keystroke used the arm
      e.preventDefault();
      e.stopPropagation();
      sendTermInput(out);
    };
    host.addEventListener("keydown", termAccKey, true);
  }

  term.onData(sendTermInput);
  term.onResize(({ cols, rows }) => {
    sendTermControl({ type: "resize", cols, rows });
  });

  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const url =
    `${proto}//${location.host}/api/stacks/${encodeURIComponent(termStack)}` +
    `/services/${encodeURIComponent(termService)}/attach?shell=${encodeURIComponent(shell)}`;
  setTermStatus("connecting…", "");
  let ws;
  try {
    ws = new WebSocket(url);
  } catch (e) {
    termConnecting = false;
    setTermStatus(`could not open the connection: ${(e && e.message) || e}`, "err");
    return;
  }
  termWs = ws;
  ws.binaryType = "arraybuffer";
  ws.onopen = () => {
    setTermStatus("", "");
    // Align the pty with the fitted terminal right away.
    sendTermControl({ type: "resize", cols: term.cols, rows: term.rows });
    term.focus();
  };
  ws.onmessage = (ev) => {
    if (typeof ev.data === "string") {
      // Control frame: exit / error. An unparseable frame is ignored —
      // a terminal that keeps showing its scrollback beats a dead one.
      let frame;
      try {
        frame = JSON.parse(ev.data);
      } catch {
        return;
      }
      if (frame.type === "exit") {
        // A shell that has exited has nothing left to say: close the
        // dialog at once — a live-looking terminal invites typing into a
        // dead connection — and let a toast carry the exit code.
        closeTerm();
        const code = Number(frame.code) || 0;
        if (code === 0) toast("Terminal — shell exited (0)", "ok");
        else toast(`Terminal — shell exited (code ${code})`, "error");
      } else if (frame.type === "error") {
        setTermStatus(frame.message || "terminal error", "err");
      }
      return;
    }
    if (term) term.write(new Uint8Array(ev.data));
  };
  ws.onclose = () => {
    if (term) term.options.disableStdin = true;
    termWs = null;
    // The exit frame arrives before the close and sets the better message;
    // anything else means the bridge went away mid-session.
    if (!termExited) {
      termExited = true;
      setTermStatus("disconnected", "err");
    }
  };
  // onerror is always followed by onclose, which reports the failure.
  ws.onerror = () => {};
  termConnecting = false;
}

function sendTermControl(obj) {
  if (termWs && termWs.readyState === WebSocket.OPEN) {
    termWs.send(JSON.stringify(obj));
  }
}

/* ---------- terminal accessory keys (touch) ----------

   Phones' on-screen keyboards lack Esc/Tab/modifiers/arrows — without
   them vim, top, and Ctrl+C are out of reach. The row below the terminal
   (see .term-acc) fills the gaps: plain keys send their escape sequence
   straight down the stdin path; Ctrl/Alt stay armed until the next key
   typed (or another tap cancels), and a capture-phase keydown filter
   folds them into what xterm would otherwise receive. */

const TERM_ACC_SEQUENCES = {
  esc: "\x1b",
  tab: "\t",
  left: "\x1b[D",
  up: "\x1b[A",
  right: "\x1b[C",
  down: "\x1b[B",
};

// The arrow keys' CSI final bytes, for the modifier combos below.
const TERM_ACC_ARROW = { left: "D", up: "A", right: "C", down: "B" };

/* What an accessory tap sends. Armed sticky modifiers combine with the
   arrows the way xterm encodes them (CSI 1 ; mod, mod = 1 + 2·Alt + 4·Ctrl),
   so vim/tmux/fzf read a tapped Ctrl+← like a hardware one — and the
   combo is then consumed, like every applied keystroke. Esc/Tab have no
   modifier forms worth sending: they ignore the arm (and keep it) rather
   than silently dropping it. */
function termAccSeq(name) {
  const mod = (termAccCtrl ? 4 : 0) | (termAccAlt ? 2 : 0);
  if (!mod || !TERM_ACC_ARROW[name]) return TERM_ACC_SEQUENCES[name];
  setTermAccMods(false, false);
  return `\x1b[1;${1 + mod}${TERM_ACC_ARROW[name]}`;
}

// Terminal stdin: one path for everything the terminal emits — xterm's
// own key events and the accessory row alike. stdin is a BINARY frame;
// text frames are control-only (see sendTermControl). The encoder is
// stateless and reused: one allocation per page, not one per keystroke.
const TERM_ENC = new TextEncoder();
function sendTermInput(data) {
  if (termWs && termWs.readyState === WebSocket.OPEN && !termExited) {
    termWs.send(TERM_ENC.encode(data));
  }
}

// Ctrl+key → the C0 control byte terminals use for the combination;
// null where there is no standard mapping (digits and the like pass
// through untouched).
function termAccCtrlByte(key) {
  const c = key.toUpperCase();
  if (c >= "A" && c <= "Z") return String.fromCharCode(c.charCodeAt(0) - 64);
  if (c === "@" || c === "`" || c === " ") return "\x00";
  if (c === "[") return "\x1b";
  if (c === "\\") return "\x1c";
  if (c === "]") return "\x1d";
  if (c === "^") return "\x1e";
  if (c === "_") return "\x1f";
  return null;
}

function setTermAccMods(ctrl, alt) {
  termAccCtrl = ctrl;
  termAccAlt = alt;
  const acc = $("term-acc");
  for (const [name, on] of [["ctrl", ctrl], ["alt", alt]]) {
    const btn = acc.querySelector(`[data-acc="${name}"]`);
    btn.setAttribute("aria-pressed", String(on));
    btn.classList.toggle("on", on);
  }
}

// Refit the terminal to its host. A zero-size host (stage hidden) must
// never drive a resize to 0×0, so the measurement gates the fit.
function fitTerm() {
  const host = $("term-host");
  if (!termFit || !term || host.clientWidth < 2 || host.clientHeight < 2) return;
  try {
    termFit.fit();
  } catch {
    // A failed fit is cosmetic; the terminal keeps its last geometry.
  }
}

// Tears the session down without touching the dialog's stage classes:
// used by closeTerm (full reset) and defensively by leaveDetail.
function teardownTermSession() {
  if (termRO) {
    termRO.disconnect();
    termRO = null;
  }
  if (termVV && window.visualViewport) {
    window.visualViewport.removeEventListener("resize", termVV);
    termVV = null;
    termVVPending = false;
  }
  if (termAccKey) {
    $("term-host").removeEventListener("keydown", termAccKey, true);
    termAccKey = null;
  }
  setTermAccMods(false, false);
  if (termWs) {
    // Detach the handlers first: a deliberate close must not report
    // "disconnected" over an exit the user already saw.
    termWs.onopen = termWs.onmessage = termWs.onerror = termWs.onclose = null;
    try {
      termWs.close();
    } catch {
      // Already closed — nothing to tear down.
    }
    termWs = null;
  }
  if (term) {
    try {
      term.dispose();
    } catch {
      // Disposal failure can't strand anything: the host is cleared below.
    }
    term = null;
  }
  termFit = null;
  termExited = false;
  $("term-host").innerHTML = "";
}

/* ---------- live logs ---------- */

const MAX_LOG_LINES = 5000; // client-side cap; oldest lines are dropped

function startLogStream() {
  stopLogStream();
  if (!logsStack) return;
  // A fresh stream tails from the start: don't mix old and new output.
  logEntries = [];
  logFollow = true;
  logPendingNew = 0;
  clearLogsDom();
  updateLogsCount();
  updateJumpBtn();
  const params = new URLSearchParams({ tail: $("logs-tail").value });
  if (logsService) params.set("service", logsService);
  const es = new EventSource(`/api/stacks/${encodeURIComponent(logsStack)}/logs?${params.toString()}`);
  logsEs = es;
  logsPhase = "streaming";
  es.onopen = () => {
    // A reconnect no longer touches the buffer: every frame carries its
    // seq as the SSE id, the browser sends it back as `Last-Event-ID`, and
    // the hub resumes from there — the missed lines just arrive. The one
    // thing that may still follow a reconnect is a `reset` frame (a gap the
    // ring can't cover: wrap, reap, or a seq space that restarted); see the
    // listener below.
    logRetryDelay = 1000;
    setLive(true);
  };
  // A fresh seed — a new view, or a reconnect whose gap fell out of the
  // ring — arrives behind a `reset` frame: drop the buffer so the seed that
  // follows is the whole story, not an append to a stale pane. An exact
  // resume sends no reset, and the pane keeps what it had.
  es.addEventListener("reset", () => {
    if (logsEs !== es) return; // superseded stream; ignore its late frames
    logEntries = [];
    logPendingNew = 0;
    // Rebuild rather than just clear: an active filter that matches nothing
    // in the reseeded pane gets its zero-match note back — a blank pane
    // under a filter otherwise reads as a dead stream.
    rerenderLogs();
  });
  // Container stdout: a bare `data:` frame.
  es.onmessage = (e) => appendLog(e.data);
  // Container stderr arrives as a named event — `onmessage` never fires for
  // those. Prefixed so it reads as container output, not stdout.
  es.addEventListener("stderr", (e) => appendLog("[stderr] " + e.data));
  // Stack-action output (docker compose progress) interleaves with the
  // container logs in stream order: a named event carrying the raw line,
  // rendered inline as a styled entry — not a popup or a separate strip.
  es.addEventListener("action", (e) => {
    if (logsEs !== es) return; // superseded stream; ignore its late events
    appendAction(e.data);
  });
  // The stream never ends server-side (the hub keeps action output flowing
  // even with no containers up), so there is no `done` event to handle.
  es.onerror = () => {
    if (logsEs !== es) return; // superseded stream; ignore its late events
    setLive(false);
    $("logs-status").textContent = "reconnecting…";
    // CONNECTING means the browser is already retrying on its own and will
    // recover when the server answers again. CLOSED is terminal — the server
    // answered a retry with an error (404/5xx) — and EventSource never tries
    // again from there. Rebuild the stream manually with backoff instead of
    // sticking on "reconnecting…" until the user navigates away and back.
    if (es.readyState !== EventSource.CLOSED) return;
    es.close();
    logsEs = null;
    clearTimeout(logRetryTimer);
    logRetryTimer = setTimeout(() => {
      logRetryTimer = null;
      startLogStream();
    }, logRetryDelay);
    logRetryDelay = Math.min(logRetryDelay * 2, 15000);
  };
}

function setLive(on) {
  $("logs-live").classList.toggle("on", on);
  if (on) $("logs-status").textContent = "";
}

function stopLogStream() {
  clearTimeout(logRetryTimer);
  logRetryTimer = null;
  if (logsEs) { logsEs.close(); logsEs = null; }
  logQueue = [];
  $("logs-status").textContent = "";
  setLive(false);
}

// Log entries are queued and flushed once per animation frame: a chatty
// service would otherwise force a DOM write per line.
let logQueue = [];
let logFlushPending = false;

/* The log body mixes two kinds of content. Container log lines are plain
   text appended to a persistent Text node with appendData — O(new lines) —
   instead of `textContent +=`, which rewrites the whole body per flush.
   Stack-action output (docker compose progress) interleaves inline as
   styled .log-action block divs. Consecutive container lines share one Text
   node; an action line closes the run and appends a styled div, and the
   next container line opens a fresh run. The DOM copy is bounded like the
   entry buffer: once it grows past the cap plus a headroom, it is rebuilt
   from the (trimmed) buffer, so a long session's DOM stays small instead of
   growing forever. */
let logDomText = null; // the current Text run inside #logs-body; null when
                       // the last rendered entry was an action line
let logDomLines = 0;   // lines currently in the DOM

function clearLogsDom() {
  $("logs-body").textContent = "";
  logDomText = null;
  logDomLines = 0;
}

function pushLogEntry(en) {
  logQueue.push(en);
  if (logFlushPending) return;
  logFlushPending = true;
  requestAnimationFrame(flushLogs);
}

/* A container log line (stdout, or stderr with its prefix). */
function appendLog(text) {
  pushLogEntry({ action: false, text });
}

/* A line of stack-action output — rendered inline, styled apart from
   container output so the two read as distinct textures of one stream. */
function appendAction(text) {
  pushLogEntry({ action: true, text });
}

function flushLogs() {
  logFlushPending = false;
  if (!logQueue.length) return;
  const entries = logQueue;
  logQueue = [];
  for (const en of entries) logEntries.push(en);
  if (logEntries.length > MAX_LOG_LINES) {
    logEntries.splice(0, logEntries.length - MAX_LOG_LINES);
  }
  if (logFollow) {
    const body = $("logs-body");
    let rendered = 0;
    for (const en of entries) {
      if (!matchesLogEntry(en)) continue;
      renderLogEntry(body, en);
      rendered++;
    }
    if (rendered) {
      // A matching line just landed: an empty-filter note in the pane, if
      // any, is stale — the filter does match something now.
      const note = body.querySelector(".log-none");
      if (note) note.remove();
      if (logDomLines > MAX_LOG_LINES + 500) {
        rerenderLogs(); // bound the DOM: rebuild from the trimmed buffer
      } else {
        body.scrollTop = body.scrollHeight;
      }
    }
  } else {
    // Paused: keep the DOM untouched so the reading position never jumps;
    // the jump button offers the accumulated count instead.
    for (const en of entries) if (matchesLogEntry(en)) logPendingNew++;
  }
  updateLogsCount();
  updateJumpBtn();
}

/* Render one entry into the body. A container line extends the current Text
   run — a leading \n separates it from the run's previous line; runs carry
   no trailing newline, so an action div that follows never doubles up a
   blank line. An action line closes the run and appends a styled block div. */
function renderLogEntry(body, en) {
  if (en.action) {
    logDomText = null;
    const div = document.createElement("div");
    div.className = "log-action";
    div.textContent = en.text;
    body.appendChild(div);
  } else {
    if (!logDomText) {
      logDomText = document.createTextNode("");
      body.appendChild(logDomText);
    } else {
      logDomText.appendData("\n");
    }
    logDomText.appendData(en.text);
  }
  logDomLines++;
}

/* ----- log line filter ----- */

let logFilterText = "";

function matchesLogEntry(en) {
  return !logFilterText || en.text.toLowerCase().includes(logFilterText);
}

/* Rebuild the visible DOM from the entry buffer (filter change, or resuming
   the follow after a pause buffered new lines out of sight). Also the trim
   path: rebuilding from the capped buffer keeps the DOM bounded. */
function rerenderLogs() {
  const body = $("logs-body");
  body.textContent = "";
  logDomText = null;
  logDomLines = 0;
  let shown = 0;
  for (const en of logEntries) {
    if (!matchesLogEntry(en)) continue;
    renderLogEntry(body, en);
    shown++;
  }
  if (logFilterText && !shown) {
    // A filter that matches nothing must not read as a dead stream. The
    // head's match count says so — but phones hide the count (see the
    // responsive section), so the pane says it too.
    const note = document.createElement("div");
    note.className = "log-none";
    note.textContent = `no lines match “${logFilterText}”`;
    body.appendChild(note);
  }
  if (logFollow) body.scrollTop = body.scrollHeight;
  updateLogsCount();
}

function updateLogsCount() {
  const n = logEntries.length;
  if (!n) {
    $("logs-count").textContent = "";
    return;
  }
  // While filtering, lead with the match count: a blank pane showing only
  // the buffer total reads like a dead stream, not an empty result.
  if (logFilterText) {
    let m = 0;
    for (const en of logEntries) if (matchesLogEntry(en)) m++;
    $("logs-count").textContent =
      `${m.toLocaleString()} / ${n.toLocaleString()} line${n === 1 ? "" : "s"} match`;
    return;
  }
  $("logs-count").textContent = `${n.toLocaleString()} line${n === 1 ? "" : "s"}`;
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

/* ---------- usage charts (detail page) ---------- */

/* The Usage tab polls /api/stacks/{name}/stats while it is open. The
   server samples usage in the background and keeps a two-minute sliding
   window per stack. The first poll takes the whole window (the charts
   open full, even mid-session, and every client watches the same
   server-side timeline); later polls pass `?since=<t>` and only append
   the samples taken since — a fraction of the payload of the old
   wholesale replace. A `resync` response (the cursor fell behind the
   server's retention window, e.g. after a long sleep) replaces the
   buffer instead. Two hand-rolled canvas charts (CPU percent and memory
   used per container) render the samples — no chart library: a few
   polylines are all we need, and the app stays dependency-free. */

const USAGE_POLL_MS = 2000;     // stats poll interval while the tab is open
const USAGE_WINDOW_MS = 120000; // chart x-axis window — matches the server's history window
const USAGE_COLORS = ["#4f8cff", "#3ddc84", "#ffb454", "#ff5d5d", "#b57cff", "#4fd2e8", "#ff8ac2", "#a4c05e"];

let detailTab = "logs"; // which pane of the logs/usage pair is showing
let usageTimer = null;
let usageStack = null;  // stack the current samples belong to
let usageSamples = [];  // server history: [{ t, rows: [ContainerStats, ...] }], oldest first
let usageSince = null;  // t of the newest sample seen — the incremental-poll cursor
let usageFetching = false;
const usageColors = new Map(); // container name → chart color
let usageColorSeq = 0;

/* Stable color per container name for as long as the stack is open. */
function usageColor(name) {
  let c = usageColors.get(name);
  if (!c) {
    c = USAGE_COLORS[usageColorSeq++ % USAGE_COLORS.length];
    usageColors.set(name, c);
  }
  return c;
}

/* ----- tab switching ----- */

function setDetailTab(tab) {
  if (tab !== "logs" && tab !== "usage") return;
  detailTab = tab;
  const onLogs = tab === "logs";
  for (const [id, on] of [["tab-logs", onLogs], ["tab-usage", !onLogs]]) {
    const b = $(id);
    b.classList.toggle("on", on);
    b.setAttribute("aria-selected", String(on));
  }
  $("logs-view").classList.toggle("hidden", !onLogs);
  $("usage-view").classList.toggle("hidden", onLogs);
  // Log-only chrome (filter, wrap, tail, live dot, counters) steps aside.
  $("logs-pane").classList.toggle("usage-mode", !onLogs);
  if (onLogs) stopUsagePolling();
  else startUsagePolling();
}

/* ----- polling lifecycle ----- */

function startUsagePolling() {
  stopUsagePolling();
  usageStack = route.stack;
  usageSamples = [];
  usageSince = null;
  usageFetching = false;
  renderUsageLegend([]);
  hideUsageNote();
  pollUsage(); // first sample without waiting a full interval
  usageTimer = setInterval(() => {
    // Hidden tabs are throttled by browsers anyway; don't pile up requests.
    if (!document.hidden) pollUsage();
  }, USAGE_POLL_MS);
}

function stopUsagePolling() {
  if (usageTimer) {
    clearInterval(usageTimer);
    usageTimer = null;
  }
  usageStack = null;
}

/* New stack (or leaving the detail page): drop every trace of the old one. */
function resetUsage() {
  stopUsagePolling();
  usageSamples = [];
  usageSince = null;
  usageColors.clear();
  usageColorSeq = 0;
  renderUsageLegend([]);
  hideUsageNote();
}

async function pollUsage() {
  const stack = usageStack;
  if (!stack || usageFetching) return;
  usageFetching = true;
  try {
    // Incremental after the first poll: only the samples taken since the
    // newest one we hold. `resync` (cursor behind the server's retention
    // window) means the buffer can't be trusted — replace it.
    const qs = usageSince == null ? "" : `?since=${usageSince}`;
    const r = await api(`/api/stacks/${encodeURIComponent(stack)}/stats${qs}`);
    // Navigated to another stack (or tab) while the request was in flight.
    if (stack !== usageStack || detailTab !== "usage") return;
    const d = r.data || {};
    if (!r.data || !d.ok || !Array.isArray(d.containers)) {
      showUsageNote(d.error || `stats unavailable (HTTP ${r.status})`);
      return;
    }
    hideUsageNote();
    if (!d.containers.length) {
      usageSamples = [];
      renderUsageLegend([]);
      showUsageNote("No running containers — usage shows up once the stack is up.");
      drawUsageCharts();
      return;
    }
    const fresh = (Array.isArray(d.history) ? d.history : []).filter(
      (s) => s && typeof s.t === "number" && Array.isArray(s.rows)
    );
    if (usageSince == null || d.resync) {
      usageSamples = fresh;
    } else {
      usageSamples = usageSamples.concat(fresh);
    }
    if (fresh.length) usageSince = fresh[fresh.length - 1].t;
    // The server's window bounds what it sends, but a resync-less append
    // after a long hidden-tab stall could pile up; keep the buffer inside
    // the chart window (sample `t`s are server-clock, the chart already
    // plots them against Date.now() — same host, same clock).
    const cutoff = Date.now() - USAGE_WINDOW_MS;
    usageSamples = usageSamples.filter((s) => s.t > cutoff);
    renderUsageLegend(d.containers);
    drawUsageCharts();
  } catch (e) {
    if (stack === usageStack) showUsageNote(String((e && e.message) || e));
  } finally {
    usageFetching = false;
  }
}

/* ----- legend / note ----- */

/* One row per container: color swatch, name, current cpu, mem used / limit. */
function renderUsageLegend(containers) {
  const el = $("usage-legend");
  if (!containers.length) {
    el.innerHTML = "";
    return;
  }
  el.innerHTML = containers
    .map((c) => {
      const color = usageColor(c.name);
      const mem =
        c.mem_used != null
          ? `${fmtBytes(c.mem_used)}${c.mem_limit != null ? ` / ${fmtBytes(c.mem_limit)}` : ""}`
          : "—";
      return (
        `<span class="usage-item" title="${esc(c.name)}">` +
        `<span class="usage-swatch" style="background:${color}"></span>` +
        `<span class="usage-name">${esc(c.name)}</span>` +
        `<span class="usage-val">${fmtCpu(c.cpu_pct)}</span>` +
        `<span class="usage-val usage-dim">${mem}</span>` +
        `</span>`
      );
    })
    .join("");
}

function showUsageNote(text) {
  const el = $("usage-note");
  el.textContent = text;
  el.classList.remove("hidden");
}

function hideUsageNote() {
  $("usage-note").classList.add("hidden");
}

/* ----- chart drawing ----- */

/* The charts read their colors from CSS and canvases don't reflow on their
   own, so theme switches and pane resizes need an explicit repaint. */
function redrawUsage() {
  if (detailTab !== "usage" || $("usage-view").classList.contains("hidden")) return;
  drawUsageCharts();
}

function drawUsageCharts() {
  drawUsageChart($("chart-cpu"), "cpu");
  drawUsageChart($("chart-mem"), "mem");
}

function drawUsageChart(canvas, key) {
  const css = getComputedStyle(document.documentElement);
  const gridColor = (css.getPropertyValue("--border-soft") || "#1d1d21").trim();
  const axisColor = (css.getPropertyValue("--text-faint") || "#6a6b73").trim();
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  if (!w || !h) return; // hidden pane
  const pw = Math.round(w * dpr);
  const ph = Math.round(h * dpr);
  if (canvas.width !== pw || canvas.height !== ph) {
    canvas.width = pw;
    canvas.height = ph;
  }
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  const padL = 48;
  const padR = 10;
  const padT = 8;
  const padB = 18;
  const iw = w - padL - padR;
  const ih = h - padT - padB;
  if (iw <= 20 || ih <= 20) return;

  const now = Date.now();
  const t0 = now - USAGE_WINDOW_MS;

  // Y scale: a nice round ceiling above the largest value in the window.
  let maxV = 0;
  for (const s of usageSamples) {
    for (const r of s.rows) maxV = Math.max(maxV, metricValue(r, key));
  }
  // CPU keeps a 10% floor so an idle stack still shows a readable scale.
  const yMax = Math.max(niceCeil(maxV), key === "cpu" ? 10 : 1);

  ctx.font = "10px system-ui, sans-serif";
  // Horizontal gridlines + y labels, four divisions.
  ctx.lineWidth = 1;
  ctx.textAlign = "right";
  ctx.textBaseline = "middle";
  for (let i = 0; i <= 4; i++) {
    const v = (yMax * i) / 4;
    const y = Math.round(padT + ih - (v / yMax) * ih) + 0.5;
    ctx.strokeStyle = gridColor;
    ctx.beginPath();
    ctx.moveTo(padL, y);
    ctx.lineTo(padL + iw, y);
    ctx.stroke();
    ctx.fillStyle = axisColor;
    ctx.fillText(key === "cpu" ? fmtAxisPct(v) : fmtBytes(v), padL - 6, y);
  }

  // X ticks every 30 s, labeled with their age.
  ctx.textAlign = "center";
  ctx.textBaseline = "top";
  const stepMs = 30000;
  for (let t = Math.ceil(t0 / stepMs) * stepMs; t <= now; t += stepMs) {
    const x = padL + ((t - t0) / USAGE_WINDOW_MS) * iw;
    if (x < padL - 1 || x > padL + iw + 1) continue;
    const px = Math.round(x) + 0.5;
    ctx.strokeStyle = gridColor;
    ctx.beginPath();
    ctx.moveTo(px, padT + ih);
    ctx.lineTo(px, padT + ih + 3);
    ctx.stroke();
    const age = Math.round((now - t) / 1000);
    ctx.fillStyle = axisColor;
    ctx.fillText(age <= 1 ? "now" : `-${age}s`, x, padT + ih + 5);
  }

  // One polyline per container. A missing sample breaks the line instead of
  // drawing a fake straight segment across the gap.
  const names = new Set();
  for (const s of usageSamples) for (const r of s.rows) names.add(r.name);
  for (const name of names) {
    const color = usageColor(name);
    ctx.strokeStyle = color;
    ctx.lineWidth = 1.6;
    ctx.lineJoin = "round";
    ctx.beginPath();
    let pen = false;
    let lastX = 0;
    let lastY = 0;
    for (const s of usageSamples) {
      const r = s.rows.find((x) => x.name === name);
      if (!r) {
        pen = false;
        continue;
      }
      const x = Math.max(padL, padL + ((s.t - t0) / USAGE_WINDOW_MS) * iw);
      const y = padT + ih - Math.min(1, metricValue(r, key) / yMax) * ih;
      if (pen) ctx.lineTo(x, y);
      else ctx.moveTo(x, y);
      pen = true;
      lastX = x;
      lastY = y;
    }
    ctx.stroke();
    // Dot on the newest sample so the current value is easy to spot.
    if (pen) {
      ctx.fillStyle = color;
      ctx.beginPath();
      ctx.arc(lastX, lastY, 2.2, 0, Math.PI * 2);
      ctx.fill();
    }
  }
}

function metricValue(row, key) {
  return key === "cpu" ? row.cpu_pct || 0 : row.mem_used || 0;
}

/* Rounds up to the next 1/2/5×10^n so the axis labels stay readable. */
function niceCeil(v) {
  if (!(v > 0)) return 0;
  const base = Math.pow(10, Math.floor(Math.log10(v)));
  const frac = v / base;
  const nice = frac <= 1 ? 1 : frac <= 2 ? 2 : frac <= 5 ? 5 : 10;
  return nice * base;
}

function fmtAxisPct(v) {
  if (v === 0) return "0";
  return String(Math.round(v * 10) / 10);
}

/* ---------- file browser / editor ---------- */

const COMPOSE_NAMES = new Set(["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml"]);

let filesStack = null;
let currentFile = null; // { path, isText, size, mtimeMs, content }
let editing = false;
let dirty = false;
let fileLoadSeq = 0; // guards against out-of-order responses
let filesPending = false; // the stack wasn't known yet; load the list when it appears

function fmtSize(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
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

/* Directories the user opened, by path. The tree starts fully collapsed;
   this set is what stays open across re-renders (a refresh doesn't pop
   anything shut or open), and clears on pane reset. */
const expandedDirs = new Set();

/* Per-directory listings, keyed by directory path ("" = the stack root):
   { entries, total, loading, error }. `entries` holds every
   entry loaded so far for that directory — "show more" appends the next
   page. Directories load lazily (on expand) and paginate, so a huge stack
   directory never truncates the tree: the server caps one page, never the
   whole listing. */
const dirListings = new Map();
// Listing generation: in-flight directory fetches from an older generation
// (pane reset, stack switch, list reload) are dropped when they land.
let fileListSeq = 0;

const DIR_CHEVRON_SVG =
  '<svg viewBox="0 0 24 24" width="11" height="11" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="m9 6 6 6-6 6"/></svg>';
const DIR_FOLDER_SVG =
  '<svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>';

async function loadFileList() {
  const stack = filesStack;
  const seq = ++fileListSeq; // supersedes any in-flight directory fetch
  const listEl = $("files-list");
  listEl.innerHTML = '<div class="file-item"><span class="file-path">loading…</span></div>';
  const r = await api(`/api/stacks/${encodeURIComponent(stack)}/files`);
  if (stack !== filesStack || seq !== fileListSeq) return; // navigated away mid-request
  const d = r.data || {};
  if (!r.data || !d.ok || !Array.isArray(d.files)) {
    dirListings.clear();
    listEl.innerHTML = "";
    showNotice(d.error || `could not list files (HTTP ${r.status})`);
    return;
  }
  dirListings.clear();
  dirListings.set("", {
    entries: d.files,
    total: typeof d.total === "number" ? d.total : d.files.length,
    loading: false,
    error: null,
  });
  if (!d.files.length) {
    listEl.innerHTML = "";
    showNotice("This stack directory is empty.");
    return;
  }
  // Only pick a default selection when nothing is open (fresh open); after
  // e.g. a save the list is refreshed but the current file stays selected.
  // Default: the stack's compose file, else the first top-level text file —
  // stack discovery only ever sees compose files at the root, so the root
  // page is the whole story for picking one.
  const freshOpen = !currentFile;
  let target = null;
  if (freshOpen) {
    const compose = d.files.find(
      (f) => !f.is_dir && COMPOSE_NAMES.has(f.path.split("/").pop().toLowerCase())
    );
    target = compose || d.files.find((f) => !f.is_dir && f.is_text);
  }
  renderFileTree();
  // A refresh keeps whatever was expanded: re-fetch those directories in
  // parallel (each fetch renders itself; one that vanished on disk answers
  // with a 404 and drops out of the tree).
  for (const p of expandedDirs) fetchDirListing(p, 0);
  if (target) await selectFile(target.path);
  else if (freshOpen && !d.files.some((f) => !f.is_dir && f.is_text)) {
    showNotice("No text files in this stack directory.");
  }
}

/* Fetches one page of a directory's listing into dirListings: `offset` 0
   replaces whatever was cached (a first expand, a refresh), beyond that it
   appends the next page ("show more"). Renders as it goes, so the tree
   shows a loading row while the request is in flight. Fetches from a
   superseded generation (pane reset, stack switch, list reload) are
   dropped; a directory that vanished mid-flight (renamed or deleted while
   collapsed) is forgotten instead of erroring. */
async function fetchDirListing(dirPath, offset) {
  const stack = filesStack;
  const seq = fileListSeq;
  const current = () => stack === filesStack && seq === fileListSeq;
  let st = dirListings.get(dirPath);
  if (!st) {
    st = { entries: [], total: 0, loading: false, error: null };
    dirListings.set(dirPath, st);
  }
  if (st.loading) return; // a page for this directory is already in flight
  st.loading = true;
  st.error = null;
  renderFileTree();
  let d;
  try {
    const r = await api(
      `/api/stacks/${encodeURIComponent(stack)}/files` +
        `?path=${encodeURIComponent(dirPath)}&offset=${offset}`
    );
    if (!current()) return;
    if (r.status === 404) {
      expandedDirs.delete(dirPath);
      dirListings.delete(dirPath);
      renderFileTree();
      return;
    }
    d = r.data || {};
    if (!r.data || !d.ok || !Array.isArray(d.files)) {
      st.error = (r.data && r.data.error) || `HTTP ${r.status}`;
      st.loading = false;
      renderFileTree();
      return;
    }
    st.entries = offset === 0 ? d.files : st.entries.concat(d.files);
    st.total = typeof d.total === "number" ? d.total : st.entries.length;
    st.loading = false;
  } catch (e) {
    if (!current()) return;
    st.error = String((e && e.message) || e);
    st.loading = false;
  }
  renderFileTree();
}

/* Renders the tree from the loaded directory listings: the root page, then
   every expanded directory's page(s), fetched lazily on expand. The rows a
   directory's state calls for — loading, a failed load, a "show more"
   continuation — are part of the tree, so a partial view always says so. */
function renderFileTree() {
  const root = dirListings.get("");
  if (!root) return;
  const listEl = $("files-list");
  listEl.innerHTML = "";
  const frag = document.createDocumentFragment();

  // A non-file row: informational ("loading…") or a continuation button
  // ("show more", a failed load's retry). `text` arrives plain and
  // unescaped: it is escaped here for the row, and the same text becomes
  // the row's tooltip — a load error easily outgrows the row's ellipsis,
  // and the tooltip is how its whole message gets read.
  const noteRow = (depth, cls, text, onClick) => {
    const row = document.createElement(onClick ? "button" : "div");
    if (onClick) row.type = "button";
    row.className = `file-item ${cls}`;
    row.style.setProperty("--depth", depth);
    row.innerHTML = `<span class="file-path">${esc(text)}</span>`;
    row.title = text;
    if (onClick) row.addEventListener("click", onClick);
    frag.appendChild(row);
  };

  const append = (dirPath, depth) => {
    const st = dirListings.get(dirPath);
    if (!st || (st.loading && !st.entries.length)) {
      noteRow(depth, "file-loading", "loading…");
      return;
    }
    if (st.error && !st.entries.length) {
      noteRow(depth, "file-error", `couldn't load: ${st.error} — retry`, () =>
        fetchDirListing(dirPath, 0)
      );
      return;
    }
    for (const f of st.entries) {
      const name = f.path.slice(f.path.lastIndexOf("/") + 1);
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "file-item";
      btn.style.setProperty("--depth", depth);
      if (f.is_dir) {
        const open = expandedDirs.has(f.path);
        btn.classList.add("file-dir");
        btn.dataset.dirPath = f.path;
        btn.setAttribute("aria-expanded", String(open));
        btn.title = f.path;
        btn.innerHTML =
          `<span class="fchev" aria-hidden="true">${DIR_CHEVRON_SVG}</span>` +
          `<span class="ficon" aria-hidden="true">${DIR_FOLDER_SVG}</span>` +
          `<span class="file-path">${esc(name)}</span>`;
        btn.addEventListener("click", () => toggleDir(f.path));
        frag.appendChild(btn);
        if (open) append(f.path, depth + 1);
      } else {
        btn.classList.toggle("binary", !f.is_text);
        btn.dataset.path = f.path;
        btn.title = f.is_text ? f.path : `${f.path} — does not look like a text file`;
        btn.innerHTML =
          fileIconHtml(name, f.is_text) +
          `<span class="file-path">${esc(name)}</span>` +
          `<span class="file-size">${f.is_text ? fmtSize(f.size) : "binary"}</span>`;
        btn.addEventListener("click", () => selectFile(f.path));
        frag.appendChild(btn);
      }
    }
    // Status / continuation rows under the directory's own entries.
    if (st.loading) {
      noteRow(depth, "file-loading", "loading…");
    } else if (st.error) {
      noteRow(depth, "file-error", `couldn't load more: ${st.error} — retry`, () =>
        fetchDirListing(dirPath, st.entries.length)
      );
    } else {
      const remaining = st.total - st.entries.length;
      if (remaining > 0) {
        noteRow(depth, "file-more", `… show ${remaining} more`, () =>
          fetchDirListing(dirPath, st.entries.length)
        );
      }
    }
  };

  append("", 0);
  listEl.appendChild(frag);
  // Rows are rebuilt from scratch on every render — including the ones a
  // lazy directory fetch lands later — so the open file's tint is
  // re-applied here, never left to the caller to remember.
  markActiveFile();
}

function toggleDir(path) {
  // Keep focus on the row when the toggle came from the keyboard.
  const refocus =
    document.activeElement && document.activeElement.dataset.dirPath === path;
  if (expandedDirs.has(path)) {
    expandedDirs.delete(path);
  } else {
    expandedDirs.add(path);
    // First expand (or a retry after the directory failed to load with
    // nothing cached): fetch its listing. A loaded directory just
    // re-renders from the cache.
    const st = dirListings.get(path);
    if (!st || (st.error && !st.entries.length)) fetchDirListing(path, 0);
  }
  renderFileTree();
  if (refocus) {
    const el = $("files-list").querySelector(`[data-dir-path="${CSS.escape(path)}"]`);
    if (el) el.focus();
  }
}

/* Marks the open file's row — or `path` when given: selectFile tints the
   clicked row up front, before its load resolves. Directory rows are never
   active, but the ones holding the open file get the tint — with the tree
   collapsed, that tint is how you find which subtree the open file lives
   in. */
function markActiveFile(path) {
  const p = path !== undefined ? path : currentFile && currentFile.path;
  document.querySelectorAll("#files-list .file-item").forEach((el) => {
    if (el.dataset.dirPath) {
      el.classList.toggle(
        "holds-open",
        Boolean(p) && p.startsWith(el.dataset.dirPath + "/")
      );
      return;
    }
    el.classList.toggle("active", Boolean(p) && el.dataset.path === p);
  });
}

async function selectFile(path) {
  if (!(await confirmLeaveDetail())) return;
  setEditing(false);
  setDirty(false);
  markActiveFile(path);
  const seq = ++fileLoadSeq;
  const r = await api(`/api/stacks/${encodeURIComponent(filesStack)}/file?path=${encodeURIComponent(path)}`);
  if (seq !== fileLoadSeq || route.view !== "detail") return; // superseded
  const d = r.data || {};
  if (!d.ok) {
    currentFile = null;
    markActiveFile();
    $("files-rename").disabled = true;
    $("files-delete").disabled = true;
    showNotice(d.error || `HTTP ${r.status}`);
    return;
  }
  $("files-title").textContent = path;
  if (!d.is_text) {
    currentFile = { path, isText: false, size: d.size, content: null };
    $("files-meta").textContent = fmtSize(d.size);
    $("files-edit").disabled = true;
    $("files-copy").disabled = true;
    // Rename and delete work on any entry — the editor just can't
    // render binaries.
    $("files-rename").disabled = false;
    $("files-delete").disabled = false;
    showNotice(`“${path}” does not look like a text file.`, "binary");
    return;
  }
  currentFile = { path, isText: true, size: d.size, mtimeMs: d.mtime_ms, content: d.content };
  $("files-meta").textContent = fmtSize(d.size);
  $("files-edit").disabled = false;
  $("files-copy").disabled = false;
  $("files-rename").disabled = false;
  $("files-delete").disabled = false;
  hideNotice();
  renderEditor(d.content);
  setViewMode();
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
  $("files-copy").disabled = !currentFile || !currentFile.isText;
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
    // On a phone the edit takes over the whole viewport: the files pane
    // becomes the editor, so the on-screen keyboard competes with the
    // textarea alone (see the mobile-editing rules in style.css).
    syncMobileEditing();
    setTimeout(() => {
      $("editor-ta").focus();
      updateCurrentLine();
    }, 0);
  } else {
    syncMobileEditing();
    setViewMode();
  }
}

/* Fullscreen edit is a narrow/short-screen takeover; desktop keeps the
   side-by-side list+editor layout, so the class rides the breakpoint.
   It is re-synced on every setEditing and on PANE_MQ changes, so a
   rotation or window resize mid-edit hands the page back cleanly. */
function syncMobileEditing() {
  document.body.classList.toggle("mobile-editing", editing && PANE_MQ.matches);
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
      // Fallback in real bytes — content.length counts UTF-16 code units.
      currentFile.size = d.size || new Blob([content]).size;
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
        "Reload to see the new version — your edits are still in the editor."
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
    } else if (
      e.key === "Enter" &&
      !e.isComposing &&
      !e.metaKey && !e.ctrlKey && !e.altKey
    ) {
      // Auto-indent: the new line opens at the current line's indent,
      // and a line ending in ":" (a mapping key — YAML is most of what
      // lives in a stack directory) opens one more level. Same manual
      // insert as Tab: rewrite the value, then fire input so the dirty
      // dot and the highlight stay in step.
      e.preventDefault();
      const { selectionStart: s, selectionEnd: en, value } = ta;
      const lineStart = value.lastIndexOf("\n", s - 1) + 1;
      const line = value.slice(lineStart, s);
      const indent = (line.match(/^[ \t]*/) || [""])[0];
      const insert = "\n" + indent + (/:[ \t]*$/.test(line) ? "  " : "");
      ta.value = value.slice(0, s) + insert + value.slice(en);
      ta.selectionStart = ta.selectionEnd = s + insert.length;
      ta.dispatchEvent(new Event("input"));
    } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      saveCurrent();
    }
  });

  $("files-edit").addEventListener("click", () => {
    ensureFilesPaneOpen(); // the pane may be collapsed (mobile default)
    if (currentFile && currentFile.isText) {
      ta.value = currentFile.content;
      setDirty(false);
      renderEditor(ta.value);
      setEditing(true);
    }
  });
  $("files-save").addEventListener("click", saveCurrent);
  $("files-cancel").addEventListener("click", async () => {
    if (!currentFile) return;
    // Leaving edit mode discards the edits — confirm first, like every
    // other exit path (sidebar, back links, Esc, switching files).
    if (!(await confirmLeaveDetail())) return;
    ta.value = currentFile.content;
    setDirty(false);
    renderEditor(ta.value);
    setEditing(false);
    // Hand the keyboard back to the pane's main button.
    $("files-edit").focus();
  });
})();/* ---------- theme ---------- */

const THEME_KEY = "dockrs-theme";

function currentTheme() {
  return document.documentElement.dataset.theme === "light" ? "light" : "dark";
}

function applyTheme(theme, persist) {
  document.documentElement.dataset.theme = theme;
  // Keep the browser UI's tint (the mobile address bar) in step with the
  // page background — the --bg token is the single source of truth.
  const meta = document.querySelector('meta[name="theme-color"]');
  if (meta) {
    const bg = getComputedStyle(document.documentElement)
      .getPropertyValue("--bg")
      .trim();
    if (bg) meta.content = bg;
  }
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

// Focusable elements inside the confirm dialog. Queried on every Tab press
// so the trap follows the dialog contents.
const DIALOG_FOCUSABLE =
  'button:not([disabled]), select, input, textarea, [tabindex]:not([tabindex="-1"])';

let lastFocus = null; // element that opened the dialog; restored on close

function rememberFocus() {
  lastFocus = document.activeElement;
}

// The button that opened a dialog may have been replaced since (an update
// rewrites the part it lives in when its markup changes); re-find the
// equivalent visible button instead (grid button in overview, detail button
// in detail).
function restoreFocus(stack, act) {
  let target = null;
  if (stack && act) {
    const candidates = document.querySelectorAll(
      `[data-stack="${CSS.escape(stack)}"] [data-act="${act}"]`
    );
    for (const el of candidates) {
      if (el.offsetParent !== null) { target = el; break; }
    }
  }
  if (!target && lastFocus && lastFocus.isConnected) target = lastFocus;
  lastFocus = null;
  if (target && !target.disabled) target.focus();
}

/* Rewrites a region that may hold the focused element, carrying focus across
   the replacement. Poll re-renders swap a subtree's markup when it changes —
   the busy spinner flipping an action button, a status dot flipping a row —
   and the browser drops focus with the old node, leaving keyboard users
   tabbing through the whole page again after every poll tick. The focused
   element's position inside the container is recorded (as a chain of
   same-tag sibling indices), `rewrite` runs, and if focus actually landed
   on <body> the element now sitting at that position gets it back. A
   position that no longer exists simply stays unfocused — the old
   behavior. (The file tree's toggle does the same for its row, on its own.) */
function keepingFocus(container, rewrite) {
  const active = document.activeElement;
  if (!container.contains(active)) {
    rewrite();
    return;
  }
  const path = [];
  for (let el = active; el && el !== container; el = el.parentElement) {
    const sibs = Array.from(el.parentElement.children).filter((c) => c.tagName === el.tagName);
    path.unshift([el.tagName, sibs.indexOf(el)]);
  }
  rewrite();
  if (document.activeElement !== document.body) return; // focus was never lost
  let el = container;
  for (const [tag, idx] of path) {
    const next = Array.from(el.children).filter((c) => c.tagName === tag)[idx];
    if (!next) return;
    el = next;
  }
  if (typeof el.focus === "function" && !el.disabled) el.focus();
}

function dialogPanel(overlay) {
  return overlay.querySelector('[role="dialog"], [role="alertdialog"]');
}

function focusDialog(overlayId) {
  const overlay = $(overlayId);
  const panel = dialogPanel(overlay);
  if (panel) panel.focus();
  // A panel taller than the viewport (help on a short screen) opens at
  // its top: focusing any control near its end would scroll the overlay
  // down and clip the title away.
  overlay.scrollTop = 0;
}

/* ---------- dialog registry ---------- */

/* Every modal in one ordered list. The Tab focus trap, the Escape cascade,
   and the global-shortcut guard all walk this instead of keeping their own
   parallel chains — a new dialog gets one entry here and is wired into all
   three at once. The first open entry wins (list order = check order).
   `overlayId` names the dialog's overlay element; `close` takes no
   arguments. */
const DIALOGS = [
  { isOpen: confirmOpen, close: () => closeConfirm(false), overlayId: "confirm-overlay" },
  { isOpen: addOpen, close: closeAddDialog, overlayId: "add-overlay" },
  { isOpen: newFileOpen, close: closeNewFileDialog, overlayId: "newfile-overlay" },
  { isOpen: renameOpen, close: closeRenameDialog, overlayId: "rename-overlay" },
  { isOpen: helpOpen, close: closeHelp, overlayId: "help-overlay" },
  { isOpen: termSvcOpen, close: closeTermSvcPicker, overlayId: "term-svc-overlay" },
  { isOpen: termOpen, close: closeTermEsc, overlayId: "term-overlay" },
];

/* The first open dialog, or null. */
function openDialog() {
  return DIALOGS.find((d) => d.isOpen()) || null;
}

/* Esc on the terminal dialog: inert while a shell runs — shells and pagers
   use the key; only the pick stage treats it as "close the dialog". */
function closeTermEsc() {
  if (!termRunning()) closeTerm();
}

// Keep Tab inside the open dialog — aria-modal promises focus never
// escapes.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Tab") return;
  // The run stage must not trap: every key belongs to the terminal (Tab
  // inside a shell is completion, not focus movement).
  if (termRunning()) return;
  const dlg = openDialog();
  if (!dlg) return;
  const panel = dialogPanel($(dlg.overlayId));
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
    const dlg = openDialog();
    if (dlg) dlg.close();
    else if (svcMenuOpen()) {
      // The row menu is a popover, not a modal — Esc closes it and puts
      // focus back on the row it came from.
      closeSvcMenu(true);
    } else if (route.view === "detail" && !isTyping()) {
      // Back to the overview — after the discard guard if edits are pending.
      confirmLeaveDetail().then((ok) => {
        if (ok) {
          navAuthorized = true;
          location.hash = "#/";
        }
      });
    } else if (route.view === "disk" && !isTyping()) {
      // The disk page has nothing to guard: straight back.
      location.hash = "#/";
    }
    return;
  }
  if (openDialog() || svcMenuOpen() || isTyping() || e.metaKey || e.ctrlKey || e.altKey) return;
  if (e.key === "/") {
    // Quick "filter the stacks" without reaching for the mouse.
    e.preventDefault();
    const s = $("search");
    s.focus();
    s.select();
  } else if (e.key === "?") {
    // Shift+/ — the classic "what can I press?" key.
    e.preventDefault();
    openHelp();
  } else if (e.key.toLowerCase() === "r") {
    refreshCurrent();
  } else if (e.key.toLowerCase() === "d") {
    // The cleanup page — a no-op when already there. It is an exit from the
    // detail page, so unsaved editor changes get the discard prompt first
    // (confirmLeaveDetail resolves straight away when there is nothing to
    // guard, so this is instant on the other two views).
    if (location.hash !== "#/disk") {
      confirmLeaveDetail().then((ok) => {
        if (ok) {
          navAuthorized = true;
          location.hash = "#/disk";
        }
      });
    }
  } else if (e.key.toLowerCase() === "n") {
    e.preventDefault();
    openAddDialog();
  }
});

/* ---------- pane splitter (logs / files) ---------- */

const SPLIT_KEY = "dockrs-pane-split";
const SPLIT_DEFAULT = 1.2 / 2.2; // matches the CSS default --split (1.2:1)
// Keep both panes usable even at the drag limits.
const SPLIT_MIN = 0.12;
const SPLIT_MAX = 0.88;

let splitFrac = SPLIT_DEFAULT;

function setPaneSplit(frac, persist) {
  splitFrac = Math.min(SPLIT_MAX, Math.max(SPLIT_MIN, frac));
  $("panes").style.setProperty("--split", splitFrac);
  const handle = $("panes-resizer");
  handle.setAttribute("aria-valuenow", Math.round(splitFrac * 100));
  handle.setAttribute("aria-valuetext", `${Math.round(splitFrac * 100)}% logs`);
  if (persist) {
    try { localStorage.setItem(SPLIT_KEY, splitFrac); } catch {}
  }
  redrawUsage(); // the charts' box just changed height
}

(function initPaneSplit() {
  const panes = $("panes");
  const handle = $("panes-resizer");

  let saved = NaN;
  try { saved = parseFloat(localStorage.getItem(SPLIT_KEY)); } catch {}
  setPaneSplit(saved >= SPLIT_MIN && saved <= SPLIT_MAX ? saved : SPLIT_DEFAULT, false);

  let dragging = false;

  handle.addEventListener("pointerdown", (e) => {
    if (e.pointerType === "mouse" && e.button !== 0) return;
    dragging = true;
    // Capture so the drag survives the pointer leaving the thin handle.
    handle.setPointerCapture(e.pointerId);
    handle.classList.add("dragging");
    document.body.classList.add("panes-dragging");
    e.preventDefault();
  });

  handle.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    const rect = panes.getBoundingClientRect();
    setPaneSplit((e.clientY - rect.top) / rect.height, false);
  });

  function endDrag() {
    if (!dragging) return;
    dragging = false;
    handle.classList.remove("dragging");
    document.body.classList.remove("panes-dragging");
    setPaneSplit(splitFrac, true); // persist the final position
  }
  handle.addEventListener("pointerup", endDrag);
  handle.addEventListener("pointercancel", endDrag);

  // Double-click snaps back to the default split.
  handle.addEventListener("dblclick", () => {
    try { localStorage.removeItem(SPLIT_KEY); } catch {}
    setPaneSplit(SPLIT_DEFAULT, false);
  });

  // Keyboard: arrows nudge the split (Shift for bigger steps),
  // Home/End snap to the limits.
  handle.addEventListener("keydown", (e) => {
    const step = e.shiftKey ? 0.1 : 0.02;
    let next = null;
    if (e.key === "ArrowUp") next = splitFrac + step;
    else if (e.key === "ArrowDown") next = splitFrac - step;
    else if (e.key === "Home") next = SPLIT_MIN;
    else if (e.key === "End") next = SPLIT_MAX;
    if (next === null) return;
    e.preventDefault();
    setPaneSplit(next, true);
  });
})();

/* ---------- mobile pane accordion ----------

   On narrow or short screens the drag resizer is gone (see the responsive
   section) and the panes instead take turns owning the page: the chevron
   in a pane head collapses that pane to its head, and opening one
   collapses the other — the survivor then simply takes the room the
   closed pane leaves (plain flexbox, no magic sizes). Desktop keeps both
   panes — the toggles are display:none there and the guard below keeps
   the state clean either way. The media query mirrors the CSS. */

const PANE_MQ = matchMedia("(max-width: 720px), (max-height: 560px)");
const PANE_TOGGLES = [
  { pane: "logs-pane", toggle: "logs-toggle" },
  { pane: "files-pane", toggle: "files-toggle" },
];

let logsScrollSaved = 0; // a paused reader's place in the logs, across a collapse

function setPaneCollapsed(paneId, toggleId, collapsed) {
  const pane = $(paneId);
  const wasCollapsed = pane.classList.contains("pane-collapsed");
  if (paneId === "logs-pane" && !wasCollapsed && collapsed) {
    // Collapsing hides the scroller (display:none), which resets it —
    // remember a paused reader's place while it is still alive. (Following
    // readers don't need it: the toggle handler re-pins them to the newest
    // line on the way back out.)
    logsScrollSaved = $("logs-body").scrollTop;
  }
  pane.classList.toggle("pane-collapsed", collapsed);
  $(toggleId).setAttribute("aria-expanded", String(!collapsed));
  if (paneId === "logs-pane" && wasCollapsed && !collapsed && !logFollow) {
    // A paused reader gets their reading position back (clamped: the pane
    // may come back smaller than they left it).
    const body = $("logs-body");
    body.scrollTop = Math.min(
      logsScrollSaved,
      Math.max(0, body.scrollHeight - body.clientHeight)
    );
  }
  syncThumbSwitcher(); // the thumb bar's segments mirror the accordion
}

/* The thumb bar's Logs/Files segments follow the accordion: the open
   pane's segment is active. Tapping a segment runs that pane's own
   toggle button, so all the accordion logic stays in one place. Synced
   from setPaneCollapsed — every path (toggles, openPane, breakpoint
   changes) lands here. Inert on desktop, where the bar is hidden. */
function syncThumbSwitcher() {
  for (const { pane } of PANE_TOGGLES) {
    const seg = document.querySelector(`.thumb-seg[data-pane="${pane}"]`);
    if (!seg) continue;
    const open = !$(pane).classList.contains("pane-collapsed");
    seg.classList.toggle("on", open);
    seg.setAttribute("aria-pressed", String(open));
  }
}

/* Opens one pane and collapses the other (the accordion's exclusive
   rule), re-pins a following log stream, and redraws the charts. The
   toggle handlers and the logs/usage tabs (which may sit in a collapsed
   head) both go through here, so the two paths can't drift. */
function openPane(paneId, toggleId) {
  setPaneCollapsed(paneId, toggleId, false);
  for (const other of PANE_TOGGLES) {
    if (other.pane !== paneId) setPaneCollapsed(other.pane, other.toggle, true);
  }
  if (paneId === "logs-pane" && logFollow) {
    // While collapsed the pane is display:none, which resets the
    // scroller — re-pin to the newest line when following.
    const body = $("logs-body");
    body.scrollTop = body.scrollHeight;
  }
  redrawUsage(); // the charts' box just changed size (usage tab)
}

for (const { pane, toggle } of PANE_TOGGLES) {
  $(toggle).addEventListener("click", () => {
    if (!PANE_MQ.matches) return;
    const wasCollapsed = $(pane).classList.contains("pane-collapsed");
    if (wasCollapsed) {
      // Opening a pane gives it the room the other one leaves.
      openPane(pane, toggle);
    } else {
      setPaneCollapsed(pane, toggle, true);
      redrawUsage(); // the charts' box just changed size (usage tab)
    }
  });
}

/* Entering the mobile layout defaults to the logs pane open and the files
   pane collapsed; leaving it restores both. Rotating a phone doesn't
   cross the media query (narrow OR short — both orientations match), so
   the user's choice survives rotation. */
function applyPaneMode() {
  if (PANE_MQ.matches) {
    if (editing) {
      // A mid-edit crossing back to the phone layout: the fullscreen
      // editor owns the files pane — the accordion's defaults must not
      // shut it while it's on screen.
      setPaneCollapsed("files-pane", "files-toggle", false);
      setPaneCollapsed("logs-pane", "logs-toggle", true);
    } else {
      setPaneCollapsed("files-pane", "files-toggle", true);
      setPaneCollapsed("logs-pane", "logs-toggle", false);
    }
  } else {
    for (const { pane, toggle } of PANE_TOGGLES) setPaneCollapsed(pane, toggle, false);
  }
  // A breakpoint crossed mid-edit hands the editor between the phone
  // takeover and the desktop side-by-side layout (see syncMobileEditing).
  syncMobileEditing();
}
PANE_MQ.addEventListener("change", applyPaneMode);
applyPaneMode();

/* Safety net for the files editor: on narrow/short screens the pane
   starts collapsed, and the collapsed head hides its toolbar — but
   should an edit ever be triggered while the pane is shut (a future
   shortcut, a deep link), expand first instead of opening onto a
   hidden editor. The accordion's exclusive rule collapses the logs
   pane in turn. Desktop and an already-open pane are no-ops. */
function ensureFilesPaneOpen() {
  if (!PANE_MQ.matches || !$("files-pane").classList.contains("pane-collapsed")) return;
  openPane("files-pane", "files-toggle");
}

/* Swipeable rows (mobile): a trailing-edge fade while buttons or chips
   hide off-screen, so the row's scroll is discoverable. The class tracks
   the real overflow — a static mask would fade the last button even when
   the row is scrolled to its end. Scroll, viewport resize, and every
   render (the thumb bar's actions and the service chips are rewritten
   when they change) re-measure; on desktop the rows wrap or list
   vertically instead of scrolling, so the class stays off. */
const SWIPE_ROWS = ["thumb-actions", "logs-actions", "detail-services", "files-list"];

function updateSwipeFades() {
  for (const id of SWIPE_ROWS) {
    const row = $(id);
    row.classList.toggle(
      "fade-end",
      row.scrollWidth - row.clientWidth - row.scrollLeft > 4
    );
  }
}

for (const id of SWIPE_ROWS) {
  $(id).addEventListener("scroll", updateSwipeFades, { passive: true });
}
window.addEventListener("resize", updateSwipeFades);

/* ---------- cleanup page (#/disk) ----------

   Docker-wide disk usage and cleanup. The data is one /system/df pass
   (the daemon's own arithmetic) plus the networks the df never reports,
   fetched when the page is opened and by hand afterwards — the endpoint
   is expensive for the daemon, so this page never polls. A prune is one
   synchronous daemon call behind a confirm, followed by a re-fetch so
   the numbers tell the new truth. */

let diskData = null;        // last snapshot from /api/disk (null until the first lands)
let diskFailed = null;      // error text from the last load attempt; null = all well
let diskLoading = false;
let diskLoadedOnce = false; // first load finished → the skeletons may go
let diskVersion = 0;        // bumped on every state change …
let diskPainted = -1;       // … and renderDisk repaints only when it moves (polls
                            // call render() too, and must not wipe selections)

async function loadDisk() {
  if (diskLoading) return; // an in-flight load already covers this one
  diskLoading = true;
  diskFailed = null;
  diskVersion++;
  render();
  try {
    const r = await api("/api/disk");
    if (r.status === 200 && r.data && r.data.source) {
      diskData = r.data;
    } else if (r.status === 503) {
      diskFailed = "The Docker daemon is not answering — disk usage is unavailable.";
    } else {
      diskFailed = (r.data && r.data.error) || `The server answered ${r.status}.`;
    }
  } catch (e) {
    diskFailed = "Can't reach the dockrs server.";
  } finally {
    diskLoading = false;
    diskLoadedOnce = true;
    diskVersion++;
    render();
  }
}

/* What the header's Refresh button and the "r" key do depends on where the
   user is: the disk page refreshes its own (expensive) snapshot, everything
   else the cheap stack poll. The background poller keeps calling refresh()
   regardless — the overview's cards and the disk page's stack chips both
   stay warm either way. */
function refreshCurrent() {
  if (route.view === "disk") loadDisk();
  else refresh();
}

/* The "updated X ago" line beside the page's Refresh button. The 1s ticker
   keeps calling this while the disk page is open, so the relative time
   keeps moving without repainting the (potentially large) tables. */
function updateDiskMeta() {
  $("disk-meta").textContent = diskLoading
    ? "fetching…"
    : diskData
      ? `updated ${ago(new Date(diskData.fetched_ms))}${diskFailed ? " (stale)" : ""}`
      : "";
}

/* The six cleanup steps, one per prune verb of the CLI. Each entry: the
   button label (short — the button sits in its category's summary card,
   which supplies the noun), the confirm dialog, and the wording the result
   toast uses. Volumes and the all-images sweep are the destructive ones —
   they get the danger styling and the stronger warning. */
const PRUNE_INFO = {
  containers: {
    button: "Prune stopped",
    cls: "",
    label: "stopped containers",
    tip: "docker container prune — remove every container that is not running",
    title: "Prune stopped containers?",
    body: "Removes every container that is not running — exited, created, or dead. Anything stored only in a container's writable layer is deleted; data in volumes and bind mounts is untouched.",
    okLabel: "Prune containers",
  },
  images: {
    button: "Prune dangling",
    cls: "",
    label: "dangling images",
    tip: "docker image prune — remove images without any tag",
    title: "Prune dangling images?",
    body: "Removes images without any tag (the <none> ones). Images a container references are kept.",
    okLabel: "Prune images",
  },
  "all-images": {
    button: "Prune all unused",
    cls: "danger",
    label: "unused images",
    tip: "docker image prune -a — remove every image no container uses",
    title: "Prune ALL unused images?",
    body: "Removes every image no container references — tagged ones included. Docker will have to pull them again when a container needs them, and this cannot be undone.",
    okLabel: "Prune all unused images",
  },
  volumes: {
    button: "Prune unused",
    cls: "danger",
    label: "unused volumes",
    tip: "docker volume prune -a — remove every volume no container references, named ones included, WITH their data",
    title: "Prune unused volumes?",
    body: "Removes every volume no container references — named volumes included — WITH ALL DATA INSIDE IT. Database contents, uploads, anything stored only in a volume, is gone for good. This cannot be undone.",
    okLabel: "Prune volumes",
  },
  networks: {
    button: "Prune unused",
    cls: "",
    label: "unused networks",
    tip: "docker network prune — remove every network no running container is attached to",
    title: "Prune unused networks?",
    body: "Removes every network no running container is connected to — the built-in bridge, host, and none networks are never touched. Stopped containers no longer hold a network, so a stopped stack's networks go too; Compose recreates them on the next up.",
    okLabel: "Prune networks",
  },
  "build-cache": {
    button: "Prune unused",
    cls: "",
    label: "build cache",
    tip: "docker builder prune -a — remove every build-cache record no build is using",
    title: "Prune build cache?",
    body: "Removes every build-cache record no build is using — shared layers and frontend caches included. Records a running build holds are kept, and no image or container is touched, but future builds start colder (nothing is reused).",
    okLabel: "Prune build cache",
  },
};

async function runPrune(target) {
  const info = PRUNE_INFO[target];
  if (!info) return;
  const ok = await askConfirm({
    title: info.title,
    body: info.body,
    okLabel: info.okLabel,
  });
  if (!ok) return;
  const key = `prune|${target}`;
  busy.add(key);
  diskVersion++;
  render(); // the button spins while the daemon works
  let msg = null;
  let kind = "ok";
  let details = null;
  try {
    const r = await api("/api/disk/prune", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ target }),
    });
    if (r.status === 200 && r.data && r.data.ok) {
      const deleted = Array.isArray(r.data.deleted) ? r.data.deleted : [];
      // The count would mislead for images (one deletion reports both the
      // untagged and the deleted id), so the toast leads with the space
      // the daemon says it reclaimed.
      const space = r.data.reclaimed != null ? ` — freed ${fmtBytes(r.data.reclaimed)}` : "";
      msg = deleted.length
        ? `Pruned ${info.label}${space}`
        : `Nothing to prune — no ${info.label}${space}`;
      await loadDisk(); // the numbers must tell the new truth
    } else {
      kind = "error";
      details = (r.data && r.data.error) || `The server answered ${r.status}.`;
      msg = "Prune failed";
    }
  } catch (e) {
    kind = "error";
    details = "Can't reach the dockrs server.";
    msg = "Prune failed";
  } finally {
    busy.delete(key);
    diskVersion++;
  }
  if (msg) toast(msg, kind, details);
  render();
}

/* One summary card: the category's headline size, what a prune of it would
   reclaim, the active/total counts — and, at the bottom, the prune button(s)
   for exactly this category, so it is plain what each one removes. */
function diskCard(title, u, countLine, targets) {
  const reclaim =
    u.reclaimable != null
      ? `<div class="disk-card-reclaim">${fmtBytes(u.reclaimable)} reclaimable</div>`
      : `<div class="disk-card-reclaim dim" title="This Docker daemon did not report a reclaimable size for this category, so no figure can be shown.">Docker didn't report a reclaimable size</div>`;
  const active = u.active_count == null ? "?" : u.active_count;
  const actions = pruneButtons(targets);
  return `<div class="disk-card">
      <div class="disk-card-title">${title}</div>
      <div class="disk-card-size">${fmtBytes(u.total_size)}</div>
      ${reclaim}
      <div class="disk-card-count">${countLine(active)} of ${u.total_count}</div>
      ${actions.length ? `<div class="disk-card-actions">${actions.join("")}</div>` : ""}
    </div>`;
}

/* One cleanup button per target: spinning while its call is in flight,
   disabled while a load is pending (the numbers it would act on are in
   motion). The full CLI semantics live in the tooltip and the confirm. */
function pruneButtons(targets) {
  return (targets || []).map((t) => {
    const info = PRUNE_INFO[t];
    const spinning = busy.has(`prune|${t}`);
    const disabled = spinning || diskLoading;
    return `<button class="btn ${info.cls}" data-prune="${t}" ${disabled ? "disabled" : ""} title="${esc(info.tip)}">${
      spinning ? '<span class="spin"></span>' : ""
    }${info.button}</button>`;
  });
}

/* The networks card: networks have no size to measure, so this one
   counts — the headline is how many networks there are, the reclaim line
   how many a prune would remove (green like the size cards' reclaimable,
   zero stated as "0 prunable" the way they state "0 B reclaimable"), and
   the count line how many containers are attached. */
function diskNetCard(d) {
  const u = d.networks;
  const prunable = (d.networks_list || []).filter((n) => n.prunable).length;
  const active = u.active_count == null ? "?" : u.active_count;
  const actions = pruneButtons(["networks"]);
  return `<div class="disk-card">
      <div class="disk-card-title">Networks</div>
      <div class="disk-card-size">${u.total_count}</div>
      <div class="disk-card-reclaim" title="Networks docker network prune would remove: not the built-in bridge, host, or none, and none a running container is attached to.">${prunable} prunable</div>
      <div class="disk-card-count">${active} in use</div>
      ${actions.length ? `<div class="disk-card-actions">${actions.join("")}</div>` : ""}
    </div>`;
}

function diskSkeleton() {
  return Array.from(
    { length: 5 },
    () => `
    <div class="disk-card skeleton" aria-hidden="true">
      <div class="sk sk-head"></div>
      <div class="sk sk-line"></div>
      <div class="sk sk-line short"></div>
    </div>`
  ).join("");
}

/* A timestamp — unix seconds (images, containers) or an RFC 3339 string
   (volumes, build cache) — as "3h ago", or a date beyond a week. */
function fmtWhen(v) {
  if (v == null) return "—";
  const d = new Date(typeof v === "number" ? v * 1000 : v);
  if (isNaN(d)) return "—";
  const s = (Date.now() - d.getTime()) / 1000;
  if (s < 0) return d.toISOString().slice(0, 10);
  if (s < 3600) return `${Math.max(1, Math.round(s / 60))}m ago`;
  if (s < 86400) return `${Math.round(s / 3600)}h ago`;
  if (s < 7 * 86400) return `${Math.round(s / 86400)}d ago`;
  return d.toISOString().slice(0, 10);
}

/* The compose project a row belongs to, as a chip. When the project matches
   a discovered stack the chip links to its page; otherwise it stays put
   (the label is still worth showing). */
function diskProjChip(project) {
  if (!project) return "";
  const stack = stacks.find((s) => s.name === project);
  const inner = esc(project);
  return stack
    ? `<a class="chip disk-proj" href="${stackHref(project)}" title="open stack ${inner}">${inner}</a>`
    : `<span class="chip disk-proj" title="compose project — no stack directory by this name">${inner}</span>`;
}

function diskStateBadge(state) {
  const cls =
    state === "running"
      ? "green"
      : state === "exited" || state === "dead"
        ? "red"
        : state === "created" || state === "restarting" || state === "stopping" || state === "paused"
          ? "amber"
          : "dim";
  return `<span class="disk-state ${cls}">${esc(state)}</span>`;
}

/* One table: headers plus rows of already-rendered cell HTML. An empty
   list gets a quiet one-liner instead of an empty grid. */
function diskTable(headers, rows) {
  if (!rows.length) return '<div class="disk-empty">Nothing here.</div>';
  return `<table>
      <thead><tr>${headers.map((h) => `<th>${h}</th>`).join("")}</tr></thead>
      <tbody>${rows
        .map((cells) => `<tr>${cells.map((c) => `<td>${c}</td>`).join("")}</tr>`)
        .join("")}</tbody>
    </table>`;
}

function diskCountChip(id, n, hidden) {
  const el = $(id);
  el.classList.toggle("hidden", hidden);
  el.textContent = String(n);
}

function renderDisk() {
  if (diskPainted === diskVersion) return; // see diskVersion: polls must not repaint
  diskPainted = diskVersion;
  const d = diskData;

  // The error box and the degraded-data caveat.
  $("disk-error").classList.toggle("hidden", !diskFailed);
  if (diskFailed) $("disk-error-text").textContent = diskFailed;
  const note = $("disk-note");
  const showNote = Boolean(d && d.note);
  note.classList.toggle("hidden", !showNote);
  if (showNote) note.textContent = d.note;

  updateDiskMeta();

  const sections = Array.from(document.querySelectorAll("#disk-view .disk-section"));
  if (!d) {
    // No data yet: skeletons until the first load lands, then nothing but
    // the error box above (a failed first load has no story to tell).
    $("disk-summary").innerHTML = diskLoadedOnce ? "" : diskSkeleton();
    for (const s of sections) s.classList.add("hidden");
    return;
  }
  for (const s of sections) s.classList.remove("hidden");
  // The lists fallback (old daemon) never sees the build cache at all.
  $("disk-cache-section").classList.toggle("hidden", d.source === "lists");

  // Each card carries the prune button(s) for its own category, so the
  // verb sits right under the numbers it would change. The networks card
  // counts instead of measuring — networks occupy no disk (see
  // diskNetCard).
  $("disk-summary").innerHTML =
    diskCard("Images", d.images, (a) => `${a} active`, ["images", "all-images"]) +
    diskCard("Containers", d.containers, (a) => `${a} running`, ["containers"]) +
    diskCard("Volumes", d.volumes, (a) => `${a} in use`, ["volumes"]) +
    diskCard("Build cache", d.build_cache, (a) => `${a} in use`, ["build-cache"]) +
    diskNetCard(d);

  diskCountChip("disk-count-containers", d.containers.total_count, false);
  diskCountChip("disk-count-images", d.images.total_count, false);
  diskCountChip("disk-count-volumes", d.volumes.total_count, false);
  diskCountChip("disk-count-cache", d.build_cache.total_count, d.source === "lists");
  diskCountChip("disk-count-networks", d.networks.total_count, false);

  $("disk-list-containers").innerHTML = diskTable(
    ["name", "image", "state", "size", "created", "stack"],
    d.containers_list.map((c) => [
      `<span class="disk-mono" title="${esc(c.id)}">${esc(c.name || c.id)}</span>`,
      esc(c.image),
      diskStateBadge(c.state) +
        (c.prunable ? ' <span class="disk-badge amber" title="docker container prune would remove it">removable</span>' : ""),
      c.size_rw != null ? fmtBytes(c.size_rw) : "—",
      esc(fmtWhen(c.created)),
      diskProjChip(c.project),
    ])
  );

  $("disk-list-images").innerHTML = diskTable(
    ["id", "tags", "size", "used by", "created", "stack"],
    d.images_list.map((i) => {
      const badges = [
        i.dangling ? '<span class="disk-badge amber" title="docker image prune would remove it">dangling</span>' : "",
        i.unused === true
          ? '<span class="disk-badge amber" title="docker image prune -a would remove it">unused</span>'
          : "",
        i.unused == null && !i.dangling
          ? '<span class="disk-badge dim" title="the daemon did not report container usage">usage ?</span>'
          : "",
      ].join(" ");
      return [
        `<span class="disk-mono" title="${esc(i.id)}">${esc(i.id.slice(0, 12))}</span>`,
        i.tags.length
          ? `${esc(i.tags.join(", "))} ${badges}`
          : `<span class="disk-dim">— no tags —</span> ${badges}`,
        i.size != null ? fmtBytes(i.size) : "—",
        i.containers == null ? "?" : String(i.containers),
        esc(fmtWhen(i.created)),
        diskProjChip(i.project),
      ];
    })
  );

  $("disk-list-volumes").innerHTML = diskTable(
    ["name", "size", "refs", "created", "status", "stack"],
    d.volumes_list.map((v) => [
      `<span class="disk-mono" title="${esc(v.mountpoint || "")}">${esc(v.name)}</span>`,
      v.size != null ? fmtBytes(v.size) : "—",
      v.ref_count == null ? "?" : String(v.ref_count),
      esc(fmtWhen(v.created_at)),
      v.prunable === true
        ? '<span class="disk-badge red" title="docker volume prune -a would remove it — with its data">unused</span>'
        : v.prunable === false
          ? ""
          : '<span class="disk-badge dim" title="the reference count is unknown">refs ?</span>',
      diskProjChip(v.project),
    ])
  );

  $("disk-list-cache").innerHTML = diskTable(
    ["id", "description", "size", "created", "last used", "status"],
    d.build_cache_list.map((c) => [
      `<span class="disk-mono">${esc(c.id.slice(0, 12))}</span>`,
      esc(c.description),
      c.size != null ? fmtBytes(c.size) : "—",
      esc(fmtWhen(c.created_at)),
      esc(fmtWhen(c.last_used_at)),
      c.prunable
        ? '<span class="disk-badge amber" title="docker builder prune -a would remove it">unused</span>'
        : "",
    ])
  );

  $("disk-list-networks").innerHTML = diskTable(
    ["name", "driver", "created", "stack", "status"],
    d.networks_list.map((n) => [
      `<span class="disk-mono" title="${esc(n.id)}">${esc(n.name)}</span>`,
      esc(n.driver),
      esc(fmtWhen(n.created)),
      diskProjChip(n.project),
      n.prunable
        ? '<span class="disk-badge amber" title="docker network prune would remove it">unused</span>'
        : n.in_use
          ? ""
          : '<span class="disk-badge dim" title="the daemon never prunes the built-in networks (bridge, host, none), and config-only networks are placeholders it skips too">built-in</span>',
    ])
  );
}

/* ---------- wiring ---------- */

$("refresh").addEventListener("click", refreshCurrent);
// The disk page's own controls: the header Refresh and "r" route here too
// (refreshCurrent).
$("disk-refresh").addEventListener("click", loadDisk);
$("disk-retry").addEventListener("click", loadDisk);
// The prune buttons live inside the summary cards, which re-render
// wholesale — so delegate through the summary container, which persists.
$("disk-summary").addEventListener("click", (e) => {
  const btn = e.target.closest("[data-prune]");
  if (btn && !btn.disabled) runPrune(btn.dataset.prune);
});
// "Check again now" re-checks both halves: the stack poll and the compose
// probe the banner's text talks about.
$("banner-retry").addEventListener("click", () => {
  refresh();
  refreshHealth();
});

/* Click delegation for the polled regions (cards, sidebar, detail actions):
   their markup is rewritten in place only when it changes, and listeners
   attached here survive every rewrite — nothing to re-attach, and a click
   that lands mid-update can't be lost. */
$("grid").addEventListener("click", (e) => {
  const btn = e.target.closest("[data-act]");
  if (btn) {
    const card = btn.closest(".card");
    if (card && card.dataset.stack) dispatchAction(card.dataset.stack, btn.dataset.act, null);
    return;
  }
  // The service row's hover icons: the same per-service actions the detail
  // page's chips run, delegated from the card (like everything here).
  const sact = e.target.closest("[data-sact]");
  if (sact) {
    const card = sact.closest(".card");
    if (!card || !card.dataset.stack) return;
    dispatchAction(card.dataset.stack, sact.dataset.sact, sact.dataset.svc);
    return;
  }
  // Clicking the rest of a service row opens its menu — the row used to
  // open the detail page directly; the menu now carries that (as "Logs of
  // …") plus the per-service controls. The name link still goes straight
  // to the detail page.
  const hit = e.target.closest(".svc-hit");
  if (hit) {
    const card = hit.closest(".card");
    if (!card || !card.dataset.stack) return;
    const sel = window.getSelection ? String(window.getSelection()) : "";
    if (sel) return; // selecting a service name shouldn't pop the menu
    openSvcMenu(hit, card, card.dataset.stack, hit.dataset.svc);
    return;
  }
  // The whole card opens the detail page — except clicks on its buttons or
  // the name link (which navigate themselves), and while text is selected
  // (copying a service name shouldn't trigger navigation). Skeleton cards
  // have no stack yet.
  if (e.target.closest("button, a")) return;
  const card = e.target.closest(".card");
  if (!card || !card.dataset.stack) return;
  const sel = window.getSelection ? String(window.getSelection()) : "";
  if (sel) return;
  navigateStack(card.dataset.stack);
});

/* The row menu: an item closes it first, then runs — a terminal or action
   from the row's own context, or the deep link to the stack's logs. */
$("svc-menu").addEventListener("click", (e) => {
  const btn = e.target.closest("[data-mact]");
  if (!btn || btn.disabled) return;
  const act = btn.dataset.mact;
  const stack = svcMenuStack;
  const svc = svcMenuSvc;
  const anchor = svcMenuAnchor;
  closeSvcMenu(false);
  if (!stack || !svc) return;
  if (act === "logs") {
    location.hash = stackLogsHref(stack, svc);
    return;
  }
  // Keep the keyboard's place: the row regains focus (when it survived
  // the poll) before the action runs.
  if (anchor && anchor.isConnected) anchor.focus();
  dispatchAction(stack, act, svc);
});

// Arrows walk the menu's items (Home/End jump); focus lands on the first
// one when it opens, so the keyboard is never stuck outside the list.
$("svc-menu").addEventListener("keydown", (e) => {
  if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "Home" && e.key !== "End") return;
  const items = Array.from($("svc-menu").querySelectorAll("button:not([disabled])"));
  if (!items.length) return;
  e.preventDefault();
  const i = items.indexOf(document.activeElement);
  let next;
  if (e.key === "Home") next = 0;
  else if (e.key === "End") next = items.length - 1;
  else if (e.key === "ArrowDown") next = (i + 1) % items.length;
  else next = i < 0 ? items.length - 1 : (i - 1 + items.length) % items.length;
  items[next].focus();
});

// The menu is a popover: anything that moves the page or the pointer's
// attention away closes it. Scroll is captured — the card list scrolls
// inside .services too, which would leave the menu anchored to a row that
// moved out from under it.
document.addEventListener("pointerdown", (e) => {
  if (svcMenuOpen() && !$("svc-menu").contains(e.target)) closeSvcMenu(false);
});
window.addEventListener("scroll", () => closeSvcMenu(false), true);
window.addEventListener("resize", () => closeSvcMenu(false));

$("stack-list").addEventListener("click", async (e) => {
  const item = e.target.closest(".stack-item");
  if (!item) return;
  const name = item.dataset.stack;
  if (name === route.stack) return;
  if (!(await confirmLeaveDetail())) return;
  navAuthorized = true; // the hashchange guard lets this through
  navigateStack(name);
});

$("detail-actions").addEventListener("click", (e) => {
  const btn = e.target.closest("[data-act]");
  if (!btn) return;
  dispatchAction(route.stack, btn.dataset.act, null);
});
/* The thumb bar (phones): the Logs/Files segments delegate to the pane
   toggles — the accordion's logic stays in one place — and the action
   buttons dispatch exactly like the head's bar. */
$("thumb-bar").addEventListener("click", (e) => {
  const seg = e.target.closest(".thumb-seg");
  if (seg) {
    $(seg.dataset.toggle).click();
    return;
  }
  const btn = e.target.closest("[data-act]");
  if (btn) dispatchAction(route.stack, btn.dataset.act, null);
});
/* Per-service action buttons live in the detail page's service chips,
   and the chip's name/state area doubles as the log filter's shortcut:
   tapping it filters the stream to (or off) that service. Delegated like
   every polled region: the chips are rewritten in place when their
   markup changes, and this listener survives every rewrite. */
$("detail-services").addEventListener("click", (e) => {
  const btn = e.target.closest("[data-sact]");
  if (btn) {
    dispatchAction(route.stack, btn.dataset.sact, btn.dataset.svc);
    return;
  }
  const hit = e.target.closest(".svc-chip-hit");
  if (!hit) return;
  const sel = window.getSelection ? String(window.getSelection()) : "";
  if (sel) return; // selecting a service name shouldn't toggle the filter
  const svc = hit.dataset.svc;
  setLogsServiceFilter(logsService === svc ? null : svc);
  // Filtering logs nobody can see would be a silent no-op — bring the
  // logs tab to the front the same way the head's tabs do.
  if (PANE_MQ.matches) onDetailTabClick("logs");
});
$("theme-toggle").addEventListener("click", () => {
  applyTheme(currentTheme() === "light" ? "dark" : "light", true);
  redrawUsage(); // charts read their colors from CSS variables
  retintTerminal(); // so does a running terminal
});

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

// Anchors that leave the detail page (the sidebar's, the detail note's, the
// brand logo, the cleanup link): don't navigate away while the editor has
// unsaved changes. The default navigation can't be taken back — intercept
// first when edits would be lost, then navigate manually once the discard
// dialog is confirmed. With nothing to guard, the default runs untouched.
function guardNav(hash) {
  return (e) => {
    if (!editing || !dirty) return;
    e.preventDefault();
    confirmLeaveDetail().then((ok) => {
      if (ok) {
        navAuthorized = true; // the hashchange guard lets this through
        location.hash = hash;
      }
    });
  };
}
$("side-back").addEventListener("click", guardNav("#/"));
$("detail-note-back").addEventListener("click", guardNav("#/"));
$("brand").addEventListener("click", guardNav("#/"));
$("disk-link").addEventListener("click", guardNav("#/disk"));

$("confirm-cancel").addEventListener("click", () => closeConfirm(false));
$("confirm-ok").addEventListener("click", () => closeConfirm(true));
$("confirm-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeConfirm(false);
});

$("add-stack").addEventListener("click", openAddDialog);
$("add-cancel").addEventListener("click", () => closeAddDialog());
$("add-create").addEventListener("click", submitAddStack);
$("add-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeAddDialog();
});

$("files-new").addEventListener("click", openNewFileDialog);
$("newfile-cancel").addEventListener("click", () => closeNewFileDialog());
$("newfile-create").addEventListener("click", submitNewFile);
$("newfile-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeNewFileDialog();
});
// Typing clears the previous error (and the invalid styling) at once.
$("newfile-name").addEventListener("input", clearNewFileError);
$("newfile-name").addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    submitNewFile();
  }
});

$("files-rename").addEventListener("click", openRenameDialog);
$("rename-cancel").addEventListener("click", () => closeRenameDialog());
$("rename-ok").addEventListener("click", submitRename);
$("rename-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeRenameDialog();
});
// Typing clears the previous error (and the invalid styling) at once.
$("rename-path").addEventListener("input", clearRenameError);
$("rename-path").addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    submitRename();
  }
});

$("files-delete").addEventListener("click", deleteCurrentFile);

/* Copy the open file's text to the clipboard. In edit mode the textarea
   holds the truth (it may carry unsaved edits); in view mode it's the
   content as loaded. The Clipboard API only exists in secure contexts
   (HTTPS or localhost) — say so instead of throwing into the void,
   the same contract as the log pane's Copy. */
$("files-copy").addEventListener("click", () => {
  if (!currentFile || !currentFile.isText) return;
  const text = editing ? $("editor-ta").value : currentFile.content;
  if (!text) {
    toast("Nothing to copy", "ok");
    return;
  }
  if (!navigator.clipboard) {
    toast("Copy unavailable", "error", "The browser only allows clipboard access over HTTPS or localhost.");
    return;
  }
  navigator.clipboard
    .writeText(text)
    .then(() => toast(`“${currentFile.path}” copied to clipboard`, "ok"))
    .catch(() => toast("Copy failed", "error"));
});

$("help-open").addEventListener("click", openHelp);
$("help-close").addEventListener("click", closeHelp);
$("help-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeHelp();
});

// The stack-level picker: a card names the service to attach to — it
// closes the picker and opens the terminal dialog for that service.
$("term-svc-cancel").addEventListener("click", closeTermSvcPicker);
$("term-svc-overlay").addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeTermSvcPicker();
});
$("term-svc-list").addEventListener("click", (e) => {
  const card = e.target.closest(".term-svc-card");
  if (!card || !termSvcStack) return;
  const stack = termSvcStack;
  closeTermSvcPicker();
  openTermDialog(stack, card.dataset.tsvc);
});

$("term-pick-cancel").addEventListener("click", closeTerm);
$("term-pick-connect").addEventListener("click", connectTerm);
$("term-close").addEventListener("click", closeTerm);

// Terminal accessory keys (touch only — see .term-acc): plain keys send
// their sequence; Ctrl/Alt arm until they combine with a key (typed or an
// arrow tap), or another tap cancels. Taps must not steal focus from the
// terminal (that would drop the on-screen keyboard), so the pointerdown
// is preempted.
$("term-acc").addEventListener("pointerdown", (e) => {
  if (e.target.closest("button")) e.preventDefault();
});
$("term-acc").addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-acc]");
  if (!btn) return;
  const name = btn.dataset.acc;
  if (name === "ctrl") setTermAccMods(!termAccCtrl, termAccAlt);
  else if (name === "alt") setTermAccMods(termAccCtrl, !termAccAlt);
  else sendTermInput(termAccSeq(name));
  // Keyboard activation (Enter/Space) leaves focus on the button — hand
  // it back to the terminal so typing keeps reaching the shell. The
  // modifier toggles included: an armed Ctrl with focus stranded on the
  // button would type into the button, not the shell.
  if (e.detail === 0 && term) term.focus();
});
$("term-overlay").addEventListener("click", (e) => {
  // Only the pick stage closes on an overlay click — a stray click must
  // not kill a running session; the run stage has its own Close button.
  if (e.target === e.currentTarget && !termRunning()) closeTerm();
});
// Clicking a suggestion fills the field; the field stays the source of
// truth, so a manual path is always one edit away.
$("term-suggest").addEventListener("click", (e) => {
  const chip = e.target.closest(".term-chip");
  if (!chip) return;
  $("term-shell").value = chip.dataset.shell;
  clearTermPickError();
  markTermCurrentChip();
  $("term-shell").focus();
});
// Typing clears the previous error (and the invalid styling) at once, and
// re-marks which suggestion (if any) the field currently holds.
$("term-shell").addEventListener("input", () => {
  clearTermPickError();
  markTermCurrentChip();
});
$("term-shell").addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    connectTerm();
  }
});
// Typing clears the previous error (and the invalid styling) at once.
$("add-name").addEventListener("input", clearAddError);
$("add-name").addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    submitAddStack();
  }
});

$("logs-clear").addEventListener("click", () => {
  logEntries = [];
  logQueue = [];
  logPendingNew = 0;
  rerenderLogs(); // rebuild — keeps the zero-match note alive while filtering
  updateJumpBtn();
});
$("logs-copy").addEventListener("click", () => {
  // Copy the filtered buffer — what the pane shows — rather than the DOM:
  // container lines and action lines are separate nodes, and the buffer is
  // the single source of truth for the visible set (one line per entry).
  const text = logEntries
    .filter(matchesLogEntry)
    .map((en) => en.text)
    .join("\n");
  // An empty pane (or a filter matching nothing) has nothing to put on the
  // clipboard — saying "copied" would have the user paste air somewhere.
  if (!text) {
    toast("No lines to copy", "ok");
    return;
  }
  // The Clipboard API only exists in secure contexts (HTTPS or localhost).
  // On a plain-HTTP LAN deploy (`http://192.168.x.x:8080`) it is simply
  // undefined — say so instead of throwing a TypeError into the void.
  if (!navigator.clipboard) {
    toast("Copy unavailable", "error", "The browser only allows clipboard access over HTTPS or localhost.");
    return;
  }
  navigator.clipboard
    .writeText(text)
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

/* The editor's wrap preference — same button contract as the log pane's
   Wrap, persisted per browser. With no stored choice the default follows
   the room: cramped screens (the narrow/short MQ) start wrapped, because
   a long compose line never fits a phone and the horizontal scroll is
   the friction; roomy screens keep the classic no-wrap editor. The wrap
   class flips both code layers at once and steps the gutter aside (see
   style.css) — no re-render needed, it's pure CSS. */
const EDITOR_WRAP_KEY = "dockrs-editor-wrap";

function applyEditorWrap(on, persist) {
  $("editor-host").classList.toggle("wrap", on);
  const btn = $("editor-wrap");
  btn.classList.toggle("on", on);
  btn.setAttribute("aria-pressed", String(on));
  if (persist) {
    try { localStorage.setItem(EDITOR_WRAP_KEY, on ? "1" : "0"); } catch {}
  }
}

(function initEditorWrap() {
  let stored = null;
  try {
    const v = localStorage.getItem(EDITOR_WRAP_KEY);
    if (v === "1") stored = true;
    if (v === "0") stored = false;
  } catch {}
  applyEditorWrap(stored === null ? PANE_MQ.matches : stored, false);
})();

$("editor-wrap").addEventListener("click", () => {
  applyEditorWrap(!$("editor-host").classList.contains("wrap"), true);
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
/* The dropdown and the chip strip are two surfaces of one filter: both
   go through setLogsServiceFilter, so whichever one moves, the other
   follows (and the stream restarts on the new service). */
$("logs-service").addEventListener("change", (e) => setLogsServiceFilter(e.target.value || null));

/* ----- usage tab ----- */

/* Tab clicks also open a collapsed logs pane: the tabs live in that
   pane's head, and switching to a view the accordion has hidden would
   be a silent no-op. setDetailTab runs first so openPane's redraw
   paints the charts against an already-visible usage view. */
function onDetailTabClick(tab) {
  setDetailTab(tab);
  if (PANE_MQ.matches && $("logs-pane").classList.contains("pane-collapsed")) {
    openPane("logs-pane", "logs-toggle");
  }
}
$("tab-logs").addEventListener("click", () => onDetailTabClick("logs"));
$("tab-usage").addEventListener("click", () => onDetailTabClick("usage"));

// The canvases don't reflow on their own: repaint (at most once per frame)
// whenever the viewport changes size.
let usageResizePending = false;
window.addEventListener("resize", () => {
  if (usageResizePending) return;
  usageResizePending = true;
  requestAnimationFrame(() => {
    usageResizePending = false;
    redrawUsage();
  });
});

/* ---------- init ---------- */

applyTheme(currentTheme(), false);
applyRoute(); // shows the view the hash names (skeletons until the first poll)
refresh();
refreshHealth();
// Pause polling while the tab is hidden (browsers throttle its timers
// anyway) and catch up as soon as it becomes visible again. Health rides
// its own slow timer — the compose binary rarely changes (see
// refreshHealth) — but it also catches up on visibility, so an answer
// that changed while away shows up immediately.
setInterval(() => {
  if (!document.hidden) refresh();
}, POLL_MS);
setInterval(() => {
  if (!document.hidden) refreshHealth();
}, HEALTH_POLL_MS);
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) {
    refresh();
    refreshHealth();
  }
});
// The "updated Xs ago" tickers: no point repainting text nobody can see.
// The disk page's line only moves while its page is the one on screen.
setInterval(() => {
  if (document.hidden) return;
  updateMeta();
  if (route.view === "disk") updateDiskMeta();
}, 1000);