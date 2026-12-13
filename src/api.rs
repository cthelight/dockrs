use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rust_embed::RustEmbed;
use serde::Serialize;
use serde_json::json;

use crate::disk;
use crate::engine;
use crate::files::{self, FileRead};
use crate::logs::LogHub;
use crate::selfupdate;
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
        // PWA surface: the web app manifest the head links to, and the icons
        // the manifest and the home screen use. Same explicit-route rule as
        // every other asset — the router has no static catch-all.
        .route(
            "/manifest.webmanifest",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "manifest.webmanifest", "application/manifest+json")
            }),
        )
        .route(
            "/apple-touch-icon.png",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "apple-touch-icon.png", "image/png")
            }),
        )
        .route(
            "/icon-192.png",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "icon-192.png", "image/png")
            }),
        )
        .route(
            "/icon-512.png",
            get(|headers: HeaderMap| async move {
                serve_asset(&headers, "icon-512.png", "image/png")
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
        // Disk usage + cleanup (the #/disk page). Static segments under a
        // distinct prefix, so they never collide with the stack routes.
        .route("/api/disk", get(disk_snapshot))
        .route("/api/disk/prune", post(disk_prune))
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

/// How long a *failed* `compose config` load is not retried for the same
/// compose files. Successes are cached per fingerprint, but a failure was
/// deliberately not cached (a transient error shouldn't stick around) —
/// which, for a *permanently* broken compose file, meant re-spawning the
/// compose process every collector pass forever: measured in seconds of
/// wall time and tens of MB of RSS per stack on the small machines this
/// app targets. The failure is now remembered (per fingerprint, see
/// `AppState::config_fail`) and retried only after this window; transient
/// errors still recover on their own. Same shape as `COMPOSE_REPROBE_SECS`.
const CONFIG_FAIL_BACKOFF_MS: u64 = 30_000;

/// Cap on concurrent `compose config` loads. A cold start — or changes
/// across the whole tree — makes every stack a fingerprint miss at once;
/// uncapped, that's N stacks spawning N compose processes simultaneously,
/// each a Go binary with its own RSS spike, thrashing the small machines
/// this app targets. The status aggregation doesn't care about order, so
/// queueing the spawns is free.
const MAX_CONFIG_LOADS: usize = 4;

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
            // definition, deliberately not cached — but *remembered*, so a
            // permanently broken compose file doesn't re-spawn the process
            // on every pass (see `CONFIG_FAIL_BACKOFF_MS`).
            let (cfg, to_cache, failed) = match defined {
                Some(d) => (d, None, false),
                None if state.config_backed_off(&stack, &fp) => {
                    // Recently failed for exactly these files: report the
                    // empty definition without spawning anything.
                    (stacks::StackConfig::default(), None, false)
                }
                None => match state.compose() {
                    Some(cmd) => {
                        // Bounded fan-out: a burst of cache misses queues
                        // here instead of spawning a compose process per
                        // stack at once (see `MAX_CONFIG_LOADS`).
                        let _permit = state
                            .config_loads
                            .acquire()
                            .await
                            .expect("config-load semaphore never closes");
                        let computed = stacks::load_config(&cmd, &stack).await;
                        let failed = computed.is_none();
                        (computed.clone().unwrap_or_default(), computed, failed)
                    }
                    // No compose installed: nothing spawned, nothing to
                    // back off — the re-probe loop's business, not this.
                    None => (stacks::StackConfig::default(), None, false),
                },
            };
            let mine: Vec<engine::ContainerInfo> = containers
                .iter()
                .filter(|c| c.project.as_deref() == Some(stack.name.as_str()))
                .cloned()
                .collect();
            let status = stacks::aggregate_status(&stack.name, &cfg, &mine);
            (stack, fp, status, to_cache, failed)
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
    let mut failed = Vec::new();
    let mut out = Vec::with_capacity(sampled.len());
    {
        let mut cache = state
            .status_cache
            .lock()
            .expect("status cache mutex poisoned");
        for (stack, fp, status, to_cache, cfg_failed) in sampled {
            if let Some(defined) = to_cache {
                fresh.push((stack.name.clone(), fp.clone(), defined));
            }
            if cfg_failed {
                failed.push((stack.name.clone(), fp.clone()));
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
    for (name, fp) in failed {
        state.note_config_failure(&name, fp);
    }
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

/// Capacity of each job's progress channel. The drain task moves lines
/// into the log hub far faster than compose produces them, so the buffer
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
    /// A self-update of the stack dockrs is running in: the images were
    /// pulled and the recreate handed to a chaperone container, which
    /// restarts dockrs itself. Terminal like `Ok`/`Failed` — the client
    /// stops polling this job and waits for dockrs to come back instead.
    Detached,
}

/// The in-flight self-update of dockrs's own stack (see [`spawn_self_update_watcher`]).
#[derive(Debug, Clone)]
struct SelfUpdateState {
    /// Name of the chaperone container doing the recreate.
    chaperone: String,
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
    /// One shared log hub per stack (see [`crate::logs`]): the single
    /// place container logs are fetched and action output is merged, so
    /// every client watching a stack reads the same buffer and the Engine
    /// is queried once per container, not once per client. `prune_caches`
    /// evicts the hubs of stacks that are gone and dormant, so the map
    /// tracks the discovered set rather than growing forever.
    hubs: Mutex<HashMap<String, LogHub>>,
    next_job_id: AtomicU64,
    /// Per-stack cache of `compose config --format json` results: stack
    /// name → (compose-file fingerprint, parsed definitions). Status polls
    /// skip the config spawn while the fingerprint (compose file paths +
    /// mtimes) is unchanged — see `stacks::compose_fingerprint`.
    defined_cache: Mutex<HashMap<String, (stacks::Fingerprint, stacks::StackConfig)>>,
    /// Per-stack record of the last *failed* `compose config` load: stack
    /// name → (fingerprint it failed for, when it failed). A fingerprint
    /// match within the backoff window skips the re-spawn — see
    /// `CONFIG_FAIL_BACKOFF_MS`. Entries are only consulted when the
    /// defined cache misses for the same fingerprint, and `prune_caches`
    /// drops them with the rest.
    config_fail: Mutex<HashMap<String, (stacks::Fingerprint, u64)>>,
    /// Length of the failure-backoff window — `CONFIG_FAIL_BACKOFF_MS` in
    /// production; tests shrink or zero it to observe expiry.
    config_fail_backoff_ms: AtomicU64,
    /// Gates concurrent `compose config` spawns (see `MAX_CONFIG_LOADS`).
    config_loads: tokio::sync::Semaphore,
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
    /// Best-effort identity of the container dockrs is running in (see
    /// [`selfupdate`]): empty when dockrs runs outside a container, in
    /// which case self-update stays inert and every update behaves like
    /// any other stack's.
    self_identity: selfupdate::SelfIdentity,
    /// Set while a self-update is in flight: `/api/health` answers 503 so
    /// the client keeps waiting for dockrs to come back, and the watcher
    /// clears it when the chaperone finishes without recreating dockrs
    /// (the no-op case — the update found nothing to change).
    self_update: Mutex<Option<SelfUpdateState>>,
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
            hubs: Mutex::new(HashMap::new()),
            next_job_id: AtomicU64::new(0),
            defined_cache: Mutex::new(HashMap::new()),
            config_fail: Mutex::new(HashMap::new()),
            config_fail_backoff_ms: AtomicU64::new(CONFIG_FAIL_BACKOFF_MS),
            config_loads: tokio::sync::Semaphore::new(MAX_CONFIG_LOADS),
            stats_cache: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(HashMap::new()),
            // Active from the moment of construction: the collectors'
            // first ticks warm the caches even before the first request.
            last_activity: AtomicU64::new(now_ms()),
            last_status_sample: AtomicU64::new(0),
            // Detected once: the cgroup path doesn't change while the
            // process lives.
            self_identity: selfupdate::detect_identity(),
            self_update: Mutex::new(None),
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

    /// The stack's log hub, created on first use. The log endpoint and the
    /// action jobs share it: fetchers write container logs into it, action
    /// drains push their compose output into it, and every connected
    /// client streams from the same buffer.
    fn hub(&self, name: &str) -> LogHub {
        let mut map = self.hubs.lock().expect("hubs mutex poisoned");
        map.entry(name.to_string())
            .or_insert_with(|| LogHub::new(name, self.engine.clone()))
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
        }
    }

    fn set_job_running(&self, id: u64) {
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        if let Some(job) = jobs.get_mut(&id) {
            job.status = JobStatus::Running;
        }
    }

    fn finish_job(&self, id: u64, ok: bool, output: String) {
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        if let Some(job) = jobs.get_mut(&id) {
            job.status = if ok { JobStatus::Ok } else { JobStatus::Failed };
            job.output = output;
            job.finished_ms = Some(now_ms());
        }
    }

    /// Ends a job as `Detached`: the work left this process on purpose (a
    /// self-update handed its recreate to a chaperone), so the client must
    /// stop polling and wait for dockrs to come back instead.
    fn finish_job_detached(&self, id: u64, output: String) {
        let mut jobs = self.jobs.lock().expect("jobs mutex poisoned");
        if let Some(job) = jobs.get_mut(&id) {
            job.status = JobStatus::Detached;
            job.output = output;
            job.finished_ms = Some(now_ms());
        }
    }

    /// The identity candidates for dockrs's own container (see
    /// [`selfupdate::SelfIdentity`]).
    fn self_identity(&self) -> &selfupdate::SelfIdentity {
        &self.self_identity
    }

    /// Whether a self-update is in flight — `/api/health` answers 503 while
    /// this is true, so a client waiting for dockrs to come back ignores
    /// the old instance.
    fn self_update_active(&self) -> bool {
        self.self_update
            .lock()
            .expect("self_update mutex poisoned")
            .is_some()
    }

    /// Marks a self-update in flight (the chaperone is running). Replaces
    /// any previous state: a second handoff supersedes the first.
    fn begin_self_update(&self, chaperone: String) {
        *self.self_update.lock().expect("self_update mutex poisoned") =
            Some(SelfUpdateState { chaperone });
    }

    /// Clears the in-flight self-update — only when it is still the given
    /// chaperone's, so a stale watcher can never clear a newer update's
    /// state.
    fn end_self_update(&self, chaperone: &str) {
        let mut cur = self.self_update.lock().expect("self_update mutex poisoned");
        if cur.as_ref().is_some_and(|s| s.chaperone == chaperone) {
            *cur = None;
        }
    }

    fn get_job(&self, id: u64) -> Option<Job> {
        self.jobs
            .lock()
            .expect("jobs mutex poisoned")
            .get(&id)
            .cloned()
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

    /// Whether a config load for this stack recently *failed* for exactly
    /// these files: within the backoff window the caller skips the re-spawn
    /// and reports the empty definition (see `CONFIG_FAIL_BACKOFF_MS`).
    /// Fingerprint-scoped, so editing the compose files clears the backoff
    /// immediately — the fix is picked up on the next pass, not after 30 s.
    fn config_backed_off(&self, stack: &stacks::Stack, fp: &stacks::Fingerprint) -> bool {
        let fails = self.config_fail.lock().expect("config_fail mutex poisoned");
        fails.get(&stack.name).is_some_and(|(ffp, at)| {
            ffp == fp
                && now_ms().saturating_sub(*at)
                    < self.config_fail_backoff_ms.load(Ordering::Relaxed)
        })
    }

    /// Record a failed config load so `config_backed_off` can gate the
    /// retry. Keyed by fingerprint: a later failure for *different* files
    /// replaces it, and a success (which populates the defined cache) makes
    /// the entry unreachable rather than stale.
    fn note_config_failure(&self, name: &str, fp: stacks::Fingerprint) {
        let mut fails = self.config_fail.lock().expect("config_fail mutex poisoned");
        fails.insert(name.to_string(), (fp, now_ms()));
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
    /// the status, defined, and config-failure caches, and evicts their
    /// dormant log hubs. Called with the full discovered set (the list
    /// endpoint on every poll, the collector on every tick) — partial
    /// sampling passes must not prune.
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
        let mut fails = self.config_fail.lock().expect("config_fail mutex poisoned");
        fails.retain(|name, _| seen.contains(name));
        // Evict the hubs of stacks that are gone *and* fully dormant (no
        // clients, fetchers, or supervisor). A vanished stack's hub whose
        // clients are still streaming stays: the reaper retires it, and a
        // later prune evicts it then.
        let mut hubs = self.hubs.lock().expect("hubs mutex poisoned");
        hubs.retain(|name, hub| seen.contains(name) || !hub.is_dormant());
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
    /// The stack dockrs is running in (the one whose Update action takes
    /// the self-update path), or `null` when dockrs runs outside a
    /// container or no container matches its identity. The client uses it
    /// to warn before actions that would take dockrs offline.
    self_stack: Option<String>,
    /// The service within that stack dockrs runs as (from the container's
    /// compose labels), or `null` when unknown.
    self_service: Option<String>,
}

/// GET /api/health — liveness and the bits of self-awareness the client
/// needs. Two things make it more than a ping:
///
/// - While a self-update is in flight it answers **503**: the instance
///   serving the answer is the one about to be replaced, and a client
///   waiting for dockrs to come back must ignore it (the new instance
///   answers 200 with a fresh state).
/// - It reports which stack (and service) dockrs itself runs in, so the
///   client can warn before actions that would take dockrs offline and
///   recognize the self-update flow. Resolving that costs one Engine API
///   list, and only when dockrs actually runs in a container.
pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    if state.self_update_active() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "self-update in progress" })),
        )
            .into_response();
    }
    let (self_stack, self_service) = match self_placement(&state).await {
        Some((stack, service)) => (Some(stack), service),
        None => (None, None),
    };
    (
        StatusCode::OK,
        Json(Health {
            compose: state.compose().map(|c| c.version().to_string()),
            self_stack,
            self_service,
        }),
    )
        .into_response()
}

/// Cap for the self-awareness lookups (the health handler's placement
/// fields and the Update action's self-detection). The lookup is one
/// Engine API list, normally milliseconds — but the health endpoint is
/// also what the container's healthcheck probes, on a 5 s budget, and it
/// was pure in-memory before self-awareness: a sick daemon must not be
/// able to hang it (or starve the UI's fetch pool with pending requests).
/// A timeout degrades like any other resolution failure — health reports
/// a null placement, an Update takes the regular path.
const SELF_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// [`selfupdate::find_own`], bounded by [`SELF_LOOKUP_TIMEOUT`].
async fn find_own_bounded(state: &Arc<AppState>) -> Option<engine::ContainerInfo> {
    let identity = state.self_identity();
    if identity.is_empty() {
        return None;
    }
    let engine = state.engine()?;
    tokio::time::timeout(SELF_LOOKUP_TIMEOUT, selfupdate::find_own(&engine, identity))
        .await
        .ok()?
}

/// Resolves dockrs's own container to its compose placement: the stack
/// (project name) and, when labeled, the service. `None` when dockrs runs
/// outside a container, the engine cannot be reached (or is too slow to
/// answer within [`SELF_LOOKUP_TIMEOUT`]), or no container matches — all
/// of which just mean "no self-awareness right now".
async fn self_placement(state: &Arc<AppState>) -> Option<(String, Option<String>)> {
    let own = find_own_bounded(state).await?;
    Some((own.project?, own.service))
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
    // No compose-presence gate here: usage comes from the Engine API
    // (the collector's container stats), which works regardless of whether
    // the compose binary exists — only the actions and the status
    // aggregation need it.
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

/// What a spawned job task runs: a stack-level action, an action on a
/// single service, or a self-update. All three share the job/lock/progress
/// machinery; only the compose invocation differs — and the self-update
/// additionally hands its dangerous half to a chaperone container (see
/// [`self_update_phase`]).
enum JobWork {
    Stack(stacks::Action),
    Service(stacks::ServiceAction, String),
    /// Self-update of the stack dockrs is running in: pull in-process,
    /// then hand the recreate to a chaperone. The payload is the id of
    /// dockrs's own container.
    SelfUpdate(String),
}

/// Registers an action job and spawns the task that runs it — the shared
/// tail of `stack_action` and `stack_service_action`. Both kinds of action
/// serialize per stack (the same lock), stream their compose output into
/// the stack's log hub (inline in the log stream), and resample the
/// stack's status before going terminal, so the client's post-job refresh
/// sees the new state. Returns the queued job (the response payload).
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

    // Live output: the action's compose lines stream into a bounded
    // channel; a drain task pushes them into the stack's log hub, so they
    // interleave with the container logs in the one stream every client
    // watches. Best-effort end to end — a full channel drops lines and a
    // stalled drain is capped below — so progress can never slow or break
    // the action itself.
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<String>(PROGRESS_CHANNEL_CAP);
    let hub = state.hub(&stack.name);
    let drain_hub = hub.clone();
    let drain = tokio::spawn(async move {
        while let Some(line) = progress_rx.recv().await {
            drain_hub.push_action(&line);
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
        // A self-update is in flight: this process is about to be replaced by
        // the chaperone's recreate. Any job started now runs its compose
        // subprocess as a *child of this process*, so the recreate kills it
        // mid-flight — possibly leaving its stack half-applied — and on the
        // self stack it would also race the chaperone's own compose command.
        // Refuse until dockrs is back; the client retries. (The self-update
        // job itself is exempt — it is the one setting this state.)
        if !matches!(work, JobWork::SelfUpdate(_)) && jobs_state.self_update_active() {
            let msg = "dockrs is restarting to apply an update — this action was not \
                       started; try again once it is back";
            hub.push_action(msg);
            jobs_state.finish_job(id, false, msg.to_string());
            return;
        }
        // The engine answers the restart/update container probes natively
        // when there is one (see `stacks::probe_all`); bound so the borrow
        // outlives the call.
        let engine = jobs_state.engine();

        // The self-update path diverges from the generic tail below: it
        // finishes the job as `Detached` (the work deliberately left this
        // process — a chaperone is about to recreate the container this
        // one runs in) and skips the status resample (the containers are
        // about to change under it, and the new instance resamples for
        // itself).
        if let JobWork::SelfUpdate(self_id) = &work {
            let outcome = self_update_phase(
                &jobs_state,
                &stack,
                &compose,
                engine.as_deref(),
                self_id,
                progress_tx,
            )
            .await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
            hub.notify_changed();
            match outcome {
                Ok(output) => jobs_state.finish_job_detached(id, output),
                Err(e) => jobs_state.finish_job(id, false, e.to_string()),
            }
            return;
        }

        let result = match work {
            JobWork::Stack(action) => {
                action
                    .run(&compose, engine.as_deref(), &stack, Some(progress_tx))
                    .await
            }
            JobWork::Service(action, svc) => {
                action
                    .run(&compose, engine.as_deref(), &stack, &svc, Some(progress_tx))
                    .await
            }
            JobWork::SelfUpdate(_) => unreachable!("handled above"),
        };
        // Give the drain task a moment to move the command's last lines
        // into the hub before the job goes terminal — and before the
        // rescan below can pull the new containers' logs in — so the
        // action's output keeps its place in the stream, ahead of whatever
        // the action started. Normally the channel closes the instant the
        // command's pipe readers finish, so this resolves in microseconds;
        // the cap only guards the pathological case of a timed-out
        // action's detached readers still trickling lines.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
        // The action changed what's running (containers started, stopped,
        // or replaced): wake the hub's supervisor so its next rescan — and
        // the fetchers for the new containers — start now instead of up to
        // a rescan tick away.
        hub.notify_changed();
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

/// The self-update job's work, in two halves:
///
/// 1. **Pull, in-process** — the fresh images stream into the log hub like
///    any action's output, and the pull is best-effort exactly like the
///    normal Update action (build-only services have nothing to pull);
///    the chaperone's `up -d` is the source of truth for what runs.
/// 2. **Handoff** — start the chaperone container (dockrs's own image, by
///    id; see [`selfupdate::chaperone_create_body`]) and confirm it is
///    running. That is the last irreversible step: everything before it
///    can fail with the old instance untouched, and everything after it
///    belongs to the chaperone — it recreates the container (which kills
///    this process), health-gates the new one, and rolls back to the old
///    image if it never comes up healthy.
///
/// On success the caller finishes the job as `Detached`; the watcher
/// ([`spawn_self_update_watcher`]) keeps an eye on the chaperone for the
/// case where it finishes *without* recreating dockrs.
async fn self_update_phase(
    state: &Arc<AppState>,
    stack: &stacks::Stack,
    compose: &stacks::ComposeCmd,
    engine: Option<&engine::Engine>,
    self_id: &str,
    progress: stacks::ProgressSink,
) -> Result<String, String> {
    // 1. Pull (best-effort; live lines already streamed via `progress`).
    let pull = compose
        .run(
            stack,
            &["pull".to_string()],
            std::time::Duration::from_secs(600),
            Some(progress),
        )
        .await;
    match &pull {
        Ok(o) if o.ok => {}
        Ok(o) => tracing::warn!("self-update: pull exited {} — continuing anyway", o.code),
        Err(e) => tracing::warn!("self-update: pull failed: {e} — continuing anyway"),
    }

    // 2. Handoff.
    let Some(engine) = engine else {
        return Err("no docker engine — cannot start the self-update chaperone".into());
    };
    let docker = engine.docker();
    let name = selfupdate::chaperone_name(self_id);

    // The old container's inspect drives the chaperone's spec: its image
    // id (what the chaperone runs from), its env (DOCKER_HOST, the stacks
    // dir), and its binds (the Docker socket, the stacks directory).
    let old = docker
        .inspect_container(self_id, None)
        .await
        .map_err(|e| format!("cannot inspect dockrs's own container {self_id}: {e}"))?;

    // A chaperone of a previous run (a crash, or a manual invocation) sits
    // under this name — the name is scoped to this dockrs instance's
    // container id, so the only thing it can collide with is an earlier
    // version of itself. A *running* one means an update is genuinely in
    // flight (a second Update clicked while the first chaperone works):
    // refuse rather than kill it mid-`up -d`. An *exited* one is debris to
    // clean up before reusing the name.
    if let Ok(existing) = docker.inspect_container(&name, None).await {
        if existing
            .state
            .as_ref()
            .and_then(|s| s.running)
            .unwrap_or(false)
        {
            return Err(format!(
                "a self-update is already in progress — chaperone `{name}` is running; \
                 let it finish (or remove it with `docker rm -f {name}`) first"
            ));
        }
        docker
            .remove_container(
                &name,
                Some(
                    bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                        .force(true)
                        .build(),
                ),
            )
            .await
            .map_err(|e| format!("a stale `{name}` container exists and cannot be removed: {e}"))?;
    }

    let body = selfupdate::chaperone_create_body(&old, &stack.name, self_id)
        .map_err(|e| format!("cannot build the chaperone spec: {e}"))?;
    let opts = bollard::query_parameters::CreateContainerOptionsBuilder::default()
        .name(&name)
        .build();
    docker
        .create_container(Some(opts), body)
        .await
        .map_err(|e| format!("cannot create the chaperone container: {e}"))?;

    // Flag /api/health as "under maintenance" *before* starting: the
    // chaperone may recreate this container within seconds, and a client
    // waiting for dockrs to come back must not mistake this instance for
    // the post-update one.
    state.begin_self_update(name.clone());
    if let Err(e) = docker.start_container(&name, None).await {
        state.end_self_update(&name);
        return Err(format!("cannot start the chaperone container: {e}"));
    }

    // Confirm it is actually running before letting go: an immediately
    // exited chaperone means the handoff failed (bad args, missing image),
    // and the old instance is still alive to report it.
    match docker.inspect_container(&name, None).await {
        Ok(insp) => {
            let st = insp.state.as_ref();
            if !st.and_then(|s| s.running).unwrap_or(false) {
                let code = st.and_then(|s| s.exit_code);
                state.end_self_update(&name);
                return Err(format!(
                    "the chaperone exited immediately (exit code {}) — see `docker logs {name}`",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string())
                ));
            }
        }
        Err(e) => {
            state.end_self_update(&name);
            return Err(format!("cannot inspect the chaperone after start: {e}"));
        }
    }

    // The handoff is complete. The chaperone now owns the recreate, the
    // health gate, and the rollback; this process lives exactly as long as
    // the chaperone lets it.
    spawn_self_update_watcher(state.clone(), stack.name.clone(), name.clone());
    Ok(format!(
        "pulled; handed the recreate to chaperone `{name}` — dockrs will restart itself. \
         If the new version fails to come up healthy, the chaperone rolls back to the old image."
    ))
}

/// Watches the chaperone while dockrs is still alive. It only ever
/// *reports*: the recreate itself is the chaperone's job (and this task
/// dies with the container when that happens — exactly right). The one
/// thing it must do is clear the health flag when the chaperone finishes
/// *without* recreating dockrs — the no-op case, where this instance lives
/// on and `/api/health` would otherwise stay 503 forever.
fn spawn_self_update_watcher(state: Arc<AppState>, stack_name: String, chaperone: String) {
    const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
    // The chaperone bounds its own work: a 900 s `up -d`, a 180 s health
    // gate, and — if the new version fails — a full rollback (another 900 s
    // `up -d` plus a 180 s gate), ~38 min worst case. This is only the
    // give-up cap, set past that so a legitimately working chaperone can
    // never have the flag cleared under it; it only catches a wedged one.
    const WATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45 * 60);
    tokio::spawn(async move {
        let hub = state.hub(&stack_name);
        let deadline = tokio::time::Instant::now() + WATCH_TIMEOUT;
        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;
            let Some(engine) = state.engine() else {
                // Engine unreachable: nothing can be learned — wait it out.
                if tokio::time::Instant::now() >= deadline {
                    hub.push_action(
                        "self-update: the engine stayed unreachable for the whole watch — \
                         giving up (health flag cleared)",
                    );
                    state.end_self_update(&chaperone);
                    return;
                }
                continue;
            };
            match engine.docker().inspect_container(&chaperone, None).await {
                Ok(insp) => {
                    let st = insp.state.as_ref();
                    if st.and_then(|s| s.running).unwrap_or(false) {
                        if tokio::time::Instant::now() >= deadline {
                            hub.push_action(&format!(
                                "self-update: `{chaperone}` is still running after {} min — \
                                 giving up on the watch (health flag cleared)",
                                WATCH_TIMEOUT.as_secs() / 60
                            ));
                            state.end_self_update(&chaperone);
                            return;
                        }
                        continue;
                    }
                    // The chaperone exited while dockrs lives: the recreate
                    // never happened (nothing to update, or a failure before
                    // it). Report the verdict — the detail lives in the
                    // chaperone's own logs.
                    let code = st.and_then(|s| s.exit_code).unwrap_or(-1);
                    let msg = if code == i64::from(selfupdate::EXIT_OK) {
                        "self-update: finished — nothing to recreate (dockrs is already up to date)"
                            .to_string()
                    } else {
                        format!(
                            "self-update: `{chaperone}` exited with code {code} — \
                             see `docker logs {chaperone}` for details"
                        )
                    };
                    hub.push_action(&msg);
                    state.end_self_update(&chaperone);
                    return;
                }
                Err(e) => {
                    // Gone (removed by hand, or never persisted): clear and
                    // stop. Any other error (a daemon hiccup) keeps watching
                    // until the deadline.
                    let gone = matches!(
                        e,
                        bollard::errors::Error::DockerResponseServerError {
                            status_code: 404,
                            ..
                        }
                    );
                    if gone {
                        hub.push_action(
                            "self-update: the chaperone container disappeared — health flag cleared",
                        );
                        state.end_self_update(&chaperone);
                        return;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        state.end_self_update(&chaperone);
                        return;
                    }
                }
            }
        }
    });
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

    // An Update that would recreate the container dockrs is running in
    // takes the self-update path: the compose CLI subprocess lives inside
    // that container, so the in-process `up -d` would die before the
    // replacement is created. Everything else behaves like any stack's
    // action.
    let work = if matches!(action, stacks::Action::Update) {
        match self_update_target(&state, &stack).await {
            Some(self_id) => JobWork::SelfUpdate(self_id),
            None => JobWork::Stack(action),
        }
    } else {
        JobWork::Stack(action)
    };

    let job = spawn_action_job(state, stack, action_name, None, compose, work);
    (StatusCode::ACCEPTED, Json(job)).into_response()
}

/// When an Update on `stack` would recreate the container dockrs is running
/// in, the id of that container — the self-update path. `None` when dockrs
/// runs outside a container, the engine cannot be reached (or is too slow
/// to answer within [`SELF_LOOKUP_TIMEOUT`]), or no container of this stack
/// is dockrs: the update then behaves like any other stack's.
async fn self_update_target(state: &Arc<AppState>, stack: &stacks::Stack) -> Option<String> {
    let own = find_own_bounded(state).await?;
    (own.project.as_deref() == Some(stack.name.as_str())).then_some(own.id)
}

/// POST /api/stacks/{name}/services/{service}/{action} — start an action on
/// a single service as a background job. Same machinery as the stack-level
/// `stack_action` (per-stack lock, log-hub output, polled job), scoped to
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

/// Live log stream (SSE): the stack's shared log hub (see [`crate::logs`])
/// — container logs fetched natively from the Engine API and action output
/// from the stack's compose runs, merged into one ordered stream. The
/// connection stays open (a `: ping` comment keeps it alive); every client
/// watching the stack reads the same server-side buffer, and the Engine is
/// queried once per container, not once per client.
pub async fn stack_logs_live(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<LogsQuery>,
    headers: HeaderMap,
) -> Response {
    // The stack must exist: the hub is keyed by stack name, and a typo'd
    // name would otherwise spin up a hub (and a client-counted stream) for
    // nothing.
    if state.find_stack(&name).is_none() {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "stack not found",
        )
            .into_response();
    }

    let tail = q.tail.unwrap_or(300).clamp(10, 2000);
    // The service name filters the stream per connection: a `-`-prefixed
    // value or anything outside compose's service-name charset can't name
    // a service, so reject it with a clean 400 instead of serving an
    // always-empty stream.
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

    // The client's SSE cursor — the `id` (seq) of the last line it saw,
    // sent back as `Last-Event-ID` on reconnect. When the ring can prove
    // contiguity from it the stream resumes from there instead of
    // re-seeding under the client's buffer; a malformed value just reads
    // as a fresh connect.
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok());
    let hub = state.hub(&name);
    let body = axum::body::Body::from_stream(hub.serve(
        tail as usize,
        q.service.as_deref(),
        last_event_id,
    ));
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

/// True when the error chain carries an `ENAMETOOLONG` from the OS: a name
/// component past NAME_MAX or a full path past PATH_MAX. `std` reports it
/// as `InvalidFilename`. The name came from the client, so this is client
/// input the filesystem refuses, not a server fault.
fn name_too_long(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .map(|io| io.kind() == std::io::ErrorKind::InvalidFilename)
            .unwrap_or(false)
    })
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
    // An over-long name is a 400, not a 500: the request itself is the
    // problem (and the raw io message would bury it under the rejected
    // name's full text).
    if name_too_long(&e) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "the name is too long for the filesystem (255 bytes per path component)".to_string(),
        );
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

/// Query for GET /api/stacks/{name}/files. `path` selects which directory
/// to list (absent or empty: the stack root); `offset`/`limit` page through
/// a directory too large for one response. All strings, parsed here, so a
/// malformed value is a clean 400 like every other files error.
#[derive(serde::Deserialize)]
pub struct ListFilesQuery {
    pub path: Option<String>,
    pub offset: Option<String>,
    pub limit: Option<String>,
}

/// GET /api/stacks/{name}/files[?path=…&offset=…&limit=…] — list one
/// directory inside the stack's directory (default: the stack root).
///
/// The tree UI loads directories lazily (a directory's entries are fetched
/// when it is expanded) and follows up with `offset` pages when a directory
/// holds more than `limit` entries, so no listing is ever truncated: the
/// response carries `total` and `truncated` so the client can offer the
/// continuation.
pub async fn list_files(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<ListFilesQuery>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let rel = q.path.unwrap_or_default();
    let offset = match q.offset.as_deref().filter(|s| !s.is_empty()) {
        None => 0,
        Some(s) => match s.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "`offset` must be a non-negative integer".into(),
                );
            }
        },
    };
    let limit = match q.limit.as_deref().filter(|s| !s.is_empty()) {
        None => files::MAX_LIST_PAGE,
        Some(s) => match s.parse::<usize>() {
            Ok(0) => return json_err(StatusCode::BAD_REQUEST, "`limit` must be at least 1".into()),
            Ok(n) => n.min(files::MAX_LIST_PAGE),
            Err(_) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "`limit` must be a positive integer".into(),
                );
            }
        },
    };
    let dir = stack.dir;
    // The clone feeds the blocking task; `rel` stays here for the response.
    let rel_io = rel.clone();
    match blocking_files(move || files::list_dir(&dir, &rel_io, offset, limit)).await {
        Ok(list) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "path": rel,
                "offset": offset,
                "files": list.files,
                "total": list.total,
                "truncated": list.truncated,
            })),
        )
            .into_response(),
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

/* ---------- disk usage / cleanup ---------- */

/// GET /api/disk — the disk page's data in one payload: per-category usage
/// summaries and per-object rows (images, containers, volumes, build
/// cache) with the flags saying whether a prune would remove each one.
///
/// Synchronous by design: the daemon computes the snapshot in a single
/// `GET /system/df` pass (seconds at most, and only while nothing else
/// holds the daemon), so there is nothing to hand to the job machinery.
/// The client gates its own refresh rate — the endpoint is expensive for
/// the daemon and must not be polled.
pub async fn disk_snapshot(State(state): State<Arc<AppState>>) -> Response {
    let Some(engine) = state.engine() else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker engine is unavailable".to_string(),
        );
    };
    match disk::snapshot(&engine).await {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => json_err(
            StatusCode::BAD_GATEWAY,
            format!("docker engine disk query failed: {e}"),
        ),
    }
}

#[derive(serde::Deserialize)]
pub struct DiskPrune {
    pub target: String,
}

/// POST /api/disk/prune — runs one cleanup step (`docker container prune`,
/// `docker image prune [-a]`, `docker volume prune`, `docker network
/// prune`, `docker builder prune`) and returns what the daemon reports it
/// removed. Body: {target}.
///
/// Synchronous like the snapshot: one prune is a single daemon call, and
/// the job machinery is stack-scoped (per-stack locks, log hubs) and does
/// not apply. The client shows its busy state while the call is in flight.
pub async fn disk_prune(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DiskPrune>,
) -> Response {
    let Some(target) = disk::PruneTarget::parse(&body.target) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "unknown prune target `{}` (expected: containers, images, all-images, volumes, networks, build-cache)",
                body.target
            ),
        );
    };
    let Some(engine) = state.engine() else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker engine is unavailable".to_string(),
        );
    };
    match disk::prune(&engine, target).await {
        Ok(report) => Json(json!({
            "ok": true,
            "target": report.target,
            "deleted": report.deleted,
            "reclaimed": report.reclaimed,
        }))
        .into_response(),
        Err(e) => json_err(
            StatusCode::BAD_GATEWAY,
            format!("docker engine prune failed: {e}"),
        ),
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
    /// dockrs uses. `ps -q [--all]` is the restart/update probe's
    /// *fallback* — the Engine API answers those natively — and prints
    /// container IDs only while the `qfile` marker exists. `config --format json` answers
    /// with a fixed JSON document (web image-only, db buildable) and
    /// writes stderr noise around it — structured `time=…` log lines and a
    /// classic `WARN[…]` note — mimicking what real compose emits; dockrs
    /// must parse stdout only, or the noise breaks the JSON parse. Two more
    /// markers flip behaviour for the log-hub tests: `failfile` makes
    /// stack actions exit 1 (a failed job, its diagnostic streamed into
    /// the log hub as inline action output), and `slowfile` makes stack
    /// actions emit progress lines with pauses between them, so the
    /// inline action output can be observed mid-action. The paths are
    /// baked into the script because edition 2024 makes `env::set_var`
    /// unsafe and the script runs in its own process anyway.
    fn write_fake_compose(
        base: &Path,
        log_path: &Path,
        qfile: &Path,
        failfile: &Path,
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
    -f) shift 2 ;;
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
      # Container probe (restart `--all`, update): container IDs, but
      # only if the marker file exists.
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
      # Pause before the closing line: a test reading the log stream can
      # observe the mid-run lines deterministically before the action
      # finishes.
      sleep 0.4
    fi
    echo "ok" ;;
  *) echo "fake-compose: unknown subcommand" >&2; exit 1 ;;
esac
"#,
                log = log_path.display(),
                qfile = qfile.display(),
                failfile = failfile.display(),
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
    /// /containers/json`, `GET /containers/{id}/stats`, the container
    /// logs follow-stream (`GET /containers/{id}/logs`), and the exec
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

        // The container logs follow-stream hijacks the connection too:
        // 200 + multiplexed frames, held open until the client hangs up.
        if request_line.contains("/containers/") && request_line.contains("/logs") {
            serve_container_logs(stream, &request_line).await;
            return;
        }

        let (status, body) = if request_line.contains("/containers/json") {
            if dir.join("list-fail").exists() {
                (
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"message":"fake list failure"}"#.to_string(),
                )
            } else if dir.join("no-containers").exists() {
                // A stack that has never been up: the Engine reports no
                // containers at all.
                ("HTTP/1.1 200 OK", "[]".to_string())
            } else if dir.join("stopped").exists() {
                ("HTTP/1.1 200 OK", stopped_list_body())
            } else if dir.join("starting").exists() {
                ("HTTP/1.1 200 OK", starting_list_body())
            } else if dir.join("with-mounts").exists() {
                // The disk fallback's reference-count source: the running
                // container mounts a named volume.
                ("HTTP/1.1 200 OK", running_mounts_list_body())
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
        } else if request_line.contains("/system/df") {
            // The disk page's data source. `df-fail` makes the daemon
            // error out; `df-legacy` answers like a daemon older than
            // API 1.52 — legacy item arrays only, no `*Usage` aggregates
            // — which sends the snapshot down the list-endpoint fallback.
            if dir.join("df-fail").exists() {
                (
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"message":"fake df failure"}"#.to_string(),
                )
            } else if dir.join("df-legacy").exists() {
                ("HTTP/1.1 200 OK", legacy_df_body())
            } else {
                ("HTTP/1.1 200 OK", df_body())
            }
        } else if request_line.contains("/images/json") {
            // Only the disk fallback reads this; the default list body
            // above answers the Engine's container queries.
            ("HTTP/1.1 200 OK", images_list_body())
        } else if request_line.contains("/containers/prune") {
            prune_response(
                &dir,
                r#"{"ContainersDeleted":["ctrdead"],"SpaceReclaimed":4096}"#,
            )
        } else if request_line.contains("/images/prune") {
            prune_response(
                &dir,
                r#"{"ImagesDeleted":[{"Untagged":"web:old","Deleted":"sha256:imgold","Size":1024}],"SpaceReclaimed":1024}"#,
            )
        } else if request_line.contains("/volumes/prune") {
            prune_response(
                &dir,
                r#"{"VolumesDeleted":["volgone"],"SpaceReclaimed":2048}"#,
            )
        } else if request_line.contains("/networks/prune") {
            prune_response(&dir, r#"{"NetworksDeleted":["netgone"]}"#)
        } else if request_line.contains("/build/prune") {
            prune_response(
                &dir,
                r#"{"CachesDeleted":["sha256:cachebb"],"SpaceReclaimed":512}"#,
            )
        } else if request_line.contains("/networks") {
            // The disk page's networks summary — both snapshot paths
            // read it here (df never mentions networks).
            ("HTTP/1.1 200 OK", networks_list_body())
        } else if request_line.contains("/volumes") {
            if dir.join("vol-options").exists() {
                // The disk fallback's prune-eligibility fixture: includes
                // volumes the daemon's prune never removes.
                ("HTTP/1.1 200 OK", volumes_with_options_body())
            } else {
                ("HTTP/1.1 200 OK", volumes_list_body())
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

    /// Serves a container logs follow-stream, like the real daemon does:
    /// a 200 with the multiplexed content-type (which bollard trusts
    /// unconditionally — no inspect fallback needed), the container's
    /// canned history as multiplexed frames, then the connection held
    /// open. One line is deliberately split across two frames, so the
    /// hub's line buffering across chunk boundaries is exercised.
    ///
    /// The hold loop drips a zero-length frame every second — a keepalive
    /// that also fails once the client has hung up, ending the task with
    /// the connection.
    ///
    /// Like the daemon, the request's `tail` decides the history: `tail=0`
    /// (the hub's re-attach of an already-tailed container) gets follow-only
    /// — no history frames — which is what lets the tests observe that a
    /// restart doesn't re-inject it.
    async fn serve_container_logs(mut stream: tokio::net::UnixStream, request_line: &str) {
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: application/vnd.docker.multiplexed-stream\r\n\r\n";
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        // [stream type, 3 zero bytes, payload length BE]: type 1 is
        // stdout, type 2 stderr (as in the Docker Engine API).
        let frames: [(u8, &str); 4] = [
            (1, "fake log line\n"),
            (2, "fake stderr note\n"),
            (1, "fake split "),
            (1, "line two\n"),
        ];
        if !request_line.contains("tail=0") {
            for (kind, payload) in frames {
                let mut frame = vec![kind, 0, 0, 0];
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(payload.as_bytes());
                if stream.write_all(&frame).await.is_err() {
                    return;
                }
            }
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let keepalive = vec![1u8, 0, 0, 0, 0, 0, 0, 0];
            if stream.write_all(&keepalive).await.is_err() {
                return;
            }
        }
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
                // The disk page's networks summary reads the attachment
                // from here — the network the running container sits on.
                "NetworkSettings": {
                    "Networks": {
                        "netkeep": {"IPAddress": "172.20.0.2"},
                    },
                },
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

    /// The disk page's df fixture: a modern daemon (API >= 1.52) answering
    /// `GET /system/df` with usage summaries plus the item arrays. Two
    /// images (one tagged and used, one dangling), two containers (one
    /// running, one exited with a writable layer), two volumes (one
    /// referenced, one not), two build-cache records (one in use).
    fn df_body() -> String {
        json!({
            "LayersSize": 0,
            "ImageUsage": {
                "TotalCount": 2,
                "ActiveCount": 1,
                "Reclaimable": 100,
                "TotalSize": 300,
                "Items": [
                    {
                        "Id": "sha256:imgaa",
                        "RepoTags": ["web:latest"],
                        "Created": 1700000000i64,
                        "Size": 200,
                        "SharedSize": 0,
                        "Containers": 1,
                        "Labels": {"com.docker.compose.project": "faketest"},
                    },
                    {
                        "Id": "sha256:imgbb",
                        "RepoTags": null,
                        "Created": 1700000001i64,
                        "Size": 100,
                        "SharedSize": 0,
                        "Containers": 0,
                        "Labels": {},
                    },
                ],
            },
            "ContainerUsage": {
                "TotalCount": 2,
                "ActiveCount": 1,
                "Items": [
                    {
                        "Id": "ctrweb",
                        "Names": ["/ctrweb"],
                        "Image": "web:latest",
                        "State": "running",
                        "Status": "Up 2 seconds",
                        "Created": 1700000002i64,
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
                        "Created": 1700000003i64,
                        "SizeRw": 512,
                        "Labels": {
                            "com.docker.compose.project": "faketest",
                            "com.docker.compose.service": "db",
                        },
                    },
                ],
            },
            "VolumeUsage": {
                "TotalCount": 2,
                "ActiveCount": 1,
                "Reclaimable": 2048,
                "TotalSize": 3072,
                "Items": [
                    {
                        "Name": "volkeep",
                        "Driver": "local",
                        "Mountpoint": "/var/lib/docker/volumes/volkeep/_data",
                        "CreatedAt": "2025-01-01T00:00:00Z",
                        "Labels": {
                            "com.docker.compose.project": "faketest",
                            "com.docker.compose.volume": "data",
                        },
                        "UsageData": {"RefCount": 1, "Size": 1024},
                    },
                    {
                        "Name": "volgone",
                        "Driver": "local",
                        "Mountpoint": "/var/lib/docker/volumes/volgone/_data",
                        "CreatedAt": "2025-01-02T00:00:00Z",
                        "Labels": {},
                        "UsageData": {"RefCount": 0, "Size": 2048},
                    },
                ],
            },
            "BuildCacheUsage": {
                "TotalCount": 2,
                "ActiveCount": 1,
                "TotalSize": 640,
                "Items": [
                    {
                        "ID": "sha256:cacheaa",
                        "Type": "moebius",
                        "Description": "in-use record",
                        "InUse": true,
                        "Shared": false,
                        "Size": 128,
                        "CreatedAt": "2025-01-03T00:00:00Z",
                        "LastUsedAt": "2025-01-04T00:00:00Z",
                        "UsageCount": 3,
                    },
                    {
                        "ID": "sha256:cachebb",
                        "Type": "moebius",
                        "Description": "stale record",
                        "InUse": false,
                        "Shared": false,
                        "Size": 512,
                        "CreatedAt": "2025-01-03T00:00:00Z",
                        "LastUsedAt": null,
                        "UsageCount": 0,
                    },
                ],
            },
        })
        .to_string()
    }

    /// The legacy df fixture: a daemon older than API 1.52 answers with
    /// only the legacy item arrays. The typed client models just the
    /// `*Usage` aggregates and drops the rest, so the snapshot sees an
    /// all-`None` response and falls back to the list endpoints.
    fn legacy_df_body() -> String {
        json!({
            "LayersSize": 0,
            "Images": [],
            "Containers": [],
            "Volumes": [],
            "BuildCache": [],
        })
        .to_string()
    }

    /// The `GET /images/json` fixture for the legacy fallback: the same
    /// two images as [`df_body`], in the list shape (`SharedSize: -1` is
    /// the daemon's "not computed").
    fn images_list_body() -> String {
        json!([
            {
                "Id": "sha256:imgaa",
                "ParentId": "",
                "RepoTags": ["web:latest"],
                "RepoDigests": [],
                "Created": 1700000000i64,
                "Size": 200,
                "SharedSize": -1,
                "Labels": {"com.docker.compose.project": "faketest"},
                "Containers": 1,
            },
            {
                "Id": "sha256:imgbb",
                "ParentId": "",
                "RepoTags": [],
                "RepoDigests": [],
                "Created": 1700000001i64,
                "Size": 100,
                "SharedSize": -1,
                "Labels": {},
                "Containers": 0,
            },
        ])
        .to_string()
    }

    /// The `GET /volumes` fixture for the legacy fallback: the same two
    /// volumes as [`df_body`], minus `UsageData` — the real daemon never
    /// populates it here, which is exactly why the fallback counts the
    /// containers' mounts instead.
    fn volumes_list_body() -> String {
        json!({
            "Volumes": [
                {
                    "Name": "volkeep",
                    "Driver": "local",
                    "Mountpoint": "/var/lib/docker/volumes/volkeep/_data",
                    "CreatedAt": "2025-01-01T00:00:00Z",
                    "Labels": {
                        "com.docker.compose.project": "faketest",
                        "com.docker.compose.volume": "data",
                    },
                    "Scope": "local",
                    "Options": {},
                },
                {
                    "Name": "volgone",
                    "Driver": "local",
                    "Mountpoint": "/var/lib/docker/volumes/volgone/_data",
                    "CreatedAt": "2025-01-02T00:00:00Z",
                    "Labels": {},
                    "Scope": "local",
                    "Options": {},
                },
            ],
            "Warnings": [],
        })
        .to_string()
    }

    /// The `GET /volumes` fixture for the `vol-options` marker: the same
    /// two volumes plus a local one with mount options and a non-local
    /// one. The daemon's prune never removes either kind — even with
    /// `all` — so the disk page must not claim them as prunable.
    fn volumes_with_options_body() -> String {
        json!({
            "Volumes": [
                {
                    "Name": "volkeep",
                    "Driver": "local",
                    "Mountpoint": "/var/lib/docker/volumes/volkeep/_data",
                    "CreatedAt": "2025-01-01T00:00:00Z",
                    "Labels": {
                        "com.docker.compose.project": "faketest",
                        "com.docker.compose.volume": "data",
                    },
                    "Scope": "local",
                    "Options": {},
                },
                {
                    "Name": "volgone",
                    "Driver": "local",
                    "Mountpoint": "/var/lib/docker/volumes/volgone/_data",
                    "CreatedAt": "2025-01-02T00:00:00Z",
                    "Labels": {},
                    "Scope": "local",
                    "Options": {},
                },
                {
                    "Name": "volmounted",
                    "Driver": "local",
                    "Mountpoint": "/var/lib/docker/volumes/volmounted/_data",
                    "CreatedAt": "2025-01-03T00:00:00Z",
                    "Labels": {},
                    "Scope": "local",
                    "Options": {"device": "/srv/data", "type": "none", "o": "bind"},
                },
                {
                    "Name": "voltmpfs",
                    "Driver": "tmpfs",
                    "Mountpoint": "",
                    "CreatedAt": "2025-01-04T00:00:00Z",
                    "Labels": {},
                    "Scope": "local",
                    "Options": {},
                },
            ],
            "Warnings": [],
        })
        .to_string()
    }

    /// The `GET /networks` fixture for the disk page's networks summary
    /// (both snapshot paths read it): the two built-in networks, one
    /// network the running container is attached to, and one nothing is
    /// attached to. The attachment itself comes from the container list
    /// (`GET /networks` never populates its own) — see
    /// [`running_list_body`].
    fn networks_list_body() -> String {
        json!([
            {
                "Name": "bridge",
                "Id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "Created": "2024-12-01T00:00:00Z",
                "Driver": "bridge",
                "Scope": "local",
            },
            {
                "Name": "host",
                "Id": "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "Created": "2024-12-01T00:00:00Z",
                "Driver": "host",
                "Scope": "local",
            },
            {
                "Name": "netkeep",
                "Id": "2123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "Created": "2025-01-01T00:00:00Z",
                "Driver": "bridge",
                "Scope": "local",
                "Labels": {"com.docker.compose.project": "faketest"},
            },
            {
                "Name": "netgone",
                "Id": "3123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "Created": "2025-01-02T00:00:00Z",
                "Driver": "bridge",
                "Scope": "local",
                "Labels": {},
            },
        ])
        .to_string()
    }

    /// The running list with `ctrweb` mounting the `volkeep` volume — the
    /// disk fallback's reference-count source (the `with-mounts` marker).
    /// The exited container carries a writable-layer size, which the real
    /// daemon reports once the list is requested with `size=1` — the
    /// fallback's only container-size source.
    fn running_mounts_list_body() -> String {
        json!([
            {
                "Id": "ctrweb",
                "Names": ["/ctrweb"],
                "Image": "web:latest",
                "State": "running",
                "Status": "Up 2 seconds",
                "NetworkSettings": {
                    "Networks": {
                        "netkeep": {"IPAddress": "172.20.0.2"},
                    },
                },
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "web",
                },
                "Mounts": [
                    {
                        "Type": "volume",
                        "Name": "volkeep",
                        "Source": "/var/lib/docker/volumes/volkeep/_data",
                        "Destination": "/data",
                        "Driver": "local",
                        "Mode": "rw",
                        "RW": true,
                    },
                ],
            },
            {
                "Id": "ctrdb",
                "Names": ["/ctrdb"],
                "Image": "db:latest",
                "State": "exited",
                "Status": "Exited (0) a minute ago",
                "SizeRw": 777,
                "Labels": {
                    "com.docker.compose.project": "faketest",
                    "com.docker.compose.service": "db",
                },
            },
        ])
        .to_string()
    }

    /// Answers one of the prune endpoints: `prune-fail` makes the daemon
    /// reject every one of them (500), otherwise the canned report goes
    /// out. The per-target reports mirror the daemon's shapes — image
    /// deletions carry both the untagged and the deleted id, as the real
    /// endpoint does.
    fn prune_response(dir: &Path, ok_body: &str) -> (&'static str, String) {
        if dir.join("prune-fail").exists() {
            (
                "HTTP/1.1 500 Internal Server Error",
                r#"{"message":"fake prune failure"}"#.to_string(),
            )
        } else {
            ("HTTP/1.1 200 OK", ok_body.to_string())
        }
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
        /// Marker file the fake's compose `ps -q` probe *fallback* checks
        /// (the Engine API answers the probes natively when it's there):
        /// whether the stack has (running) containers.
        qfile: PathBuf,
        /// Marker file that makes the fake's stack actions exit 1.
        failfile: PathBuf,
        /// Marker file that makes the fake's stack actions emit progress
        /// lines with pauses between them (inline-action-output tests).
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
            let slowfile = tmp.path().join("slow-action");
            let fake = write_fake_compose(tmp.path(), &log_path, &qfile, &failfile, &slowfile);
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
                slowfile,
                docker,
                _tmp: tmp,
            }
        }

        /// A harness without an engine: the status endpoints 503, but the
        /// log hub still works (action output flows; there are just no
        /// container logs to fetch).
        fn without_engine() -> Self {
            let mut h = Self::new();
            // Replace the state with an engine-less twin; the router is
            // rebuilt against it.
            let tmp = &h._tmp;
            let stacks_dir = tmp.path().join("stacks");
            let fake =
                write_fake_compose(tmp.path(), &h.log_path, &h.qfile, &h.failfile, &h.slowfile);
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

        /// Creates the marker file that makes the fake's compose `ps -q`
        /// probe fallback report containers, as if the stack had been
        /// started. Only the engine-less harness reaches it — with an
        /// engine, the probes read the Engine API fixture instead (see
        /// [`FakeDocker::mark`]: `no-containers`, `stopped`).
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
        /// pull or build, so the inline action output in the log stream can
        /// be observed mid-action.
        fn mark_slow(&self) {
            std::fs::write(&self.slowfile, "1").unwrap();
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

    /// Opens the stack's log stream, returning the response parts without
    /// buffering the body: the stream never ends on its own, so
    /// [`Harness::send`] (which collects the whole body) would hang on it.
    async fn open_logs(h: &Harness, query: &str) -> (StatusCode, HeaderMap, Body) {
        open_logs_with(h, query, &[]).await
    }

    /// [`open_logs`] with extra request headers — the reconnect test sends
    /// `Last-Event-ID` the way a browser's `EventSource` does.
    async fn open_logs_with(
        h: &Harness,
        query: &str,
        extra: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Body) {
        let uri = format!("/api/stacks/faketest/logs{query}");
        let res = h
            .router
            .clone()
            .oneshot(request(Method::GET, &uri, "", extra))
            .await
            .expect("router call");
        let status = res.status();
        let headers = res.headers().clone();
        (status, headers, res.into_body())
    }

    /// The accumulated stream text without its `id:` lines: tests match on
    /// the event/data frames, and the ids get their own exercises (the hub's
    /// unit tests, the reconnect flow).
    fn strip_id_lines(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for line in s.lines() {
            if line.starts_with("id: ") {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// Reads a streaming SSE body chunk by chunk until `done` sees the
    /// accumulated text (minus the `id:` lines — see [`strip_id_lines`])
    /// return true, then returns it. Panics if the stream ends or stays
    /// quiet for 10 s before `done` fires — either means the awaited frame
    /// never arrived.
    async fn read_sse_until(body: Body, done: impl Fn(&str) -> bool) -> String {
        let mut stream = body.into_data_stream();
        let mut acc = String::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            if done(&strip_id_lines(&acc)) {
                return strip_id_lines(&acc);
            }
            tokio::select! {
                chunk = stream.next() => {
                    match chunk {
                        Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                        Some(Err(e)) => panic!("log stream errored: {e}"),
                        None => panic!("log stream ended before its frames arrived; got: {acc}"),
                    }
                }
                () = &mut deadline => panic!("log stream went quiet; got: {acc}"),
            }
        }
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
        // The self-awareness fields are always part of the payload — null
        // when dockrs's own container can't be resolved (as here: the fake
        // daemon's fixture containers don't match this machine's identity).
        assert!(v.get("self_stack").is_some_and(Value::is_null));
        assert!(v.get("self_service").is_some_and(Value::is_null));
    }

    #[tokio::test]
    async fn health_is_503_while_a_self_update_is_in_flight() {
        let h = Harness::new();
        // The window: once a handoff happened, this instance is the one
        // about to be replaced — clients waiting for dockrs must ignore it.
        h.state
            .begin_self_update("dockrs-selfupdate-test".to_string());
        let (status, _, body) = h.send(request(Method::GET, "/api/health", "", &[])).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "self-update in progress");

        // Ending it for a *different* chaperone changes nothing (a stale
        // watcher must not clear a newer update's flag).
        h.state.end_self_update("some-other-chaperone");
        let (status, _, _) = h.send(request(Method::GET, "/api/health", "", &[])).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        // The matching chaperone finishes (the no-op case): the flag
        // clears and health answers normally again.
        h.state.end_self_update("dockrs-selfupdate-test");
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
    async fn pwa_assets_serve_with_their_types() {
        // The head links the manifest and the icons; a missing route or a
        // wrong content type would make the browser ignore them silently,
        // so pin them down here (PNGs by signature, the manifest by name).
        let h = Harness::new();
        for (path, mime) in [
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/apple-touch-icon.png", "image/png"),
            ("/icon-192.png", "image/png"),
            ("/icon-512.png", "image/png"),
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
            if path.ends_with(".png") {
                assert!(
                    body.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
                    "{path}: missing the PNG signature"
                );
            } else {
                assert!(
                    String::from_utf8_lossy(&body).contains("\"dockrs\""),
                    "{path}: unexpected content"
                );
            }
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

    /// A self-update in flight replaces this very process, so any action
    /// dispatched during that window would have its compose subprocess — a
    /// child of this process — killed mid-flight by the recreate, possibly
    /// leaving its stack half-applied. The job guard refuses it instead of
    /// letting it die half-done; once the update settles (the flag clears),
    /// the same action goes through.
    #[tokio::test]
    async fn actions_are_refused_while_a_self_update_is_in_flight() {
        let h = Harness::new();
        // Mark a self-update as in flight (its chaperone is running).
        h.state
            .begin_self_update("dockrs-selfupdate-test".to_string());

        // Dispatch a regular action; the job is still created...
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

        // ...but it ends `failed` with an explanatory message...
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "failed", "the guard should refuse the job");
        assert!(
            final_job["output"]
                .as_str()
                .unwrap()
                .contains("restarting to apply an update"),
            "unexpected output: {final_job}"
        );

        // ...and compose is never invoked — the action did not run at all.
        assert!(
            h.invocations().is_empty(),
            "the guarded action must not reach compose, got {:?}",
            h.invocations()
        );

        // Once the self-update settles and the flag clears, the same action
        // runs normally.
        h.state.end_self_update("dockrs-selfupdate-test");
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
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(
            status_value, "ok",
            "the action should run once the flag clears: {final_job}"
        );
        assert!(
            h.invocations()
                .iter()
                .any(|i| i.contains("--project-name faketest")),
            "expected the action to reach compose after the flag cleared"
        );
    }

    /// `docker compose restart` exits 0 doing nothing when the project has
    /// no containers at all, so restart must probe first and `up -d` a
    /// stack that has never been started. The probe is native: one Engine
    /// API list, no compose process.
    #[tokio::test]
    async fn restart_starts_a_stack_that_has_never_been_up() {
        let h = Harness::new();
        // The Engine reports no containers for the stack: never been up.
        h.docker.mark("no-containers");
        let job = run_action_ok(&h, "restart").await;
        let output = job["output"].as_str().unwrap();
        assert!(
            output.contains("nothing to restart"),
            "unexpected output: {output}"
        );
        assert!(output.contains("up -d"), "unexpected output: {output}");

        let invocations = h.invocations();
        assert!(
            h.docker
                .log()
                .iter()
                .any(|l| l.contains("/containers/json")),
            "the probe should be a native Engine list: {:?}",
            h.docker.log()
        );
        assert!(
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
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

    /// A stack that has containers takes the plain `restart` path. The
    /// default Engine fixture reports the stack's containers, so the
    /// native probe answers without spawning compose.
    #[tokio::test]
    async fn restart_restarts_a_stack_with_containers() {
        let h = Harness::new();
        let job = run_action_ok(&h, "restart").await;
        assert_eq!(job["output"].as_str().unwrap(), "ok");

        let invocations = h.invocations();
        assert!(
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
        );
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

    /// Update on a stack with nothing running must pull the fresh images
    /// but never start containers: the native probe reports nothing up,
    /// so the action stops after the pull and says so — `up -d` would
    /// otherwise create and start the stack (the pre-fix behavior).
    #[tokio::test]
    async fn update_pulls_but_never_starts_a_stopped_stack() {
        let h = Harness::new();
        // The Engine reports the stack's containers exited: nothing is
        // running.
        h.docker.mark("stopped");
        let job = run_action_ok(&h, "update").await;
        let output = job["output"].as_str().unwrap();
        assert!(output.contains("pull:"), "unexpected output: {output}");
        assert!(
            output.contains("nothing running"),
            "the output must explain why nothing was started: {output}"
        );

        let invocations = h.invocations();
        assert!(
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
        );
        assert!(
            invocations.iter().any(|i| i.ends_with("pull")),
            "expected a `pull` invocation, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains("up -d")),
            "a stopped stack must not be brought up: {invocations:?}"
        );
    }

    /// The pull-only path's explanation streams into the log pane as an
    /// action line: the note is the whole story of why nothing was started,
    /// and the job output (its only other home) is no longer where the UI
    /// looks. The stream is open before the action starts, so this is the
    /// live path.
    #[tokio::test]
    async fn update_pull_only_note_streams_into_the_log_pane() {
        let h = Harness::new();
        // The Engine reports nothing running, so the update takes the
        // pull-only path.
        h.docker.mark("stopped");
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);

        let (status, _, post) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/update",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&post).unwrap();
        let id = job["id"].as_u64().unwrap();

        // The note arrives as an action frame, after the pull's own lines.
        let s = read_sse_until(body, |acc| {
            acc.contains("event: action\ndata: (nothing running — images refreshed; the next start will use them)")
        })
        .await;
        let pulled = s
            .find("event: action\ndata: ok")
            .expect("the pull's output should stream too");
        let noted = s
            .find("event: action\ndata: (nothing running")
            .expect("the note should stream");
        assert!(
            pulled < noted,
            "the note must follow the pull's output: {s}"
        );

        let (job_status, _) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "ok");
    }

    /// Update on a running stack keeps the full path: pull, then
    /// `up -d --build --remove-orphans` to apply the fresh images.
    #[tokio::test]
    async fn update_applies_to_a_running_stack() {
        let h = Harness::new();
        // The default Engine fixture has the stack running.
        let job = run_action_ok(&h, "update").await;
        let output = job["output"].as_str().unwrap();
        assert!(
            output.contains("--- up -d --build ---"),
            "unexpected output: {output}"
        );

        let invocations = h.invocations();
        assert!(
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
        );
        assert!(
            invocations.iter().any(|i| i.ends_with("pull")),
            "expected a `pull` invocation, got {invocations:?}"
        );
        assert!(
            invocations
                .iter()
                .any(|i| i.contains("up -d --build --remove-orphans")),
            "expected the `up -d --build` apply step, got {invocations:?}"
        );
    }

    /// The pull-only path owns the job's result: a failing pull fails
    /// the job with the command's diagnostic (there is no `up -d` step
    /// to mask it).
    #[tokio::test]
    async fn update_pull_only_path_reports_pull_failures() {
        let h = Harness::new();
        h.mark_action_fails();
        // The Engine reports nothing running either, so the pull is the
        // whole action.
        h.docker.mark("stopped");
        let (status, _, body) = h
            .send(request(
                Method::POST,
                "/api/stacks/faketest/update",
                "",
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let job: Value = serde_json::from_slice(&body).unwrap();
        let id = job["id"].as_u64().unwrap();
        let (status_value, final_job) = wait_for_job(&h, id).await;
        assert_eq!(status_value, "failed", "job should fail: {final_job}");
        let output = final_job["output"].as_str().unwrap();
        assert!(
            output.contains("error while applying fake changes"),
            "the pull's diagnostic must reach the job: {output}"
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

    /// Per-service restart on a service with containers probes first (a
    /// native Engine list, filtered by the service label) and takes the
    /// plain `restart <svc>` path — no `up` fallback.
    #[tokio::test]
    async fn service_restart_restarts_a_service_with_containers() {
        let h = Harness::new();
        // The default Engine fixture has the `web` service running.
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
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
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
        // The Engine reports no containers at all: never been up.
        h.docker.mark("no-containers");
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
            !invocations.iter().any(|i| i.contains("ps -q")),
            "the probe must not spawn compose: {invocations:?}"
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

    /// Without an engine the restart probe falls back to compose `ps -q
    /// --all` — the pre-native behavior — so the branch decision still
    /// works on an engine-less host (action output flows, there are just
    /// no native probes to make).
    #[tokio::test]
    async fn restart_falls_back_to_the_compose_probe_without_an_engine() {
        let h = Harness::without_engine();
        h.mark_has_containers();
        let job = run_action_ok(&h, "restart").await;
        assert_eq!(job["output"].as_str().unwrap(), "ok");

        let invocations = h.invocations();
        assert!(
            invocations.iter().any(|i| i.ends_with("ps -q --all")),
            "the engine-less fallback must probe via compose, got {invocations:?}"
        );
        assert!(
            invocations.iter().any(|i| i.contains(" restart")),
            "expected a `restart` invocation, got {invocations:?}"
        );
        assert!(
            !invocations.iter().any(|i| i.contains("up -d")),
            "containers exist per the fallback probe: {invocations:?}"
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

    /// A *failing* `compose config` — what a broken compose file looks like
    /// to the collector — must not re-spawn the process on every pass: the
    /// failure is negatively cached per fingerprint and retried only after
    /// the backoff window, but never when the files change (a fix must not
    /// wait out the window).
    #[tokio::test]
    async fn failed_config_loads_back_off_instead_of_respawning_forever() {
        let h = Harness::new();
        // A compose stand-in that logs every invocation and fails.
        let spawns = h._tmp.path().join("broken-spawns.log");
        let script = h._tmp.path().join("broken-compose.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' config >> '{}'\nexit 1\n",
                spawns.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        h.state.set_compose(stacks::ComposeCmd::new(
            script.to_str().unwrap(),
            Vec::new(),
            "v9.9.9-broken",
        ));
        let spawn_count = || {
            std::fs::read_to_string(&spawns)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // First pass: the spawn happens, fails, and the failure is recorded
        // against the current fingerprint.
        h.collect().await;
        assert_eq!(spawn_count(), 1);

        // Immediately after: the defined cache still misses (the failure is
        // not cached as definitions), but the backoff suppresses the
        // re-spawn — the pass runs without touching compose at all.
        h.collect().await;
        h.collect().await;
        assert_eq!(spawn_count(), 1, "the backoff must suppress the retry");

        // Expired window: the retry proceeds — and failing again restarts
        // the backoff.
        h.state.config_fail_backoff_ms.store(0, Ordering::Relaxed);
        h.collect().await;
        assert_eq!(spawn_count(), 2);

        // Fingerprint-scoped: with the full window back in effect, editing
        // the compose files must clear the backoff, so a fix is picked up
        // on the very next pass instead of waiting it out.
        h.state
            .config_fail_backoff_ms
            .store(CONFIG_FAIL_BACKOFF_MS, Ordering::Relaxed);
        std::fs::write(h.stack_dir.join("compose.yml"), "services:\n  web:\n").unwrap();
        h.collect().await;
        assert_eq!(spawn_count(), 3, "a compose edit must clear the backoff");
    }

    /// A burst of config-cache misses (cold start, or a `touch` across the
    /// whole tree) must not spawn one compose process per stack at once:
    /// the loads run with bounded parallelism — overlapping, but never past
    /// the cap.
    #[tokio::test]
    async fn config_loads_run_with_bounded_parallelism() {
        let h = Harness::new();
        // Eight more stacks, so one sampling pass fans out over nine
        // cold misses.
        let stacks_dir = h._tmp.path().join("stacks");
        for i in 0..8 {
            let dir = stacks_dir.join(format!("s{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("compose.yml"), "services:\n  web:\n").unwrap();
        }
        // A slow compose that brackets each run with a start/end event;
        // the failure is fine — only the concurrency is measured.
        let events = h._tmp.path().join("config-events.log");
        let script = h._tmp.path().join("slow-compose.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 's\\n' >> '{}'\nsleep 0.3\nprintf 'e\\n' >> '{}'\nexit 1\n",
                events.display(),
                events.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        h.state.set_compose(stacks::ComposeCmd::new(
            script.to_str().unwrap(),
            Vec::new(),
            "v9.9.9-slow",
        ));

        // One sampling pass over all nine stacks: every one a miss.
        let found = h.state.discover();
        assert_eq!(found.len(), 9);
        sample_statuses_with(&h.state, &found, Arc::new(Vec::new())).await;

        // Concurrency from the interleaved start/end log: genuinely
        // parallel (a serialized regression would show depth 1), but never
        // past the cap.
        let mut depth = 0i32;
        let mut max = 0;
        for line in std::fs::read_to_string(&events).unwrap().lines() {
            if line == "s" {
                depth += 1;
                max = max.max(depth);
            } else {
                depth -= 1;
            }
        }
        assert!(
            max <= MAX_CONFIG_LOADS as i32,
            "parallelism exceeded the cap: {max}"
        );
        assert!(max >= 2, "loads must actually overlap, saw depth {max}");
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

    /// The logs endpoint rejects a `?service=` value that can't name a
    /// service — a flag (`-`-prefixed), the empty string, or anything
    /// outside compose's service-name charset — with a 400. The stream
    /// itself never touches compose (container logs come from the Engine
    /// API), so a valid name simply opens the hub's stream.
    #[tokio::test]
    async fn logs_endpoint_rejects_invalid_service_names() {
        let h = Harness::new();
        // Percent-encoded where the charset rules demand it (a raw space
        // would break the request line itself).
        for bad in [
            "--help", // would be read as one of the Engine's own flags
            "-f",
            "",            // empty: not a service name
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

        // A valid name opens the stream (200, event-stream) — and compose
        // is still never invoked: the hub fetches container logs from the
        // Engine API, not from compose.
        let (status, headers, body) = open_logs(&h, "?service=web").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
        drop(body);
        assert!(
            h.invocations().is_empty(),
            "logs must never invoke compose: {:?}",
            h.invocations()
        );

        // An unknown stack is a 404 — no hub is created for it.
        let res = h
            .router
            .clone()
            .oneshot(request(
                Method::GET,
                "/api/stacks/nosuchstack/logs",
                "",
                &[],
            ))
            .await
            .expect("router call");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// The stream carries the container's stdout as `data:` lines and its
    /// stderr as named `event: stderr` frames, and reassembles a line the
    /// daemon split across two frames — the hub buffers per stream, so a
    /// chunk boundary never corrupts (or duplicates) a line.
    #[tokio::test]
    async fn logs_stream_forwards_container_stdout_and_stderr() {
        let h = Harness::new();
        let (status, headers, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
        // The split line is the last of the fake's canned history; once it
        // arrives (reassembled), everything before it has too.
        let s = read_sse_until(body, |acc| acc.contains("data: fake split line two\n\n")).await;
        assert!(s.contains("data: fake log line\n\n"), "{s}");
        assert!(
            s.contains("event: stderr\ndata: fake stderr note\n\n"),
            "{s}"
        );
        // Emission order is preserved: stdout, stderr, then the split line.
        let out_at = s.find("data: fake log line").unwrap();
        let err_at = s.find("event: stderr").unwrap();
        let split_at = s.find("data: fake split line two").unwrap();
        assert!(out_at < err_at && err_at < split_at, "{s}");
    }

    /// One fetch per stack, however many clients watch: the Engine's logs
    /// endpoint is hit exactly once per running container, and a client
    /// that connects after the history is buffered is seeded from the
    /// shared ring instead of triggering a second fetch.
    #[tokio::test]
    async fn logs_stream_shares_one_ring_across_clients() {
        let h = Harness::new();
        // First client: drives the supervisor's rescan and the (single)
        // fetcher for the one running container.
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        let a = read_sse_until(body, |acc| acc.matches("data: ").count() >= 3).await;
        assert!(a.contains("data: fake log line\n\n"), "{a}");

        // Second client: the ring already holds the history, so its seed
        // carries the same lines — no second Engine request.
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        let b = read_sse_until(body, |acc| acc.matches("data: ").count() >= 3).await;
        assert!(b.contains("data: fake log line\n\n"), "{b}");
        assert!(
            b.contains("event: stderr\ndata: fake stderr note\n\n"),
            "{b}"
        );

        // Exactly one logs request — for the running container, and none
        // for the exited one (no fetcher for it).
        let logs_requests: Vec<String> = h
            .docker
            .log()
            .into_iter()
            .filter(|l| l.contains("/logs"))
            .collect();
        assert_eq!(logs_requests.len(), 1, "{logs_requests:?}");
        assert!(logs_requests[0].contains("ctrweb"), "{logs_requests:?}");
    }

    /// The per-connection `?service=` filter: container lines carry their
    /// service from the Engine's labels, so a filtered stream sees only its
    /// service's copy of the (identically-worded) fake output, while an
    /// unfiltered stream sees both containers'.
    #[tokio::test]
    async fn logs_stream_service_filter_passes_only_that_service() {
        let h = Harness::new();
        // Both containers running: each gets a fetcher, and each pushes the
        // same canned lines (labelled with its own service).
        h.docker.mark("starting");
        let (status, _, body) = open_logs(&h, "?service=web").await;
        assert_eq!(status, StatusCode::OK);
        let filtered = read_sse_until(body, |acc| acc.matches("data: ").count() >= 3).await;
        // Exactly one copy of each line — the web container's; the db
        // container's identical lines are filtered out.
        assert_eq!(
            filtered.matches("data: fake log line").count(),
            1,
            "{filtered}"
        );
        assert_eq!(
            filtered
                .matches("event: stderr\ndata: fake stderr note")
                .count(),
            1,
            "{filtered}"
        );

        // An unfiltered stream on the same hub sees both copies.
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        let all = read_sse_until(body, |acc| acc.matches("data: ").count() >= 6).await;
        assert_eq!(all.matches("data: fake log line").count(), 2, "{all}");
        assert_eq!(
            all.matches("event: stderr\ndata: fake stderr note").count(),
            2,
            "{all}"
        );
    }

    /// Action output renders inline in the log stream: the action's compose
    /// lines arrive as `event: action` frames in emission order,
    /// interleaved with the container logs — no separate strip, no
    /// polling. The stream is open before the action starts, so this is the
    /// live path, not a replay.
    #[tokio::test]
    async fn logs_stream_shows_action_output_inline() {
        let h = Harness::new();
        h.mark_slow();
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);

        // Run a slow action while the stream is open.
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

        // The progress lines arrive as action frames as they're emitted...
        let s = read_sse_until(body, |acc| {
            acc.contains("event: action\ndata: Extracting fake layer")
        })
        .await;
        let l1 = s.find("event: action\ndata: Pulling fake layer 1").unwrap();
        let l2 = s.find("event: action\ndata: Pulling fake layer 2").unwrap();
        let l3 = s
            .find("event: action\ndata: Extracting fake layer")
            .unwrap();
        assert!(l1 < l2 && l2 < l3, "{s}");

        // ...and the job still finishes ok (the inline output is
        // best-effort; the job's own result is authoritative).
        let (job_status, _) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "ok");
    }

    /// A failing action's diagnostic streams into the log as an action line
    /// while the stream is open — the failure is visible where the user is
    /// looking, without a toast or a reopen.
    #[tokio::test]
    async fn logs_stream_shows_action_failure_inline() {
        let h = Harness::new();
        h.mark_action_fails();
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);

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

        // The diagnostic (compose's stderr) arrives as an action frame...
        let s = read_sse_until(body, |acc| {
            acc.contains("event: action\ndata: fake-compose: error while applying fake changes")
        })
        .await;
        // ...while the job still reaches its terminal (failed) state.
        let (job_status, final_job) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "failed");
        assert!(
            final_job["output"]
                .as_str()
                .unwrap()
                .contains("error while applying fake changes"),
            "{final_job}"
        );
        assert!(s.contains("event: action"), "{s}");
    }

    /// Without an engine the hub still streams: there are no container logs
    /// to fetch, but action output flows — the logs endpoint no longer
    /// depends on compose or the engine being reachable.
    #[tokio::test]
    async fn logs_stream_works_without_an_engine() {
        let h = Harness::without_engine();
        let (status, headers, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");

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
        let s = read_sse_until(body, |acc| acc.contains("event: action\ndata: ok")).await;
        assert!(s.contains("event: action\ndata: ok"), "{s}");
        let (job_status, _) = wait_for_job(&h, id).await;
        assert_eq!(job_status, "ok");
        // No engine: no container logs were fetched.
        assert!(
            h.docker.log().iter().all(|l| !l.contains("/logs")),
            "{:?}",
            h.docker.log()
        );
    }

    /// A restarted container must not re-flood the stream with its history.
    /// The hub injects a container's history once per generation (the first
    /// attach tails it in; a re-attach after the container comes back up
    /// follows only fresh lines). Re-tailing on every re-attach would push
    /// the same lines into the ring — and into every open pane — a second
    /// time on each restart, burying everything else under a wall of stale
    /// output.
    #[tokio::test]
    async fn reattaching_a_tailed_container_does_not_reflood_its_history() {
        let h = Harness::new();
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();

        // First attach: the container's history streams into the ring once.
        let mut acc = String::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            if acc.contains("fake split line two") {
                break;
            }
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                    Some(Err(e)) => panic!("log stream errored: {e}"),
                    None => panic!("log stream ended before the history arrived; got: {acc}"),
                },
                () = &mut deadline => panic!("the history never arrived; got: {acc}"),
            }
        }
        assert_eq!(
            acc.matches("fake log line").count(),
            1,
            "the first attach injects the history once: {acc}"
        );

        // The stack stops and comes back up. The marker plus a notify stand
        // in for what the supervisor observes on its own: the first rescan
        // cancels the fetcher (nothing running), the second spawns its
        // replacement — which must follow only fresh lines.
        h.mark_stopped();
        h.state.hub("faketest").notify_changed();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await; // the cancel lands
        h.docker.unmark("stopped");
        h.state.hub("faketest").notify_changed();

        // The fake drips nothing but zero-length keepalives after a
        // follow-only attach, so quiet is the expected outcome; the window
        // only has to be long enough for a wrongful re-tail to show up.
        let idle = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(idle);
        loop {
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                    Some(Err(e)) => panic!("log stream errored: {e}"),
                    None => break,
                },
                () = &mut idle => break,
            }
        }
        assert_eq!(
            acc.matches("fake log line").count(),
            1,
            "the restart must not re-inject the history: {acc}"
        );
        assert_eq!(
            acc.matches("fake stderr note").count(),
            1,
            "neither may the stderr history: {acc}"
        );
    }

    /// The reconnect flow at the wire, end to end: a fresh connect reseeds
    /// behind a `reset` frame; a reconnect carrying the `Last-Event-ID` of
    /// the last frame it saw resumes — no reset, no replay of what the pane
    /// already holds, and a line pushed while "disconnected" arrives.
    #[tokio::test]
    async fn reconnect_resumes_from_last_event_id_without_resetting() {
        let h = Harness::new();
        let (status, _, body) = open_logs(&h, "").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();

        // Fresh connect: the seed leads with `reset`, then the history.
        let mut acc = String::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            if acc.contains("fake split line two") {
                break;
            }
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                    Some(Err(e)) => panic!("log stream errored: {e}"),
                    None => panic!("log stream ended early; got: {acc}"),
                },
                () = &mut deadline => panic!("the history never arrived; got: {acc}"),
            }
        }
        assert!(
            acc.contains("event: reset\n"),
            "a fresh connect reseeds: {acc}"
        );
        // The cursor the client would send back: the id of its last frame.
        let last_id: String = acc
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("frames carry their id")
            .trim()
            .to_string();
        drop(stream); // the client goes away

        // Reconnect with the cursor, and push a line while "disconnected":
        // the resume must carry it — and nothing the pane already had.
        let (status, _, body) = open_logs_with(&h, "", &[("Last-Event-ID", &last_id)]).await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();
        h.state
            .hub("faketest")
            .push_action("resumed after the blip");
        let mut acc = String::new();
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            if acc.contains("resumed after the blip") {
                break;
            }
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                    Some(Err(e)) => panic!("log stream errored: {e}"),
                    None => panic!("log stream ended early; got: {acc}"),
                },
                () = &mut deadline => panic!("the resumed line never arrived; got: {acc}"),
            }
        }
        assert!(
            !acc.contains("event: reset"),
            "an exact resume must not reset the pane: {acc}"
        );
        assert!(
            !acc.contains("fake log line"),
            "a resume must not replay history the pane holds: {acc}"
        );
    }

    /// `prune_caches` evicts the hubs of stacks that are gone *and* dormant,
    /// so rename/delete churn can't accumulate orphaned rings and buffers
    /// for the app's lifetime. A hub with a live client stays even when its
    /// stack is undiscovered — eviction waits for the reaper.
    #[tokio::test]
    async fn prune_evicts_orphaned_dormant_hubs_but_not_live_ones() {
        let h = Harness::new();
        // A hub for the discovered stack, and one for a stack that no
        // longer exists — both dormant until proven otherwise.
        let _live = h.state.hub("faketest");
        let orphan = h.state.hub("ghost");
        assert!(
            orphan.is_dormant(),
            "a fresh hub has no clients, fetchers, or supervisor"
        );

        // The discovered stack's hub stays; the dormant orphan goes.
        let found = h.state.discover();
        h.state.prune_caches(&found);
        assert!(
            h.state.hubs.lock().unwrap().contains_key("faketest"),
            "a discovered stack's hub must survive"
        );
        assert!(
            !h.state.hubs.lock().unwrap().contains_key("ghost"),
            "an orphaned dormant hub must be evicted"
        );

        // With a client attached, the hub is no longer evictable — even
        // with nothing discovered at all. (The stream body stays in scope:
        // dropping it would detach the client.)
        let (_status, _, body) = open_logs(&h, "").await;
        h.state.prune_caches(&[]);
        assert!(
            h.state.hubs.lock().unwrap().contains_key("faketest"),
            "a hub with a live client must not be evicted"
        );
        drop(body);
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

        // Listing flags the compose file as text; the root page reports
        // itself complete (nothing left beyond it).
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
        assert!(v["total"].as_u64().unwrap() >= 1);
        assert_eq!(v["truncated"], false);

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

    /// The listing endpoint pages through a directory: `limit` bounds a
    /// page, `offset` continues it, `total` says how much is left — and a
    /// garbage pagination parameter is a clean 400, never a 500.
    #[tokio::test]
    async fn files_listing_paginates() {
        let h = Harness::new();
        // Three entries in the root: the seeded compose.yml plus two.
        for name in ["a.txt", "b.txt"] {
            std::fs::write(h.stack_dir.join(name), "x").unwrap();
        }

        // A page of two: the third entry is reported as remaining.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/files?limit=2",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["files"].as_array().unwrap().len(), 2);
        assert_eq!(v["total"], 3);
        assert_eq!(v["truncated"], true);

        // The continuation: the last entry, now complete.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/files?offset=2",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["path"], "compose.yml"); // directories-first, then a, b, compose
        assert_eq!(v["truncated"], false);

        // A limit past the server's page cap is clamped, not rejected.
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/files?limit=999999",
                "",
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["files"].as_array().unwrap().len(), 3);

        for qs in ["offset=abc", "offset=-1", "limit=0", "limit=x"] {
            let (status, _, _) = h
                .send(request(
                    Method::GET,
                    &format!("/api/stacks/faketest/files?{qs}"),
                    "",
                    &[],
                ))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "query `{qs}`");
        }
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

        // The new file shows up in its directory's listing; the root only
        // carries the directory itself (listings are per-directory now).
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
                .any(|f| f["path"] == "conf.d" && f["is_dir"] == true)
        );
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/files?path=conf.d",
                "",
                &[],
            ))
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
        assert_eq!(v["total"], 1);
        assert_eq!(v["truncated"], false);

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

        // The listings follow the rename: the old path is gone from the
        // root, and the new one shows up under its directory.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/files", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let files = v["files"].as_array().unwrap();
        assert!(
            files
                .iter()
                .any(|f| f["path"] == "conf.d" && f["is_dir"] == true)
        );
        assert!(!files.iter().any(|f| f["path"] == "app.conf"));
        let (status, _, body) = h
            .send(request(
                Method::GET,
                "/api/stacks/faketest/files?path=conf.d",
                "",
                &[],
            ))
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

    /// A name the filesystem refuses as too long (a component past NAME_MAX)
    /// is client input, not a server fault: a clear 400, never a 500.
    #[tokio::test]
    async fn over_long_names_are_bad_requests_not_server_faults() {
        let h = Harness::new();
        let long = format!("{}.txt", "n".repeat(255)); // 259 > NAME_MAX
        std::fs::write(h.stack_dir.join("keepme.txt"), "x").unwrap();

        let body = json!({"name": long});
        let (status, _, resp) = h
            .send(post_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "create with an over-long name"
        );
        let v: Value = serde_json::from_slice(&resp).unwrap();
        assert!(
            v["error"].as_str().unwrap().contains("too long"),
            "the error explains itself: {v:?}"
        );

        // Renaming onto an over-long name is the same story.
        let body = json!({"from": "keepme.txt", "to": long});
        let (status, _, resp) = h
            .send(patch_json(
                "/api/stacks/faketest/files",
                &body.to_string(),
                CSRF,
            ))
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "rename onto an over-long name"
        );
        let v: Value = serde_json::from_slice(&resp).unwrap();
        assert!(v["error"].as_str().unwrap().contains("too long"), "{v:?}");
        // The source is untouched.
        assert!(h.stack_dir.join("keepme.txt").is_file());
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

    /* ---------- disk usage / cleanup ---------- */

    /// GET /api/disk serves the df path: the daemon's usage summaries
    /// become the category aggregates, the item arrays become the rows,
    /// and the prunability flags follow the CLI's rules — a dangling
    /// image is prunable, a stopped container is, an unreferenced volume
    /// is, an unused cache record is.
    #[tokio::test]
    async fn disk_snapshot_serves_the_df_path() {
        let h = Harness::new();
        let (status, _, body) = h.send(request(Method::GET, "/api/disk", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["source"], "df");
        assert!(v["note"].is_null());

        // The category summaries pass the daemon's figures through.
        assert_eq!(v["images"]["total_count"], 2);
        assert_eq!(v["images"]["active_count"], 1);
        assert_eq!(v["images"]["total_size"], 300);
        assert_eq!(v["images"]["reclaimable"], 100);
        // Containers carry no daemon-reported category size: the snapshot
        // sums the writable layers instead (only the exited one has one,
        // and it is the prunable one).
        assert_eq!(v["containers"]["total_count"], 2);
        assert_eq!(v["containers"]["active_count"], 1);
        assert_eq!(v["containers"]["total_size"], 512);
        assert_eq!(v["containers"]["reclaimable"], 512);
        assert_eq!(v["volumes"]["reclaimable"], 2048);
        // The build cache has no daemon reclaimable figure either: the
        // snapshot sums the prunable records.
        assert_eq!(v["build_cache"]["total_size"], 640);
        assert_eq!(v["build_cache"]["reclaimable"], 512);

        // Image rows: the tagged, used image is untouchable; the
        // dangling one is prunable by every sweep.
        let imgs = v["images_list"].as_array().unwrap();
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0]["id"], "imgaa");
        assert_eq!(imgs[0]["dangling"], false);
        assert_eq!(imgs[0]["unused"], false);
        assert_eq!(imgs[0]["prunable"], false);
        assert_eq!(imgs[0]["project"], "faketest");
        assert_eq!(imgs[1]["id"], "imgbb");
        assert_eq!(imgs[1]["dangling"], true);
        assert_eq!(imgs[1]["unused"], true);
        assert_eq!(imgs[1]["prunable"], true);

        // Container rows: the name loses its leading slash, compose
        // labels map through, and only the exited one is prunable.
        let ctrs = v["containers_list"].as_array().unwrap();
        assert_eq!(ctrs.len(), 2);
        assert_eq!(ctrs[0]["name"], "ctrweb");
        assert_eq!(ctrs[0]["project"], "faketest");
        assert_eq!(ctrs[0]["service"], "web");
        assert_eq!(ctrs[0]["prunable"], false);
        assert_eq!(ctrs[1]["prunable"], true);

        // Volume rows: the compose volume name maps, and only the
        // unreferenced volume is prunable.
        let vols = v["volumes_list"].as_array().unwrap();
        assert_eq!(vols[0]["name"], "volkeep");
        assert_eq!(vols[0]["volume"], "data");
        assert_eq!(vols[0]["ref_count"], 1);
        assert_eq!(vols[0]["prunable"], false);
        assert_eq!(vols[1]["ref_count"], 0);
        assert_eq!(vols[1]["prunable"], true);

        // Build-cache rows: in-use records survive a prune.
        let cache = v["build_cache_list"].as_array().unwrap();
        assert_eq!(cache[0]["id"], "cacheaa");
        assert_eq!(cache[0]["prunable"], false);
        assert_eq!(cache[1]["prunable"], true);

        // Networks: df reports nothing about them, so the summary comes
        // from the list endpoints — and carries no sizes, since
        // networks occupy no disk. The built-ins are never prunable,
        // the attached network is in use, the idle one is.
        assert_eq!(v["networks"]["total_count"], 4);
        assert_eq!(v["networks"]["active_count"], 1);
        assert!(v["networks"]["total_size"].is_null());
        assert!(v["networks"]["reclaimable"].is_null());
        let nets = v["networks_list"].as_array().unwrap();
        let net = |name: &str| nets.iter().find(|n| n["name"] == name).unwrap();
        assert_eq!(net("bridge")["id"], "0123456789ab");
        assert_eq!(net("bridge")["prunable"], false); // built-in
        assert_eq!(net("host")["prunable"], false); // built-in
        assert_eq!(net("netkeep")["in_use"], true); // ctrweb is attached
        assert_eq!(net("netkeep")["prunable"], false);
        assert_eq!(net("netkeep")["project"], "faketest");
        assert_eq!(net("netgone")["in_use"], false);
        assert_eq!(net("netgone")["prunable"], true);

        // One daemon call, one connection.
        assert_eq!(
            h.docker
                .log()
                .iter()
                .filter(|l| l.contains("/system/df"))
                .count(),
            1
        );
    }

    /// On a daemon that reports no usage summaries (older than API 1.52)
    /// the snapshot falls back to the list endpoints and computes the
    /// aggregates itself: volume reference counts come from the
    /// containers' mounts (GET /volumes never populates UsageData), and
    /// the payload carries a note saying the figures are sums.
    #[tokio::test]
    async fn disk_snapshot_falls_back_to_the_lists_on_legacy_daemons() {
        let h = Harness::new();
        h.docker.mark("df-legacy");
        h.docker.mark("with-mounts");
        let (status, _, body) = h.send(request(Method::GET, "/api/disk", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["source"], "lists");
        assert!(
            v["note"].as_str().unwrap().contains("1.52"),
            "the note should explain the degraded figures"
        );

        // Aggregates summed from the lists: the dangling image is the
        // only reclaimable one.
        assert_eq!(v["images"]["total_count"], 2);
        assert_eq!(v["images"]["total_size"], 300);
        assert_eq!(v["images"]["reclaimable"], 100);
        assert_eq!(v["containers"]["total_count"], 2);
        assert_eq!(v["volumes"]["total_count"], 2);
        // The build cache is not reported on this path at all.
        assert_eq!(v["build_cache"]["total_count"], 0);
        assert_eq!(v["build_cache_list"].as_array().unwrap().len(), 0);

        // Networks are reported on both paths — df never mentions them,
        // so the lists path reads them from the list endpoints too.
        assert_eq!(v["networks"]["total_count"], 4);
        assert_eq!(v["networks"]["active_count"], 1);

        // Reference counts from the container mounts: volkeep is mounted
        // by ctrweb, volgone by nothing.
        let vols = v["volumes_list"].as_array().unwrap();
        let volkeep = vols.iter().find(|x| x["name"] == "volkeep").unwrap();
        assert_eq!(volkeep["ref_count"], 1);
        assert_eq!(volkeep["prunable"], false);
        let volgone = vols.iter().find(|x| x["name"] == "volgone").unwrap();
        assert_eq!(volgone["ref_count"], 0);
        assert_eq!(volgone["prunable"], true);

        // The fallback read all three list endpoints.
        let log = h.docker.log();
        assert!(log.iter().any(|l| l.contains("/images/json")));
        assert!(log.iter().any(|l| l.contains("/volumes")));
        assert!(log.iter().any(|l| l.contains("/containers/json")));
    }

    /// Without an engine connection both disk endpoints 503 with a JSON
    /// error — and the daemon is never queried.
    #[tokio::test]
    async fn disk_endpoints_503_without_an_engine() {
        let h = Harness::without_engine();
        let (status, _, body) = h.send(request(Method::GET, "/api/disk", "", &[])).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        let (status, _, body) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"containers"}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        assert!(
            h.docker.log().is_empty(),
            "an engine-less app must not query the engine: {:?}",
            h.docker.log()
        );
    }

    /// POST /api/disk/prune runs the daemon's prune for the requested
    /// target and returns its report; the request log shows the exact
    /// endpoint each target maps to.
    #[tokio::test]
    async fn disk_prune_runs_the_target_and_reports() {
        let h = Harness::new();
        for (target, path, deleted, reclaimed) in [
            ("containers", "/containers/prune", "ctrdead", Some(4096)),
            ("images", "/images/prune", "sha256:imgold", Some(1024)),
            ("volumes", "/volumes/prune", "volgone", Some(2048)),
            ("networks", "/networks/prune", "netgone", None),
            ("build-cache", "/build/prune", "sha256:cachebb", Some(512)),
        ] {
            let (status, _, body) = h
                .send(post_json(
                    "/api/disk/prune",
                    &format!(r#"{{"target":"{target}"}}"#),
                    CSRF,
                ))
                .await;
            assert_eq!(status, StatusCode::OK, "{target}");
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["ok"], true);
            assert_eq!(v["target"], target);
            let ids: Vec<&str> = v["deleted"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d.as_str().unwrap())
                .collect();
            assert!(ids.contains(&deleted), "{target} deleted {ids:?}");
            match reclaimed {
                Some(n) => assert_eq!(v["reclaimed"], n, "{target}"),
                None => assert!(v["reclaimed"].is_null(), "{target}"),
            }
            let log = h.docker.log();
            assert!(
                log.iter().any(|l| l.contains(path)),
                "{target} should hit {path}: {log:?}"
            );
        }
        // Image deletions carry both ids the daemon reports (untagged +
        // deleted): the plain sweep's report lists both.
        let (status, _, body) = h
            .send(post_json("/api/disk/prune", r#"{"target":"images"}"#, CSRF))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["deleted"],
            json!(["web:old", "sha256:imgold"]),
            "an image deletion reports both ids"
        );
    }

    /// The `-a` sweep: `image prune -a` sends the `dangling=false`
    /// filter — what distinguishes it from the plain dangling sweep in
    /// the daemon's API. The plain sweep carries no filter at all.
    #[tokio::test]
    async fn disk_prune_all_images_sends_the_dangling_filter() {
        let h = Harness::new();
        let (status, _, _) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"all-images"}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let log = h.docker.log();
        let prune_line = log
            .iter()
            .find(|l| l.contains("/images/prune"))
            .expect("images prune request");
        assert!(
            prune_line.contains("dangling"),
            "the -a sweep must carry the filter: {prune_line}"
        );

        let (status, _, _) = h
            .send(post_json("/api/disk/prune", r#"{"target":"images"}"#, CSRF))
            .await;
        assert_eq!(status, StatusCode::OK);
        let log = h.docker.log();
        let plain = log
            .iter()
            .rev()
            .find(|l| l.contains("/images/prune"))
            .expect("images prune request");
        assert!(!plain.contains("dangling"), "the plain sweep: {plain}");
    }

    /// The build-cache sweep carries `all=true` — the `-a` semantics.
    /// Without it a BuildKit daemon only removes records that are
    /// neither shared nor internal/frontend (typically nothing: most
    /// records are shared between builds), while the page's reclaimable
    /// figure counts every record no build is using.
    #[tokio::test]
    async fn disk_prune_build_cache_sends_all() {
        let h = Harness::new();
        let (status, _, _) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"build-cache"}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let log = h.docker.log();
        let prune_line = log
            .iter()
            .find(|l| l.contains("/build/prune"))
            .expect("build prune request");
        assert!(
            prune_line.contains("all=true"),
            "the sweep must carry all=true: {prune_line}"
        );
    }

    /// The volume sweep carries the `all` filter — the `-a` semantics.
    /// Without it the daemon removes only anonymous volumes, while the
    /// page's reclaimable figure counts every unused one (named compose
    /// and buildx state volumes included) — the button would reclaim
    /// nothing on a daemon whose unused volumes are all named.
    #[tokio::test]
    async fn disk_prune_volumes_sends_all() {
        let h = Harness::new();
        let (status, _, _) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"volumes"}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let log = h.docker.log();
        let prune_line = log
            .iter()
            .find(|l| l.contains("/volumes/prune"))
            .expect("volume prune request");
        // bollard serializes the filters as JSON: {"all":["true"]}
        assert!(
            prune_line.contains("%22all%22%3A%5B%22true%22%5D"),
            "the sweep must carry the all=true filter: {prune_line}"
        );
    }

    /// The lists fallback asks the container list for writable-layer
    /// sizes (its only size source) and never claims prune-immune
    /// volumes — non-local driver or mount options — as prunable: the
    /// daemon's prune skips them even with `all`.
    #[tokio::test]
    async fn disk_lists_path_respects_prune_eligibility() {
        let h = Harness::new();
        h.docker.mark("df-legacy");
        h.docker.mark("with-mounts");
        h.docker.mark("vol-options");
        let (status, _, body) = h.send(request(Method::GET, "/api/disk", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["source"], "lists");

        let vols = v["volumes_list"].as_array().unwrap();
        let volmounted = vols.iter().find(|x| x["name"] == "volmounted").unwrap();
        // Nothing mounts it, but the prune skips it anyway (options).
        assert_eq!(volmounted["ref_count"], 0);
        assert_eq!(volmounted["prunable"], false);
        let voltmpfs = vols.iter().find(|x| x["name"] == "voltmpfs").unwrap();
        assert_eq!(voltmpfs["prunable"], false);
        let volgone = vols.iter().find(|x| x["name"] == "volgone").unwrap();
        assert_eq!(volgone["prunable"], true);

        // The exited container's writable layer is the reclaimable sum.
        assert_eq!(v["containers"]["reclaimable"], 777);

        let log = h.docker.log();
        let list_line = log
            .iter()
            .find(|l| l.contains("/containers/json"))
            .expect("container list request");
        assert!(
            list_line.contains("size=true"),
            "the fallback needs container sizes: {list_line}"
        );
    }

    /// Prune input validation: an unknown target is a 400 that never
    /// reaches the daemon, and a POST without the CSRF header is rejected
    /// by the middleware before the handler runs.
    #[tokio::test]
    async fn disk_prune_validates_its_input() {
        let h = Harness::new();
        let (status, _, body) = h
            .send(post_json("/api/disk/prune", r#"{"target":"system"}"#, CSRF))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        let (status, _, _) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"containers"}"#,
                &[],
            ))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            !h.docker.log().iter().any(|l| l.contains("/prune")),
            "no prune should have reached the daemon: {:?}",
            h.docker.log()
        );
    }

    /// Daemon failures surface as 502s carrying the daemon's message —
    /// the disk page shows them as toasts, not crashes.
    #[tokio::test]
    async fn disk_daemon_failures_are_502s() {
        let h = Harness::new();
        h.docker.mark("df-fail");
        let (status, _, body) = h.send(request(Method::GET, "/api/disk", "", &[])).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("fake df failure"));

        h.docker.mark("prune-fail");
        let (status, _, body) = h
            .send(post_json(
                "/api/disk/prune",
                r#"{"target":"containers"}"#,
                CSRF,
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v["error"].as_str().unwrap().contains("fake prune failure"));
    }
}
