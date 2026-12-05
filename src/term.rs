//! Interactive terminal: attach the browser's terminal to a running container.
//!
//! Two endpoints back the terminal dialog (the vendored xterm.js in
//! `static/vendor/`, wired up in `static/app.js`):
//!
//! - `GET /api/stacks/{name}/services/{service}/shells` probes the running
//!   container for the shells that exist in it, so the dialog can suggest
//!   them instead of guessing. The probe is a non-TTY `exec` of
//!   `sh -c 'command -v …'` over a fixed candidate list; whatever it finds
//!   is a suggestion only — any path stays manually enterable.
//! - `GET /api/stacks/{name}/services/{service}/attach?shell=/bin/bash`
//!   upgrades to a WebSocket and bridges it to a TTY `exec` of that shell.
//!   Binary WS frames carry raw terminal bytes in both directions; JSON text
//!   frames control the session (`{"type":"resize",…}` from the client,
//!   `{"type":"exit","code":…}` from the server when the shell ends).
//!
//! Both talk to the Docker Engine API directly — a terminal is per-container,
//! and compose has nothing to say about exec. The shell path reaches exec as
//! a single argv element: no shell parsing, no word splitting, so whatever
//! the user typed is exactly what runs (spaces and metacharacters included).
//!
//! The app has no auth by design (see `require_dockrs_header`), and the
//! attach endpoint is the sharpest edge in it — it runs an arbitrary binary
//! in a container. Two things keep that from being a drive-by hazard: the
//! server binds loopback by default, and the WebSocket handshake is rejected
//! when its `Origin` does not match the request's `Host` (browsers always
//! send `Origin` on an upgrade; non-browser clients omit it and pass).

use std::sync::Arc;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bollard::container::LogOutput;
use bollard::errors::Error;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::query_parameters::ResizeExecOptions;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::api::{AppState, json_err, valid_service_name};
use crate::engine;

/// The probe script: `command -v` prints one resolved path per candidate
/// shell that exists, in this order — `sh` first because every shell-capable
/// image has it, the rest by prevalence. Run under `sh`, the one shell a
/// shell-capable image is guaranteed to have; an image without any makes the
/// probe fail, which the dialog reports as "no suggestions" (manual entry is
/// always allowed, so that is a fine outcome, not an error).
const PROBE_SCRIPT: &str =
    r#"for c in sh bash dash ash zsh ksh tcsh csh fish; do command -v "$c"; done"#;

/// Upper bound for the whole probe (exec create + start + output). A shell
/// that exists answers instantly, so anything past this is a wedged daemon
/// or a container that cannot run the probe — reported as "no suggestions",
/// never as a hung dialog.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest shell path the attach endpoint accepts. Real paths are far
/// shorter; the cap bounds what a hand-crafted request can put on the
/// command line (the path is a single argv element, so it cannot do anything
/// worse than name a very long file).
const MAX_SHELL_PATH: usize = 256;

/// Query parameters of the attach endpoint.
#[derive(Deserialize)]
pub struct AttachQuery {
    /// Path of the shell to exec, e.g. `/bin/bash`. Required — a missing or
    /// invalid value is a 400 (see `valid_shell_path`).
    shell: Option<String>,
}

/// GET /api/stacks/{name}/services/{service}/shells — which shells the
/// service's running container actually has, as suggestions for the terminal
/// dialog.
///
/// Best-effort by design: only "no engine / no stack / nothing running" are
/// errors. A probe that fails or times out answers 200 with an empty list —
/// the dialog keeps its manual path entry, which is the fallback, not a
/// failure state.
pub async fn probe_shells(
    State(state): State<Arc<AppState>>,
    Path((name, service)): Path<(String, String)>,
) -> Response {
    // Same guard as the per-service actions: the name must be a sane service
    // identifier before it goes anywhere near the engine.
    if !valid_service_name(&service) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid service name `{service}`"),
        );
    }
    let Some(engine) = state.engine() else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker engine unavailable".into(),
        );
    };
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let container = match running_container(&engine, &stack.name, &service).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("service `{service}` has no running container"),
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("docker engine list failed: {e}"),
            );
        }
    };

    let (shells, probed) =
        match tokio::time::timeout(PROBE_TIMEOUT, probe_container_shells(&engine, &container.id))
            .await
        {
            Ok(Ok(out)) => (parse_shell_lines(&out), true),
            Ok(Err(e)) => {
                tracing::debug!("shell probe for {} failed: {e}", container.id);
                (Vec::new(), false)
            }
            Err(_) => {
                tracing::debug!("shell probe for {} timed out", container.id);
                (Vec::new(), false)
            }
        };
    let mut body = json!({ "shells": shells });
    if !probed || body["shells"].as_array().is_some_and(Vec::is_empty) {
        body["note"] = json!("no shells found in the container");
    }
    (StatusCode::OK, Json(body)).into_response()
}

/// GET /api/stacks/{name}/services/{service}/attach?shell=… — the terminal's
/// WebSocket: upgrades to a bridged TTY exec of `shell` (see [`bridge`]).
///
/// Everything that can still be a plain HTTP error is checked before the
/// upgrade; after it there is no status line left to carry bad news, so a
/// failure travels as a WS error frame instead.
pub async fn attach(
    State(state): State<Arc<AppState>>,
    Path((name, service)): Path<(String, String)>,
    Query(query): Query<AttachQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !valid_service_name(&service) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid service name `{service}`"),
        );
    }
    let shell = query.shell.unwrap_or_default();
    if let Err(msg) = valid_shell_path(&shell) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    if !origin_allowed(&headers) {
        return json_err(
            StatusCode::FORBIDDEN,
            "cross-site WebSocket handshake rejected".into(),
        );
    }
    let Some(engine) = state.engine() else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "docker engine unavailable".into(),
        );
    };
    let Some(stack) = state.find_stack(&name) else {
        return json_err(StatusCode::NOT_FOUND, format!("stack `{name}` not found"));
    };
    let container = match running_container(&engine, &stack.name, &service).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("service `{service}` has no running container"),
            );
        }
        Err(e) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("docker engine list failed: {e}"),
            );
        }
    };

    // The exec is created before the upgrade so a failure here (the container
    // died between the list and this call, the daemon refuses) is still a
    // plain HTTP error the client can render.
    let exec = match engine
        .docker()
        .create_exec(
            &container.id,
            CreateExecOptions {
                attach_stdin: Some(true),
                attach_stdout: Some(true),
                // A TTY merges stderr into stdout; a separate stderr stream
                // is exactly what the CLI does not ask for.
                attach_stderr: Some(false),
                tty: Some(true),
                // One argv element: the path runs verbatim, no shell involved.
                cmd: Some(vec![shell.clone()]),
                ..Default::default()
            },
        )
        .await
    {
        Ok(exec) => exec,
        Err(e) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("could not create the shell exec: {e}"),
            );
        }
    };

    ws.on_upgrade(move |socket| bridge(socket, engine, exec.id))
}

/// The WebSocket side of the terminal: bridges `socket` to the already
/// created TTY exec `exec_id`.
///
/// - binary WS frames carry raw terminal bytes in both directions (client →
///   exec stdin; exec stdout → client);
/// - text frames are JSON control messages: the client sends
///   `{"type":"resize","cols":…,"rows":…}`, and the server reports the
///   shell's exit with `{"type":"exit","code":…}` before closing.
///
/// The loop ends when either side ends. When the exec's output stream ends
/// the shell exited — its exit code is reported first. When the WebSocket
/// closes or errors, everything is dropped: the upgraded connection to the
/// daemon dies with it, the daemon-side pty hangs up, and the shell takes
/// the SIGHUP that follows — so an abandoned terminal never leaves a shell
/// running in the container.
async fn bridge(socket: WebSocket, engine: Arc<engine::Engine>, exec_id: String) {
    let docker = engine.docker().clone();
    // Split up front: the two halves are then independent locals, and the
    // select! below borrows each exactly once.
    let (mut sink, mut stream) = socket.split();

    let (mut input, mut output) = match docker
        .start_exec(
            &exec_id,
            Some(StartExecOptions {
                detach: false,
                tty: true,
                ..Default::default()
            }),
        )
        .await
    {
        Ok(StartExecResults::Attached { input, output }) => (input, output),
        Ok(StartExecResults::Detached) => {
            let _ = sink
                .send(Message::Text(
                    json!({ "type": "error", "message": "the exec did not attach" })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
        Err(e) => {
            let _ = sink
                .send(Message::Text(
                    json!({ "type": "error", "message": format!("could not start the shell: {e}") })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    loop {
        tokio::select! {
            frame = output.next() => {
                let Some(frame) = frame else {
                    // The shell exited: report its code, then close. A daemon
                    // that has not recorded the code yet (the stream can end
                    // a moment before the reaping is visible) reads as -1.
                    let code = docker
                        .inspect_exec(&exec_id)
                        .await
                        .ok()
                        .and_then(|r| r.exit_code)
                        .unwrap_or(-1);
                    let _ = sink
                        .send(Message::Text(
                            json!({ "type": "exit", "code": code }).to_string().into(),
                        ))
                        .await;
                    return;
                };
                match frame {
                    Ok(chunk) => {
                        // A TTY exec's output is raw terminal bytes, one
                        // `Console` record per daemon chunk; the multiplexed
                        // variants are matched defensively so a stray frame
                        // still reaches the terminal instead of vanishing.
                        let bytes = match chunk {
                            LogOutput::Console { message }
                            | LogOutput::StdOut { message }
                            | LogOutput::StdErr { message } => message,
                            LogOutput::StdIn { .. } => continue,
                        };
                        if sink.send(Message::Binary(bytes)).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        // Control frame: resize is the only one the client
                        // sends. Anything unparseable is ignored — a terminal
                        // that keeps running at its old size beats one that
                        // dies over a bad frame.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.as_str()) {
                            if v.get("type").and_then(|t| t.as_str()) == Some("resize") {
                                let cols = v
                                    .get("cols")
                                    .and_then(|c| c.as_u64())
                                    .unwrap_or(80)
                                    .clamp(1, 512) as i32;
                                let rows = v
                                    .get("rows")
                                    .and_then(|r| r.as_u64())
                                    .unwrap_or(24)
                                    .clamp(1, 512) as i32;
                                // A failed resize is not fatal either.
                                let _ = docker
                                    .resize_exec(&exec_id, ResizeExecOptions { h: rows, w: cols })
                                    .await;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        // Raw stdin. The bundled client sends its control
                        // frames as text; binary keeps the protocol honest
                        // for anything else that speaks it.
                        if input.write_all(&data).await.is_err() || input.flush().await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(_)) => return,
                    // Ping/Pong: answered automatically underneath.
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// The running container of `service` in the `project` stack, if any: the
/// same label match the status collector uses (`project` + `service` +
/// running), sorted by name so a scaled service resolves deterministically
/// to its alphabetically-first running container.
async fn running_container(
    engine: &engine::Engine,
    project: &str,
    service: &str,
) -> Result<Option<engine::ContainerInfo>, Error> {
    let mut running: Vec<engine::ContainerInfo> = engine
        .list_containers()
        .await?
        .into_iter()
        .filter(|c| {
            c.running
                && c.project.as_deref() == Some(project)
                && c.service.as_deref() == Some(service)
        })
        .collect();
    running.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(running.into_iter().next())
}

/// Runs the probe exec in `container` and collects everything it wrote to
/// stdout. Non-TTY, so the daemon frames the output into stdout/stderr
/// records; only stdout matters — `command -v` prints paths there, and a
/// shell that does not exist is silent. The stream ends when the probe
/// command exits.
async fn probe_container_shells(
    engine: &engine::Engine,
    container: &str,
) -> Result<Vec<u8>, Error> {
    let exec = engine
        .docker()
        .create_exec(
            container,
            CreateExecOptions {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                tty: Some(false),
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    PROBE_SCRIPT.to_string(),
                ]),
                ..Default::default()
            },
        )
        .await?;
    let StartExecResults::Attached {
        mut output, ..
    } = engine
        .docker()
        .start_exec(
            &exec.id,
            Some(StartExecOptions {
                detach: false,
                tty: false,
                ..Default::default()
            }),
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    while let Some(frame) = output.next().await {
        match frame {
            Ok(LogOutput::StdOut { message }) => out.extend_from_slice(&message),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Parses the probe's stdout into shell paths: one per line, in the order
/// `command -v` printed them (candidate order), deduplicated. Lines that
/// are not plausible paths are skipped — `command -v` resolves every
/// candidate to an absolute path, so anything else is a builtin name, stray
/// output, or a path too long/malformed to offer.
fn parse_shell_lines(stdout: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(stdout).lines() {
        let line = line.trim();
        if !line.starts_with('/')
            || line.len() > MAX_SHELL_PATH
            || line.chars().any(char::is_control)
        {
            continue;
        }
        if !out.iter().any(|s| s == line) {
            out.push(line.to_string());
        }
    }
    out
}

/// Validates a user-supplied shell path. It reaches exec as a single argv
/// element — nothing is parsed or split — so the checks are about protocol
/// sanity, not injection: non-empty, bounded, and free of control
/// characters (which could spoof the WS control frames or the UI).
fn valid_shell_path(s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Err("shell path must not be empty".into());
    }
    if s.len() > MAX_SHELL_PATH {
        return Err(format!(
            "shell path too long (max {MAX_SHELL_PATH} bytes)"
        ));
    }
    if s.chars().any(char::is_control) {
        return Err("shell path must not contain control characters".into());
    }
    Ok(())
}

/// The WebSocket upgrade's CSRF guard: a browser always sends `Origin` on a
/// handshake, so a page from another origin cannot complete one silently —
/// its origin shows up here and gets rejected against the request's `Host`.
/// Non-browser clients (curl, the test client) omit `Origin` entirely and
/// are allowed through: the app has no auth by design and binds loopback by
/// default, so the check exists solely to stop drive-by browsers, which
/// always identify themselves.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    // `null` is what sandboxed iframes and file:// pages send — never a real
    // page served by this server.
    if origin == "null" {
        return false;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    // Origin is `scheme://authority`; only the authority matters — the app is
    // plain HTTP and has no scheme of its own to compare.
    origin
        .split_once("://")
        .is_some_and(|(_, authority)| authority == host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(v) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(v).unwrap());
        }
        if let Some(v) = host {
            headers.insert(header::HOST, HeaderValue::from_str(v).unwrap());
        }
        headers
    }

    #[test]
    fn probe_output_parses_to_deduped_paths_in_order() {
        // `command -v` prints one resolved path per line, in candidate
        // order; duplicates and stray output are dropped, order kept.
        let out = b"/bin/sh\n/bin/bash\n/bin/sh\nnot a path\n\n";
        assert_eq!(
            parse_shell_lines(out),
            vec!["/bin/sh".to_string(), "/bin/bash".to_string()]
        );
    }

    #[test]
    fn probe_output_skips_unusable_lines() {
        // Control characters could spoof the WS control protocol, and an
        // overlong line is not a path worth offering; both are skipped.
        let mut out = b"/bin/sh\n".to_vec();
        out.extend_from_slice(b"/bin/\x07bell\n");
        out.extend_from_slice(format!("/{}\n", "x".repeat(MAX_SHELL_PATH + 1)).as_bytes());
        assert_eq!(parse_shell_lines(&out), vec!["/bin/sh".to_string()]);
    }

    #[test]
    fn shell_path_validation() {
        assert!(valid_shell_path("/bin/sh").is_ok());
        // A path with spaces is fine — it is one argv element, no parsing.
        assert!(valid_shell_path("/opt/my shells/bash").is_ok());
        assert!(valid_shell_path("").is_err());
        assert!(valid_shell_path(&"/bin/\u{1}").is_err());
        assert!(valid_shell_path(&"x".repeat(MAX_SHELL_PATH + 1)).is_err());
        // Exactly at the cap is allowed.
        assert!(valid_shell_path(&"x".repeat(MAX_SHELL_PATH)).is_ok());
    }

    #[test]
    fn origin_check_lets_non_browsers_and_same_site_pages_through() {
        // No Origin at all: curl, the test client — allowed by design.
        assert!(origin_allowed(&headers(None, Some("127.0.0.1:9000"))));
        // Origin authority equal to Host: a page served by this server.
        assert!(origin_allowed(&headers(
            Some("http://127.0.0.1:9000"),
            Some("127.0.0.1:9000"),
        )));
        // Any other authority: a cross-site page, rejected.
        assert!(!origin_allowed(&headers(
            Some("http://evil.example"),
            Some("127.0.0.1:9000"),
        )));
        // Sandboxed iframe / file:// pages send `null`.
        assert!(!origin_allowed(&headers(Some("null"), Some("127.0.0.1:9000"))));
        // An Origin with no Host to compare against cannot be verified.
        assert!(!origin_allowed(&headers(Some("http://x.example"), None)));
    }
}
