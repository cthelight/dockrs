use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{Stream, StreamExt};
use rust_embed::RustEmbed;
use serde::Serialize;
use serde_json::json;

use crate::engine;
use crate::files::{self, FileRead};
use crate::stacks;
use crate::term;

/// The web client's static files (`static/` in the crate root), served by the
/// router below. With rust-embed's default behaviour, debug builds read them
/// from disk on every request — so editing `static/` needs no recompile —
/// while release builds embed them into the binary.
#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

/// Request body cap (see the DefaultBodyLimit layer in `router`).
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Deterministic 64-bit FNV-1a hash of the content, used to build an asset
/// ETag. Derived from the bytes actually served, so an unchanged asset keeps
/// the same ETag across runs and restarts (no needless refetch).
fn content_etag(content: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"dockrs-{hash:016x}\"")
}

/// Release-build ETag cache: embedded assets are compile-time constants, so
/// each asset's hash is computed on first use and reused for every later
/// request — including the `If-None-Match` revalidations that answer 304
/// with no body. Debug builds read assets from disk per request (so
/// on-disk edits show up without a recompile) and re-hash instead.
#[cfg(not(debug_assertions))]
static ASSET_ETAGS: std::sync::OnceLock<Mutex<HashMap<&'static str, String>>> =
    std::sync::OnceLock::new();

/// The ETag for one asset: cached in release builds (the embedded bytes can
/// never change), hashed per request in debug builds (the bytes on disk
/// can).
fn asset_etag(path: &'static str, content: &[u8]) -> String {
    #[cfg(debug_assertions)]
    {
        let _ = path;
        content_etag(content)
    }
    #[cfg(not(debug_assertions))]
    {
        let cache = ASSET_ETAGS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache.lock().expect("asset etag cache poisoned");
        cache
            .entry(path)
            .or_insert_with(|| content_etag(content))
            .clone()
    }
}

/// Serves a static asset with conditional-GET support: browsers send
/// `If-None-Match` on reload, and a matching ETag (or `*`) gets a 304 with no
/// body, so unchanged assets cost almost nothing on repeated loads.
fn serve_asset(headers: &HeaderMap, path: &'static str, mime: &str) -> Response {
    let Some(file) = Assets::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = asset_etag(path, &file.data);
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|c| c.trim() == etag || c.trim() == "*"));
    if unchanged {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    // In debug the data is an owned `Vec` read from disk, so `into_owned` is
    // a no-op move; in release it's a borrowed static slice, so this copies it
    // into a `Vec`. The assets are a few tens of KiB at most, so the copy is
    // negligible.
    let body = file.data.into_owned();
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::ETAG, etag.as_str()),
            // Revalidate on every load so the client code can never drift from
            // the server; a matching ETag turns the check into a bodiless 304.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// Builds the full HTTP router, including the static assets. The assets come
/// from `static/` via rust-embed: read from disk per request in debug builds
/// (so client edits need no recompile) and embedded into the binary in
/// release. ETags are content hashes, so browsers can revalidate cheaply and
/// always run the client that matches the server.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "index.html", "text/html; charset=utf-8")
            }),
        )
        .route(
            "/style.css",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "style.css", "text/css; charset=utf-8")
            }),
        )
        .route(
            "/app.js",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "app.js", "text/javascript; charset=utf-8")
            }),
        )
        .route(
            "/highlight.js",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "highlight.js", "text/javascript; charset=utf-8")
            }),
        )
        // Vendored xterm.js and its fit addon (see static/vendor/VENDOR.md
        // for provenance). The client lazy-loads these when the terminal
        // dialog first opens; like every other asset they need an explicit
        // route — the router has no static catch-all.
        .route(
            "/vendor/xterm/xterm.css",
            get(|headers: HeaderMap| async move {
                serve_asset(
                    &headers,
                    "vendor/xterm/xterm.css",
                    "text/css; charset=utf-8",
                )
            }),
        )
        .route(
            "/vendor/xterm/xterm.js",
            get(|headers: HeaderMap| async move {
                serve_asset(
                    &headers,
                    "vendor/xterm/xterm.js",
                    "text/javascript; charset=utf-8",
                )
            }),
        )
        .route(
            "/vendor/addon-fit/addon-fit.js",
            get(|headers: HeaderMap| async move {
                serve_asset(
                    &headers,
                    "vendor/addon-fit/addon-fit.js",
                    "text/javascript; charset=utf-8",
                )
            }),
        )
        .route("/api/health", get(health))
        .route("/api/stacks", get(list_stacks).post(create_stack))
        .route(
            "/api/stacks/{name}/files",
            get(list_files)
                .post(create_file_entry)
                .patch(rename_file_entry)
                .delete(delete_file_entry),
        )
        .route("/api/stacks/{name}/file", get(get_file).put(put_file))
        .route("/api/stacks/{name}/logs", get(stack_logs_live))
        .route("/api/stacks/{name}/stats", get(stack_stats_live))
        // Static segment: takes precedence over `{action}` (matchit ranks
        // static above dynamic), so this never shadows an action POST —
        // and `jobs` was never a valid action name anyway.
        .route("/api/stacks/{name}/jobs", get(stack_jobs))
        .route(
            "/api/stacks/{name}/services/{service}/{action}",
            post(stack_service_action),
        )
        // Static segments beside the `{action}` POST above: matchit ranks
        // static above dynamic, so the terminal's GETs never collide with
        // the actions POST (and `shells`/`attach` were never valid actions).
        .route(
            "/api/stacks/{name}/services/{service}/shells",
            get(term::probe_shells),
        )
        .route(
            "/api/stacks/{name}/services/{service}/attach",
            get(term::attach),
        )
        .route("/api/stacks/{name}/{action}", post(stack_action))
        .route("/api/jobs/{id}", get(job_status))
        // Cap request bodies: the editor accepts 1 MiB of content, and JSON
        // escaping can roughly double that; 4 MiB bounds memory use without
        // affecting legitimate saves.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn(require_dockrs_header))
        // Outermost: stamps activity on every request, including the ones
        // the CSRF check or body limit rejects.
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            track_activity,
        ))
        .with_state(state)
}

/// How long the compose re-probe waits between attempts while compose is
/// missing. Short enough that installing Docker is picked up promptly, long
/// enough that a permanently-missing binary doesn't spawn a process every
/// second.
const COMPOSE_REPROBE_SECS: u64 = 30;

/// Re-probes for `docker compose` in the background when it wasn't available
/// at startup, so installing Docker later doesn't require a restart. The task
/// resolves as soon as compose appears; while it's still missing it retries at
/// a fixed interval. No-op when compose is already present.
pub fn spawn_compose_reprobe(state: Arc<AppState>) {
    if state.compose().is_some() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(COMPOSE_REPROBE_SECS)).await;
            // Another path may have set it already (or it was never missing).
            if state.compose().is_some() {
                return;
            }
            if let Ok(cmd) = stacks::ComposeCmd::detect().await {
                tracing::info!("docker compose became available: {}", cmd.version());
                state.set_compose(cmd);
                return;
            }
        }
    });
}

/// One collector tick: the body of [`spawn_collector`]'s loop, split out
/// so tests can drive a pass instead of waiting on the background ticker.
/// A single Engine API list feeds both caches — every discovered stack's
/// status and the per-stack usage window. The usage half runs only while
/// a client is active (idle: it stops and the window ages out); the
/// status half runs at full rate while active and, once idle, at most
/// every `IDLE_STATUS_COLLECT_MS`.
async fn collect_tick(state: &Arc<AppState>) {
    let active = state.is_active();
    // Active clients get both halves at full rate; while idle the status
    // half runs at the slow interval and the usage half is stopped.
    // (`status_due` is always true while active.)
    if !active && !state.status_due(now_ms()) {
        return;
    }
    let found = state.discover();
    // Any pass — even one that finds no engine — counts for the idle
    // gate's spacing, so background passes stay paced like the inline
    // ones (see `sample_statuses`).
    state.last_status_sample.store(now_ms(), Ordering::Relaxed);
    let Some(engine) = state.engine() else {
        state.prune_caches(&found);
        return;
    };
    let containers = match engine.list_containers().await {
        Ok(c) => Arc::new(c),
        Err(e) => {
            tracing::debug!("engine list failed: {e}");
            // The status half caches nothing (the next poll re-samples);
            // the usage half keeps its previous samples but records the
            // error — but only when it would have sampled at all (idle:
            // it is stopped).
            if active {
                record_list_error(state, &found, &format!("docker engine list failed: {e}"));
            }
            state.prune_caches(&found);
            return;
        }
    };
    if active {
        merge_usage(state, &engine, &found, &containers).await;
    }
    sample_statuses_with(state, &found, Arc::clone(&containers)).await;
    state.prune_caches(&found);
}

/// Records a failed Engine API list against every discovered stack in the
/// usage cache and keeps their previous samples (they age out of the
/// window on their own); stacks that disappeared are dropped.
fn record_list_error(state: &AppState, found: &[stacks::Stack], err: &str) {
    let mut cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    for stack in found {
        cache.entry(stack.name.clone()).or_default().error = Some(err.to_string());
    }
    let seen: std::collections::BTreeSet<String> = found.iter().map(|s| s.name.clone()).collect();
    cache.retain(|name, _| seen.contains(name));
}

/// Groups a freshly listed container set into per-stack usage rows and
/// merges the samples into the cache: one-shot stats for every running
/// container, grouped per discovered stack through the compose project
/// labels. A row whose container has no project label cannot be placed on
/// a stack and is dropped.
async fn merge_usage(
    state: &Arc<AppState>,
    engine: &engine::Engine,
    found: &[stacks::Stack],
    containers: &[engine::ContainerInfo],
) {
    let project_of: HashMap<&str, &str> = containers
        .iter()
        .filter_map(|c| Some((c.name.as_str(), c.project.as_deref()?)))
        .collect();
    let mut grouped: HashMap<String, Vec<engine::ContainerStats>> = HashMap::new();
    for row in engine.sample_stats(containers).await {
        if let Some(project) = project_of.get(row.name.as_str()) {
            grouped.entry((*project).to_string()).or_default().push(row);
        }
    }

    let now = now_ms();
    let cutoff = now.saturating_sub(STATS_WINDOW_MS);
    let mut cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    for stack in found {
        let entry = cache.entry(stack.name.clone()).or_default();
        entry.error = None;
        // Stacks with nothing running still get an (empty) sample so the
        // window slides and the last error clears — the Engine API path's
        // equivalent of `compose stats` exiting 0 with no output.
        entry.history.push_back(UsageSample {
            t: now,
            rows: grouped.remove(&stack.name).unwrap_or_default(),
        });
        while entry.history.front().is_some_and(|s| s.t < cutoff) {
            entry.history.pop_front();
        }
    }
    let seen: std::collections::BTreeSet<String> = found.iter().map(|s| s.name.clone()).collect();
    cache.retain(|name, _| seen.contains(name));
}

/// Snapshot of one stack's usage window for the API, optionally filtered
/// to the samples taken after a client's `since` cursor (epoch ms). Only
/// samples still inside `STATS_WINDOW_MS` are eligible, so a collector
/// that died or keeps failing empties the view on its own. `None` when
/// the stack was never sampled. Synchronous so the guard never crosses an
/// await.
fn cached_usage(state: &AppState, name: &str, since: Option<u64>) -> Option<UsageView> {
    let cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    let entry = cache.get(name)?;
    let now = now_ms();
    let cutoff = now.saturating_sub(STATS_WINDOW_MS);
    // With a cursor, send just the unseen samples; when the cursor fell
    // behind the retention window that is naturally the whole window, and
    // `resync` tells the client to replace (not append to) its buffer.
    // Without one, the full window — the shape every existing client and
    // test expects.
    let history: Vec<UsageSample> = match since {
        Some(since) => entry
            .history
            .iter()
            .filter(|s| s.t > since)
            .cloned()
            .collect(),
        None => entry
            .history
            .iter()
            .filter(|s| s.t >= cutoff)
            .cloned()
            .collect(),
    };
    let latest = entry
        .history
        .back()
        .filter(|s| s.t >= cutoff)
        .map(|s| s.rows.clone())
        .unwrap_or_default();
    // Oldest first: the front is the oldest sample, so an empty deque or
    // an all-aged-out window means the view is empty.
    let empty = entry.history.front().is_none_or(|s| s.t < cutoff);
    Some(UsageView {
        history,
        latest,
        error: entry.error.clone(),
        resync: since.is_some_and(|s| s < cutoff),
        empty,
    })
}

/// The newest usage rows for one stack — the overview cards' usage line.
/// One lock and one clone, no window copy: [`cached_usage`] clones the
/// whole history, which the list endpoint only needs the last sample of.
/// Like the window snapshot, aged-out samples don't count (a dead
/// collector must not leave stale usage on the cards). `None` when the
/// stack was never sampled or its window is empty.
fn latest_usage(state: &AppState, name: &str) -> Option<Vec<engine::ContainerStats>> {
    let cutoff = now_ms().saturating_sub(STATS_WINDOW_MS);
    let cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    cache
        .get(name)?
        .history
        .back()
        .filter(|s| s.t >= cutoff)
        .map(|s| s.rows.clone())
}

/// One status-sampling pass: a single Engine API list for all containers,
/// grouped per stack through the compose project label and aggregated
/// with the fingerprint-cached compose definitions (`compose config
/// --format json` spawns only on cache miss). Results are stored in the
/// status cache.
/// Driven by the background collector and, inline, by `list_stacks` for
/// stacks the cache can't serve (never sampled, compose files edited,
/// entry aged out) and by stack actions, which resample so the client's
/// post-job refresh sees the new state. Returns the sampled statuses.
/// Pruning is the caller's job (only full passes know the complete
/// discovered set).
///
/// Without an engine — or when its list call fails — every stack reports
/// `unknown` and nothing is cached, so the next poll re-samples and
/// recovers as soon as the engine answers again.
pub async fn sample_statuses(
    state: &Arc<AppState>,
    found: &[stacks::Stack],
) -> Vec<stacks::StackStatus> {
    if found.is_empty() {
        return Vec::new();
    }
    // Any pass — including one that finds no engine — counts for the idle
    // gate's spacing, so a client's inline re-sample also spaces out the
    // background collector's next idle pass.
    state.last_status_sample.store(now_ms(), Ordering::Relaxed);
    let Some(engine) = state.engine() else {
        return found
            .iter()
            .map(|s| stacks::unknown_status(&s.name))
            .collect();
    };
    let containers = match engine.list_containers().await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("engine list failed, reporting unknown status: {e}");
            return found
                .iter()
                .map(|s| stacks::unknown_status(&s.name))
                .collect();
        }
    };
    sample_statuses_with(state, found, Arc::new(containers)).await
}

/// The aggregation half of [`sample_statuses`]: groups an already-fetched
/// container list per stack and caches the result. The background
/// collector drives this directly with the list it shares with the usage
/// half; [`sample_statuses`] wraps it with the list fetch for inline
/// callers.
async fn sample_statuses_with(
    state: &Arc<AppState>,
    found: &[stacks::Stack],
    containers: Arc<Vec<engine::ContainerInfo>>,
) -> Vec<stacks::StackStatus> {
    // Attach cached definitions (skips `compose config` while the compose
    // files are unchanged); the cache guard lives in a sync helper so the
    // handler's future stays Send.
    let tasks = state.cached_defined(found);

    let mut handles = Vec::with_capacity(tasks.len());
    for (stack, fp, defined) in tasks {
        let state = state.clone();
        let containers = Arc::clone(&containers);
        handles.push(tokio::spawn(async move {
            // Cache hit: the cached definitions stand. Miss: recompute via
            // compose when available; a failed recompute yields the empty
            // definition, deliberately not cached.
            let (cfg, to_cache) = match defined {
                Some(d) => (d, None),
                None => {
                    let computed = match state.compose() {
                        Some(cmd) => stacks::load_config(&cmd, &stack).await,
                        None => None,
                    };
                    let d = computed.clone().unwrap_or_default();
                    (d, computed)
                }
            };
            let mine: Vec<engine::ContainerInfo> = containers
                .iter()
                .filter(|c| c.project.as_deref() == Some(stack.name.as_str()))
                .cloned()
                .collect();
            let status = stacks::aggregate_status(&stack.name, &cfg, &mine);
            (stack, fp, status, to_cache)
        }));
    }

    // Awaited before the lock is taken: a `MutexGuard` held across an
    // await would make the future !Send (and stall every reader).
    let mut sampled = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(r) = h.await {
            sampled.push(r);
        }
    }

    let now = now_ms();
    let mut fresh = Vec::new();
    let mut out = Vec::with_capacity(sampled.len());
    {
        let mut cache = state
            .status_cache
            .lock()
            .expect("status cache mutex poisoned");
        for (stack, fp, status, to_cache) in sampled {
            if let Some(defined) = to_cache {
                fresh.push((stack.name.clone(), fp.clone(), defined));
            }
            cache.insert(
                stack.name.clone(),
                StatusEntry {
                    status: status.clone(),
                    fingerprint: fp,
                    sampled_ms: now,
                },
            );
            out.push(status);
        }
    }
    state.update_defined_cache(fresh);
    out
}

/// Spawns the background collector: every `COLLECT_MS` it re-samples the
/// Engine API once — a single container list plus one-shot stats for the
/// running ones — and feeds both caches from it: every stack's status
/// (so the list endpoint serves state from memory instead of spawning a
/// compose process per stack per poll) and a short per-stack usage
/// history (so the Usage tab is instant too). One list per tick, no
/// status/usage skew between the two caches. The first tick fires
/// immediately, so the caches are warm moments after startup; later ticks
/// that fall behind are delayed, never piled up.
///
/// Idle backoff: while no API request has arrived for `IDLE_AFTER_MS`,
/// usage sampling stops entirely (the window ages out on its own) and
/// status sampling slows to `IDLE_STATUS_COLLECT_MS`; the first request
/// picks the full rate back up on the next tick.
pub fn spawn_collector(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(COLLECT_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            collect_tick(&state).await;
        }
    });
}

/// Stamps client activity for the idle backoff: every request counts
/// except the health probe — a container healthcheck or uptime monitor
/// must not keep the collectors at full rate while nobody watches the UI.
/// The collectors read the stamp via `AppState::is_active`; the first
/// request after an idle period wakes them on their next tick.
async fn track_activity(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if req.uri().path() != "/api/health" {
        state.note_activity();
    }
    next.run(req).await
}

/// Mutating requests must carry a custom `x-dockrs` header. Cross-site HTML
/// forms can only issue "simple" requests — no custom headers, and adding
/// one would trigger a CORS preflight this server never answers — so this
/// blocks classic CSRF without cookies or tokens (the app has no auth by
/// design). The bundled client sets the header on every request.
async fn require_dockrs_header(req: Request, next: Next) -> Response {
    let mutating = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    );
    if mutating && !req.headers().contains_key("x-dockrs") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "missing x-dockrs header" })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Maximum number of finished jobs kept for polling; older ones are evicted.
const MAX_JOBS: usize = 64;

/// How many of a stack's recent failed jobs the log stream replays when it
/// opens (`stack_logs_live`) — enough to catch up on what broke while the
/// pane was closed, without flooding the top of the log.
const REPLAY_MAX_JOBS: usize = 5;

/// Capacity of each stack's failure broadcast channel. Failures are rare
/// and log-stream receivers read continuously, so the buffer only guards
/// against a stalled reader; a receiver that falls this far behind skips
/// events (the next stream open replays recent failures from the job map
/// anyway).
const FAILURE_CHANNEL_CAP: usize = 16;

/// Recent output lines kept per *running* job, for the action-progress
/// strip (`GET /api/stacks/{name}/jobs`): enough context to see what a
/// long pull or build is doing, small enough that polling stays cheap.
/// The ring exists only while the job runs — a finished job's full output
/// is in its `output` field.
const PROGRESS_LINES: usize = 40;

/// Capacity of each job's progress channel. The drain task moves lines
/// into the ring far faster than compose produces them, so the buffer
/// only guards against a stalled drain; a full channel drops lines
/// (best-effort — the job's final output still has everything).
const PROGRESS_CHANNEL_CAP: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    /// Accepted, waiting for the stack's action lock.
    Queued,
    /// The compose command is running.
    Running,
    /// Finished with exit status 0.
    Ok,
    /// Finished with a non-zero exit or a spawn error.
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: u64,
    pub stack: String,
    pub action: String,
    /// The service a per-service action targets; `null` for stack-level
    /// actions. Always serialized (like `finished_ms`) so clients can key
    /// on its presence without a shape check.
    pub service: Option<String>,
    pub status: JobStatus,
    /// Command output; empty until the job finishes.
    pub output: String,
    /// Milliseconds since the UNIX epoch.
    pub created_ms: u64,
    pub finished_ms: Option<u64>,
}

/// A job plus its live output ring — the payload of
/// `GET /api/stacks/{name}/jobs`. The job's fields are flattened in, so a
/// job looks exactly like it does in `GET /api/jobs/{id}`; the ring is
/// purely additive (and only ever served for in-flight jobs, so that
/// endpoint stays free of it).
#[derive(Debug, Clone, Serialize)]
struct JobWithProgress {
    #[serde(flatten)]
    job: Job,
    /// Recent compose output lines, oldest first; empty until the command
    /// produces any (a queued job, or the first moments of a run).
    progress: Vec<String>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// How often the background collector samples the Engine API: one list
/// plus one-shot stats for the running containers, feeding both the
/// status and the usage caches. A tick that falls behind is delayed
/// rather than piled up; clients read whatever the collector last saw.
const COLLECT_MS: u64 = 2000;

/// Sliding window of usage samples kept per stack. Matches the client's
/// chart window, so a client that opens the Usage tab mid-session sees the
/// recent past instead of a chart that fills up over two minutes.
const STATS_WINDOW_MS: u64 = 120_000;

/// A status entry older than this is treated as stale and re-sampled inline
/// by the list endpoint — self-healing if the collector task died or keeps
/// failing (five missed ticks at `COLLECT_MS`).
const STATUS_MAX_AGE_MS: u64 = COLLECT_MS * 5;

/// A server that sees no API request for this long counts as idle: the
/// background collectors back off (status sampling slows to
/// `IDLE_STATUS_COLLECT_MS`, usage sampling stops) until the next request.
/// The UI polls every couple of seconds while a tab is open, so idle means
/// "nobody is watching" — a closed dashboard, or a background tab whose
/// polling the browser throttles. The first request wakes the collectors
/// on their next tick, at most `COLLECT_MS` away.
const IDLE_AFTER_MS: u64 = 15_000;

/// How often the status collector samples while idle. Slow enough that an
/// unattended server stays nearly silent; the samples are older than
/// `STATUS_MAX_AGE_MS` around the idle interval's edges, so a returning
/// client's first poll re-samples inline and still sees fresh state.
const IDLE_STATUS_COLLECT_MS: u64 = 10_000;

/// TTL of the `stacks_dir` scan cache. Scanning the directory is blocking
/// filesystem work and nearly every endpoint needs it (list, stats, logs,
/// files, actions), so a short window collapses bursts — a poll plus a
/// stats probe plus a file read within the same few hundred milliseconds —
/// into one scan. Well below any human-perceptible staleness: the only
/// mutations are `create_stack`, which refreshes the cache itself.
const DISCOVER_CACHE_MS: u64 = 300;

/// One usage sample: when it was taken and the per-container rows.
#[derive(Debug, Clone, Serialize)]
pub struct UsageSample {
    /// Milliseconds since the UNIX epoch, on the server's clock.
    pub t: u64,
    pub rows: Vec<engine::ContainerStats>,
}

/// Background-collected usage state for one stack.
#[derive(Debug, Default)]
struct StatsEntry {
    /// Samples within `STATS_WINDOW_MS`, oldest first.
    history: VecDeque<UsageSample>,
    /// Most recent collection error (e.g. the Engine API list call failed);
    /// cleared on success. The stats endpoint reports it only when there is
    /// no history to show.
    error: Option<String>,
}

/// What the API serves for one stack: the samples to send (the full
/// window, or just those after the client's `since` cursor), the latest
/// rows (empty when the window is empty), the last collection error, and
/// whether the client must replace its buffer (`resync`) because its
/// cursor fell behind the retention window.
#[derive(Debug)]
struct UsageView {
    history: Vec<UsageSample>,
    latest: Vec<engine::ContainerStats>,
    error: Option<String>,
    resync: bool,
    /// The whole retention window is empty (never sampled, or the
    /// collector died and the samples aged out) — the error is reportable
    /// in this state, regardless of any `since` cursor.
    empty: bool,
}

/// Background-collected status for one stack: the last status sample,
/// the compose-file fingerprint it was taken for (a changed fingerprint
/// means the service list may be stale), and when it was sampled.
#[derive(Debug)]
struct StatusEntry {
    status: stacks::StackStatus,
    fingerprint: stacks::Fingerprint,
    sampled_ms: u64,
}

pub struct AppState {
    pub stacks_dir: PathBuf,
    /// Cached result of scanning `stacks_dir`: the epoch-ms timestamp the
    /// scan ran at and the stacks it found. See `discover` / `DISCOVER_CACHE_MS`.
    discover_cache: Mutex<(u64, Vec<stacks::Stack>)>,
    compose: Mutex<Option<stacks::ComposeCmd>>,
    /// Native Docker Engine API client for live state and usage, shared
    /// with the background collectors. `None` only when the connection
    /// could not be constructed at all (an unparseable `DOCKER_HOST`); a
    /// daemon that is down — or appears later — needs no re-plumbing, the
    /// lazily-connecting client heals per request.
    engine: Option<Arc<engine::Engine>>,
    /// Per-stack action locks so concurrent clicks can't interleave commands.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Background stack actions, polled via `GET /api/jobs/{id}`.
    jobs: Mutex<HashMap<u64, Job>>,
    /// Live output rings for *in-flight* jobs (job id → recent compose
    /// lines, oldest first): `insert_job` creates the ring, `finish_job`
    /// removes it, and the job's drain task fills it via
    /// [`AppState::push_progress`]. Served by
    /// `GET /api/stacks/{name}/jobs` while the job runs. Lock order is
    /// always `jobs` → `progress`.
    progress: Mutex<HashMap<u64, VecDeque<String>>>,
    next_job_id: AtomicU64,
    /// Per-stack broadcast of failed-action jobs: the log stream
    /// subscribes when it opens (`stack_logs_live`) so a failure that
    /// happens while the pane is open is pushed live; `finish_job`
    /// publishes to it. Senders are created lazily by the first
    /// subscriber and kept — one channel per stack ever streamed,
    /// bounded by the stack count.
    failures: Mutex<HashMap<String, tokio::sync::broadcast::Sender<Job>>>,
    /// Per-stack cache of `compose config --format json` results: stack
    /// name → (compose-file fingerprint, parsed definitions). Status polls
    /// skip the config spawn while the fingerprint (compose file paths +
    /// mtimes) is unchanged — see `stacks::compose_fingerprint`.
    defined_cache: Mutex<HashMap<String, (stacks::Fingerprint, stacks::StackConfig)>>,
    /// Per-stack usage history gathered by the background collector
    /// (`spawn_collector`): stack name → recent samples. Status and
    /// stats requests read from here and never sample themselves.
    stats_cache: Mutex<HashMap<String, StatsEntry>>,
    /// Per-stack status gathered by the background collector
    /// (`spawn_collector`): stack name → last status sample
    /// (Engine API list aggregated per stack). The list endpoint serves
    /// status from here and only samples inline for stacks the cache
    /// can't serve (never seen, compose files edited, or entry aged past
    /// `STATUS_MAX_AGE_MS`) — a warm poll is pure memory.
    status_cache: Mutex<HashMap<String, StatusEntry>>,
    /// Epoch milliseconds of the last API request (every path but the
    /// health probe — see `track_activity`). The background collectors
    /// gate on this: while it's recent they sample at full rate, once it
    /// goes stale they back off (see `IDLE_AFTER_MS`).
    last_activity: AtomicU64,
    /// Epoch milliseconds of the last status-sampling pass, of any kind
    /// (background collector or an inline sample from a poll). The idle
    /// gate spaces background passes against this.
    last_status_sample: AtomicU64,
}

impl AppState {
    pub fn new(
        stacks_dir: PathBuf,
        compose: Option<stacks::ComposeCmd>,
        engine: Option<Arc<engine::Engine>>,
    ) -> Self {
        Self {
            stacks_dir,
            discover_cache: Mutex::new((0, Vec::new())),
            compose: Mutex::new(compose),
            engine,
            locks: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            progress: Mutex::new(HashMap::new()),
            next_job_id: AtomicU64::new(0),
            failures: Mutex::new(HashMap::new()),
            defined_cache: Mutex::new(HashMap::new()),
            stats_cache: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(HashMap::new()),
            // Active from the moment of construction: the collectors'
            // first ticks warm the caches even before the first request.
            last_activity: AtomicU64::new(now_ms()),
            last_status_sample: AtomicU64::new(0),
        }
    }

    /// Records client activity — the request middleware calls this for
    /// every request but the health probe. Wakes the idle collectors:
    /// their next tick (at most `COLLECT_MS`
    /// away) samples at full rate again.
    fn note_activity(&self) {
        self.last_activity.store(now_ms(), Ordering::Relaxed);
    }

    /// True while client activity is recent enough that the collectors
    /// should sample at full rate.
    fn is_active(&self) -> bool {
        self.active_at(now_ms())
    }

    fn active_at(&self, now: u64) -> bool {
        now.saturating_sub(self.last_activity.load(Ordering::Relaxed)) < IDLE_AFTER_MS
    }

    /// Whether the status collector should run a pass on this tick:
    /// always while a client is active; while idle, at most every
    /// `IDLE_STATUS_COLLECT_MS` — measured from the last pass of any
    /// kind, so an inline sample from a poll also spaces out the
    /// background ones. The clock is the caller's so tests can drive it.
    fn status_due(&self, now: u64) -> bool {
        self.active_at(now)
            || now.saturating_sub(self.last_status_sample.load(Ordering::Relaxed))
                >= IDLE_STATUS_COLLECT_MS
    }

    fn compose(&self) -> Option<stacks::ComposeCmd> {
        self.compose.lock().expect("compose mutex poisoned").clone()
    }

    pub(crate) fn engine(&self) -> Option<Arc<engine::Engine>> {
        self.engine.clone()
    }

    fn set_compose(&self, cmd: stacks::ComposeCmd) {
        *self.compose.lock().expect("compose mutex poisoned") = Some(cmd);
    }

    fn lock(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().expect("locks mutex poisoned");
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// The discovered stacks, cached for `DISCOVER_CACHE_MS`. The scan is
    /// blocking filesystem work that nearly every endpoint needs, so bursts
    /// of requests share one scan; anything that changes the tree
    /// (`create_stack`) calls `refresh_discover` so the next read sees it.
    fn discover(&self) -> Vec<stacks::Stack> {
        let now = now_ms();
        {
            let (at, found) = &*self
                .discover_cache
                .lock()
                .expect("discover cache mutex poisoned");
            if now.saturating_sub(*at) < DISCOVER_CACHE_MS {
                return found.clone();
            }
        }
        self.refresh_discover()
    }

    /// Scans `stacks_dir` right now and stores the result in the cache.
    fn refresh_discover(&self) -> Vec<stacks::Stack> {
        let found = stacks::discover(&self.stacks_dir);
        *self
            .discover_cache
            .lock()
            .expect("discover cache mutex poisoned") = (now_ms(), found.clone());
        found
    }

    pub(crate) fn find_stack(&self, name: &str) -> Option<stacks::Stack> {
        self.discover().into_iter().find(|s| s.name == name)
    }

    fn insert_job(&self, job: Job) {
        let job_id = job.id;
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        jobs.insert(job.id, job);
        // Bound memory: evict the oldest *finished* job past the cap. If none
        // are finished (all still queued/running), keep everything.
        while jobs.len() > MAX_JOBS {
            let Some(oldest) = jobs
                .values()
                .filter(|j| j.finished_ms.is_some())
                .min_by_key(|j| j.created_ms)
                .map(|j| j.id)
            else {
                break;
            };
            jobs.remove(&oldest);
            // Evicted jobs are finished, so their ring is already gone —
            // but a finished job's ring can only exist if `finish_job` was
            // skipped (it never is); removing it anyway keeps the maps in
            // sync regardless.
            self.progress
                .lock()
                .expect("progress mutex poisoned")
                .remove(&oldest);
        }
        // Ring for the live-progress endpoint (empty until the job runs;
        // `finish_job` removes it again).
        self.progress
            .lock()
            .expect("progress mutex poisoned")
            .insert(job_id, VecDeque::new());
    }

    /// One live output line into a job's ring, capped at `PROGRESS_LINES`
    /// (oldest dropped). A no-op once the job is finished: the drain task
    /// can still hold the channel open for a moment after the command
    /// exits — e.g. a timed-out action's detached pipe readers — and its
    /// trailing lines must not reappear on the strip.
    fn push_progress(&self, id: u64, line: String) {
        let mut ring = self.progress.lock().expect("progress mutex poisoned");
        if let Some(lines) = ring.get_mut(&id) {
            lines.push_back(line);
            while lines.len() > PROGRESS_LINES {
                lines.pop_front();
            }
        }
    }

    /// The stack's in-flight jobs (queued or running), oldest first, each
    /// paired with its live output ring — the payload of
    /// `GET /api/stacks/{name}/jobs`. Finished jobs are absent: their full
    /// output lives in the job's `output` field.
    fn active_jobs(&self, stack: &str) -> Vec<JobWithProgress> {
        let jobs = self.jobs.lock().expect("jobs mutex poisoned");
        let ring = self.progress.lock().expect("progress mutex poisoned");
        let mut out: Vec<JobWithProgress> = jobs
            .values()
            .filter(|j| {
                j.stack == stack && matches!(j.status, JobStatus::Queued | JobStatus::Running)
            })
            .map(|j| JobWithProgress {
                progress: ring
                    .get(&j.id)
                    .map(|r| r.iter().cloned().collect())
                    .unwrap_or_default(),
                job: j.clone(),
            })
            .collect();
        drop(ring);
        drop(jobs);
        out.sort_by_key(|j| j.job.created_ms);
        out
    }

    fn set_job_running(&self, id: u64) {
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        if let Some(job) = jobs.get_mut(&id) {
            job.status = JobStatus::Running;
        }
    }

    fn finish_job(&self, id: u64, ok: bool, output: String) {
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        // The ring goes under the same lock hold (lock order:
        // `jobs` → `progress`): once the job is terminal it must stop
        // appearing on the progress endpoint, and late lines from a drain
        // task that outlived the command must not resurrect it.
        self.progress
            .lock()
            .expect("progress mutex poisoned")
            .remove(&id);
        if let Some(job) = jobs.get_mut(&id) {
            job.status = if ok { JobStatus::Ok } else { JobStatus::Failed };
            job.output = output;
            job.finished_ms = Some(now_ms());
            // Live push to any log stream open on this stack. Published
            // under the same lock hold: a poller can only observe the
            // terminal state after the broadcast went out, so no client
            // can see "failed" before the open streams got their push.
            // `send` never blocks and cannot re-enter the job map; this
            // is the only place holding `jobs` while taking `progress`
            // or `failures`, so the lock order is unambiguous.
            if !ok
                && let Some(tx) = self
                    .failures
                    .lock()
                    .expect("failures mutex poisoned")
                    .get(&job.stack)
            {
                let _ = tx.send(job.clone());
            }
        }
    }

    fn get_job(&self, id: u64) -> Option<Job> {
        self.jobs
            .lock()
            .expect("jobs mutex poisoned")
            .get(&id)
            .cloned()
    }

    /// Subscribes to the stack's failed-action broadcast, creating the
    /// channel on first use. `stack_logs_live` merges these events with
    /// the container log stream; `finish_job` publishes to them.
    fn failure_channel(&self, name: &str) -> tokio::sync::broadcast::Receiver<Job> {
        let mut map = self.failures.lock().expect("failures mutex poisoned");
        map.entry(name.to_string())
            .or_insert_with(|| tokio::sync::broadcast::channel(FAILURE_CHANNEL_CAP).0)
            .subscribe()
    }

    /// The stack's most recent failed jobs, oldest first — replayed into
    /// the log stream when it opens (see `stack_logs_live`).
    fn recent_failed_jobs(&self, stack: &str) -> Vec<Job> {
        let jobs = self.jobs.lock().expect("jobs mutex poisoned");
        let mut failed: Vec<Job> = jobs
            .values()
            .filter(|j| j.stack == stack && j.status == JobStatus::Failed)
            .cloned()
            .collect();
        // Keep the most recent `REPLAY_MAX_JOBS`, in chronological order.
        failed.sort_by_key(|j| j.finished_ms.unwrap_or(j.created_ms));
        let excess = failed.len().saturating_sub(REPLAY_MAX_JOBS);
        failed.drain(..excess);
        failed
    }

    /// Snapshot of the cached `compose config --format json` definitions
    /// for the given stacks: each stack paired with its compose-file
    /// fingerprint and the cached definitions (if the fingerprint still
    /// matches). A cache hit lets the status poll skip the `compose
    /// config` spawn.
    ///
    /// Synchronous on purpose: `MutexGuard` is `!Send`, and even a dropped
    /// one makes an async fn's future `!Send` (rustc treats it as possibly
    /// used across awaits), so guards must never enter a handler's state.
    fn cached_defined(
        &self,
        found: &[stacks::Stack],
    ) -> Vec<(
        stacks::Stack,
        stacks::Fingerprint,
        Option<stacks::StackConfig>,
    )> {
        let cache = self
            .defined_cache
            .lock()
            .expect("defined_cache mutex poisoned");
        found
            .iter()
            .map(|s| {
                let fp = stacks::compose_fingerprint(s);
                let defined = cache
                    .get(&s.name)
                    .filter(|(cfp, _)| *cfp == fp)
                    .map(|(_, d)| d.clone());
                (s.clone(), fp, defined)
            })
            .collect()
    }

    /// Whether a stack defines a service, per the cached `compose config
    /// --format json` definitions: `Some(false)` when the cache holds the
    /// stack's current fingerprint and the name is not among the defined
    /// services, `None` when the cache is cold or stale for it. `None` is
    /// deliberately not a rejection — the caller proceeds and lets compose
    /// report a genuinely unknown service. Synchronous on purpose (see
    /// `cached_defined`).
    fn cached_service(&self, stack: &stacks::Stack, service: &str) -> Option<bool> {
        let cache = self
            .defined_cache
            .lock()
            .expect("defined_cache mutex poisoned");
        let (fp, defined) = cache.get(&stack.name)?;
        if *fp != stacks::compose_fingerprint(stack) {
            return None;
        }
        Some(defined.services.iter().any(|s| s.name == service))
    }

    /// Record freshly computed definitions. Retention of vanished stacks
    /// is `prune_caches`' job (only full passes know the complete set).
    fn update_defined_cache(&self, fresh: Vec<(String, stacks::Fingerprint, stacks::StackConfig)>) {
        let mut cache = self
            .defined_cache
            .lock()
            .expect("defined_cache mutex poisoned");
        for (name, fp, defined) in fresh {
            cache.insert(name, (fp, defined));
        }
    }

    /// Status-cache lookup for the discovered stacks: each stack paired
    /// with its entry when the entry is servable — present, compose-file
    /// fingerprint unchanged, and sampled within `STATUS_MAX_AGE_MS` —
    /// plus the stacks that need a fresh sample. Synchronous on purpose:
    /// the cache guard must never cross an await.
    fn cached_statuses(
        &self,
        found: &[stacks::Stack],
    ) -> (HashMap<String, stacks::StackStatus>, Vec<stacks::Stack>) {
        let cache = self
            .status_cache
            .lock()
            .expect("status cache mutex poisoned");
        let cutoff = now_ms().saturating_sub(STATUS_MAX_AGE_MS);
        let mut hit = HashMap::new();
        let mut stale = Vec::new();
        for s in found {
            match cache.get(&s.name) {
                Some(e)
                    if e.fingerprint == stacks::compose_fingerprint(s)
                        && e.sampled_ms >= cutoff =>
                {
                    hit.insert(s.name.clone(), e.status.clone());
                }
                _ => stale.push(s.clone()),
            }
        }
        (hit, stale)
    }

    /// Drops cache entries for stacks that are no longer discovered, from
    /// both the status and defined caches. Called with the full discovered
    /// set (the list endpoint on every poll, the collector on every tick) —
    /// partial sampling passes must not prune.
    fn prune_caches(&self, found: &[stacks::Stack]) {
        let seen: std::collections::BTreeSet<String> =
            found.iter().map(|s| s.name.clone()).collect();
        let mut status = self
            .status_cache
            .lock()
            .expect("status cache mutex poisoned");
        status.retain(|name, _| seen.contains(name));
        drop(status);
        let mut defined = self
            .defined_cache
            .lock()
            .expect("defined_cache mutex poisoned");
        defined.retain(|name, _| seen.contains(name));
    }
}

#[derive(Serialize)]
struct ActionResponse {
    ok: bool,
    output: String,
}

#[derive(Serialize)]
pub struct Health {
    compose: Option<String>,
}

pub async fn health(State(state): State<Arc<AppState>>) -> Json<Health> {
    Json(Health {
        compose: state.compose().map(|c| c.version().to_string()),
    })
}

pub async fn list_stacks(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // Both halves are required: compose maps containers to stacks
    // (service definitions) and performs actions; the engine supplies the
    // live state. Missing either, the list cannot be served — the client
    // retries and picks the data up once it appears.
    if state.compose().is_none() || state.engine().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Vec::<stacks::StackStatus>::new()),
        )
            .into_response();
    }
    let found = state.discover();

    // Serve from the background collector's cache. Only stacks the cache
    // can't serve — never sampled, compose files edited since the sample,
    // or the entry aged past `STATUS_MAX_AGE_MS` — are sampled inline; a
    // warm poll never spawns compose and is pure memory.
    state.prune_caches(&found);
    let (mut by_name, stale) = state.cached_statuses(&found);
    if !stale.is_empty() {
        for status in sample_statuses(&state, &stale).await {
            by_name.insert(status.name.clone(), status);
        }
    }

    // Discovery order (sorted by name) keeps the payload deterministic.
    let mut out = Vec::with_capacity(found.len());
    for s in &found {
        if let Some(status) = by_name.remove(&s.name) {
            out.push(status);
        }
    }

    // Overlay the collector's latest sample: a cache read is instant, so
    // the status poll never waits on `compose stats` (which takes a second
    // or two per stack). Empty until the collector has a fresh sample.
    // Only stacks with something up are overlaid (`up` counts the still-
    // starting/unhealthy containers too — the collector samples those): a
    // just-stopped stack's last sample would otherwise linger for up to a
    // collector tick (or longer, while `compose stats` keeps erroring),
    // showing usage for containers that are no longer up.
    for status in &mut out {
        if status.up > 0
            && let Some(stats) = latest_usage(&state, &status.name)
        {
            status.stats = stats;
        }
    }

    (StatusCode::OK, Json(out)).into_response()
}

#[derive(serde::Deserialize)]
pub struct CreateStack {
    pub name: String,
}

/// POST /api/stacks — create a new, empty stack. Body: {name}.
///
/// Creates `stacks_dir/<name>/` seeded with a minimal valid compose file
/// and returns the normalized project name. Pure filesystem work — no
/// compose or engine involved — so it works even while `list_stacks` is
/// unavailable (503 until Docker is reachable). The client then navigates
/// to the new stack's detail page, where the editor takes over.
pub async fn create_stack(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateStack>,
) -> Response {
    let name = match stacks::check_new_stack_name(&body.name) {
        Ok(name) => name,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let project = stacks::normalize_project_name(&name);

    // Refuse anything that would collide: an existing entry under the
    // name itself (even a directory without a compose file, which
    // discovery would skip but the directory would shadow), or a
    // discovered stack whose normalized project name matches — loose
    // files (`foo.yml` vs. `Foo`) and differently-cased names included.
    // A fresh scan, not the cache: a name created moments ago (or by
    // another tool) must collide even inside the cache TTL.
    if std::fs::symlink_metadata(state.stacks_dir.join(&name)).is_ok() {
        return json_err(StatusCode::CONFLICT, format!("`{name}` already exists"));
    }
    if stacks::discover(&state.stacks_dir)
        .iter()
        .any(|s| s.name == project)
    {
        return json_err(
            StatusCode::CONFLICT,
            format!("`{name}` clashes with the existing stack `{project}`"),
        );
    }

    let dir = state.stacks_dir.join(&name);
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        // Another request won the race; treat it as "already exists".
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return json_err(StatusCode::CONFLICT, format!("`{name}` already exists"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "stacks directory `{}` does not exist",
                    state.stacks_dir.display()
                ),
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not create `{name}`: {e}"),
            );
        }
    }

    // Seed with a minimal valid compose file (see `seed_compose` for why
    // an empty file would break the status polling). The directory was
    // just created exclusively by this request, so the plain write can't
    // clobber anything; on failure, clean up so no half-made stack lingers.
    let file = dir.join("compose.yaml");
    if let Err(e) = std::fs::write(&file, stacks::seed_compose(&name)) {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not seed `{name}`: {e}"),
        );
    }

    // The tree changed: refresh the scan cache so the next request sees
    // the new stack without waiting out the TTL.
    state.refresh_discover();

    (
        StatusCode::CREATED,
        Json(json!({ "ok": true, "name": project })),
    )
        .into_response()
}

/// Query for [`stack_stats_live`]: `since` (epoch ms on the server's
/// clock) restricts the response to samples taken after that instant —
/// the client's incremental-poll cursor. Absent: the full window.
#[derive(serde::Deserialize)]
pub struct StatsQuery {
    since: Option<u64>,
}

/// GET /api/stacks/{name}/stats — the stack's usage window from the
/// background collector's cache. Without `?since=` the response is the
/// full window (latest per-container rows plus the sample history), so a
/// client that opens the Usage tab (or reconnects) immediately sees the
/// recent past. With `?since=<t>` it carries only the samples taken
/// after `t` — what the incremental poller appends to its buffer — plus
/// `resync: true` when `t` fell behind the retention window, telling the
/// client its buffer can't be trusted and must be replaced. Never samples
/// inline. A stack the collector cannot sample at all (the engine's list
/// call failing) reports the error once there is no history to show.
pub async fn stack_stats_live(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<StatsQuery>,
) -> Response {
    if state.find_stack(&name).is_none() {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    }
    if state.compose().is_none() {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker compose not found on this host".into(),
        );
    }
    let Some(view) = cached_usage(&state, &name, q.since) else {
        // Not sampled yet (the collector's first tick is in flight):
        // empty rather than an error — the client shows no data for a
        // moment and the next poll picks the samples up.
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "containers": [], "history": [] })),
        )
            .into_response();
    };
    // The error only counts when the whole window is empty: a caught-up
    // incremental poll (`history` empty because nothing is newer than its
    // cursor) must not turn into a 500.
    if view.empty
        && let Some(err) = view.error
    {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    let mut body = json!({
        "ok": true,
        "containers": view.latest,
        "history": view.history,
    });
    if q.since.is_some() {
        body["resync"] = json!(view.resync);
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// What a spawned job task runs: a stack-level action, or an action on a
/// single service. Both share the job/lock/progress machinery; only the
/// compose invocation differs.
enum JobWork {
    Stack(stacks::Action),
    Service(stacks::ServiceAction, String),
}

/// Registers an action job and spawns the task that runs it — the shared
/// tail of `stack_action` and `stack_service_action`. Both kinds of action
/// serialize per stack (the same lock), stream their compose output into
/// the job's progress ring, and resample the stack's status before going
/// terminal, so the client's post-job refresh sees the new state. Returns
/// the queued job (the response payload).
fn spawn_action_job(
    state: Arc<AppState>,
    stack: stacks::Stack,
    action_name: String,
    service: Option<String>,
    compose: stacks::ComposeCmd,
    work: JobWork,
) -> Job {
    let id = state.next_job_id.fetch_add(1, Ordering::Relaxed) + 1;
    let job = Job {
        id,
        stack: stack.name.clone(),
        action: action_name,
        service,
        status: JobStatus::Queued,
        output: String::new(),
        created_ms: now_ms(),
        finished_ms: None,
    };
    state.insert_job(job.clone());

    // Live progress: the action's compose output lines stream into a
    // bounded channel; a drain task moves them into the job's ring, which
    // `GET /api/stacks/{name}/jobs` serves while the job runs. Best-effort
    // end to end — a full channel drops lines and a stalled drain is capped
    // below — so progress can never slow or break the action itself.
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<String>(PROGRESS_CHANNEL_CAP);
    let drain_state = Arc::clone(&state);
    let drain = tokio::spawn(async move {
        while let Some(line) = progress_rx.recv().await {
            drain_state.push_progress(id, line);
        }
    });

    let name = stack.name.clone();
    let lock = state.lock(&name);
    let jobs_state = Arc::clone(&state);
    tokio::spawn(async move {
        // Serialize per stack: a second action on the same stack waits —
        // including a per-service action queued behind a stack-level one
        // (or vice versa): they touch the same containers.
        let _guard = lock.lock().await;
        jobs_state.set_job_running(id);
        let result = match work {
            JobWork::Stack(action) => action.run(&compose, &stack, Some(progress_tx)).await,
            JobWork::Service(action, svc) => {
                action.run(&compose, &stack, &svc, Some(progress_tx)).await
            }
        };
        // Give the drain task a moment to move the command's last lines
        // into the ring before the job goes terminal (finish_job drops the
        // ring). Normally the channel closes the instant the command's pipe
        // readers finish, so this resolves in microseconds; the cap only
        // guards the pathological case of a timed-out action's detached
        // readers still trickling lines.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
        // Refresh this stack's status before the job is marked finished:
        // the client refreshes the moment it sees a terminal job, and a
        // stale cache would make the action look like it did nothing. One
        // Engine API list — negligible next to the action itself.
        sample_statuses(&jobs_state, std::slice::from_ref(&stack)).await;
        match result {
            Ok(out) => jobs_state.finish_job(id, out.ok, out.output),
            Err(e) => jobs_state.finish_job(id, false, e.to_string()),
        }
    });

    job
}

/// POST /api/stacks/{name}/{action} — start a stack action as a background
/// job. Compose commands can take minutes (builds, pulls), so holding the
/// HTTP request open that long is fragile; the client instead polls
/// `GET /api/jobs/{id}` until the job finishes.
pub async fn stack_action(
    State(state): State<Arc<AppState>>,
    Path((name, action_name)): Path<(String, String)>,
) -> Response {
    let action = match stacks::Action::parse(&action_name) {
        Some(a) => a,
        None => return (
            StatusCode::BAD_REQUEST,
            Json(ActionResponse {
                ok: false,
                output: format!(
                    "unknown action `{action_name}` (expected: start, stop, restart, update, build, down)"
                ),
            }),
        )
            .into_response(),
    };

    let Some(compose) = state.compose() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ActionResponse {
                ok: false,
                output: "docker compose not found on this host".to_string(),
            }),
        )
            .into_response();
    };

    let Some(stack) = state.find_stack(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ActionResponse {
                ok: false,
                output: format!("stack `{name}` not found"),
            }),
        )
            .into_response();
    };

    let job = spawn_action_job(
        state,
        stack,
        action_name,
        None,
        compose,
        JobWork::Stack(action),
    );
    (StatusCode::ACCEPTED, Json(job)).into_response()
}

/// POST /api/stacks/{name}/services/{service}/{action} — start an action on
/// a single service as a background job. Same machinery as the stack-level
/// `stack_action` (per-stack lock, progress ring, polled job), scoped to
/// one service: only that service's containers are started, stopped, or
/// restarted, and dependencies are never touched.
pub async fn stack_service_action(
    State(state): State<Arc<AppState>>,
    Path((name, service, action_name)): Path<(String, String, String)>,
) -> Response {
    // Same guard as the logs endpoint: the name must be safe to put on a
    // compose command line (no leading `-` to be read as a flag).
    if !valid_service_name(&service) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ActionResponse {
                ok: false,
                output: format!("invalid service name `{service}`"),
            }),
        )
            .into_response();
    }

    let action =
        match stacks::ServiceAction::parse(&action_name) {
            Some(a) => a,
            None => return (
                StatusCode::BAD_REQUEST,
                Json(ActionResponse {
                    ok: false,
                    output: format!(
                        "unknown service action `{action_name}` (expected: start, stop, restart)"
                    ),
                }),
            )
                .into_response(),
        };

    let Some(compose) = state.compose() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ActionResponse {
                ok: false,
                output: "docker compose not found on this host".to_string(),
            }),
        )
            .into_response();
    };

    let Some(stack) = state.find_stack(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ActionResponse {
                ok: false,
                output: format!("stack `{name}` not found"),
            }),
        )
            .into_response();
    };

    // A service the current definitions don't list can't exist — reject
    // before spawning a job that would only fail. A cold or stale cache is
    // no evidence of absence (the compose file may define services the
    // cached load never saw); proceed and let compose report.
    if state.cached_service(&stack, &service) == Some(false) {
        return (
            StatusCode::NOT_FOUND,
            Json(ActionResponse {
                ok: false,
                output: format!("stack `{name}` does not define service `{service}`"),
            }),
        )
            .into_response();
    }

    let job = spawn_action_job(
        state,
        stack,
        action_name.clone(),
        Some(service.clone()),
        compose,
        JobWork::Service(action, service),
    );
    (StatusCode::ACCEPTED, Json(job)).into_response()
}

/// GET /api/stacks/{name}/jobs — the stack's in-flight action jobs
/// (`queued`/`running`), each with its recent compose output lines, oldest
/// first. The UI polls this while a detail page is open so a long action
/// (a big image pull) shows live progress instead of a silent spinner;
/// finished jobs are absent — their full output is in `GET /api/jobs/{id}`.
pub async fn stack_jobs(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    if state.find_stack(&name).is_none() {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    }
    (StatusCode::OK, Json(state.active_jobs(&name))).into_response()
}

/// GET /api/jobs/{id} — poll the status of an action started via POST.
pub async fn job_status(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.get_job(id) {
        Some(job) => (StatusCode::OK, Json(job)).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("job {id} not found")),
    }
}

#[derive(serde::Deserialize)]
pub struct LogsQuery {
    tail: Option<u32>,
    service: Option<String>,
}

/// Compose service names are `[A-Za-z0-9._-]+` and never start with a
/// `-` (compose would parse such a value as one of its own flags); the
/// empty string can't name a service either. Anything else is rejected
/// before it reaches the command line.
pub(crate) fn valid_service_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Encodes one failed job as an SSE frame on the `action` event, carrying
/// the job's JSON (id, action, output, timestamps). Action output is the
/// compose CLI's own stdout/stderr — it never appears in container logs,
/// so the log stream injects it as its own event type rather than mixing
/// it into the `data:` lines.
fn encode_action_frame(job: &Job) -> Option<Vec<u8>> {
    let data = serde_json::to_string(job).ok()?;
    let mut out = Vec::with_capacity(data.len() + 32);
    out.extend_from_slice(b"event: action\ndata: ");
    out.extend_from_slice(data.as_bytes());
    out.extend_from_slice(b"\n\n");
    Some(out)
}

/// Merges the stack's failure broadcast into the container log stream.
///
/// The merged stream ends as soon as the log stream ends: the endpoint's
/// contract is that the connection closes when `logs -f` exits (its
/// `done` frame having gone out first). A plain `select` would instead
/// wait for *both* sides — and the failure broadcast never ends while the
/// app runs — holding the connection open for every client that didn't
/// close it on `done` itself. Failures that land after the log stream
/// ends are not lost: the job map keeps them, and the next stream open
/// replays them (`recent_failed_jobs`).
struct FailureMerge {
    logs: Pin<Box<dyn Stream<Item = Result<Vec<u8>, std::convert::Infallible>> + Send>>,
    failures: Pin<Box<dyn Stream<Item = Result<Vec<u8>, std::convert::Infallible>> + Send>>,
}

impl Stream for FailureMerge {
    type Item = Result<Vec<u8>, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Logs first: their end terminates the merged stream (see above).
        if let Poll::Ready(item) = self.logs.as_mut().poll_next(cx) {
            return Poll::Ready(item);
        }
        // Logs pending: try a failure frame. A closed broadcast (all
        // senders dropped) must not end the stream, so it is replaced by
        // one that pends forever and the logs continue alone.
        loop {
            match self.failures.as_mut().poll_next(cx) {
                Poll::Ready(Some(frame)) => return Poll::Ready(Some(frame)),
                Poll::Ready(None) => {
                    self.failures = Box::pin(futures_util::stream::pending());
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Live log stream (SSE): opens `docker compose logs -f` and forwards
/// lines, with the stack's recent failed actions replayed first and later
/// failures pushed live — both as `event: action` frames (see
/// `encode_action_frame`).
pub async fn stack_logs_live(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let Some(compose) = state.compose() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "docker compose not found",
        )
            .into_response();
    };
    let Some(stack) = state.find_stack(&name) else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "stack not found",
        )
            .into_response();
    };

    let tail = q.tail.unwrap_or(300).clamp(10, 2000);
    // The service name goes to compose as a bare argv element: a
    // `-`-prefixed value would be parsed as one of compose's own flags,
    // and anything outside compose's service-name charset can't name a
    // service anyway. Reject both with a clean 400 instead of letting
    // compose's own error surface through the stream.
    if let Some(s) = q.service.as_deref()
        && !valid_service_name(s)
    {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "invalid service name",
        )
            .into_response();
    }
    let child = match stacks::spawn_logs(&compose, &stack, q.service.as_deref(), tail) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                e.to_string(),
            )
                .into_response();
        }
    };

    // Recent failed actions replay first (oldest → newest), then the
    // stack's failure broadcast merges with the container log stream: an
    // action that fails while the pane is open arrives as an
    // `event: action` frame. Replay and push share the encoder, so the
    // client handles both through one path.
    let replay = state
        .recent_failed_jobs(&name)
        .iter()
        .filter_map(encode_action_frame)
        .map(Ok)
        .collect::<Vec<Result<Vec<u8>, std::convert::Infallible>>>();
    // tokio's broadcast receivers have no `Stream` impl of their own;
    // adapt one with unfold. A lagged receiver (the 16-event cap
    // exceeded) skips events instead of ending the log stream — the
    // next open replays recent failures from the job map anyway.
    let live_failures =
        futures_util::stream::unfold(state.failure_channel(&name), |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(job) => {
                        if let Some(frame) = encode_action_frame(&job) {
                            return Some((Ok(frame), rx));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
    let logs = FailureMerge {
        logs: Box::pin(stacks::sse_logs(child)),
        failures: Box::pin(live_failures),
    };
    let body = axum::body::Body::from_stream(futures_util::stream::iter(replay).chain(logs));
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    headers.insert(
        header::CACHE_CONTROL,
        "no-cache, no-transform".parse().unwrap(),
    );
    headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
    (headers, body).into_response()
}

/* ---------- file browsing / editing ---------- */

pub(crate) fn json_err(status: StatusCode, msg: String) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

/// Maps a `files` error to a precise status via its marker type; anything
/// untyped is an unexpected I/O failure and becomes a 500.
fn files_error(e: anyhow::Error) -> Response {
    // Stale-mtime conflicts get a machine-readable code so the client can
    // offer a reload instead of a generic error.
    if let Some(m) = e.downcast_ref::<files::MtimeConflict>() {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "code": "mtime_conflict", "error": m.to_string() })),
        )
            .into_response();
    }
    let status = if e.downcast_ref::<files::FileNotFound>().is_some() {
        StatusCode::NOT_FOUND
    } else if e.downcast_ref::<files::Conflict>().is_some() {
        StatusCode::CONFLICT
    } else if e.downcast_ref::<files::BadRequest>().is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    json_err(status, e.to_string())
}

/// Runs a blocking filesystem operation on the blocking pool instead of
/// the async runtime's worker threads: the editor's file I/O is small,
/// but a slow or busy disk (or a stalled mount) would otherwise stall
/// every request the worker happens to serve. A panicked or cancelled
/// task surfaces as an untyped error — [`files_error`] maps it to a 500.
async fn blocking_files<T, F>(f: F) -> Result<T, anyhow::Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, anyhow::Error> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => res,
        Err(e) => Err(anyhow::anyhow!("file operation failed: {e}")),
    }
}

/// GET /api/stacks/{name}/files — list files in the stack directory.
pub async fn list_files(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let dir = stack.dir;
    match blocking_files(move || files::list_files(&dir)).await {
        Ok(list) => (StatusCode::OK, Json(json!({ "ok": true, "files": list }))).into_response(),
        Err(e) => files_error(e),
    }
}

#[derive(serde::Deserialize)]
pub struct CreateFile {
    pub name: String,
}

/// POST /api/stacks/{name}/files — create a new file or directory inside a
/// stack's directory. Body: {name}.
///
/// A name ending in `/` creates a directory, anything else an empty file;
/// parent directories are created as needed. The path is validated to stay
/// inside the stack directory (see [`files::create_entry`]), and an
/// existing entry is a 409, never overwritten. Returns the normalized
/// path and the kind created.
pub async fn create_file_entry(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<CreateFile>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let dir = stack.dir;
    let created = blocking_files(move || files::create_entry(&dir, &body.name)).await;
    match created {
        Ok(entry) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "path": entry.path, "is_dir": entry.is_dir })),
        )
            .into_response(),
        Err(e) => files_error(e),
    }
}

#[derive(serde::Deserialize)]
pub struct RenameFile {
    pub from: String,
    pub to: String,
}

/// PATCH /api/stacks/{name}/files — rename (or move) an entry inside a
/// stack's directory. Body: {from, to}.
///
/// Missing parent directories of the target are created; an existing
/// target is a 409, never overwritten (see [`files::rename_entry`]).
pub async fn rename_file_entry(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<RenameFile>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let dir = stack.dir;
    let RenameFile { from, to } = body;
    let renamed = blocking_files(move || files::rename_entry(&dir, &from, &to)).await;
    match renamed {
        Ok(r) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "from": r.from, "to": r.to, "is_dir": r.is_dir })),
        )
            .into_response(),
        Err(e) => files_error(e),
    }
}

/// DELETE /api/stacks/{name}/files?path=… — delete one entry: a file, or
/// a directory that is empty (409 otherwise — recursive deletion is never
/// offered). Returns the deleted path.
pub async fn delete_file_entry(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<FileQuery>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let Some(rel) = q.path.as_deref().filter(|p| !p.is_empty()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing `path` parameter".into());
    };
    let rel = rel.to_string();
    let dir = stack.dir;
    // The clone feeds the blocking task; `rel` stays here for the response.
    let rel_io = rel.clone();
    match blocking_files(move || files::delete_entry(&dir, &rel_io)).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "path": rel }))).into_response(),
        Err(e) => files_error(e),
    }
}

#[derive(serde::Deserialize)]
pub struct FileQuery {
    pub path: Option<String>,
}

/// GET /api/stacks/{name}/file?path=… — read one file for the editor.
pub async fn get_file(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<FileQuery>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let Some(rel) = q.path.as_deref().filter(|p| !p.is_empty()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing `path` parameter".into());
    };
    let rel = rel.to_string();
    let dir = stack.dir;
    // The clone feeds the blocking task; `rel` stays here for the response.
    let rel_io = rel.clone();
    let read = blocking_files(move || files::read_file(&dir, &rel_io)).await;
    match read {
        Ok(FileRead::Text {
            content,
            size,
            mtime_ms,
        }) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "path": rel,
                "is_text": true,
                "size": size,
                "mtime_ms": mtime_ms,
                "content": content,
            })),
        )
            .into_response(),
        Ok(FileRead::Binary { size }) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "path": rel, "is_text": false, "size": size })),
        )
            .into_response(),
        Ok(FileRead::TooLarge { size }) => json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "`{rel}` is {} — larger than the {} KiB editor limit",
                human_size(size),
                files::MAX_EDIT_BYTES / 1024
            ),
        ),
        Err(e) => files_error(e),
    }
}

#[derive(serde::Deserialize)]
pub struct PutFile {
    pub path: String,
    pub content: String,
    /// Mtime (ms) from the corresponding GET; if set and the file changed
    /// since, the save is rejected with 409 `mtime_conflict`. `None` (old
    /// clients) skips the check.
    pub mtime_ms: Option<u64>,
}

/// PUT /api/stacks/{name}/file — save edited content.
/// Body: {path, content, mtime_ms?}.
pub async fn put_file(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<PutFile>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let PutFile {
        path,
        content,
        mtime_ms,
    } = body;
    let dir = stack.dir;
    let written = blocking_files(move || files::write_file(&dir, &path, &content, mtime_ms)).await;
    match written {
        Ok((size, mtime_ms)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "size": size, "mtime_ms": mtime_ms })),
        )
            .into_response(),
        Err(e) => files_error(e),
    }
}

fn human_size(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
    }
}

/* ---------- router integration tests ----------
 *
 * The whole app is driven in-process: each test builds a temp tree with one
 * stack, points a `ComposeCmd` at a fake compose script and an
 * [`Engine`] at a [`FakeDocker`] (a minimal Docker Engine API server on a
 * unix socket), and sends requests through a clone of the real `router()`
 * (tower `oneshot`, no listener). The fakes record every call, so tests
 * can assert on the exact compose commands and Engine API requests the
 * handlers produce — in particular that status and usage polling never
 * shells out to compose.
 *
 * In-crate on purpose: the harness needs the `cfg(test)` `ComposeCmd`
 * constructor, which an external `tests/` binary cannot see. Unix-only:
 * the fake compose is a `/bin/sh` script and the fake engine speaks over
 * a unix socket. */
#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use axum::body::Body;
    use axum::http::{Method, Request};
    use bollard::Docker;
    use futures_util::{SinkExt, StreamExt};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio_tungstenite::tungstenite::Message;
    use tower::ServiceExt;

    use super::*;

    /// Unique-per-test temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dockrs-router-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a fake `docker compose` shell script: logs every invocation to
    /// a baked-in path, strips the `--project-name X` / `-f F` pairs so
    /// dispatch sees the bare subcommand, then answers the subcommands
    /// dockrs uses. `ps -q --all` (the restart probe) prints container IDs
    /// only while the `qfile` marker exists; a bare `ps` now exits 1 —
    /// status comes from the Engine API, so any `ps` call is a regression
    /// and the failure makes it visible. `config --format json` answers
    /// with a fixed JSON document (web image-only, db buildable) and
    /// writes stderr noise around it — structured `time=…` log lines and a
    /// classic `WARN[…]` note — mimicking what real compose emits; dockrs
    /// must parse stdout only, or the noise breaks the JSON parse. Three more
    /// markers flip behaviour for the action-progress tests: `failfile`
    /// makes stack actions exit 1 (a failed job), `holdfile` holds
    /// `logs` open until removed (bounded, so a stuck assertion can never
    /// hang the suite) so an action can fail while the stream is being
    /// read, and `slowfile` makes stack actions emit progress lines with
    /// pauses between them, so the live-progress endpoint can be observed
    /// mid-action. The paths are baked into the script because edition
    /// 2024 makes `env::set_var` unsafe and the script runs in its own
    /// process anyway.
    fn write_fake_compose(
        base: &Path,
        log_path: &Path,
        qfile: &Path,
        failfile: &Path,
        holdfile: &Path,
        slowfile: &Path,
    ) -> PathBuf {
        let bin_dir = base.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("fake-compose");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
# Fake docker compose for dockrs router tests.
printf '%s\n' "$*" >> '{log}'
args=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --project-name) shift 2 ;;
    # -f takes a file — except the trailing follow flag of `logs`, which
    # has nothing after it (a bare `shift 2` there would loop forever).
    -f) shift; [ "$#" -gt 0 ] && shift ;;
    *) args="$args $1"; shift ;;
  esac
done
args="${{args# }}"
set -- $args
case "${{1:-}}" in
  version) echo "Docker Compose version v9.9.9-fake" ;;
  config)
    printf 'time=2026-12-04T09:00:00.000Z level=info msg="starting services"\n' >&2
    printf 'WARN[0000] /stacks/faketest/compose.yml: the attribute `version` is obsolete\n' >&2
    printf '{{"name":"faketest","services":{{"web":{{"image":"web:latest"}},"db":{{"build":{{"context":".","dockerfile":"Dockerfile"}},"image":"db:latest"}}}}}}\n'
    ;;
  ps)
    if [ "${{2:-}}" = "-q" ]; then
      # Restart probe: container IDs, but only if the marker file exists.
      if [ -f '{qfile}' ]; then
        printf 'fakectr1\nfakectr2\n'
      fi
    else
      # Status polling must use the Engine API, never compose ps.
      echo "fake-compose: ps is not supported; use the Docker Engine API" >&2
      exit 1
    fi
    ;;
  up|stop|restart|pull|down|build)
    if [ -f '{failfile}' ]; then
      echo "fake-compose: error while applying fake changes" >&2
      exit 1
    fi
    if [ -f '{slowfile}' ]; then
      echo "Pulling fake layer 1"
      sleep 0.15
      echo "Pulling fake layer 2"
      sleep 0.15
      echo "Extracting fake layer"
      # Pause before the closing line: a test polling the progress
      # endpoint can observe the full mid-run ring deterministically
      # (the job's finish drops the ring, so the very last line is by
      # design not guaranteed to be seen live).
      sleep 0.4
    fi
    echo "ok" ;;
  logs)
    # Held open until the marker is removed (bounded wait), so the
    # live-push test can fail an action while the stream is being read.
    if [ -f '{holdfile}' ]; then
      i=0
      while [ -f '{holdfile}' ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i+1)); done
    fi
    echo "fake log line"; echo "fake stderr note" >&2 ;;
  *) echo "fake-compose: unknown subcommand" >&2; exit 1 ;;
esac
"#,
                log = log_path.display(),
                qfile = qfile.display(),
                failfile = failfile.display(),
                holdfile = holdfile.display(),
                slowfile = slowfile.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A minimal fake Docker Engine API server on a unix socket. Answers
    /// the endpoints the engine and the terminal use — `GET
    /// /containers/json`, `GET /containers/{id}/stats`, and the exec
    /// quartet (`POST /containers/{id}/exec`, `POST /exec/{id}/start`,
    /// `GET /exec/{id}/json`, `POST /exec/{id}/resize`) — and logs every
    /// request line to `engine.log`, so tests can assert on the exact
    /// Engine API calls the handlers produce. Marker files baked into the
    /// directory flip behaviour:
    ///
    /// - `list-fail`: the list endpoint answers 500 (engine down).
    /// - `stats-fail`: the stats endpoint answers 409 (container stopped).
    /// - `stopped`: the list reports every container exited (no running
    ///   ones to sample), simulating a stopped stack.
    /// - `starting`: the list reports every container up with its health
    ///   check still starting, simulating a freshly launched stack.
    /// - `term-close`: the fake TTY shell exits right after its banner
    ///   instead of echoing, so the exit-code path can be observed.
    ///
    /// The stats fixture advances a counter on every call, so consecutive
    /// samples carry different CPU deltas (the first sample has no
    /// baseline and reports 0.0%) and memory bytes.
    struct FakeDocker {
        socket: PathBuf,
        dir: PathBuf,
    }

    impl FakeDocker {
        fn start(dir: &Path) -> Self {
            let socket = dir.join("docker.sock");
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).unwrap();
            // The stats counter is shared by every connection task: each
            // stats request advances it, so consecutive samples carry
            // different CPU deltas.
            let stats_calls = Arc::new(AtomicU64::new(0));
            let dir_owned = dir.to_path_buf();
            let dir_task = dir_owned.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let stats_calls = Arc::clone(&stats_calls);
                    let dir = dir_task.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, stats_calls, dir).await;
                    });
                }
            });
            Self {
                socket,
                dir: dir_owned,
            }
        }

        /// Every request line the engine server has seen so far, oldest
        /// first. The line is appended *before* the response is sent, so
        /// an in-flight request is already visible.
        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("engine.log"))
                .map(|s| s.lines().map(str::to_string).collect())
                .unwrap_or_default()
        }

        /// How many container-list requests the engine has served.
        fn list_count(&self) -> usize {
            self.log()
                .iter()
                .filter(|l| l.contains("/containers/json"))
                .count()
        }

        /// How many container-stats requests the engine has served.
        fn stats_count(&self) -> usize {
            self.log().iter().filter(|l| l.contains("/stats")).count()
        }

        fn mark(&self, name: &str) {
            std::fs::write(self.dir.join(name), "1").unwrap();
        }

        fn unmark(&self, name: &str) {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
    }

    /// Serves one Engine API connection: reads until the header
    /// terminator, drains any body, logs the request line, then answers
    /// with a canned JSON body and closes. One request per connection
    /// mirrors how the real client behaves for these endpoints (and keeps
    /// the fake trivial). The exec *start* is the exception: it hijacks
    /// the connection with a 101 and streams raw bytes (see
    /// [`serve_exec_stream`]), exactly like the real daemon.
    async fn handle_connection(
        mut stream: tokio::net::UnixStream,
        stats_calls: Arc<AtomicU64>,
        dir: PathBuf,
    ) {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut byte))
                .await
            {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(_)) => {
                    buf.push(byte[0]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Ok(Err(_)) => break,
            }
        }
        let request_line = String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();

        // Drain the request body (the exec endpoints POST JSON): leaving
        // unread bytes in the socket would desynchronize nothing here —
        // one request per connection — but the create exec's body is what
        // tells the two fake execs apart, so it has to be read anyway.
        let content_length: usize = String::from_utf8_lossy(&buf)
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; content_length];
        if content_length > 0
            && !matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    stream.read_exact(&mut body),
                )
                .await,
                Ok(Ok(_))
            )
        {
            return;
        }

        // Log before responding: a test that observes the response can
        // always see the request that caused it.
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("engine.log"))
        {
            let _ = writeln!(f, "{request_line}");
        }

        // The exec start hijacks the connection: 101 + a byte stream, no
        // canned response, no close until the stream is done.
        if request_line.contains("/exec/") && request_line.contains("/start") {
            serve_exec_stream(stream, &request_line, dir).await;
            return;
        }

        let (status, body) = if request_line.contains("/containers/json") {
            if dir.join("list-fail").exists() {
                (
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"message":"fake list failure"}"#.to_string(),
                )
            } else if dir.join("stopped").exists() {
                ("HTTP/1.1 200 OK", stopped_list_body())
            } else if dir.join("starting").exists() {
                ("HTTP/1.1 200 OK", starting_list_body())
            } else {
                ("HTTP/1.1 200 OK", running_list_body())
            }
        } else if request_line.contains("/stats") {
            if dir.join("stats-fail").exists() {
                (
                    "HTTP/1.1 409 Conflict",
                    r#"{"message":"container is not running"}"#.to_string(),
                )
            } else {
                let n = stats_calls.fetch_add(1, Ordering::SeqCst) + 1;
                ("HTTP/1.1 200 OK", stats_body(n))
            }
        } else if request_line.contains("/exec/") && request_line.contains("/json") {
            // Inspect: the exec has already ended by the time anything
            // inspects it (the fake streams finish instantly), exit 0.
            (
                "HTTP/1.1 200 OK",
                r#"{"ExitCode":0,"Running":false}"#.to_string(),
            )
        } else if request_line.contains("/exec/") && request_line.contains("/resize") {
            ("HTTP/1.1 200 OK", String::new())
        } else if request_line.contains("/containers/") && request_line.contains("/exec") {
            // Create: the body's `Tty` flag tells the two fakes apart —
            // `exec1` is the terminal's TTY shell (raw-stream framing),
            // `probe1` the shell probe's non-TTY exec (multiplexed).
            let id = if String::from_utf8_lossy(&body).contains("\"Tty\":true") {
                "exec1"
            } else {
                "probe1"
            };
            ("HTTP/1.1 201 Created", format!(r#"{{"Id":"{id}"}}"#))
        } else {
            (
                "HTTP/1.1 404 Not Found",
                r#"{"message":"not found"}"#.to_string(),
            )
        };

        let response = format!(
            "{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    /// Serves a hijacked exec-start connection, like the real daemon does:
    /// a 101 with the negotiated framing, then the byte stream, then EOF.
    ///
    /// `exec1` (created with `Tty:true`) is the terminal's shell: raw
    /// stream, a banner, then an echo of everything the client sends until
    /// it hangs up. The `term-close` marker makes it exit right after the
    /// banner instead, so the bridge's exit-code path can be observed.
    /// `probe1` (everything else) is the shell probe: multiplexed stdout
    /// frames — `[stream=1, 0, 0, 0, size BE]` + payload — listing the two
    /// shells the probe "finds", then EOF.
    async fn serve_exec_stream(
        mut stream: tokio::net::UnixStream,
        request_line: &str,
        dir: PathBuf,
    ) {
        let tty = request_line.contains("/exec/exec1/");
        let head = if tty {
            "HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: tcp\r\ncontent-type: application/vnd.docker.raw-stream\r\napi-version: 1.52\r\n\r\n"
        } else {
            "HTTP/1.1 101 Switching Protocols\r\nconnection: Upgrade\r\nupgrade: tcp\r\ncontent-type: application/vnd.docker.multiplexed-stream\r\napi-version: 1.52\r\n\r\n"
        };
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        if !tty {
            for line in ["/bin/sh\n", "/bin/bash\n"] {
                let mut frame = vec![1u8, 0, 0, 0];
                frame.extend_from_slice(&(line.len() as u32).to_be_bytes());
                frame.extend_from_slice(line.as_bytes());
                if stream.write_all(&frame).await.is_err() {
                    return;
                }
            }
            let _ = stream.shutdown().await;
            return;
        }
        if stream.write_all(b"fake-shell: ready\r\n").await.is_err() {
            return;
        }
        if dir.join("term-close").exists() {
            // The shell exits immediately: EOF right after the banner, so
            // the bridge reports the exit code and closes the WebSocket.
            let _ = stream.shutdown().await;
            return;
        }
        // Echo loop: everything the client sends comes straight back.
        // Bounded so a stuck assertion can never hang the suite.
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut buf))
                .await
            {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(n)) => {
                    if stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Ok(Err(_)) => break,
            }
        }
        let _ = stream.shutdown().await;
    }

    /// The default fixture: one running container (`ctrweb`, service
    /// `web`) and one exited one (`ctrdb`, service `db`), both in the
    /// `faketest` project.
    fn running_list_body() -> String {
        json!([
            {
                "Id": "ctrweb",
                "Names": ["/ctrweb"],
                "Image": "web:latest",
                "State": "running",
                "Status": "Up 2 seconds",
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "web",
                },
            },
            {
                "Id": "ctrdb",
                "Names": ["/ctrdb"],
                "Image": "db:latest",
                "State": "exited",
                "Status": "Exited (0) a minute ago",
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "db",
                },
            },
        ])
        .to_string()
    }

    /// The `stopped` fixture: both containers exited.
    fn stopped_list_body() -> String {
        json!([
            {
                "Id": "ctrweb",
                "Names": ["/ctrweb"],
                "Image": "web:latest",
                "State": "exited",
                "Status": "Exited (0) a second ago",
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "web",
                },
            },
            {
                "Id": "ctrdb",
                "Names": ["/ctrdb"],
                "Image": "db:latest",
                "State": "exited",
                "Status": "Exited (0) a minute ago",
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "db",
                },
            },
        ])
        .to_string()
    }

    /// The `starting` fixture: both containers up, health checks not yet
    /// passing — the intermediate state between stopped and running.
    fn starting_list_body() -> String {
        json!([
            {
                "Id": "ctrweb",
                "Names": ["/ctrweb"],
                "Image": "web:latest",
                "State": "running",
                "Status": "Up 2 seconds (starting)",
                "Health": {"Status": "starting"},
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "web",
                },
            },
            {
                "Id": "ctrdb",
                "Names": ["/ctrdb"],
                "Image": "db:latest",
                "State": "running",
                "Status": "Up 2 seconds (starting)",
                "Health": {"Status": "starting"},
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "db",
                },
            },
        ])
        .to_string()
    }

    /// A one-shot stats fixture for the running container. The nth call
    /// reports `cpu 1e6*n` user + `1e8*n` system nanoseconds and 4 online
    /// CPUs, so the delta between two consecutive samples is exactly
    /// `1e6/1e8 × 4 × 100 = 4.0%`; memory is a constant 10 MiB against a
    /// 2 GiB limit (0.49%).
    fn stats_body(n: u64) -> String {
        json!({
            "cpu_stats": {
                "cpu_usage": {
                    "total_usage": 1_000_000 * n,
                    "percpu_usage": [],
                },
                "system_cpu_usage": 100_000_000 * n,
                "online_cpus": 4,
            },
            "precpu_stats": {
                "cpu_usage": {
                    "total_usage": 0,
                    "percpu_usage": [],
                },
                "system_cpu_usage": 0,
            },
            "memory_stats": {
                "usage": 10_485_760u64,
                "limit": 2_147_483_648u64,
                "stats": {},
            },
            "name": "/ctrweb",
        })
        .to_string()
    }

    /// Router + state wired to a fake compose binary and a fake Docker
    /// Engine API, plus the temp tree: `stacks/faketest/compose.yml`,
    /// `bin/fake-compose`, `invocations.log`, `docker.sock`, `engine.log`.
    /// The fakes live outside `stacks/` so discovery never sees them.
    struct Harness {
        state: Arc<AppState>,
        router: Router,
        stack_dir: PathBuf,
        log_path: PathBuf,
        /// Marker file the fake's `ps -q --all` probe checks to decide
        /// whether the stack has containers.
        qfile: PathBuf,
        /// Marker file that makes the fake's stack actions exit 1.
        failfile: PathBuf,
        /// Marker file that holds the fake's `logs` stream open.
        holdfile: PathBuf,
        /// Marker file that makes the fake's stack actions emit progress
        /// lines with pauses between them (live-progress tests).
        slowfile: PathBuf,
        docker: FakeDocker,
        _tmp: TempDir,
    }

    impl Harness {
        fn new() -> Self {
            let tmp = TempDir::new("main");
            let stacks_dir = tmp.path().join("stacks");
            let stack_dir = stacks_dir.join("faketest");
            std::fs::create_dir_all(&stack_dir).unwrap();
            let compose_content = "services:\n  web:\n  db:\n";
            std::fs::write(stack_dir.join("compose.yml"), compose_content).unwrap();

            let log_path = tmp.path().join("invocations.log");
            let qfile = tmp.path().join("has-containers");
            let failfile = tmp.path().join("fail-action");
            let holdfile = tmp.path().join("hold-logs");
            let slowfile = tmp.path().join("slow-action");
            let fake = write_fake_compose(
                tmp.path(),
                &log_path,
                &qfile,
                &failfile,
                &holdfile,
                &slowfile,
            );
            let docker = FakeDocker::start(tmp.path());

            let cmd = stacks::ComposeCmd::new(
                fake.to_str().unwrap(),
                Vec::new(),
                "Docker Compose version v9.9.9-fake",
            );
            // The engine connects lazily, so a fresh client against the
            // fake socket is all it takes.
            let docker_client =
                Docker::connect_with_host(&format!("unix://{}", docker.socket.display()))
                    .expect("fake docker connect");
            let engine = engine::Engine::from_docker(docker_client);
            let state = Arc::new(AppState::new(stacks_dir, Some(cmd), Some(Arc::new(engine))));
            Harness {
                state: Arc::clone(&state),
                router: router(Arc::clone(&state)),
                stack_dir,
                log_path,
                qfile,
                failfile,
                holdfile,
                slowfile,
                docker,
                _tmp: tmp,
            }
        }

        /// A harness without an engine, for the 503 path.
        fn without_engine() -> Self {
            let mut h = Self::new();
            // Replace the state with an engine-less twin; the router is
            // rebuilt against it.
            let tmp = &h._tmp;
            let stacks_dir = tmp.path().join("stacks");
            let fake = write_fake_compose(
                tmp.path(),
                &h.log_path,
                &h.qfile,
                &h.failfile,
                &h.holdfile,
                &h.slowfile,
            );
            let cmd = stacks::ComposeCmd::new(
                fake.to_str().unwrap(),
                Vec::new(),
                "Docker Compose version v9.9.9-fake",
            );
            let state = Arc::new(AppState::new(stacks_dir, Some(cmd), None));
            h.state = Arc::clone(&state);
            h.router = router(Arc::clone(&state));
            h
        }

        /// One background-collector pass (the same tick the ticker runs:
        /// one Engine API list feeding both the status and the usage
        /// caches). Tests drive the collector directly instead of waiting
        /// on the background ticker.
        async fn collect(&self) {
            collect_tick(&self.state).await;
        }

        /// One request through a clone of the router; returns the response
        /// parts plus the fully buffered body.
        async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
            let res = self.router.clone().oneshot(req).await.expect("router call");
            let status = res.status();
            let headers = res.headers().clone();
            let body = res.into_body().collect().await.expect("body").to_bytes();
            (status, headers, body.to_vec())
        }

        /// Every compose invocation recorded so far, oldest first.
        fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log_path)
                .map(|s| s.lines().map(str::to_string).collect())
                .unwrap_or_default()
        }

        /// Creates the marker file that makes the fake's `ps -q --all`
        /// probe report containers, as if the stack had been started.
        fn mark_has_containers(&self) {
            std::fs::write(&self.qfile, "1").unwrap();
        }

        /// Flips the engine fixture to all-exited, as if the stack had been
        /// stopped: no running containers, so no usage samples.
        fn mark_stopped(&self) {
            self.docker.mark("stopped");
        }

        /// Creates the marker file that makes the fake's stack actions
        /// exit 1 with a diagnostic, as a broken compose file would.
        fn mark_action_fails(&self) {
            std::fs::write(&self.failfile, "1").unwrap();
        }

        /// Creates the marker file that makes the fake's stack actions emit
        /// progress lines with pauses between them — a stand-in for a slow
        /// pull or build, so the live-progress endpoint can be observed
        /// mid-action.
        fn mark_slow(&self) {
            std::fs::write(&self.slowfile, "1").unwrap();
        }

        /// Holds the fake's `logs` stream open until [`Harness::release_logs`]
        /// removes the marker — the live-push test fails an action while the
        /// stream is still being read. The fake's wait is bounded, so a stuck
        /// assertion can never hang the suite.
        fn hold_logs(&self) {
            std::fs::write(&self.holdfile, "1").unwrap();
        }

        fn release_logs(&self) {
            let _ = std::fs::remove_file(&self.holdfile);
        }
    }

    /// Polls `GET /api/jobs/{id}` until the job reaches a terminal state.
    /// The fake compose is instant, so the iteration bound only guards
    /// against a regression that never completes. Returns the final job
    /// JSON and its status; callers assert on the status.
    async fn wait_for_job(h: &Harness, id: u64) -> (String, Value) {
        let mut final_job = Value::Null;
        let mut status_value = String::new();
        for _ in 0..200 {
            let uri = format!("/api/jobs/{id}");
            let (status, _, body) = h.send(request(Method::GET, &uri, "", &[])).await;
            assert_eq!(status, StatusCode::OK);
            final_job = serde_json::from_slice(&body).unwrap();
            status_value = final_job["status"].as_str().unwrap().to_string();
            if status_value == "ok" || status_value == "failed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        (status_value, final_job)
    }

    /// POSTs a stack action and waits for its job to finish OK; returns the
    /// finished job JSON.
    async fn run_action_ok(h: &Harness, action: &str) -> Value {
        let (status, _, body) = h
            .send(request(
                Method::POST,
                &format!("/api/stacks/faketest/{action}"),
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        final_job
    }

    fn request(
        method: Method,
        uri: &str,
        body: &str,
        extra_headers: &[(&str, &str)],
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    const CSRF: &[(&str, &str)] = &[("x-dockrs", "1")];

    /// A PUT with a JSON body, carrying the `Content-Type` the bundled
    /// client sends (the `Json` extractor rejects bodies without it).
    fn put_json(uri: &str, body: &str, extra: &[(&str, &str)]) -> Request<Body> {
        let mut headers = vec![("content-type", "application/json")];
        headers.extend_from_slice(extra);
        request(Method::PUT, uri, body, &headers)
    }

    /// The POST twin of [`put_json`].
    fn post_json(uri: &str, body: &str, extra: &[(&str, &str)]) -> Request<Body> {
        let mut headers = vec![("content-type", "application/json")];
        headers.extend_from_slice(extra);
        request(Method::POST, uri, body, &headers)
    }

    #[tokio::test]
    async fn health_reports_the_compose_version() {
        let h = Harness::new();
        let (status, _, body) = h.send(request(Method::GET, "/api/health", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["compose"], "Docker Compose version v9.9.9-fake");
    }

    #[tokio::test]
    async fn static_assets_serve_etags_and_honour_conditional_gets() {
        let h = Harness::new();
        let (status, headers, body) = h.send(request(Method::GET, "/", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
        let etag = headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("etag header")
            .to_string();
        assert!(etag.starts_with("\"dockrs-"), "unexpected etag: {etag}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        // A matching ETag (or `*`) turns the reload into a bodiless 304.
        for inm in [etag.clone(), "*".to_string()] {
            let (status, _, body) = h
                .send(request(
                    Method::GET,
                    "/",
                    "",
                    &[("if-none-match", inm.as_str())],
                ))
                .await;
            assert_eq!(status, StatusCode::NOT_MODIFIED);
            assert!(body.is_empty());
        }

        // A stale ETag still gets the full asset.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/app.js",
                "",
                &[("if-none-match", "\"dockrs-stale\"")],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
    }

    #[tokio::test]
    async fn vendored_xterm_assets_serve_with_their_types() {
        // The terminal client lazy-loads these three; a missing route or a
        // wrong content type would break the dialog silently, so pin them
        // down here (the marker strings only exist in the vendored files).
        let h = Harness::new();
        for (path, mime, marker) in [
            (
                "/vendor/xterm/xterm.css",
                "text/css",
                "The xterm.js authors",
            ),
            ("/vendor/xterm/xterm.js", "text/javascript", "Terminal"),
            (
                "/vendor/addon-fit/addon-fit.js",
                "text/javascript",
                "FitAddon",
            ),
        ] {
            let (status, headers, body) = h.send(request(Method::GET, path, "", &[])).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|ct| ct.starts_with(mime)),
                "{path}: wrong content type"
            );
            assert!(
                String::from_utf8_lossy(&body).contains(marker),
                "{path}: unexpected content"
            );
        }
    }

    #[tokio::test]
    async fn mutations_require_the_csrf_header() {
        let h = Harness::new();
        // Without the custom header: rejected before a job is even created.
        let (status, _, body) = h
            .send(request(Method::POST, "/api/stacks/faketest/start", "", &[]))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);

        let (status, _, _) = h
            .send(put_json("/api/stacks/faketest/file", "{}", &[]))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // With it: accepted as a job.
        let (status, _, _) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        // Reads are never challenged.
        let (status, _, _) = h.send(request(Method::GET, "/api/health", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn stack_action_runs_as_a_polled_job() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(job["stack"], "faketest");
        assert_eq!(job["action"], "start");
        assert_eq!(job["status"], "queued");
        // Stack-level jobs carry an explicit null service (always
        // serialized, like `finished_ms`).
        assert!(
            job["service"].is_null(),
            "job should carry a null service: {job}"
        );
        let id = job["id"].as_u64().unwrap();

        // Poll until the background task finishes.
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        assert!(final_job["finished_ms"].as_u64().is_some());
        assert_eq!(final_job["output"], "ok");

        // The job ran the exact compose command for `start`.
        let invocations = h.invocations();
        assert!(
            invocations
                .iter()
                .any(|i| i.contains("--project-name faketest")
                    && i.contains("up -d --remove-orphans")),
            "expected an `up -d --remove-orphans` invocation, got {invocations:?}"
        );

        // The job resampled the stack's status before finishing — via the
        // Engine API, not compose — so the client's post-job refresh sees
        // the new state, and the next list poll is served from that fresh
        // cache without new engine calls.
        assert!(
            h.docker
                .log()
                .iter()
                .any(|l| l.contains("/containers/json")),
            "expected a post-action status resample, got {:?}",
            h.docker.log()
        );
        let before = h.docker.list_count();
        let (status, _, _) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            before,
            h.docker.list_count(),
            "the list poll must not re-sample after the resample"
        );

        // Unknown jobs and actions are rejected.
        let (status, _, _) = h
            .send(request(Method::GET, "/api/jobs/999999", "", &[]))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/bogus",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v["output"].as_str().unwrap().contains("unknown action"));
    }

    /// While an action runs, `GET /api/stacks/{name}/jobs` lists it with
    /// its compose output lines arriving in emission order (the fake's
    /// slow path pauses between lines, like a real pull). Once it
    /// finishes the endpoint no longer lists it, and the job's own
    /// endpoint never carries a `progress` key.
    #[tokio::test]
    async fn stack_jobs_endpoint_shows_live_action_progress() {
        let h = Harness::new();
        h.mark_slow();

        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();

        // Poll the endpoint while the action runs. The fake emits three
        // progress lines (brief pauses between them, like a real pull),
        // then pauses before its closing line — so the full mid-run ring
        // is observable before the job finishes and drops it. The ring
        // only grows while the job runs, so each snapshot extends the
        // previous one — merging them reconstructs every line seen, in
        // order.
        let mut merged: Vec<String> = Vec::new();
        let mut saw_running = false;
        for _ in 0..400 {
            let (status, _, body) = h
                .send(request(Method::GET, "/api/stacks/faketest/jobs", "", &[]))
                .await;
            assert_eq!(status, StatusCode::OK);
            let jobs: Vec<Value> = serde_json::from_slice(&body).unwrap();
            match jobs.iter().find(|j| j["id"].as_u64() == Some(id)) {
                Some(mine) => {
                    saw_running |= mine["status"].as_str() == Some("running");
                    for line in mine["progress"].as_array().unwrap() {
                        let line = line.as_str().unwrap().to_string();
                        if !merged.contains(&line) {
                            merged.push(line);
                        }
                    }
                    // All three mid-run lines seen; the fake now pauses,
                    // so this is the whole ring. Stop here — the closing
                    // line lands as the job finishes, and the ring is gone
                    // by then by design (a finished job's full output is
                    // in its `output` field, checked below).
                    if merged.len() >= 3 {
                        break;
                    }
                }
                // The job finished before all three lines were seen — a
                // regression (the fake pauses precisely to prevent it).
                // Break so the assertion below reports what was seen.
                None => break,
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_running, "never observed the job running");

        // The lines arrived in emission order.
        assert_eq!(
            merged,
            vec![
                "Pulling fake layer 1",
                "Pulling fake layer 2",
                "Extracting fake layer",
            ]
        );

        // The job finishes ok, and its own endpoint stays free of the ring.
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        assert!(
            final_job.get("progress").is_none(),
            "the job endpoint must not carry a progress ring: {final_job}"
        );

        // With the job finished, the stack has no active jobs left.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/jobs", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let jobs: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert!(jobs.is_empty(), "expected no active jobs, got {jobs:?}");

        // Unknown stacks are 404.
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/nosuchstack/jobs",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// `docker compose restart` exits 0 doing nothing when the project has
    /// no containers at all, so restart must probe first and `up -d` a
    /// stack that has never been started.
    #[tokio::test]
    async fn restart_starts_a_stack_that_has_never_been_up() {
        let h = Harness::new();
        // No marker file: the fake's `ps -q --all` probe prints nothing.
        let job = run_action_ok(&h, "restart").await;
        let output = job["output"].as_str().unwrap();
        assert!(
            output.contains("nothing to restart"),
            "unexpected output: {output}"
        );
        assert!(output.contains("up -d"), "unexpected output: {output}");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("ps -q --all")),
            "expected a container probe, got {invocations:?}"
        );
        assert!(
            invocations
                .iter()
                .any(|i| i.contains("up -d --remove-orphans")),
            "expected a fallback `up -d`, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains(" restart")),
            "restart must not run for a stack with no containers: {invocations:?}"
        );
    }

    /// A stack that has containers takes the plain `restart` path.
    #[tokio::test]
    async fn restart_restarts_a_stack_with_containers() {
        let h = Harness::new();
        h.mark_has_containers();
        let job = run_action_ok(&h, "restart").await;
        assert_eq!(job["output"].as_str().unwrap(), "ok");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.contains(" restart")),
            "expected a `restart` invocation, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains("up -d")),
            "a stack with containers must not be brought up again: {invocations:?}"
        );
    }

    /// The Build action runs `docker compose build` as an ordinary job:
    /// its output lands in the job, and no other compose verb runs.
    #[tokio::test]
    async fn build_action_runs_compose_build() {
        let h = Harness::new();
        let job = run_action_ok(&h, "build").await;
        assert_eq!(job["action"], "build");
        assert_eq!(job["output"].as_str().unwrap(), "ok");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("build")),
            "expected a `build` invocation, got {invocations:?}"
        );
        assert!(
            !invocations
                .iter()
                .any(|i| i.contains("up -d") || i.contains("pull")),
            "build must not pull or bring the stack up: {invocations:?}"
        );
        // The post-job status resample reads the definitions (the cache
        // was cold: no status poll ran before the action).
        assert!(
            invocations
                .iter()
                .any(|i| i.ends_with("config --format json")),
            "the post-job resample needs the definitions: {invocations:?}"
        );
    }

    /// A per-service stop is an ordinary job scoped to one service: the
    /// job carries the service name, and the only compose verb is
    /// `stop <svc>` — no stack-wide `up` or `down` alongside it.
    #[tokio::test]
    async fn service_stop_runs_compose_stop_for_one_service() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/stop",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(job["stack"], "faketest");
        assert_eq!(job["action"], "stop");
        assert_eq!(job["service"], "web");
        assert_eq!(job["status"], "queued");
        let id = job["id"].as_u64().unwrap();

        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        assert_eq!(final_job["output"], "ok");
        assert_eq!(final_job["service"], "web");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("stop web")),
            "expected a `stop web` invocation, got {invocations:?}"
        );
        assert!(
            !invocations
                .iter()
                .any(|i| i.contains("down") || i.contains("up -d")),
            "a service stop must not touch the rest of the stack: {invocations:?}"
        );
    }

    /// A per-service start brings up exactly that service, with
    /// `--no-deps` so a stopped dependency is not started alongside it.
    #[tokio::test]
    async fn service_start_uses_no_deps_up() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/db/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");

        let invocations = h.invocations();
        assert!(
            invocations
                .iter()
                .any(|i| i.ends_with("up -d --no-deps db")),
            "expected an `up -d --no-deps db` invocation, got {invocations:?}"
        );
        assert!(
            !invocations
                .iter()
                .any(|i| i.contains("--remove-orphans") || i.ends_with("web")),
            "a service start must not bring up other services: {invocations:?}"
        );
    }

    /// Per-service restart on a service with containers probes first
    /// (`ps -q --all <svc>`) and takes the plain `restart <svc>` path —
    /// no `up` fallback.
    #[tokio::test]
    async fn service_restart_restarts_a_service_with_containers() {
        let h = Harness::new();
        h.mark_has_containers();
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/restart",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        assert_eq!(final_job["output"].as_str().unwrap(), "ok");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("ps -q --all web")),
            "expected a service container probe, got {invocations:?}"
        );
        assert!(
            invocations.iter().any(|i| i.ends_with("restart web")),
            "expected a `restart web` invocation, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains("up -d")),
            "a service with containers must not be brought up again: {invocations:?}"
        );
    }

    /// `restart <svc>` exits 0 doing nothing when the service has no
    /// containers, so restart probes first and `up -d --no-deps` a service
    /// that has never been started — the per-service twin of the
    /// stack-level probe-and-fallback.
    #[tokio::test]
    async fn service_restart_brings_up_a_service_that_has_never_been_up() {
        let h = Harness::new();
        // No marker file: the fake's `ps -q --all web` probe prints nothing.
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/restart",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
        let output = final_job["output"].as_str().unwrap();
        assert!(
            output.contains("nothing to restart"),
            "unexpected output: {output}"
        );
        assert!(output.contains("up -d"), "unexpected output: {output}");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("ps -q --all web")),
            "expected a service container probe, got {invocations:?}"
        );
        assert!(
            invocations
                .iter()
                .any(|i| i.ends_with("up -d --no-deps web")),
            "expected a fallback `up -d --no-deps web`, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains(" restart")),
            "restart must not run for a service with no containers: {invocations:?}"
        );
    }

    /// Per-service actions validate their inputs before spawning a job:
    /// an unknown action or an unsafe service name is a 400, an unknown
    /// stack a 404 — and a service the current definitions don't list is
    /// a 404 too (the cache is warm after a list poll).
    #[tokio::test]
    async fn service_action_rejects_bad_input() {
        let h = Harness::new();
        // Warm the definitions cache so the service check has something
        // to consult (the list endpoint samples inline on a cold cache).
        let (status, _, _) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);

        // Unknown action: 400 listing the valid ones; nothing spawned.
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/bogus",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("unknown service action")
        );

        // Invalid service name (a leading `-` would parse as a compose
        // flag): 400. Stack-only verbs are not per-service actions.
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/-x/stop",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("invalid service name")
        );
        let (status, _, _) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/down",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Unknown stack: 404.
        let (status, _, _) = h
            .send(request(
                Method::POST,
                "/api/stacks/nosuchstack/services/web/stop",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A service the definitions don't list: 404, and no compose verb
        // ran for it.
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/nosuch/stop",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("does not define service")
        );
        assert!(
            !h.invocations().iter().any(|i| i.contains("nosuch")),
            "no compose verb should name the unknown service"
        );

        // A defined service passes the same check (the job runs).
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/services/web/stop",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "ok", "job never finished: {final_job}");
    }

    #[tokio::test]
    async fn stacks_are_discovered_with_parsed_status() {
        let h = Harness::new();
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let s = &arr[0];
        assert_eq!(s["name"], "faketest");
        // The fake reports web running and db exited → partial.
        assert_eq!(s["state"], "partial");
        assert_eq!(s["running"], 1);
        assert_eq!(s["containers"], 2);
        let services = s["services"].as_array().unwrap();
        let names: Vec<&str> = services
            .iter()
            .map(|x| x["name"].as_str().unwrap())
            .collect();
        // Definitions come from `config --format json`, whose services map
        // is sorted: db before web.
        assert_eq!(names, ["db", "web"]);
        // The fake's JSON gives db a `build` section and web none, so the
        // stack is buildable and only db's row is marked.
        assert_eq!(s["buildable"], true);
        assert_eq!(services[0]["defined"], true);
        assert_eq!(services[0]["builds"], true);
        assert_eq!(services[0]["image"], json!("db:latest"));
        assert_eq!(services[0]["running"], 0);
        assert_eq!(services[0]["states"], json!(["exited"]));
        assert_eq!(services[1]["defined"], true);
        assert_eq!(services[1]["builds"], false);
        assert_eq!(services[1]["image"], json!("web:latest"));
        assert_eq!(services[1]["running"], 1);
        assert_eq!(services[1]["states"], json!(["running"]));

        // Usage row: empty until the collector has a sample. The status
        // poll itself queries the engine once (the list) and spawns compose
        // once (the service definitions) — nothing else.
        assert_eq!(s["stats"].as_array().unwrap().len(), 0);
        let invocations = h.invocations();
        assert_eq!(
            invocations
                .iter()
                .filter(|i| i.ends_with("config --format json"))
                .count(),
            1,
            "config should run once for the first status sample: {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains(" ps")),
            "the status poll must not run compose ps: {invocations:?}"
        );
        assert_eq!(
            h.docker.list_count(),
            1,
            "one engine list per status sample: {:?}",
            h.docker.log()
        );
        assert_eq!(
            h.docker.stats_count(),
            0,
            "the status poll must not sample usage: {:?}",
            h.docker.log()
        );

        // One collector pass, then poll again: the usage row comes from
        // the cache, `config` stays cached, and the engine was queried
        // only by the collector.
        h.collect().await;
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stats = v[0]["stats"].as_array().unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0]["name"], "ctrweb");
        // First sample: no CPU baseline to diff against yet.
        assert_eq!(stats[0]["cpu_pct"], 0.0);
        assert_eq!(stats[0]["mem_used"], 10_485_760i64);
        assert_eq!(stats[0]["mem_limit"], 2_147_483_648i64);
        assert!((stats[0]["mem_pct"].as_f64().unwrap() - 0.49).abs() < 1e-9);

        let invocations = h.invocations();
        assert_eq!(
            invocations
                .iter()
                .filter(|i| i.ends_with("config --format json"))
                .count(),
            1,
            "config should run once, then be cached: {invocations:?}"
        );
        assert_eq!(
            h.docker.list_count(),
            2,
            "one list per status sample plus the collector pass: {:?}",
            h.docker.log()
        );
        assert_eq!(
            h.docker.stats_count(),
            1,
            "stats only inside the collector, for the one running container: {:?}",
            h.docker.log()
        );
    }

    /// A freshly launched stack whose health checks haven't passed reports
    /// the intermediate `starting` state — up but not running, and far
    /// from stopped — with the up-but-unhealthy containers counted in `up`
    /// so stop/terminal stay available.
    #[tokio::test]
    async fn stacks_report_starting_while_health_checks_settle() {
        let h = Harness::new();
        h.docker.mark("starting");
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let s = &v.as_array().unwrap()[0];
        assert_eq!(s["name"], "faketest");
        assert_eq!(s["state"], "starting");
        assert_eq!(s["running"], 0);
        assert_eq!(s["up"], 2);
        assert_eq!(s["containers"], 2);
        let services = s["services"].as_array().unwrap();
        for sv in services {
            assert_eq!(sv["up"], 1);
            assert_eq!(sv["running"], 0);
            assert_eq!(sv["states"], json!(["starting"]));
        }
    }

    /// The list endpoint serves repeated polls from the status cache — no
    /// engine call, no compose process per poll — and re-samples inline
    /// when a stack's compose files change (the cached service list may be
    /// stale).
    #[tokio::test]
    async fn status_polls_hit_the_cache_until_compose_files_change() {
        let h = Harness::new();
        let poll = || async { h.send(request(Method::GET, "/api/stacks", "", &[])).await };

        // First poll: nothing cached, so the status is sampled inline —
        // one engine list plus one compose config.
        let (status, _, body) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&body)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(h.docker.list_count(), 1);

        // Second poll: cache hit — no new engine call, no compose spawn.
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            h.docker.list_count(),
            1,
            "a warm poll must not re-sample: {:?}",
            h.docker.log()
        );

        // Editing the compose file invalidates the entry: the next poll
        // re-samples (config + engine list). The fake's `config` output is
        // fixed, so the service list is unchanged — the re-sample is what's
        // asserted.
        std::fs::write(
            h.stack_dir.join("compose.yml"),
            "services:\n  web:\n  db:\n",
        )
        .unwrap();
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            h.docker.list_count(),
            2,
            "a changed compose file must re-sample: {:?}",
            h.docker.log()
        );
        assert_eq!(
            h.invocations()
                .iter()
                .filter(|i| i.ends_with("config --format json"))
                .count(),
            2,
            "the changed compose file must re-run config: {:?}",
            h.invocations()
        );

        // And the fresh sample is cached again.
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.docker.list_count(), 2);
    }

    #[tokio::test]
    async fn stats_endpoint_returns_container_usage() {
        let h = Harness::new();
        // Before the collector's first pass there is no data yet — empty,
        // not an error.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["containers"].as_array().unwrap().len(), 0);
        assert_eq!(v["history"].as_array().unwrap().len(), 0);

        // One collector pass: the endpoint serves the latest rows plus the
        // sample history that seeds the client's charts. The first sample
        // has no CPU baseline yet (0.0%); memory is served as the daemon
        // reported it.
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        let containers = v["containers"].as_array().unwrap();
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0]["name"], "ctrweb");
        assert_eq!(containers[0]["cpu_pct"], 0.0);
        assert_eq!(containers[0]["mem_used"], 10_485_760i64);
        assert_eq!(containers[0]["mem_limit"], 2_147_483_648i64);
        assert!((containers[0]["mem_pct"].as_f64().unwrap() - 0.49).abs() < 1e-9);
        let history = v["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0]["t"].as_u64().unwrap() > 0);
        assert_eq!(history[0]["rows"][0]["name"], "ctrweb");

        // Samples accumulate across passes — a client connecting later
        // sees the whole window, not just the newest sample. The second
        // sample carries a real CPU delta: the fixture's counters advance
        // by 1e6 ns user / 1e8 ns system per call on 4 online CPUs, so
        // the delta is exactly 4.0%.
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["history"].as_array().unwrap().len(), 2);
        assert!((v["containers"][0]["cpu_pct"].as_f64().unwrap() - 4.0).abs() < 1e-9);

        // A stats call that fails (the container stopped between the list
        // and the stats fetch) is silently dropped: the sample lands
        // empty, the previous error clears, and the earlier samples stay
        // in the window.
        h.docker.mark("stats-fail");
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["containers"].as_array().unwrap().len(), 0);
        assert_eq!(v["history"].as_array().unwrap().len(), 3);

        // A failing list records the error against the stack but keeps the
        // previous samples (they age out of the window on their own); with
        // history to show, the endpoint keeps serving it.
        h.docker.unmark("stats-fail");
        h.docker.mark("list-fail");
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["history"].as_array().unwrap().len(), 3);

        // An engine that fails from the start never has history: the
        // endpoint reports the failure instead of crashing or hanging.
        let h2 = Harness::new();
        h2.docker.mark("list-fail");
        h2.collect().await;
        let (status, _, body) = h2
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("docker engine list failed"),
            "{v}"
        );
    }

    /// The `?since=` cursor: incremental polls get only the samples after
    /// it, a cursor behind the retention window forces a client resync,
    /// and a caught-up client never turns a recorded error into a 500.
    #[tokio::test]
    async fn stats_endpoint_since_cursor_serves_incremental_samples() {
        let h = Harness::new();
        // Seed the cache with samples at known timestamps — collector
        // ticks land within the same millisecond, which a `t > since`
        // filter cannot distinguish.
        let now = now_ms();
        let row = || engine::ContainerStats {
            name: "ctrweb".to_string(),
            cpu_pct: 0.0,
            mem_used: Some(10),
            mem_limit: Some(20),
            mem_pct: 50.0,
        };
        {
            let mut cache = h.state.stats_cache.lock().unwrap();
            let entry = cache.entry("faketest".to_string()).or_default();
            for t in [now - 90_000, now - 60_000, now - 30_000] {
                entry.history.push_back(UsageSample {
                    t,
                    rows: vec![row()],
                });
            }
        }

        // No cursor: the full window, and no resync field — the shape
        // every existing client and test expects.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["history"].as_array().unwrap().len(), 3);
        assert!(v.get("resync").is_none());
        assert_eq!(v["containers"].as_array().unwrap().len(), 1);

        // A cursor inside the window: only the samples after it, no
        // resync — and the latest rows ride along whatever the cursor.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                &format!("/api/stacks/faketest/stats?since={}", now - 60_000),
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let history = v["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["t"].as_u64().unwrap(), now - 30_000);
        assert_eq!(v["resync"], false);
        assert_eq!(v["containers"].as_array().unwrap().len(), 1);

        // A cursor behind the retention window: the whole window comes
        // back, flagged so the client replaces (not appends to) its
        // buffer.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/stats?since=1",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["resync"], true);
        assert_eq!(v["history"].as_array().unwrap().len(), 3);

        // A caught-up client (cursor in the future) with a recorded error:
        // the window isn't empty, so the error stays hidden and the delta
        // is empty — not a 500.
        h.state
            .stats_cache
            .lock()
            .unwrap()
            .get_mut("faketest")
            .unwrap()
            .error = Some("boom".into());
        let (status, _, body) = h
            .send(request(
                Method::GET,
                &format!("/api/stacks/faketest/stats?since={}", now + 60_000),
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["history"].as_array().unwrap().len(), 0);
        assert_eq!(v["resync"], false);
        assert_eq!(v["containers"].as_array().unwrap().len(), 1);

        // Empty window + recorded error: the error surfaces even with a
        // cursor — there is nothing to append to.
        h.state
            .stats_cache
            .lock()
            .unwrap()
            .get_mut("faketest")
            .unwrap()
            .history
            .clear();
        let (status, _, _body) = h
            .send(request(
                Method::GET,
                &format!("/api/stacks/faketest/stats?since={}", now + 60_000),
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// The logs endpoint rejects a `?service=` value that compose would
    /// misread — a flag (`-`-prefixed), the empty string, or anything
    /// outside the service-name charset — with a 400 before anything
    /// spawns; a valid name passes through to compose.
    #[tokio::test]
    async fn logs_endpoint_rejects_invalid_service_names() {
        let h = Harness::new();
        // Percent-encoded where the charset rules demand it (a raw space
        // would break the request line itself).
        for bad in [
            "--help", // compose would read it as one of its own flags
            "-f",
            "",            // empty: compose errors on an empty name
            "web%20db",    // space
            "web%2Frm",    // path separator
            "w%E2%82%ACb", // non-ASCII
        ] {
            let (status, _, _) = h
                .send(request(
                    Method::GET,
                    &format!("/api/stacks/faketest/logs?service={bad}"),
                    "",
                    &[],
                ))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "service `{bad}`");
        }
        assert!(
            h.invocations().is_empty(),
            "compose must never be invoked for an invalid service: {:?}",
            h.invocations()
        );

        // A valid name reaches compose: the stream carries the fake's log
        // line and ends with its done event — the request completes.
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/logs?service=web",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let invocations = h.invocations();
        assert_eq!(invocations.len(), 1, "{invocations:?}");
        assert!(invocations[0].contains("logs"), "{invocations:?}");
        assert!(invocations[0].contains("web"), "{invocations:?}");
    }

    /// The SSE stream forwards compose's stderr as named `event: stderr`
    /// frames instead of discarding it — warnings and fatal errors must be
    /// visible, not just the container's own stdout.
    #[tokio::test]
    async fn logs_endpoint_forwards_stderr_as_named_events() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/logs", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let s = String::from_utf8(body).unwrap();
        assert!(s.contains("data: fake log line\n\n"), "{s}");
        assert!(
            s.contains("event: stderr\ndata: fake stderr note\n\n"),
            "{s}"
        );
        // The stderr event precedes the done event, so a client sees it
        // before the stream closes.
        let stderr_at = s.find("event: stderr").unwrap();
        let done_at = s.find("event: done").unwrap();
        assert!(stderr_at < done_at, "{s}");
    }

    /// The log stream replays the stack's recent failed jobs as
    /// `event: action` frames when it opens — before any container output,
    /// carrying the job's own JSON (what compose printed when it failed).
    /// Successful jobs are never replayed.
    #[tokio::test]
    async fn logs_endpoint_replays_recent_failed_jobs() {
        let h = Harness::new();
        // A successful action first: it must not be replayed.
        run_action_ok(&h, "stop").await;

        // Now a failing one.
        h.mark_action_fails();
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (job_status, final_job) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "failed");
        let output = final_job["output"].as_str().unwrap().to_string();
        assert!(
            output.contains("error while applying fake changes"),
            "{output}"
        );

        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/logs", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let s = String::from_utf8(body).unwrap();
        // Exactly one replayed failure — the successful `stop` is skipped.
        assert_eq!(s.matches("event: action").count(), 1, "{s}");
        // The frame carries the failed job's JSON...
        let frame = s
            .split("event: action\ndata: ")
            .nth(1)
            .unwrap()
            .split("\n\n")
            .next()
            .unwrap();
        let v: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(v["id"], id);
        assert_eq!(v["action"], "start");
        assert_eq!(v["status"], "failed");
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("error while applying fake changes"),
            "{v}"
        );
        // ...and the replay leads: the failure frame arrives before any
        // container output, so the pane shows what broke before the tail.
        let action_at = s.find("event: action").unwrap();
        let log_at = s.find("data: fake log line").unwrap();
        assert!(action_at < log_at, "{s}");
    }

    /// A failure that happens while the log stream is open is pushed
    /// live: the stream merges the stack's failure broadcast with the
    /// container output, so an `event: action` frame arrives ahead of the
    /// stream's end — no reopening needed. (The stream opened before the
    /// failure existed, so the replay alone could not have produced it.)
    #[tokio::test]
    async fn logs_endpoint_pushes_action_failures_live() {
        let h = Harness::new();
        // The fake holds `logs` open, so the stream is still being read
        // when the action fails.
        h.hold_logs();
        h.mark_action_fails();

        // Opening the stream subscribes it to the failure broadcast (the
        // handler runs before `oneshot` returns); the body is drained
        // after the job fails.
        let res = h
            .router
            .clone()
            .oneshot(request(Method::GET, "/api/stacks/faketest/logs", "", &[]))
            .await
            .expect("router call");
        let body = res.into_body();

        // Fail an action while the stream is open.
        let (status, _, post) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/start",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&post).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (job_status, _) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "failed");

        // Let the fake's `logs` finish, then drain the stream to its end.
        h.release_logs();
        let collected = tokio::time::timeout(std::time::Duration::from_secs(15), body.collect())
            .await
            .expect("stream stalled before ending")
            .expect("body collect failed");
        let s = String::from_utf8(collected.to_bytes().to_vec()).unwrap();
        // The pushed failure arrived...
        assert_eq!(s.matches("event: action").count(), 1, "{s}");
        assert!(s.contains("error while applying fake changes"), "{s}");
        // ...before the container output and the stream's end.
        let action_at = s.find("event: action").unwrap();
        let log_at = s.find("data: fake log line").unwrap();
        let done_at = s.find("event: done").unwrap();
        assert!(action_at < log_at && log_at < done_at, "{s}");
    }

    #[tokio::test]
    async fn stacks_endpoint_overlays_usage_only_while_running() {
        let h = Harness::new();

        // One collector pass while the stack is "running": the usage rows
        // land in the cache.
        h.collect().await;

        // The status poll overlays the collector's rows on the running
        // stack — the overview cards' usage line.
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stacks = v.as_array().unwrap();
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0]["running"], 1);
        assert_eq!(
            stacks[0]["stats"].as_array().unwrap().len(),
            1,
            "a running stack gets the collector's latest rows"
        );

        // The stack stops: the action's post-job resample updates the
        // status cache to 0 running. The cached usage rows must NOT linger
        // on the stopped stack's card (the overlay is gated on running).
        h.mark_stopped();
        let _job = run_action_ok(&h, "stop").await;
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stacks = v.as_array().unwrap();
        assert_eq!(stacks[0]["running"], 0);
        assert_eq!(
            stacks[0]["stats"].as_array().unwrap().len(),
            0,
            "a stopped stack must not show stale usage"
        );
    }

    /// Without an engine connection the list endpoint cannot serve live
    /// state: 503 with an empty array — the client retries and picks the
    /// data up once Docker is reachable again. Nothing is sampled in the
    /// meantime.
    #[tokio::test]
    async fn stacks_endpoint_503_without_an_engine() {
        let h = Harness::without_engine();
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 0);
        assert_eq!(
            h.docker.list_count(),
            0,
            "an engine-less app must not query the engine: {:?}",
            h.docker.log()
        );
    }

    /// POST /api/stacks creates the directory with a valid seed file and
    /// never touches compose or the engine — creation is pure filesystem
    /// work, so it costs nothing on the polling paths.
    #[tokio::test]
    async fn create_stack_seeds_a_new_stack() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(post_json(
                "/api/stacks",
                r#"{"name":"  My.New_App "}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        // The name is trimmed, and the response carries the normalized
        // project name the client will navigate to.
        assert_eq!(v["name"], "mynew_app");

        let dir = h.state.stacks_dir.join("My.New_App");
        let seed = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
        assert!(seed.contains("services: {}"), "seed: {seed:?}");
        assert!(
            seed.contains("My.New_App"),
            "seed should name the dir: {seed:?}"
        );

        // Discovery sees it as a normal stack from here on.
        let found = stacks::discover(&h.state.stacks_dir);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"mynew_app"), "got {names:?}");
        let mine = found.iter().find(|s| s.name == "mynew_app").unwrap();
        assert_eq!(mine.files, ["compose.yaml"]);

        // Nothing was spawned: no compose, no engine calls.
        assert!(
            h.invocations().is_empty(),
            "creation must not run compose: {:?}",
            h.invocations()
        );
        assert_eq!(
            h.docker.list_count(),
            0,
            "creation must not query the engine"
        );
    }

    /// Invalid names are rejected with 400 and create nothing.
    #[tokio::test]
    async fn create_stack_rejects_bad_names() {
        let h = Harness::new();
        for bad in [
            r#"{"name":""}"#,
            r#"{"name":"   "}"#,
            r#"{"name":"../evil"}"#,
            r#"{"name":"a/b"}"#,
            r#"{"name":"my stack"}"#,
            r#"{"name":"-lead"}"#,
            r#"{"name":"_lead"}"#,
            r#"{"name":".lead"}"#,
            r#"{"name":"ünïcode"}"#,
            &format!(r#"{{"name":"{}"}}"#, "a".repeat(65)),
        ] {
            let (status, _, body) = h.send(post_json("/api/stacks", bad, CSRF)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "should reject {bad}");
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["ok"], false);
        }
        // Only the fixture stack exists; no bad name left anything behind.
        let mut entries: Vec<String> = std::fs::read_dir(&h.state.stacks_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        assert_eq!(entries, ["faketest"]);
    }

    /// Collisions are rejected with 409: the exact name (even a directory
    /// without a compose file), and any name that normalizes onto a
    /// discovered stack — loose files and case variants included.
    #[tokio::test]
    async fn create_stack_rejects_collisions() {
        let h = Harness::new();
        // A loose stack file and a directory without a compose file.
        std::fs::write(h.state.stacks_dir.join("loose.yml"), "services: {}\n").unwrap();
        std::fs::create_dir(h.state.stacks_dir.join("emptydir")).unwrap();

        for (name, why) in [
            ("faketest", "existing directory"),
            ("Faketest", "case-variant of a discovered stack"),
            ("loose", "loose file `loose.yml`"),
            ("Loose", "loose file, case-variant"),
            ("emptydir", "directory without a compose file"),
        ] {
            let (status, _, body) = h
                .send(post_json(
                    "/api/stacks",
                    &format!(r#"{{"name":"{name}"}}"#),
                    CSRF,
                ))
                .await;
            assert_eq!(status, StatusCode::CONFLICT, "{name}: {why}");
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["ok"], false);
        }
        // None of the rejected attempts created anything.
        let mut entries: Vec<String> = std::fs::read_dir(&h.state.stacks_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        assert_eq!(entries, ["emptydir", "faketest", "loose.yml"]);
    }

    /// Creation is a pure filesystem op: it works even while the status
    /// endpoints are unavailable (no engine), which is exactly the state
    /// a fresh server is in before Docker comes up.
    #[tokio::test]
    async fn create_stack_works_without_an_engine() {
        let h = Harness::without_engine();
        let (status, _, _) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let (status, _, body) = h
            .send(post_json("/api/stacks", r#"{"name":"newapp"}"#, CSRF))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["name"], "newapp");
        assert!(h.state.stacks_dir.join("newapp/compose.yaml").is_file());
    }

    /// The CSRF gate applies to the new endpoint like every mutating one.
    #[tokio::test]
    async fn create_stack_requires_the_csrf_header() {
        let h = Harness::new();
        let (status, _, _) = h
            .send(post_json("/api/stacks", r#"{"name":"sneaky"}"#, &[]))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!h.state.stacks_dir.join("sneaky").exists());
    }

    /// When the engine's list call fails, every stack reports `unknown`
    /// and nothing is cached — the next poll re-samples and recovers as
    /// soon as the engine answers again.
    #[tokio::test]
    async fn status_poll_reports_unknown_when_the_engine_list_fails() {
        let h = Harness::new();
        h.docker.mark("list-fail");
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stacks = v.as_array().unwrap();
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0]["state"], "unknown");
        assert_eq!(stacks[0]["services"].as_array().unwrap().len(), 0);

        // The failure was not cached: with the engine answering again, the
        // very next poll samples real state.
        h.docker.unmark("list-fail");
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stacks = v.as_array().unwrap();
        assert_eq!(stacks[0]["state"], "partial");
        assert_eq!(stacks[0]["running"], 1);
        assert_eq!(stacks[0]["containers"], 2);
    }

    /// The idle gate: full-rate sampling while a client is active, spaced
    /// out once no request has arrived for `IDLE_AFTER_MS` — measured from
    /// the last pass of any kind, so inline samples count too.
    #[test]
    fn the_idle_gate_spaces_status_samples() {
        let state = AppState::new(PathBuf::new(), None, None);
        let now = 1_000_000_000u64;

        // An active client: due on every tick.
        state.last_activity.store(now, Ordering::Relaxed);
        assert!(state.status_due(now));

        // Idle, but a sample just landed (inline or background): hold off
        // until the idle interval has passed.
        state
            .last_activity
            .store(now - IDLE_AFTER_MS - 1, Ordering::Relaxed);
        state.last_status_sample.store(now - 1, Ordering::Relaxed);
        assert!(!state.status_due(now));

        // Idle and the last sample aged past the idle interval: due again.
        state
            .last_status_sample
            .store(now - IDLE_STATUS_COLLECT_MS, Ordering::Relaxed);
        assert!(state.status_due(now));

        // A request wakes the gate immediately (real clock here).
        state.note_activity();
        assert!(state.is_active());
        assert!(state.status_due(now_ms()));
    }

    /// Every request except the health probe counts as client activity:
    /// the collectors sample at full rate while it is fresh and back off
    /// once it goes stale.
    #[tokio::test]
    async fn requests_stamp_activity_but_health_probes_do_not() {
        let h = Harness::new();
        // Active from the moment of construction.
        assert!(h.state.is_active());

        // A health probe does not count: a container healthcheck or uptime
        // monitor must not keep the collectors busy.
        h.state.last_activity.store(0, Ordering::Relaxed);
        assert!(!h.state.is_active());
        let (status, _, _) = h.send(request(Method::GET, "/api/health", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !h.state.is_active(),
            "a health probe must not count as activity"
        );

        // Any other request does — and the collectors pick the full rate
        // back up on their next tick.
        let (status, _, _) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(h.state.is_active());
    }

    #[tokio::test]
    async fn unknown_stacks_are_404() {
        let h = Harness::new();
        let (status, _, _) = h
            .send(request(Method::GET, "/api/stacks/nope/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/nope/file?path=compose.yml",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = h
            .send(request(Method::GET, "/api/stacks/nope/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = h
            .send(request(Method::POST, "/api/stacks/nope/start", "", CSRF))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn file_routes_roundtrip_with_optimistic_locking() {
        let h = Harness::new();
        let compose_path = h.stack_dir.join("compose.yml");
        let original = std::fs::read_to_string(&compose_path).unwrap();

        // Listing flags the compose file as text.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let files = v["files"].as_array().unwrap();
        assert!(
            files
                .iter()
                .any(|f| f["path"] == "compose.yml" && f["is_text"] == true)
        );

        // Reading returns the content plus the mtime baseline.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/file?path=compose.yml",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["content"], original);
        let mtime = v["mtime_ms"].as_u64().unwrap();
        assert!(mtime > 0);

        // An external edit (with a deterministically newer mtime, so the
        // conflict holds even on filesystems with coarse timestamps) makes
        // the client's baseline stale.
        let external = "services:\n  web:\n    image: nginx\n";
        std::fs::write(&compose_path, external).unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&compose_path)
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        drop(f);

        // Stale mtime → 409 with a machine-readable code; the file is left
        // untouched.
        let stale = json!({"path": "compose.yml", "content": "client edit\n", "mtime_ms": mtime});
        let (status, _, body) = h
            .send(put_json(
                "/api/stacks/faketest/file",
                &stale.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], "mtime_conflict");
        assert_eq!(std::fs::read_to_string(&compose_path).unwrap(), external);

        // Reload → fresh mtime; saving with it succeeds and lands on disk.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/file?path=compose.yml",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let mtime2 = v["mtime_ms"].as_u64().unwrap();
        assert!(mtime2 > mtime);

        let fresh = json!({"path": "compose.yml", "content": "saved: true\n", "mtime_ms": mtime2});
        let (status, _, body) = h
            .send(put_json(
                "/api/stacks/faketest/file",
                &fresh.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(
            std::fs::read_to_string(&compose_path).unwrap(),
            "saved: true\n"
        );

        // A traversal attempt is a 400, not a 500.
        let evil = json!({"path": "../evil", "content": "x"});
        let (status, _, _) = h
            .send(put_json(
                "/api/stacks/faketest/file",
                &evil.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn create_file_entry_roundtrip() {
        let h = Harness::new();

        // A nested name creates the parents and an empty file; the
        // response carries the normalized path and kind.
        let body = json!({"name": "conf.d/app.conf"});
        let (status, _, body) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["path"], "conf.d/app.conf");
        assert_eq!(v["is_dir"], false);
        assert!(h.stack_dir.join("conf.d").is_dir());
        assert_eq!(
            std::fs::metadata(h.stack_dir.join("conf.d/app.conf"))
                .unwrap()
                .len(),
            0
        );

        // A trailing slash creates a directory.
        let body = json!({"name": "data/"});
        let (status, _, body) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["path"], "data");
        assert_eq!(v["is_dir"], true);
        assert!(h.stack_dir.join("data").is_dir());

        // The new file shows up in the listing.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            v["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "conf.d/app.conf")
        );

        // An existing name is a 409, and an escaping path a 400 — neither
        // touches the disk.
        let body = json!({"name": "conf.d/app.conf"});
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let body = json!({"name": "../escape.txt"});
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // The escape landed nowhere: not beside the stack, either.
        assert!(!h.stack_dir.parent().unwrap().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn create_file_entry_requires_stack_and_csrf() {
        let h = Harness::new();
        let body = json!({"name": "x.txt"});
        // Unknown stack → 404.
        let (status, _, _) = h
            .send(post_json("/api/stacks/nope/files", &body.to_string(), CSRF))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Missing CSRF header → 403, before the handler runs.
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!h.stack_dir.join("x.txt").exists());
    }

    /// A PATCH with a JSON body, carrying the `Content-Type` the bundled
    /// client sends (the `Json` extractor rejects bodies without it).
    fn patch_json(uri: &str, body: &str, extra: &[(&str, &str)]) -> Request<Body> {
        let mut headers = vec![("content-type", "application/json")];
        headers.extend_from_slice(extra);
        request(Method::PATCH, uri, body, &headers)
    }

    #[tokio::test]
    async fn rename_file_entry_roundtrip() {
        let h = Harness::new();
        // Create a file, then rename it into a new subdirectory.
        let body = json!({"name": "app.conf"});
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);

        let body = json!({"from": "app.conf", "to": "conf.d/app.conf"});
        let (status, _, body) = h
            .send(patch_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["from"], "app.conf");
        assert_eq!(v["to"], "conf.d/app.conf");
        assert_eq!(v["is_dir"], false);
        assert!(!h.stack_dir.join("app.conf").exists());
        assert!(h.stack_dir.join("conf.d/app.conf").is_file());

        // A collision is a 409 and a missing source a 404; an escaping
        // target a 400 — none touches the disk.
        let body = json!({"from": "conf.d/app.conf", "to": "compose.yml"});
        let (status, _, _) = h
            .send(patch_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let body = json!({"from": "nope.txt", "to": "x.txt"});
        let (status, _, _) = h
            .send(patch_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = json!({"from": "conf.d/app.conf", "to": "../escape.txt"});
        let (status, _, _) = h
            .send(patch_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!h.stack_dir.parent().unwrap().join("escape.txt").exists());

        // The listing follows the rename: new path present, old one gone.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let files = v["files"].as_array().unwrap();
        assert!(files.iter().any(|f| f["path"] == "conf.d/app.conf"));
        assert!(!files.iter().any(|f| f["path"] == "app.conf"));
    }

    #[tokio::test]
    async fn delete_file_entry_roundtrip() {
        let h = Harness::new();
        // Create a file and delete it through the API.
        let body = json!({"name": "gone.txt"});
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _, body) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files?path=gone.txt",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["path"], "gone.txt");
        assert!(!h.stack_dir.join("gone.txt").exists());
        // The listing no longer shows it.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            !v["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "gone.txt")
        );

        // A directory is deleted only once empty.
        for name in ["data/", "data/keep.txt"] {
            let body = json!({"name": name});
            let (status, _, _) = h
                .send(post_json(
                    "/api/stacks/faketest/files",
                    &body.to_string(),
                    CSRF,
                ))
                .await;
            assert_eq!(status, StatusCode::CREATED, "creating `{name}`");
        }
        let (status, _, body) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files?path=data",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v["error"].as_str().unwrap().contains("not empty"));
        assert!(h.stack_dir.join("data/keep.txt").is_file());
        let (status, _, _) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files?path=data/keep.txt",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files?path=data",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!h.stack_dir.join("data").exists());

        // Guards: missing `path` is a 400, unknown stack a 404, and the
        // CSRF gate applies like every mutating route.
        let (status, _, _) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/nope/files?path=x",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = json!({"name": "keepme.txt"});
        let (status, _, _) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _, _) = h
            .send(request(
                Method::DELETE,
                "/api/stacks/faketest/files?path=keepme.txt",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(h.stack_dir.join("keepme.txt").is_file());
    }

    #[tokio::test]
    async fn oversized_bodies_are_rejected() {
        let h = Harness::new();
        // Over the 4 MiB DefaultBodyLimit: rejected during extraction, before
        // the handler runs.
        let big = json!({
            "path": "compose.yml",
            "content": "a".repeat(4 * 1024 * 1024 + 1024),
        });
        let (status, _, _) = h
            .send(put_json(
                "/api/stacks/faketest/file",
                &big.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    // -------------------------------------------------------------------------
    // Terminal (attach / shells) endpoints
    // -------------------------------------------------------------------------

    /// Serves the router on a real TCP listener and returns its address.
    /// The `WebSocketUpgrade` extractor needs hyper's `OnUpgrade`
    /// extension, which `tower::oneshot` never provides — so the attach
    /// tests cannot drive the router in-process and connect to a real
    /// listener with a tungstenite client instead.
    async fn spawn_ws_server(router: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    }

    /// Connects to `uri` and returns the status of the plain HTTP response
    /// the server sent instead of an upgrade — every pre-upgrade rejection
    /// (400/403/404) arrives that way. Panics if the handshake succeeds or
    /// fails with something other than an HTTP response.
    async fn attach_http_error(uri: &str) -> StatusCode {
        match tokio_tungstenite::connect_async(uri).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response.status(),
            Err(e) => panic!("expected an HTTP error response, got {e:?}"),
            Ok(_) => panic!("expected the handshake to be rejected"),
        }
    }

    #[tokio::test]
    async fn attach_bridges_a_tty_session_over_websocket() {
        let h = Harness::new();
        let addr = spawn_ws_server(h.router.clone()).await;
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach?shell=/bin/sh");
        let (mut ws, response) = tokio_tungstenite::connect_async(&uri)
            .await
            .expect("handshake");
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);

        // The fake shell greets, then echoes everything back verbatim.
        let Some(Ok(Message::Binary(banner))) = ws.next().await else {
            panic!("expected the shell banner");
        };
        assert_eq!(banner.as_ref(), b"fake-shell: ready\r\n".as_slice());

        ws.send(Message::Binary("hello ".into())).await.unwrap();
        let Some(Ok(Message::Binary(echo))) = ws.next().await else {
            panic!("expected the echo");
        };
        assert_eq!(echo.as_ref(), b"hello ".as_slice());

        // A resize control frame reaches the engine as a resize request.
        ws.send(Message::Text(
            r#"{"type":"resize","cols":100,"rows":30}"#.into(),
        ))
        .await
        .unwrap();
        let mut resized = false;
        for _ in 0..100 {
            if h.docker
                .log()
                .iter()
                .any(|l| l.contains("/exec/exec1/resize"))
            {
                resized = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(resized, "the resize never reached the engine");
    }

    #[tokio::test]
    async fn attach_reports_the_exit_code_when_the_shell_ends() {
        let h = Harness::new();
        // The marker makes the fake shell exit right after its banner.
        h.docker.mark("term-close");
        let addr = spawn_ws_server(h.router.clone()).await;
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach?shell=/bin/sh");
        let (mut ws, _response) = tokio_tungstenite::connect_async(&uri)
            .await
            .expect("handshake");

        let Some(Ok(Message::Binary(banner))) = ws.next().await else {
            panic!("expected the shell banner");
        };
        assert_eq!(banner.as_ref(), b"fake-shell: ready\r\n".as_slice());
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            panic!("expected an exit frame");
        };
        let value: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(value["type"], json!("exit"));
        assert_eq!(value["code"], json!(0));
    }

    #[tokio::test]
    async fn attach_rejects_a_cross_site_origin() {
        let h = Harness::new();
        let addr = spawn_ws_server(h.router.clone()).await;
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach?shell=/bin/sh");
        // A browser page from another origin cannot complete the
        // handshake: the Origin does not match the request's Host, so the
        // server answers 403 before the upgrade. The request carries the
        // full set of WebSocket headers a browser would send — tungstenite
        // validates them client-side — with a foreign Origin on top.
        let request = tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(uri.as_str())
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Sec-WebSocket-Version", "13")
            .header("Origin", "http://evil.example")
            .body(())
            .unwrap();
        match tokio_tungstenite::connect_async(request).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
            Err(e) => panic!("expected a 403 HTTP error, got {e:?}"),
            Ok(_) => panic!("expected the handshake to be rejected"),
        }
    }

    #[tokio::test]
    async fn attach_requires_a_shell_path() {
        let h = Harness::new();
        let addr = spawn_ws_server(h.router.clone()).await;
        // No `shell` parameter at all.
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach");
        assert_eq!(attach_http_error(&uri).await, StatusCode::BAD_REQUEST);
        // Empty value: the handler's own 400.
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach?shell=");
        assert_eq!(attach_http_error(&uri).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn attach_needs_a_running_container() {
        let h = Harness::new();
        h.docker.mark("stopped");
        let addr = spawn_ws_server(h.router.clone()).await;
        let uri = format!("ws://{addr}/api/stacks/faketest/services/web/attach?shell=/bin/sh");
        assert_eq!(attach_http_error(&uri).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn shells_endpoint_probes_the_running_container() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/services/web/shells",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        // The fake probe exec finds exactly these two, in candidate order.
        assert_eq!(v["shells"], json!(["/bin/sh", "/bin/bash"]));
        assert!(v.get("note").is_none());
    }

    #[tokio::test]
    async fn shells_endpoint_reports_the_rejections() {
        let h = Harness::new();
        // Invalid service name: 400.
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/services/-x/shells",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Unknown stack: 404.
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/nosuch/services/web/shells",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Stopped stack: 404 (nothing running to probe).
        h.docker.mark("stopped");
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/services/web/shells",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No engine at all: 503.
        let h = Harness::without_engine();
        let (status, _, _) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/services/web/shells",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
