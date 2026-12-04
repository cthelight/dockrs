use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use serde::Serialize;
use serde_json::json;

use crate::files::{self, FileRead};
use crate::stacks;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLE_CSS: &str = include_str!("../static/style.css");
const APP_JS: &str = include_str!("../static/app.js");
const HIGHLIGHT_JS: &str = include_str!("../static/highlight.js");

/// Request body cap (see the DefaultBodyLimit layer in `router`).
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Deterministic 64-bit FNV-1a hash of the content, used to build an asset
/// ETag. Computed once at router construction and stable across runs, so an
/// unchanged asset keeps the same ETag after a restart (no needless refetch).
fn content_etag(content: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"dockrs-{hash:016x}\"")
}

/// Promotes a runtime-computed ETag to `&'static str`. The router is built
/// once and the ETag lives for the process lifetime, so this one-time
/// allocation is effectively static data — and a `&'static str` is `Copy`,
/// which keeps the handler closures simple to write.
fn static_etag(content: &str) -> &'static str {
    Box::leak(content_etag(content).into_boxed_str())
}

/// Serves an embedded static asset with conditional-GET support: browsers send
/// `If-None-Match` on reload, and a matching ETag (or `*`) gets a 304 with no
/// body, so unchanged assets cost almost nothing on repeated loads.
async fn serve_asset(headers: &HeaderMap, content: &'static str, mime: &str, etag: &str) -> Response {
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|c| c.trim() == etag || c.trim() == "*")
        });
    if unchanged {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::ETAG, etag),
            // Revalidate on every load so the client code can never drift from
            // the server; a matching ETag turns the check into a bodiless 304.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        content,
    )
        .into_response()
}

/// Builds the full HTTP router, including the embedded static assets.
pub fn router(state: Arc<AppState>) -> Router {
    // ETags are content hashes computed once; they change only when the
    // embedded assets change (i.e. on rebuild), so browsers can revalidate
    // cheaply and always run the client that matches the server.
    let etag_index = static_etag(INDEX_HTML);
    let etag_style = static_etag(STYLE_CSS);
    let etag_app = static_etag(APP_JS);
    let etag_highlight = static_etag(HIGHLIGHT_JS);
    Router::new()
        .route(
            "/",
            get(move |headers: HeaderMap| async move {
                serve_asset(&headers, INDEX_HTML, "text/html; charset=utf-8", etag_index).await
            }),
        )
        .route(
            "/style.css",
            get(move |headers: HeaderMap| async move {
                serve_asset(&headers, STYLE_CSS, "text/css; charset=utf-8", etag_style).await
            }),
        )
        .route(
            "/app.js",
            get(move |headers: HeaderMap| async move {
                serve_asset(&headers, APP_JS, "text/javascript; charset=utf-8", etag_app).await
            }),
        )
        .route(
            "/highlight.js",
            get(move |headers: HeaderMap| async move {
                serve_asset(&headers, HIGHLIGHT_JS, "text/javascript; charset=utf-8", etag_highlight).await
            }),
        )
        .route("/api/health", get(health))
        .route("/api/stacks", get(list_stacks))
        .route("/api/stacks/{name}/files", get(list_files))
        .route(
            "/api/stacks/{name}/file",
            get(get_file).put(put_file),
        )
        .route("/api/stacks/{name}/logs", get(stack_logs_live))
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

/// Mutating requests must carry a custom `x-dockrs` header. Cross-site HTML
/// forms can only issue "simple" requests — no custom headers, and adding
/// one would trigger a CORS preflight this server never answers — so this
/// blocks classic CSRF without cookies or tokens (the app has no auth by
/// design). The bundled client sets the header on every request.
async fn require_dockrs_header(req: Request, next: Next) -> Response {
    let mutating = matches!(*req.method(), Method::POST | Method::PUT | Method::DELETE | Method::PATCH);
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
        stacks::discover(&self.stacks_dir).into_iter().find(|s| s.name == name)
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
        self.jobs.lock().expect("jobs mutex poisoned").get(&id).cloned()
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
        let cache = self.defined_cache.lock().expect("defined_cache mutex poisoned");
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

    /// Record freshly computed service lists and drop entries for stacks
    /// that are no longer discovered.
    fn update_defined_cache(
        &self,
        fresh: Vec<(String, stacks::Fingerprint, Vec<String>)>,
        seen: &std::collections::BTreeSet<String>,
    ) {
        let mut cache = self.defined_cache.lock().expect("defined_cache mutex poisoned");
        for (name, fp, defined) in fresh {
            cache.insert(name, (fp, defined));
        }
        cache.retain(|name, _| seen.contains(name));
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
    let Some(cmd) = state.compose() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(Vec::<stacks::StackStatus>::new())).into_response();
    };
    let found = stacks::discover(&state.stacks_dir);

    // Attach cached service lists (skips `compose config` while the compose
    // files are unchanged); the cache guard lives in a sync helper so the
    // handler's future stays Send.
    let tasks = state.cached_defined(&found);

    let mut handles = Vec::with_capacity(tasks.len());
    for (stack, fp, defined) in tasks {
        let cmd = cmd.clone();
        handles.push(tokio::spawn(async move {
            let (status, to_cache) = stacks::stack_status(&cmd, &stack, defined).await;
            (stack.name, fp, status, to_cache)
        }));
    }

    let mut out = Vec::new();
    let mut fresh = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for h in handles {
        if let Ok((name, fp, status, to_cache)) = h.await {
            seen.insert(name.clone());
            if let Some(defined) = to_cache {
                fresh.push((name, fp, defined));
            }
            out.push(status);
        }
    }
    state.update_defined_cache(fresh, &seen);

    (StatusCode::OK, Json(out)).into_response()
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
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ActionResponse {
                    ok: false,
                    output: format!("unknown action `{action_name}` (expected: start, stop, restart, update, down)"),
                }),
            )
                .into_response()
        }
    };

    let Some(compose) = state.compose() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ActionResponse {
                ok: false,
                output: "docker compose not found on this host".to_string(),
            }),
        )
            .into_response()
    };

    let Some(stack) = state.find_stack(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ActionResponse {
                ok: false,
                output: format!("stack `{name}` not found"),
            }),
        )
            .into_response()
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
        match action.run(&compose, &stack).await {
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
                .into_response()
        }
    };

    let body = axum::body::Body::from_stream(stacks::sse_logs(child));
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-cache, no-transform".parse().unwrap());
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
pub async fn list_files(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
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
        Ok(FileRead::Text { content, size, mtime_ms }) => (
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
