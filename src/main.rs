mod ansi;
mod api;
mod disk;
mod engine;
mod files;
mod logs;
mod selfupdate;
mod stacks;
mod term;

use std::path::PathBuf;
use std::sync::Arc;

use tracing_subscriber::EnvFilter;

/// How long axum's graceful shutdown may take to drain open connections
/// after Ctrl+C before the watchdog force-exits the process.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

fn main() -> anyhow::Result<()> {
    // `dockrs health` is a self-contained liveness probe — this is what the
    // container's HEALTHCHECK runs (a scratch image has no shell or curl to
    // borrow). It makes one request to /api/health and exits 0 on HTTP 200,
    // 1 otherwise. Dispatched before the async runtime starts so the probe
    // works with zero setup.
    if std::env::args().nth(1).as_deref() == Some("health") {
        std::process::exit(probe_health());
    }
    // `dockrs chaperone` is the self-update's outside-in updater: started
    // from dockrs's own image, it recreates the dockrs container (which is
    // what kills the process that started it), health-gates the new
    // container, and rolls back to the old image if it never comes up
    // healthy. Dispatched here like `health`; the exit code is the chaperone's
    // verdict (see selfupdate::EXIT_*).
    if std::env::args().nth(1).as_deref() == Some("chaperone") {
        let argv: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(selfupdate::chaperone_main(&argv));
    }
    server()
}

/// Runs the probe and maps the result to an exit code.
fn probe_health() -> i32 {
    let host = std::env::var("DOCKRS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    // A wildcard bind address isn't a connect target; loopback is.
    let connect_host = match host.as_str() {
        "0.0.0.0" | "::" | "*" => "127.0.0.1",
        h => h,
    };
    let port: u16 = std::env::var("DOCKRS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    match http_get_status(connect_host, port) {
        Ok(200) => {
            println!("healthy");
            0
        }
        Ok(code) => {
            eprintln!("unhealthy: HTTP {code}");
            1
        }
        Err(e) => {
            eprintln!("unhealthy: {e}");
            1
        }
    }
}

/// Minimal HTTP/1.0 GET that returns just the response status code. Pure
/// std and synchronous on purpose: a health probe that depends on the async
/// runtime it's checking would be circular, and the container image has
/// nothing else to borrow.
fn http_get_status(host: &str, port: u16) -> std::io::Result<u16> {
    use std::io::{BufRead, Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("no address"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"GET /api/health HTTP/1.0\r\nHost: dockrs\r\n\r\n")?;
    // Status line only: one line, bounded so a broken server can't make us
    // buffer forever. `take` consumes the stream, which is fine — nothing
    // writes after this point. (read_line rejects non-utf8 for us.)
    let mut line = String::new();
    std::io::BufReader::new(stream.take(256)).read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    // Skip "HTTP/1.1"; the next token is the code.
    let _version = parts.next();
    parts
        .next()
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad status line"))
}

/// Waits for the first shutdown signal: Ctrl+C or SIGTERM (what `docker
/// stop` sends). Returns false only if the signal handlers couldn't be
/// installed at all.
///
/// dockrs runs as PID 1 in its container image, and the kernel does not
/// apply default signal dispositions to PID 1 — an unhandled SIGTERM is
/// silently ignored, so without this the container would always die by
/// SIGKILL after the stop timeout. Each call registers its own handlers;
/// tokio broadcasts to every registered handler, so the watchdog and
/// axum's shutdown each see every signal.
#[cfg(unix)]
async fn wait_shutdown_signal() -> bool {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("cannot watch SIGTERM: {e}");
            return tokio::signal::ctrl_c().await.is_ok();
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => r.is_ok(),
        _ = terminate.recv() => true,
    }
}

#[cfg(not(unix))]
async fn wait_shutdown_signal() -> bool {
    tokio::signal::ctrl_c().await.is_ok()
}

#[tokio::main]
async fn server() -> anyhow::Result<()> {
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

    // Native Docker Engine API client for live state and usage. The
    // underlying client connects lazily, so this only fails on an
    // unparseable DOCKER_HOST; a daemon that is down (or comes back later)
    // surfaces per request and heals on its own — no re-probe needed.
    let engine = match engine::Engine::connect_with_defaults() {
        Ok(e) => {
            tracing::info!("docker engine API available");
            Some(Arc::new(e))
        }
        Err(e) => {
            tracing::error!(
                "docker engine connection failed: {e} — the UI will load, but stack status and usage will be unavailable"
            );
            None
        }
    };

    let found = stacks::discover(&stacks_dir);
    tracing::info!(
        "dockrs ready — {} stack(s) in {}",
        found.len(),
        stacks_dir.display()
    );

    let state = Arc::new(api::AppState::new(stacks_dir.clone(), compose, engine));
    // Pick up a Docker install that happened after startup without a restart.
    api::spawn_compose_reprobe(state.clone());
    // Background collector: one Engine API pass per tick (container list +
    // one-shot stats for the running ones) feeds both caches — every
    // stack's status and a short per-stack usage history — so status,
    // list, and stats requests all stay instant.
    api::spawn_collector(state.clone());
    let app = api::router(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!("listening on http://{host}:{port}");

    // Watchdog for the shutdown signal (Ctrl+C or SIGTERM — see
    // wait_shutdown_signal): axum's graceful shutdown stops accepting
    // connections but then waits for every open connection to finish on
    // its own — a long-lived SSE log stream never does, so the process
    // would hang forever after the first signal. This task bounds the
    // wait: a second signal exits immediately, and after the grace
    // period the process exits even if connections are still open.
    // (tokio broadcasts every signal to all registered handlers, so this
    // task and axum's handler each see every press.) Exit code 0: the
    // shutdown was deliberate, the watchdog only cut off stragglers.
    tokio::spawn(async {
        if !wait_shutdown_signal().await {
            return;
        }
        tokio::select! {
            _ = wait_shutdown_signal() => {
                tracing::warn!("second shutdown signal — exiting immediately");
            }
            _ = tokio::time::sleep(SHUTDOWN_GRACE) => {
                tracing::warn!(
                    "connections still open {:?} after shutdown signal — exiting anyway",
                    SHUTDOWN_GRACE
                );
            }
        }
        std::process::exit(0);
    });

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if wait_shutdown_signal().await {
                tracing::info!("shutting down — send the signal again to force-exit");
            }
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::http_get_status;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Runs `respond` against one connection on an ephemeral port and
    /// returns the port. The listener thread answers a single request, so
    /// tests can't leak state into each other.
    fn with_responding_server(respond: impl FnOnce(&mut TcpListener) + Send + 'static) -> u16 {
        let mut listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || respond(&mut listener));
        port
    }

    #[test]
    fn status_200_is_parsed() {
        let port = with_responding_server(|l| {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                .unwrap();
        });
        assert_eq!(http_get_status("127.0.0.1", port).unwrap(), 200);
    }

    #[test]
    fn non_200_status_is_returned_not_an_error() {
        let port = with_responding_server(|l| {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                .unwrap();
        });
        assert_eq!(http_get_status("127.0.0.1", port).unwrap(), 503);
    }

    #[test]
    fn refused_connection_is_an_error() {
        // Bind, grab the port, then drop: nothing is listening anymore.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(http_get_status("127.0.0.1", port).is_err());
    }

    #[test]
    fn garbage_response_is_an_error() {
        let port = with_responding_server(|l| {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            s.write_all(b"not http at all\r\n").unwrap();
        });
        assert!(http_get_status("127.0.0.1", port).is_err());
    }
}
