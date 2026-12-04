use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::stacks;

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
