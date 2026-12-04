mod ansi;
mod api;
mod files;
mod stacks;

use std::path::PathBuf;
use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let host = std::env::var("DOCKRS_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let port: u16 = std::env::var("DOCKRS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let stacks_dir = PathBuf::from(
        std::env::var("DOCKRS_STACKS_DIR").unwrap_or_else(|_| "stacks".to_string()),
    );

    if host == "0.0.0.0" {
        tracing::warn!(
            "binding to 0.0.0.0 with no auth — anyone on your network can control Docker. \
             set DOCKRS_HOST=127.0.0.1 for local-only use"
        );
    }

    let compose = match stacks::ComposeCmd::detect().await {
        Ok(c) => {
            tracing::info!("docker compose available: {}", c.version());
            Some(c)
        }
        Err(e) => {
            tracing::error!("{e} — the UI will load, but stack actions will fail");
            None
        }
    };

    let found = stacks::discover(&stacks_dir);
    tracing::info!(
        "dockrs ready — {} stack(s) in {}",
        found.len(),
        stacks_dir.display()
    );

    let state = Arc::new(api::AppState::new(stacks_dir.clone(), compose));

    let index_html = include_str!("../static/index.html");
    let style_css = include_str!("../static/style.css");
    let app_js = include_str!("../static/app.js");
    let highlight_js = include_str!("../static/highlight.js");

    let app = Router::new()
        .route(
            "/",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    index_html.to_string(),
                )
            }),
        )
        .route(
            "/style.css",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    style_css.to_string(),
                )
            }),
        )
        .route(
            "/app.js",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    app_js.to_string(),
                )
            }),
        )
        .route(
            "/highlight.js",
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    highlight_js.to_string(),
                )
            }),
        )
        .route("/api/health", get(api::health))
        .route("/api/stacks", get(api::list_stacks))
        .route("/api/stacks/{name}/files", get(api::list_files))
        .route(
            "/api/stacks/{name}/file",
            get(api::get_file).put(api::put_file),
        )
        .route("/api/stacks/{name}/logs", get(api::stack_logs_live))
        .route("/api/stacks/{name}/{action}", post(api::stack_action))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!("listening on http://{host}:{port}");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutting down");
        })
        .await?;
    Ok(())
}
