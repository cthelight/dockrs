use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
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

/// Builds the full HTTP router, including the embedded static assets.
pub fn router(state: Arc<AppState>) -> Router {
    let index_html = INDEX_HTML;
    let style_css = STYLE_CSS;
    let app_js = APP_JS;
    let highlight_js = HIGHLIGHT_JS;
    Router::new()
        .route(
            "/",
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    index_html.to_string(),
                )
            }),
        )
        .route(
            "/style.css",
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    style_css.to_string(),
                )
            }),
        )
        .route(
            "/app.js",
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    app_js.to_string(),
                )
            }),
        )
        .route(
            "/highlight.js",
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    highlight_js.to_string(),
                )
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
        .with_state(state)
}

pub struct AppState {
    pub stacks_dir: PathBuf,
    compose: Mutex<Option<stacks::ComposeCmd>>,
    /// Per-stack action locks so concurrent clicks can't interleave commands.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AppState {
    pub fn new(stacks_dir: PathBuf, compose: Option<stacks::ComposeCmd>) -> Self {
        Self {
            stacks_dir,
            compose: Mutex::new(compose),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn compose(&self) -> Option<stacks::ComposeCmd> {
        self.compose.lock().expect("compose mutex poisoned").clone()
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
    let mut handles = Vec::with_capacity(found.len());
    for stack in found {
        let cmd = cmd.clone();
        handles.push(tokio::spawn(async move { stacks::stack_status(&cmd, &stack).await }));
    }
    let mut out = Vec::new();
    for h in handles {
        if let Ok(s) = h.await {
            out.push(s);
        }
    }
    (StatusCode::OK, Json(out)).into_response()
}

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

    let lock = state.lock(&name);
    let _guard = lock.lock().await;

    match action.run(&compose, &stack).await {
        Ok(out) => (StatusCode::OK, Json(ActionResponse { ok: out.ok, output: out.output })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ActionResponse { ok: false, output: e.to_string() }),
        )
            .into_response(),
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
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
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
        Ok(FileRead::Text { content, size }) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "path": rel, "is_text": true, "size": size, "content": content })),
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
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
pub struct PutFile {
    pub path: String,
    pub content: String,
}

/// PUT /api/stacks/{name}/file — save edited content. Body: {path, content}.
pub async fn put_file(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<PutFile>,
) -> Response {
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    match files::write_file(&stack.dir, &body.path, &body.content) {
        Ok(size) => (StatusCode::OK, Json(json!({ "ok": true, "size": size }))).into_response(),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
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
