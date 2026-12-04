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

use crate::files::{self, FileRead};
use crate::stacks;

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
/// the same ETag across runs and restarts (no needless refetch), and in debug
/// builds the ETag tracks on-disk edits automatically.
fn content_etag(content: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"dockrs-{hash:016x}\"")
}

/// Serves a static asset with conditional-GET support: browsers send
/// `If-None-Match` on reload, and a matching ETag (or `*`) gets a 304 with no
/// body, so unchanged assets cost almost nothing on repeated loads.
fn serve_asset(headers: &HeaderMap, path: &str, mime: &str) -> Response {
    let Some(file) = Assets::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = content_etag(&file.data);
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
        .route("/api/health", get(health))
        .route("/api/stacks", get(list_stacks))
        .route("/api/stacks/{name}/files", get(list_files))
        .route("/api/stacks/{name}/file", get(get_file).put(put_file))
        .route("/api/stacks/{name}/logs", get(stack_logs_live))
        .route("/api/stacks/{name}/stats", get(stack_stats_live))
        .route("/api/stacks/{name}/{action}", post(stack_action))
        .route("/api/jobs/{id}", get(job_status))
        // Cap request bodies: the editor accepts 1 MiB of content, and JSON
        // escaping can roughly double that; 4 MiB bounds memory use without
        // affecting legitimate saves.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn(require_dockrs_header))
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

/// One collector pass: runs `compose stats` for every discovered stack
/// concurrently and merges the results into the cache. A failed stack
/// keeps its previous samples (they age out of the window on their own)
/// and records the error; stacks that disappeared are dropped. Public so
/// tests can drive a pass instead of waiting on the background ticker.
pub async fn collect_usage(state: &Arc<AppState>) {
    let Some(cmd) = state.compose() else {
        return; // compose missing; the re-probe task re-enables sampling
    };
    let found = stacks::discover(&state.stacks_dir);
    let mut handles = Vec::with_capacity(found.len());
    for stack in &found {
        let cmd = cmd.clone();
        let stack = stack.clone();
        handles.push(tokio::spawn(async move {
            let name = stack.name.clone();
            (name, stacks::stack_stats(&cmd, &stack).await)
        }));
    }

    // Awaited before the lock is taken: a `MutexGuard` held across an
    // await would make the future !Send (and stall every reader).
    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(r) = h.await {
            results.push(r);
        }
    }

    let now = now_ms();
    let cutoff = now.saturating_sub(STATS_WINDOW_MS);
    let mut cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    for (name, result) in results {
        let entry = cache.entry(name).or_default();
        match result {
            Ok(rows) => {
                entry.error = None;
                entry.history.push_back(UsageSample { t: now, rows });
            }
            Err(e) => entry.error = Some(e.to_string()),
        }
        while entry.history.front().is_some_and(|s| s.t < cutoff) {
            entry.history.pop_front();
        }
    }
    let seen: std::collections::BTreeSet<String> =
        found.iter().map(|s| s.name.clone()).collect();
    cache.retain(|name, _| seen.contains(name));
}

/// Snapshot of one stack's usage window for the API: only samples still
/// inside `STATS_WINDOW_MS`, so a collector that died or keeps failing
/// empties the view on its own. Synchronous so the guard never crosses an
/// await. `None` when the stack was never sampled.
fn cached_usage(state: &AppState, name: &str) -> Option<UsageView> {
    let cache = state
        .stats_cache
        .lock()
        .expect("stats cache mutex poisoned");
    let entry = cache.get(name)?;
    let cutoff = now_ms().saturating_sub(STATS_WINDOW_MS);
    let history: Vec<UsageSample> = entry
        .history
        .iter()
        .filter(|s| s.t >= cutoff)
        .cloned()
        .collect();
    let latest = history.last().map(|s| s.rows.clone()).unwrap_or_default();
    Some(UsageView {
        history,
        latest,
        error: entry.error.clone(),
    })
}

/// Spawns the background usage collector: every `STATS_COLLECT_MS` it
/// samples `compose stats` for all stacks and keeps a short per-stack
/// history that the API serves. The first tick fires immediately, so the
/// cache is warm moments after startup; later ticks that fall behind are
/// delayed, never piled up.
pub fn spawn_stats_collector(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_millis(STATS_COLLECT_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            collect_usage(&state).await;
        }
    });
}

/// One status-sampling pass: runs `compose ps` for each of the given stacks
/// (concurrently, reusing the `defined` cache via compose-file fingerprints)
/// and stores the results in the status cache. Driven by the background
/// ticker and, inline, by `list_stacks` for stacks the cache can't serve
/// (never sampled, compose files edited, entry aged out) and by stack
/// actions, which resample so the client's post-job refresh sees the new
/// state. Returns the sampled statuses. Pruning is the caller's job (only
/// full passes know the complete discovered set).
pub async fn sample_statuses(state: &Arc<AppState>, found: &[stacks::Stack]) -> Vec<stacks::StackStatus> {
    let Some(cmd) = state.compose() else {
        return Vec::new();
    };
    if found.is_empty() {
        return Vec::new();
    }

    // Attach cached service lists (skips `compose config` while the compose
    // files are unchanged); the cache guard lives in a sync helper so the
    // handler's future stays Send.
    let tasks = state.cached_defined(found);

    let mut handles = Vec::with_capacity(tasks.len());
    for (stack, fp, defined) in tasks {
        let cmd = cmd.clone();
        handles.push(tokio::spawn(async move {
            let (status, to_cache) = stacks::stack_status(&cmd, &stack, defined).await;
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

/// Spawns the background status collector: every `STATUS_COLLECT_MS` it
/// re-samples `compose ps` for every discovered stack, so the list endpoint
/// can serve status from memory instead of spawning a compose process per
/// stack per poll. The first tick fires immediately, so the cache is warm
/// moments after startup.
pub fn spawn_status_collector(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_millis(STATUS_COLLECT_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let found = stacks::discover(&state.stacks_dir);
            sample_statuses(&state, &found).await;
            state.prune_caches(&found);
        }
    });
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

/// How often the background collector samples container usage. The
/// `compose stats` run itself takes a second or two, so a tick that falls
/// behind is delayed rather than piled up; clients read whatever the
/// collector last saw.
const STATS_COLLECT_MS: u64 = 2000;

/// Sliding window of usage samples kept per stack. Matches the client's
/// chart window, so a client that opens the Usage tab mid-session sees the
/// recent past instead of a chart that fills up over two minutes.
const STATS_WINDOW_MS: u64 = 120_000;

/// How often the background status collector re-samples `compose ps` for
/// every discovered stack. `ps` is fast (~50 ms) next to `stats` (seconds),
/// so it gets its own ticker and the list endpoint serves status from
/// memory instead of spawning a compose process per stack per poll.
const STATUS_COLLECT_MS: u64 = 2000;

/// A status entry older than this is treated as stale and re-sampled inline
/// by the list endpoint — self-healing if the collector task died or keeps
/// failing (five missed ticks at `STATUS_COLLECT_MS`).
const STATUS_MAX_AGE_MS: u64 = STATUS_COLLECT_MS * 5;

/// One usage sample: when it was taken and the per-container rows.
#[derive(Debug, Clone, Serialize)]
pub struct UsageSample {
    /// Milliseconds since the UNIX epoch, on the server's clock.
    pub t: u64,
    pub rows: Vec<stacks::ContainerStats>,
}

/// Background-collected usage state for one stack.
#[derive(Debug, Default)]
struct StatsEntry {
    /// Samples within `STATS_WINDOW_MS`, oldest first.
    history: VecDeque<UsageSample>,
    /// Most recent collection error (e.g. compose too old for
    /// `--format json`); cleared on success. The stats endpoint reports it
    /// only when there is no history to show.
    error: Option<String>,
}

/// What the API serves for one stack: the window's samples, the latest
/// rows (empty when the window is empty), and the last collection error.
#[derive(Debug)]
struct UsageView {
    history: Vec<UsageSample>,
    latest: Vec<stacks::ContainerStats>,
    error: Option<String>,
}

/// Background-collected status for one stack: the last `compose ps` sample,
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
    compose: Mutex<Option<stacks::ComposeCmd>>,
    /// Per-stack action locks so concurrent clicks can't interleave commands.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Background stack actions, polled via `GET /api/jobs/{id}`.
    jobs: Mutex<HashMap<u64, Job>>,
    next_job_id: AtomicU64,
    /// Per-stack cache of `compose config --services` results: stack name →
    /// (compose-file fingerprint, service names). Status polls skip the
    /// config spawn while the fingerprint (compose file paths + mtimes)
    /// is unchanged — see `stacks::compose_fingerprint`.
    defined_cache: Mutex<HashMap<String, (stacks::Fingerprint, Vec<String>)>>,
    /// Per-stack usage history gathered by the background collector
    /// (`spawn_stats_collector`): stack name → recent samples. Status and
    /// stats requests read from here and never spawn `compose stats`
    /// themselves — a stats run takes a second or two and must not sit on
    /// a request's critical path.
    stats_cache: Mutex<HashMap<String, StatsEntry>>,
    /// Per-stack status gathered by the background collector
    /// (`spawn_status_collector`): stack name → last `compose ps` sample.
    /// The list endpoint serves status from here and only samples inline
    /// for stacks the cache can't serve (never seen, compose files edited,
    /// or entry aged past `STATUS_MAX_AGE_MS`) — a warm poll never spawns
    /// compose.
    status_cache: Mutex<HashMap<String, StatusEntry>>,
}

impl AppState {
    pub fn new(stacks_dir: PathBuf, compose: Option<stacks::ComposeCmd>) -> Self {
        Self {
            stacks_dir,
            compose: Mutex::new(compose),
            locks: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            next_job_id: AtomicU64::new(0),
            defined_cache: Mutex::new(HashMap::new()),
            stats_cache: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(HashMap::new()),
        }
    }

    fn compose(&self) -> Option<stacks::ComposeCmd> {
        self.compose.lock().expect("compose mutex poisoned").clone()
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

    fn find_stack(&self, name: &str) -> Option<stacks::Stack> {
        stacks::discover(&self.stacks_dir)
            .into_iter()
            .find(|s| s.name == name)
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

    fn get_job(&self, id: u64) -> Option<Job> {
        self.jobs
            .lock()
            .expect("jobs mutex poisoned")
            .get(&id)
            .cloned()
    }

    /// Snapshot of the cached `compose config --services` lists for the
    /// given stacks: each stack paired with its compose-file fingerprint
    /// and the cached service list (if the fingerprint still matches).
    /// A cache hit lets the status poll skip the `compose config` spawn.
    ///
    /// Synchronous on purpose: `MutexGuard` is `!Send`, and even a dropped
    /// one makes an async fn's future `!Send` (rustc treats it as possibly
    /// used across awaits), so guards must never enter a handler's state.
    fn cached_defined(
        &self,
        found: &[stacks::Stack],
    ) -> Vec<(stacks::Stack, stacks::Fingerprint, Option<Vec<String>>)> {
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

    /// Record freshly computed service lists. Retention of vanished stacks
    /// is `prune_caches`' job (only full passes know the complete set).
    fn update_defined_cache(&self, fresh: Vec<(String, stacks::Fingerprint, Vec<String>)>) {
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
                Some(e) if e.fingerprint == stacks::compose_fingerprint(s) && e.sampled_ms >= cutoff => {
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
    if state.compose().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Vec::<stacks::StackStatus>::new()),
        )
            .into_response();
    }
    let found = stacks::discover(&state.stacks_dir);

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
    // Only stacks with something running are overlaid: a just-stopped
    // stack's last sample would otherwise linger for up to a collector
    // tick (or longer, while `compose stats` keeps erroring), showing
    // usage for containers that are no longer up.
    for status in &mut out {
        if status.running > 0
            && let Some(view) = cached_usage(&state, &status.name)
        {
            status.stats = view.latest;
        }
    }

    (StatusCode::OK, Json(out)).into_response()
}

/// GET /api/stacks/{name}/stats — the stack's usage window from the
/// background collector's cache: the latest per-container rows plus the
/// full sample history, so a client that opens the Usage tab (or
/// reconnects) immediately sees the recent past. Never spawns compose.
/// A stack the collector cannot sample at all (older compose rejecting
/// `--format json`) reports the error once there is no history to show.
pub async fn stack_stats_live(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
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
    let Some(view) = cached_usage(&state, &name) else {
        // Not sampled yet (the collector's first tick is in flight):
        // empty rather than an error — the client shows no data for a
        // moment and the next poll picks the samples up.
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "containers": [], "history": [] })),
        )
            .into_response();
    };
    if view.history.is_empty()
        && let Some(err) = view.error
    {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "containers": view.latest,
            "history": view.history,
        })),
    )
        .into_response()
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
                    "unknown action `{action_name}` (expected: start, stop, restart, update, down)"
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

    let id = state.next_job_id.fetch_add(1, Ordering::Relaxed) + 1;
    let job = Job {
        id,
        stack: name.clone(),
        action: action_name.clone(),
        status: JobStatus::Queued,
        output: String::new(),
        created_ms: now_ms(),
        finished_ms: None,
    };
    state.insert_job(job.clone());

    let lock = state.lock(&name);
    let jobs_state = Arc::clone(&state);
    tokio::spawn(async move {
        // Serialize per stack: a second action on the same stack waits.
        let _guard = lock.lock().await;
        jobs_state.set_job_running(id);
        let result = action.run(&compose, &stack).await;
        // Refresh this stack's status before the job is marked finished:
        // the client refreshes the moment it sees a terminal job, and a
        // stale cache would make the action look like it did nothing. One
        // `compose ps` (~50 ms) — negligible next to the action itself.
        sample_statuses(&jobs_state, std::slice::from_ref(&stack)).await;
        match result {
            Ok(out) => jobs_state.finish_job(id, out.ok, out.output),
            Err(e) => jobs_state.finish_job(id, false, e.to_string()),
        }
    });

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

/// Live log stream (SSE): opens `docker compose logs -f` and forwards lines.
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

    let body = axum::body::Body::from_stream(stacks::sse_logs(child));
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

fn json_err(status: StatusCode, msg: String) -> Response {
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

/// GET /api/stacks/{name}/files — list files in the stack directory.
pub async fn list_files(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    match files::list_files(&stack.dir) {
        Ok(list) => (StatusCode::OK, Json(json!({ "ok": true, "files": list }))).into_response(),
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
    match files::read_file(&stack.dir, rel) {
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
    match files::write_file(&stack.dir, &body.path, &body.content, body.mtime_ms) {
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
 * stack, points a `ComposeCmd` at a fake compose script, and sends requests
 * through a clone of the real `router()` (tower `oneshot`, no listener).
 * The fake records every invocation, so tests can assert on the exact
 * compose commands the handlers produce.
 *
 * In-crate on purpose: the harness needs the `cfg(test)` `ComposeCmd`
 * constructor, which an external `tests/` binary cannot see. Unix-only:
 * the fake compose is a `/bin/sh` script. */
#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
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
    /// only while the `qfile` marker exists; the `stopfile` marker flips
    /// every container to exited, simulating a stopped stack. `config` and
    /// `ps` also write stderr noise — structured `time=…` log lines and a
    /// classic `WARN[…]` note — mimicking what real compose emits; dockrs
    /// must parse stdout only, or the noise shows up as phantom services in
    /// the UI. The paths are baked into the script because edition 2024
    /// makes `env::set_var` unsafe and the script runs in its own process
    /// anyway.
    fn write_fake_compose(
        base: &Path,
        log_path: &Path,
        qfile: &Path,
        sfile: &Path,
        stopfile: &Path,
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
    --project-name|-f) shift 2 ;;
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
    printf 'web\ndb\n'
    ;;
  ps)
    printf 'time=2026-12-04T09:00:00.000Z level=info msg="probing containers"\n' >&2
    if [ "${{2:-}}" = "-q" ]; then
      # Restart probe: container IDs, but only if the marker file exists.
      if [ -f '{qfile}' ]; then
        printf 'fakectr1\nfakectr2\n'
      fi
    elif [ -f '{stopfile}' ]; then
      # The stop marker flips every container to exited.
      echo '[{{"Service":"web","State":"exited"}},{{"Service":"db","State":"exited"}}]'
    else
      echo '[{{"Service":"web","State":"running"}},{{"Service":"db","State":"exited"}}]'
    fi
    ;;
  stats)
    # One running container's usage; the marker file simulates an older
    # compose that rejects `--format json` (exit 1, message on stderr).
    if [ -f '{sfile}' ]; then
      echo "unknown shorthand flag: 'f' in -format" >&2
      exit 1
    fi
    echo '{{"Name":"faketest-web-1","CPUPerc":"1.50%","MemUsage":"10MiB / 2GiB","MemPerc":"0.49%"}}'
    ;;
  up|stop|restart|pull|down) echo "ok" ;;
  *) echo "fake-compose: unknown subcommand" >&2; exit 1 ;;
esac
"#,
                log = log_path.display(),
                qfile = qfile.display(),
                sfile = sfile.display(),
                stopfile = stopfile.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// Router + state wired to a fake compose binary, plus the temp tree:
    /// `stacks/faketest/compose.yml`, `bin/fake-compose`, `invocations.log`.
    /// The binary and log live outside `stacks/` so discovery never sees them.
    struct Harness {
        state: Arc<AppState>,
        router: Router,
        stack_dir: PathBuf,
        log_path: PathBuf,
        /// Marker file the fake's `ps -q --all` probe checks to decide
        /// whether the stack has containers.
        qfile: PathBuf,
        /// Marker file that makes the fake's `stats` fail like an older
        /// compose that rejects `--format json`.
        sfile: PathBuf,
        /// Marker file that flips the fake's `ps` to all-exited, as if the
        /// stack had been stopped.
        stopfile: PathBuf,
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
            let sfile = tmp.path().join("stats-fail");
            let stopfile = tmp.path().join("stopped");
            let fake =
                write_fake_compose(tmp.path(), &log_path, &qfile, &sfile, &stopfile);

            let cmd = stacks::ComposeCmd::new(
                fake.to_str().unwrap(),
                Vec::new(),
                "Docker Compose version v9.9.9-fake",
            );
            let state = Arc::new(AppState::new(stacks_dir, Some(cmd)));
            Harness {
                state: Arc::clone(&state),
                router: router(Arc::clone(&state)),
                stack_dir,
                log_path,
                qfile,
                sfile,
                stopfile,
                _tmp: tmp,
            }
        }

        /// One background-collector pass (`compose stats` for every stack
        /// into the cache). Tests drive the collector directly instead of
        /// waiting on the background ticker.
        async fn collect(&self) {
            collect_usage(&self.state).await;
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

        /// Creates the marker file that flips the fake's `ps` to all-exited,
        /// as if the stack had been stopped.
        fn mark_stopped(&self) {
            std::fs::write(&self.stopfile, "1").unwrap();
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

        // The job resampled the stack's status before finishing, so the
        // client's post-job refresh sees the new state — and the next list
        // poll is served from that fresh cache without spawning compose.
        assert!(
            invocations
                .iter()
                .any(|i| i.ends_with("ps --all --format json")),
            "expected a post-action status resample, got {invocations:?}"
        );
        let before = invocations.len();
        let (status, _, _) = h
            .send(request(Method::GET, "/api/stacks", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let after = h.invocations();
        assert_eq!(
            before,
            after.len(),
            "the list poll must not spawn compose after the resample: {after:?}"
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
        assert_eq!(names, ["web", "db"]);
        assert_eq!(services[0]["defined"], true);
        assert_eq!(services[0]["running"], 1);
        assert_eq!(services[0]["states"], json!(["running"]));
        assert_eq!(services[1]["running"], 0);
        assert_eq!(services[1]["states"], json!(["exited"]));

        // Usage row: empty until the collector has a sample — the status
        // poll itself must never spawn the slow `compose stats`.
        assert_eq!(s["stats"].as_array().unwrap().len(), 0);
        let invocations = h.invocations();
        assert!(
            !invocations
                .iter()
                .any(|i| i.ends_with("stats --no-stream --format json")),
            "the status poll must not run stats: {invocations:?}"
        );

        // One collector pass, then poll again: the usage row comes from
        // the cache, `config` stays cached, and `stats` ran only inside
        // the collector.
        h.collect().await;
        let (status, _, body) = h.send(request(Method::GET, "/api/stacks", "", &[])).await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        let stats = v[0]["stats"].as_array().unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0]["name"], "faketest-web-1");
        assert!((stats[0]["cpu_pct"].as_f64().unwrap() - 1.5).abs() < 1e-9);
        assert_eq!(stats[0]["mem_used"], 10 * 1024 * 1024i64);
        assert_eq!(stats[0]["mem_limit"], 2 * 1024 * 1024 * 1024i64);
        assert!((stats[0]["mem_pct"].as_f64().unwrap() - 0.49).abs() < 1e-9);

        let invocations = h.invocations();
        assert_eq!(
            invocations
                .iter()
                .filter(|i| i.ends_with("config --services"))
                .count(),
            1,
            "config should run once, then be cached: {invocations:?}"
        );
        assert_eq!(
            invocations
                .iter()
                .filter(|i| i.ends_with("ps --all --format json"))
                .count(),
            1,
            "the second poll should be served from the status cache, not spawn ps: {invocations:?}"
        );
        assert_eq!(
            invocations
                .iter()
                .filter(|i| i.ends_with("stats --no-stream --format json"))
                .count(),
            1,
            "stats should run only inside the collector: {invocations:?}"
        );
    }

    /// The list endpoint serves repeated polls from the status cache — no
    /// compose process per poll — and re-samples inline when a stack's
    /// compose files change (the cached service list may be stale).
    #[tokio::test]
    async fn status_polls_hit_the_cache_until_compose_files_change() {
        let h = Harness::new();
        let poll = || async {
            h.send(request(Method::GET, "/api/stacks", "", &[]))
                .await
        };
        let ps_count = |h: &Harness| {
            h.invocations()
                .iter()
                .filter(|i| i.ends_with("ps --all --format json"))
                .count()
        };

        // First poll: nothing cached, so the status is sampled inline.
        let (status, _, body) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(ps_count(&h), 1);

        // Second poll: cache hit — no new compose process.
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ps_count(&h), 1, "a warm poll must not spawn ps");

        // Editing the compose file invalidates the entry: the next poll
        // re-samples (config + ps). The fake's `config` output is fixed, so
        // the service list is unchanged — the re-sample is what's asserted.
        std::fs::write(
            h.stack_dir.join("compose.yml"),
            "services:\n  web:\n  db:\n",
        )
        .unwrap();
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ps_count(&h), 2, "a changed compose file must re-sample");
        assert_eq!(
            h.invocations()
                .iter()
                .filter(|i| i.ends_with("config --services"))
                .count(),
            2,
            "the changed compose file must re-run config: {:?}",
            h.invocations()
        );

        // And the fresh sample is cached again.
        let (status, _, _) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ps_count(&h), 2);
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
        // sample history that seeds the client's charts.
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        let containers = v["containers"].as_array().unwrap();
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0]["name"], "faketest-web-1");
        assert!((containers[0]["cpu_pct"].as_f64().unwrap() - 1.5).abs() < 1e-9);
        assert_eq!(containers[0]["mem_used"], 10 * 1024 * 1024i64);
        assert_eq!(containers[0]["mem_limit"], 2 * 1024 * 1024 * 1024i64);
        assert!((containers[0]["mem_pct"].as_f64().unwrap() - 0.49).abs() < 1e-9);
        let history = v["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0]["t"].as_u64().unwrap() > 0);
        assert_eq!(history[0]["rows"][0]["name"], "faketest-web-1");

        // Samples accumulate across passes — a client connecting later
        // sees the whole window, not just the newest sample.
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["history"].as_array().unwrap().len(), 2);

        // A failing later pass keeps the previous samples (they age out of
        // the window on their own) and records the error; with history to
        // show, the endpoint keeps serving it.
        std::fs::write(&h.sfile, "1").unwrap();
        h.collect().await;
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["history"].as_array().unwrap().len(), 2);

        // A compose that rejects `--format json` from the start never has
        // history: the endpoint reports the failure instead of crashing or
        // hanging.
        let h2 = Harness::new();
        std::fs::write(&h2.sfile, "1").unwrap();
        h2.collect().await;
        let (status, _, body) = h2
            .send(request(Method::GET, "/api/stacks/faketest/stats", "", &[]))
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("stats"), "{v}");
    }

    #[tokio::test]
    async fn stacks_endpoint_overlays_usage_only_while_running() {
        let h = Harness::new();

        // One collector pass while the stack is "running": the usage rows
        // land in the cache.
        h.collect().await;

        // The status poll overlays the collector's rows on the running
        // stack — the overview cards' usage line.
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks", "", &[]))
            .await;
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
        let (status, _, body) = h
            .send(request(Method::GET, "/api/stacks", "", &[]))
            .await;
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
}
