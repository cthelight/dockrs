mod ansi;
mod api;
mod files;
mod stacks;

use std::path::PathBuf;
use std::sync::Arc;

use tracing_subscriber::EnvFilter;

/// How long axum's graceful shutdown may take to drain open connections
/// after Ctrl+C before the watchdog force-exits the process.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Local-only by default: the app has no auth, so exposing it should be
    // an explicit choice.
    let host = std::env::var("DOCKRS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = match std::env::var("DOCKRS_PORT") {
        Ok(v) => match v.parse() {
            Ok(p) => p,
            Err(_) => {
                tracing::warn!("invalid DOCKRS_PORT `{v}` — falling back to 8080");
                8080
            }
        },
        Err(_) => 8080,
    };
    let stacks_dir =
        PathBuf::from(std::env::var("DOCKRS_STACKS_DIR").unwrap_or_else(|_| "stacks".to_string()));

    if !host.starts_with("127.") && host != "::1" && host != "localhost" {
        tracing::warn!(
            "binding to {host} with no auth — anyone who can reach this port can control Docker"
        );
    }
    if !stacks_dir.is_dir() {
        tracing::warn!(
            "stacks directory `{}` is missing or not a directory — no stacks will be found",
            stacks_dir.display()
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
    // Pick up a Docker install that happened after startup without a restart.
    api::spawn_compose_reprobe(state.clone());
    // Background usage collector: samples `compose stats` for every stack
    // and keeps a short history, so status/stats requests stay instant
    // instead of spawning the (slow) stats command per poll.
    api::spawn_stats_collector(state.clone());
    // Background status collector: samples `compose ps` for every stack,
    // so the list endpoint serves status from memory instead of spawning
    // a compose process per stack per poll.
    api::spawn_status_collector(state.clone());
    let app = api::router(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!("listening on http://{host}:{port}");

    // Watchdog for Ctrl+C: axum's graceful shutdown stops accepting
    // connections but then waits for every open connection to finish on
    // its own — a long-lived SSE log stream never does, so the process
    // would hang forever after the first Ctrl+C. This task bounds the
    // wait: a second Ctrl+C exits immediately, and after the grace
    // period the process exits even if connections are still open.
    // (tokio's ctrl_c() broadcasts to every concurrent waiter, so this
    // task and axum's handler each see every press.) Exit code 0: the
    // shutdown was deliberate, the watchdog only cut off stragglers.
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::warn!("second Ctrl+C — exiting immediately");
            }
            _ = tokio::time::sleep(SHUTDOWN_GRACE) => {
                tracing::warn!(
                    "connections still open {:?} after Ctrl+C — exiting anyway",
                    SHUTDOWN_GRACE
                );
            }
        }
        std::process::exit(0);
    });

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutting down — press Ctrl+C again to force-exit");
        })
        .await?;
    Ok(())
}
