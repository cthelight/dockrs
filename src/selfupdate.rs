//! Self-update plumbing: recognizing dockrs's own container, and the
//! chaperone that swaps it from the outside.
//!
//! When dockrs runs as a stack it maintains (its own directory under the
//! stacks dir), the stack's Update action would normally recreate the very
//! container that is running the update — and the compose CLI subprocess
//! lives *inside* that container, so it dies before the replacement is
//! created. Instead, the update action pulls in-process and then hands the
//! dangerous half to a **chaperone**: a short-lived container started from
//! dockrs's own image (by image id, so it is guaranteed to be present
//! locally) that runs the same `docker compose up -d` from outside the
//! blast radius, health-gates the new container, and rolls back to the old
//! image if the new one never comes up healthy.
//!
//! Two pieces live here:
//!
//! - [`SelfIdentity`] — best-effort detection of which container dockrs
//!   itself is running in (cgroup path first, hostname as a fallback).
//!   Detection failure is harmless: the feature simply stays inert and
//!   updates behave like any other stack's.
//! - The `dockrs chaperone` subcommand (`chaperone_main`) — the
//!   chaperone's whole job, dispatched from `main` before the server
//!   starts, exactly like the `health` probe.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow};
use bollard::Docker;
use bollard::models::{
    ContainerCreateBody, ContainerStateStatusEnum, HealthConfig, HealthStatusEnum, HostConfig,
};
use bollard::query_parameters::{ListContainersOptionsBuilder, TagImageOptionsBuilder};

use crate::engine::Engine;
use crate::stacks::{self, ComposeCmd, Stack};

/// Prefix of the chaperone container's name. The full name carries dockrs's
/// own 12-char container id as a suffix, so two dockrs instances sharing a
/// daemon never collide on the name.
pub const CHAPERONE_PREFIX: &str = "dockrs-selfupdate";

/// The chaperone ran the update and the new container came up healthy.
pub const EXIT_OK: i32 = 0;
/// The update failed, but the rollback restored the old image and it is
/// healthy again.
pub const EXIT_ROLLED_BACK: i32 = 1;
/// Nothing was changed: the chaperone aborted before the recreate (missing
/// stack/compose/engine/inspect), or `up -d` failed while leaving the old
/// container running.
pub const EXIT_UNTOUCHED: i32 = 2;
/// The old container is gone and the rollback could not restore it —
/// manual intervention is needed.
pub const EXIT_BROKEN: i32 = 3;

/// How long `up -d` may take (same budget as the normal Update action's
/// `up -d --build`).
const UP_TIMEOUT: Duration = Duration::from_secs(900);
/// How long the chaperone looks for a replacement container after `up -d`
/// returns. `up -d` is synchronous for the recreate it performs, so this is
/// only a short grace for the daemon's async removal of the old container.
const REPLACEMENT_GRACE: Duration = Duration::from_secs(10);
/// How long the new container gets to become healthy. The image's health
/// check runs every 30 s with a 5 s start period, so the first verdict
/// lands around 35 s; the cap only catches a wedged start.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(180);
/// With no health check defined, "running for this long" is the gate.
const PLAIN_RUNNING_GATE: Duration = Duration::from_secs(10);
/// Poll interval of the health gate and the replacement search.
const POLL: Duration = Duration::from_secs(3);

/* ---------- self-identification ---------- */

/// Best-effort identity of the container dockrs is running in: every
/// candidate string that may match one of its containers. Empty when dockrs
/// runs outside a container (bare-metal dev run) — then self-update stays
/// inert and updates behave like any other stack's.
#[derive(Debug, Clone, Default)]
pub struct SelfIdentity {
    candidates: Vec<String>,
}

impl SelfIdentity {
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

/// Detects dockrs's own container identity.
///
/// The primary source is `/proc/self/cgroup`: under Docker the container id
/// appears in the cgroup path (cgroupfs driver: `/docker/<64-hex>`; systemd
/// driver: `docker-<64-hex>.scope`). Every maximal run of exactly 64 hex
/// digits is a candidate, innermost last. The hostname is the fallback
/// (see [`hostname_candidate`]); candidates are matched against the
/// container list's ids *and* names (see [`find_own`]), so either shape
/// resolves.
pub fn detect_identity() -> SelfIdentity {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(content) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in content.lines() {
            for id in hex64_runs(line) {
                if !candidates.contains(&id) {
                    candidates.push(id);
                }
            }
        }
    }
    if let Some(h) = hostname_candidate()
        && !candidates.contains(&h)
    {
        candidates.push(h);
    }
    SelfIdentity { candidates }
}

/// The hostname as an identity candidate, or `None` when it can't be one.
///
/// `/proc/sys/kernel/hostname` is namespaced per container: Docker's default
/// is the 12-char short id, and compose may set it to the container name —
/// either resolves against the container list (see [`find_own`]).
///
/// The candidate only counts inside a container: Docker and Podman create
/// `/.dockerenv` at container start, and a bare-metal run never has that
/// file. Without the gate, a machine whose hostname happens to equal a
/// container name on the daemon would match that container and take the
/// self-update path for it.
fn hostname_candidate() -> Option<String> {
    if !std::path::Path::new("/.dockerenv").exists() {
        return None;
    }
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let h = h.trim();
    let sane = !h.is_empty()
        && h.len() <= 64
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    sane.then(|| h.to_string())
}

/// Maximal runs of exactly 64 hex digits in `s`, lowercased, in order of
/// appearance. A cgroup path like `/docker/<id>` or
/// `docker-<id>.scope` yields the id; unrelated 64-hex words would too,
/// which is harmless — matching verifies against the real container list.
fn hex64_runs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if c.is_ascii_hexdigit() {
            cur.push(c.to_ascii_lowercase());
        } else {
            if cur.len() == 64 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() == 64 {
        out.push(cur);
    }
    out
}

/// Whether `info`'s id matches a candidate: the full id, or a candidate
/// that is at least a 12-char prefix of it (Docker's short-id hostname
/// form).
fn matches_id(info: &crate::engine::ContainerInfo, id: &SelfIdentity) -> bool {
    id.candidates.iter().any(|c| {
        let c = c.as_str();
        info.id == c || (c.len() >= 12 && info.id.starts_with(c))
    })
}

/// Whether `info`'s name equals a candidate (the hostname compose sets).
fn matches_name(info: &crate::engine::ContainerInfo, id: &SelfIdentity) -> bool {
    id.candidates
        .iter()
        .any(|c| c.as_str() == info.name.as_str())
}

/// The container dockrs is running in, per the identity's candidates —
/// `None` when running outside a container or when no container matches
/// (e.g. the daemon cannot be reached).
///
/// Id matches win over name matches: the cgroup-derived id names *this*
/// container, while a hostname is only a fallback that could coincidentally
/// equal another container's name — it must never outrank the id.
pub async fn find_own(engine: &Engine, id: &SelfIdentity) -> Option<crate::engine::ContainerInfo> {
    if id.is_empty() {
        return None;
    }
    let list = engine.list_containers().await.ok()?;
    list.iter()
        .find(|c| matches_id(c, id))
        .or_else(|| list.iter().find(|c| matches_name(c, id)))
        .cloned()
}

/* ---------- chaperone container spec ---------- */

/// The chaperone container's name for dockrs's own container id: the shared
/// prefix plus the 12-char short id (unique per dockrs instance on a
/// daemon, stable across updates so a leftover can be cleaned up).
pub fn chaperone_name(self_id: &str) -> String {
    let short: String = self_id.chars().take(12).collect();
    format!("{CHAPERONE_PREFIX}-{short}")
}

/// The create body for the chaperone container, derived from the inspect of
/// dockrs's own container:
///
/// - **image**: dockrs's own image *id* — guaranteed to be present locally
///   (it is what is running right now), and id-pinned so a tag moving
///   cannot change what the chaperone runs.
/// - **cmd**: the `chaperone` subcommand with the stack name and dockrs's
///   container id. The image's entrypoint (`/dockrs`) applies.
/// - **env**: dockrs's own environment — carries `DOCKER_HOST` (if set) and
///   `DOCKRS_STACKS_DIR`, so the chaperone discovers the same stack and
///   reaches the same daemon.
/// - **binds / mounts**: dockrs's own binds and mount specifications — the
///   Docker socket and the stacks directory. Without them the chaperone has
///   neither the daemon nor the compose file. Both shapes are copied: short
///   syntax (`-v`) lands in `binds`, long syntax (`--mount` / compose's
///   `volumes:` long form) in `mounts`.
/// - **network**: only `host` is inherited; everything else gets the
///   default bridge. The chaperone talks to the daemon through the socket
///   mount, so it needs no network of its own — except when dockrs itself
///   is on the host network and reaches a `tcp://` daemon on localhost.
/// - **labels**: a marker of its own, deliberately *not* dockrs's compose
///   labels — the chaperone must never look like a member of the stack it
///   is updating.
/// - **healthcheck**: disabled (`Test: ["NONE"]`). The image's own
///   `HEALTHCHECK` probes `/api/health`, which the chaperone never serves —
///   without this, a chaperone busy building or gating would show a
///   misleading `(unhealthy)` in `docker ps` for the whole update.
pub fn chaperone_create_body(
    old: &bollard::models::ContainerInspectResponse,
    stack: &str,
    self_id: &str,
) -> Result<ContainerCreateBody> {
    let image = old
        .image
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("the old container reports no image id"))?
        .to_string();
    let config = old.config.as_ref();
    let env = config.and_then(|c| c.env.clone()).unwrap_or_default();
    let network_mode = old
        .host_config
        .as_ref()
        .and_then(|h| h.network_mode.as_deref())
        .filter(|m| *m == "host")
        .map(str::to_string);
    Ok(ContainerCreateBody {
        image: Some(image),
        cmd: Some(vec![
            "chaperone".to_string(),
            "--stack".to_string(),
            stack.to_string(),
            "--container".to_string(),
            self_id.to_string(),
        ]),
        env: Some(env),
        labels: Some(HashMap::from([
            ("dockrs.selfupdate".to_string(), "1".to_string()),
            ("dockrs.stack".to_string(), stack.to_string()),
        ])),
        healthcheck: Some(HealthConfig {
            test: Some(vec!["NONE".to_string()]),
            ..Default::default()
        }),
        host_config: Some(HostConfig {
            binds: old.host_config.as_ref().and_then(|h| h.binds.clone()),
            mounts: old.host_config.as_ref().and_then(|h| h.mounts.clone()),
            network_mode,
            ..Default::default()
        }),
        ..Default::default()
    })
}

/* ---------- the chaperone subcommand ---------- */

/// Entry point of `dockrs chaperone --stack <name> --container <id>`,
/// dispatched from `main` before the server starts (like `health`). Parses
/// the arguments, brings up a minimal runtime, and maps the outcome to the
/// process exit code (see the `EXIT_*` constants).
pub fn chaperone_main(argv: &[String]) -> i32 {
    let mut stack: Option<String> = None;
    let mut container: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        match (argv[i].as_str(), argv.get(i + 1)) {
            ("--stack", Some(v)) => {
                stack = Some(v.clone());
                i += 2;
            }
            ("--container", Some(v)) => {
                container = Some(v.clone());
                i += 2;
            }
            (other, _) => {
                eprintln!("[self-update] unexpected argument `{other}`");
                eprintln!("usage: dockrs chaperone --stack <name> --container <id>");
                return EXIT_UNTOUCHED;
            }
        }
    }
    let (Some(stack), Some(container)) = (stack, container) else {
        eprintln!("usage: dockrs chaperone --stack <name> --container <id>");
        return EXIT_UNTOUCHED;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[self-update] cannot start the runtime: {e}");
            return EXIT_UNTOUCHED;
        }
    };
    runtime.block_on(run_chaperone(&stack, &container))
}

/// The chaperone's whole job. Never panics on the update path: every
/// failure maps to an exit code (see the `EXIT_*` constants) and a log
/// line, because the chaperone is the last line of recovery — the process
/// that started it is already gone or about to be.
async fn run_chaperone(stack_name: &str, old_id: &str) -> i32 {
    match chaperone(stack_name, old_id).await {
        Ok(code) => code,
        Err(e) => {
            // Anything unexpected after the prerequisites: treat it as the
            // worst case (manual intervention) and say why.
            eprintln!("[self-update] {e:#}");
            EXIT_BROKEN
        }
    }
}

async fn chaperone(stack_name: &str, old_id: &str) -> Result<i32> {
    // --- Phase 0: prerequisites. Every failure here happens before
    // anything is touched, so it exits UNTOUCHED.
    let stacks_dir =
        PathBuf::from(std::env::var("DOCKRS_STACKS_DIR").unwrap_or_else(|_| "stacks".to_string()));
    let Some(stack) = stacks::discover(&stacks_dir)
        .into_iter()
        .find(|s| s.name == stack_name)
    else {
        eprintln!(
            "[self-update] stack `{stack_name}` not found in {} — nothing to do",
            stacks_dir.display()
        );
        return Ok(EXIT_UNTOUCHED);
    };
    let compose = match ComposeCmd::detect().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[self-update] no docker compose available: {e} — nothing to do");
            return Ok(EXIT_UNTOUCHED);
        }
    };
    let engine = match Engine::connect_with_defaults() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[self-update] docker engine connection failed: {e} — nothing to do");
            return Ok(EXIT_UNTOUCHED);
        }
    };
    let docker = engine.docker().clone();

    // Snapshot of the old container — the rollback asset: the image
    // reference the compose file resolves to (what the rollback re-tags)
    // and the image id that reference should point at again. The service
    // name finds the recreated container afterwards.
    let old = match docker.inspect_container(old_id, None).await {
        Ok(i) => i,
        Err(e) => {
            eprintln!(
                "[self-update] cannot inspect the old container {old_id}: {e} — \
                 aborting without touching anything"
            );
            return Ok(EXIT_UNTOUCHED);
        }
    };
    let old_ref = old
        .config
        .as_ref()
        .and_then(|c| c.image.as_deref())
        .unwrap_or("")
        .to_string();
    let old_image_id = old.image.clone().unwrap_or_default();
    let service = old
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|m| m.get("com.docker.compose.service"))
        .cloned();
    eprintln!(
        "[self-update] old container {old_id}: image ref `{old_ref}`, image id `{old_image_id}`, service `{}`",
        service.as_deref().unwrap_or("?")
    );

    // --- Phase 1: apply. The same command the normal Update action runs
    // (`up -d --build --remove-orphans`), from outside the blast radius.
    // The pull already happened in dockrs before the handoff, so this
    // recreates with the freshly pulled images.
    let up = compose_run(
        &compose,
        &stack,
        &["up", "-d", "--build", "--remove-orphans"],
        UP_TIMEOUT,
    )
    .await;
    let up_ok = matches!(&up, Ok(o) if o.ok);
    if let Err(e) = &up {
        eprintln!("[self-update] compose up could not run: {e}");
    }

    // Did anything get recreated? (A container of the same project/service
    // that is not the old one.)
    let mut known: HashSet<String> = HashSet::from([old_id.to_string()]);
    let new_id = find_replacement(
        &docker,
        &stack.name,
        service.as_deref(),
        &known,
        REPLACEMENT_GRACE,
    )
    .await;

    match (up_ok, new_id) {
        // Compose is happy and nothing changed: dockrs is already up to
        // date — the old container never died, the watcher on its side
        // clears the health flag.
        (true, None) => {
            eprintln!("[self-update] compose reported no changes — dockrs is already up to date");
            Ok(EXIT_OK)
        }
        // `up -d` failed and nothing was recreated: if the old container
        // is still running, nothing was touched (the failure is reported
        // by the exit code and the logs above); if it is *not* running,
        // compose died mid-recreate and the rollback has to bring the old
        // image back.
        (false, None) => {
            if container_running(&docker, old_id).await {
                eprintln!(
                    "[self-update] update failed and the old container is untouched — \
                     nothing to roll back"
                );
                Ok(EXIT_UNTOUCHED)
            } else {
                eprintln!(
                    "[self-update] update failed and the old container is gone — rolling back"
                );
                let ok = rollback(
                    &docker,
                    &compose,
                    &stack,
                    &old_ref,
                    &old_image_id,
                    &mut known,
                    service.as_deref(),
                )
                .await;
                Ok(if ok { EXIT_ROLLED_BACK } else { EXIT_BROKEN })
            }
        }
        // Something was recreated (whether or not `up -d` exited cleanly):
        // the gate decides.
        (_, Some(new_id)) => {
            known.insert(new_id.clone());
            if wait_healthy(&docker, &new_id, HEALTH_TIMEOUT).await {
                eprintln!("[self-update] the new container is healthy — update succeeded");
                return Ok(EXIT_OK);
            }
            eprintln!("[self-update] the new container never became healthy — rolling back");
            let ok = rollback(
                &docker,
                &compose,
                &stack,
                &old_ref,
                &old_image_id,
                &mut known,
                service.as_deref(),
            )
            .await;
            Ok(if ok { EXIT_ROLLED_BACK } else { EXIT_BROKEN })
        }
    }
}

/// Re-points the old image reference at the old image id (the pull moved
/// the tag), recreates the stack with `--force-recreate`, and health-gates
/// the result. Returns true when the rollback container is healthy.
async fn rollback(
    docker: &Docker,
    compose: &ComposeCmd,
    stack: &Stack,
    old_ref: &str,
    old_image_id: &str,
    known: &mut HashSet<String>,
    service: Option<&str>,
) -> bool {
    // A digest reference (`repo@sha256:…`) cannot be re-tagged, and without
    // the old image id there is nothing to restore.
    if old_ref.is_empty() || old_ref.contains('@') || old_image_id.is_empty() {
        eprintln!(
            "[self-update] rollback not possible: image ref `{old_ref}` / id `{old_image_id}` \
             cannot be re-tagged — manual intervention needed"
        );
        return false;
    }
    if let Err(e) = docker
        .tag_image(
            old_image_id,
            Some(TagImageOptionsBuilder::default().tag(old_ref).build()),
        )
        .await
    {
        eprintln!("[self-update] rollback: could not re-tag {old_image_id} → {old_ref}: {e}");
        return false;
    }
    eprintln!("[self-update] rollback: re-tagged {old_ref} → {old_image_id}, recreating");
    let up = compose_run(
        compose,
        stack,
        &["up", "-d", "--force-recreate", "--remove-orphans"],
        UP_TIMEOUT,
    )
    .await;
    if let Err(e) = &up {
        eprintln!("[self-update] rollback: compose up could not run: {e}");
    } else if !up.as_ref().is_ok_and(|o| o.ok) {
        eprintln!(
            "[self-update] rollback: compose up exited non-zero — still checking what came up"
        );
    }
    let Some(id) = find_replacement(docker, &stack.name, service, known, REPLACEMENT_GRACE).await
    else {
        eprintln!("[self-update] rollback: no container appeared — manual intervention needed");
        return false;
    };
    known.insert(id.clone());
    if wait_healthy(docker, &id, HEALTH_TIMEOUT).await {
        eprintln!("[self-update] rollback: the old version is running and healthy");
        true
    } else {
        eprintln!(
            "[self-update] rollback: the old version did not come up healthy — manual intervention needed"
        );
        false
    }
}

/// Runs a compose command with the chaperone's output streamed to stdout
/// (so `docker logs <chaperone>` shows the whole story), the same way the
/// job machinery streams into the log hub.
async fn compose_run(
    compose: &ComposeCmd,
    stack: &Stack,
    args: &[&str],
    timeout: Duration,
) -> Result<stacks::CommandOutput> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
    let drain = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            println!("[self-update] {line}");
        }
    });
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = compose.run(stack, &owned, timeout, Some(tx)).await;
    // Let the drain move the last lines out before returning (bounded, so a
    // stalled drain can never hang the chaperone).
    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    out
}

/// Whether the container is in Docker's `running` state.
async fn container_running(docker: &Docker, id: &str) -> bool {
    docker
        .inspect_container(id, None)
        .await
        .is_ok_and(|i| i.state.as_ref().and_then(|s| s.running).unwrap_or(false))
}

/// The first container of the project (and service, when known) that is not
/// in `exclude` — the recreated one. Polls for `grace`: `up -d` is
/// synchronous for the recreate it performs, so this only absorbs the
/// daemon's async removal of the old container. `None` when nothing new
/// appeared (compose had no changes to apply).
async fn find_replacement(
    docker: &Docker,
    project: &str,
    service: Option<&str>,
    exclude: &HashSet<String>,
    grace: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        let listing = docker
            .list_containers(Some(
                ListContainersOptionsBuilder::default().all(true).build(),
            ))
            .await;
        if let Ok(list) = listing {
            // Most recently created wins, should several match (a retry or
            // a duplicate should not happen, but a deterministic pick beats
            // a coin flip).
            let mut best: Option<(i64, String)> = None;
            for s in list {
                let id =
                    s.id.as_deref()
                        .unwrap_or("")
                        .trim_start_matches('/')
                        .to_string();
                if exclude.contains(&id) {
                    continue;
                }
                let labels = s.labels.as_ref();
                let label = |k: &str| {
                    labels
                        .and_then(|m| m.get(k))
                        .map(|v| v.as_str())
                        .unwrap_or("")
                };
                if label("com.docker.compose.project") != project {
                    continue;
                }
                if let Some(sv) = service
                    && label("com.docker.compose.service") != sv
                {
                    continue;
                }
                let created = s.created.unwrap_or(0);
                if best.as_ref().is_none_or(|(c, _)| created > *c) {
                    best = Some((created, id));
                }
            }
            if let Some((_, id)) = best {
                return Some(id);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether an inspected container's health check will actually run.
///
/// Docker reports a *disabled* check (`--no-healthcheck`, compose
/// `healthcheck: disable: true`) as `Test: ["NONE"]` with `State.Health`
/// null forever, so the gate must not wait for a `HEALTHY` verdict that can
/// never arrive (it would roll back a healthy update) — it has to fall back
/// to "stays running". Hence: active means a real, non-empty test command
/// that is not the `NONE` disable marker. An empty `Test` (inherit from the
/// image) does not appear in an inspect response either way.
fn healthcheck_active(test: Option<&Vec<String>>) -> bool {
    test.is_some_and(|t| !t.is_empty() && !(t.len() == 1 && t[0] == "NONE"))
}

/// The health gate: waits for the container to report `healthy` (the image
/// ships a `HEALTHCHECK`, so the daemon's verdict is the real one), or —
/// when the check is absent *or disabled* (see [`healthcheck_active`]) — to
/// stay `running` for [`PLAIN_RUNNING_GATE`]. An `exited`/`dead` state or an
/// `unhealthy` verdict fails fast; anything else waits out the timeout.
async fn wait_healthy(docker: &Docker, id: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut running_since: Option<tokio::time::Instant> = None;
    let mut has_healthcheck: Option<bool> = None;
    loop {
        let insp = match docker.inspect_container(id, None).await {
            Ok(i) => i,
            Err(e) => {
                eprintln!("[self-update] health gate: cannot inspect {id}: {e}");
                return false;
            }
        };
        let state = insp.state.as_ref();
        // A terminal state can never become healthy.
        if let Some(ContainerStateStatusEnum::EXITED) | Some(ContainerStateStatusEnum::DEAD) =
            state.and_then(|s| s.status.as_ref())
        {
            return false;
        }
        if state.and_then(|s| s.running).unwrap_or(false) {
            let health = state
                .and_then(|s| s.health.as_ref())
                .and_then(|h| h.status.as_ref());
            match health {
                Some(HealthStatusEnum::HEALTHY) => return true,
                Some(HealthStatusEnum::UNHEALTHY) => return false,
                // STARTING, NONE, or absent: with no *active* health check,
                // staying up is the best signal available.
                _ => {
                    let hc = *has_healthcheck.get_or_insert_with(|| {
                        healthcheck_active(
                            insp.config
                                .as_ref()
                                .and_then(|c| c.healthcheck.as_ref())
                                .and_then(|h| h.test.as_ref()),
                        )
                    });
                    if !hc {
                        let since = running_since.get_or_insert_with(tokio::time::Instant::now);
                        if since.elapsed() >= PLAIN_RUNNING_GATE {
                            return true;
                        }
                    }
                }
            }
        } else {
            // Not running (created, restarting, paused): the gate measures
            // an *unbroken* run — a restart resets the clock, so a container
            // crash-looping without a health check can never pass it.
            running_since = None;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/* ---------- tests ---------- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ContainerInfo;

    fn info(id: &str, name: &str) -> ContainerInfo {
        ContainerInfo {
            id: id.to_string(),
            name: name.to_string(),
            service: None,
            project: None,
            state: "running".to_string(),
            running: true,
        }
    }

    fn identity(cands: &[&str]) -> SelfIdentity {
        SelfIdentity {
            candidates: cands.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn hex64_runs_finds_ids_in_cgroup_paths() {
        let id = "a".repeat(64);
        // cgroupfs driver
        assert_eq!(hex64_runs(&format!("0::/docker/{id}")), vec![id.clone()]);
        // systemd driver
        assert_eq!(
            hex64_runs(&format!("0::/system.slice/docker-{id}.scope")),
            vec![id.clone()]
        );
        // cgroup v1: the id lives in one subsystem line, others are bare
        let v1 = format!("11:pids:/docker/{id}\n4:hugetlb:/\n1:name=systemd:/");
        assert_eq!(hex64_runs(v1.split('\n').next().unwrap()), vec![id.clone()]);
        // A docker-in-docker path carries both ids, outermost first.
        let outer = "b".repeat(64);
        let nested = format!("0::/docker/{outer}/docker/{id}");
        assert_eq!(hex64_runs(&nested), vec![outer, id]);
    }

    #[test]
    fn hex64_runs_ignores_wrong_lengths_and_non_hex() {
        assert!(hex64_runs("0::/docker/abc123").is_empty()); // too short
        let long = "c".repeat(65);
        assert!(hex64_runs(&format!("0::/docker/{long}")).is_empty()); // too long
        assert!(hex64_runs("0::/init.scope").is_empty());
        // Uppercase hex normalizes to lowercase.
        let upper = "D".repeat(64);
        assert_eq!(hex64_runs(&upper), vec!["d".repeat(64)]);
    }

    #[test]
    fn matching_covers_id_prefixes_and_names() {
        let full = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let real = info(full, "mystack-dockrs-1");
        // The full id matches by id.
        assert!(matches_id(&real, &identity(&[full])));
        // Docker's default hostname is the 12-char short id.
        assert!(matches_id(&real, &identity(&[&full[..12]])));
        // Compose may set the hostname to the container name.
        assert!(matches_name(&real, &identity(&["mystack-dockrs-1"])));
        // Unrelated containers do not match either shape.
        let other = info("f".repeat(64).as_str(), "other");
        assert!(!matches_id(&other, &identity(&[full])));
        assert!(!matches_name(&other, &identity(&[full])));
        // A short candidate shorter than 12 never prefix-matches.
        assert!(!matches_id(&real, &identity(&[&full[..8]])));
    }

    #[test]
    fn id_and_name_matching_are_separable_for_ranking() {
        // find_own ranks id matches above name matches, so the two must be
        // distinguishable: a name-only hit (a hostname that coincidentally
        // equals another container's name) matches_name but not matches_id.
        let full = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let named = identity(&["mystack-dockrs-1"]);
        let decoy = info("f".repeat(64).as_str(), "mystack-dockrs-1");
        assert!(matches_name(&decoy, &named));
        assert!(!matches_id(&decoy, &named));
        // The real container matches both shapes of the id candidate.
        let real = info(full, "mystack-dockrs-1");
        assert!(matches_id(&real, &named) || matches_name(&real, &named));
        let by_id = identity(&[full, &full[..12]]);
        assert!(matches_id(&real, &by_id));
        // A 64-hex hostname candidate that is not the id matches nothing
        // (it can only be a name).
        let other = identity(&["a".repeat(64).as_str()]);
        assert!(!matches_id(&real, &other));
        assert!(!matches_name(&real, &other));
    }

    #[test]
    fn chaperone_name_is_prefixed_and_scoped() {
        let full = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(chaperone_name(full), "dockrs-selfupdate-e3b0c44298fc");
        // Two instances on one daemon get different names.
        let other = "0".repeat(64);
        assert_ne!(chaperone_name(full), chaperone_name(&other));
    }

    #[test]
    fn chaperone_args_parse() {
        // Bad or missing arguments never start the runtime: they exit
        // UNTOUCHED with a usage line. (chaperone_main's parse loop is
        // exercised through its exit codes; the happy path needs a daemon,
        // so it is covered by the e2e/manual flow.)
        let argv: Vec<String> = ["--stack".to_string()].into();
        assert_eq!(chaperone_main(&argv), EXIT_UNTOUCHED);
        let argv: Vec<String> = ["--nope".to_string(), "x".to_string()].into();
        assert_eq!(chaperone_main(&argv), EXIT_UNTOUCHED);
    }

    #[test]
    fn disabled_healthcheck_is_not_active() {
        // The gate's fallback hinges on telling a *disabled* check from an
        // active one. Docker reports `--no-healthcheck` / compose
        // `healthcheck: disable: true` as Test: ["NONE"] — trusting
        // `is_some()` there would wait out the timeout and roll back a
        // healthy update.
        let none = vec!["NONE".to_string()];
        assert!(!healthcheck_active(Some(&none)));
        let empty: Vec<String> = vec![];
        assert!(!healthcheck_active(Some(&empty))); // inherit marker, never in inspect
        assert!(!healthcheck_active(None)); // no health check at all
        // Real commands are active, in both Docker forms.
        let cmd = vec![
            "CMD".to_string(),
            "/dockrs".to_string(),
            "health".to_string(),
        ];
        assert!(healthcheck_active(Some(&cmd)));
        let sh = vec!["CMD-SHELL".to_string(), "exit 0".to_string()];
        assert!(healthcheck_active(Some(&sh)));
    }

    /// A full inspect fixture: the fields [`chaperone_create_body`] reads.
    fn inspect_fixture() -> bollard::models::ContainerInspectResponse {
        use bollard::models::{ContainerConfig, ContainerInspectResponse, Mount};
        ContainerInspectResponse {
            image: Some("sha256:oldimageid".to_string()),
            config: Some(ContainerConfig {
                env: Some(vec![
                    "DOCKER_HOST=unix:///var/run/docker.sock".to_string(),
                    "DOCKRS_STACKS_DIR=/stacks".to_string(),
                ]),
                ..Default::default()
            }),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    "/var/run/docker.sock:/var/run/docker.sock".to_string(),
                ]),
                mounts: Some(vec![Mount {
                    source: Some("/stacks".to_string()),
                    target: Some("/stacks".to_string()),
                    ..Default::default()
                }]),
                network_mode: Some("host".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn chaperone_create_body_copies_the_spec_and_disables_its_healthcheck() {
        const SELF: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let body = chaperone_create_body(&inspect_fixture(), "mystack", SELF).expect("builds");

        // Runs from the old container's image id — guaranteed present locally.
        assert_eq!(body.image.as_deref(), Some("sha256:oldimageid"));
        // The chaperone subcommand; the image's entrypoint (/dockrs) applies.
        assert_eq!(
            body.cmd,
            Some(vec![
                "chaperone".to_string(),
                "--stack".to_string(),
                "mystack".to_string(),
                "--container".to_string(),
                SELF.to_string(),
            ])
        );
        // Env rides along (DOCKER_HOST, stacks dir) so it reaches the same daemon.
        assert_eq!(
            body.env,
            Some(vec![
                "DOCKER_HOST=unix:///var/run/docker.sock".to_string(),
                "DOCKRS_STACKS_DIR=/stacks".to_string(),
            ])
        );
        // Its own marker labels — never the compose labels, so the chaperone
        // must not look like a member of the stack it is updating.
        let labels = body.labels.as_ref().expect("labels");
        assert_eq!(
            labels.get("dockrs.selfupdate").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            labels.get("dockrs.stack").map(String::as_str),
            Some("mystack")
        );
        // Health check disabled: the image's HEALTHCHECK probes /api/health,
        // which the chaperone never serves — `docker ps` must not show it
        // (unhealthy) for the whole update.
        assert_eq!(
            body.healthcheck.as_ref().and_then(|h| h.test.as_ref()),
            Some(&vec!["NONE".to_string()])
        );
        // Both volume shapes are copied — the R2 lesson: binds *and* mounts.
        let host = body.host_config.as_ref().expect("host_config");
        assert_eq!(
            host.binds,
            Some(vec![
                "/var/run/docker.sock:/var/run/docker.sock".to_string()
            ])
        );
        assert_eq!(host.mounts.as_ref().map(Vec::len), Some(1));
        // Host network is inherited because the old container was on it.
        assert_eq!(host.network_mode.as_deref(), Some("host"));
    }

    #[test]
    fn chaperone_create_body_needs_an_image_and_drops_non_host_network() {
        const SELF: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        // No image id: nothing to run from — refuse rather than start a
        // chaperone with an empty image.
        let no_image = bollard::models::ContainerInspectResponse {
            image: None,
            ..Default::default()
        };
        assert!(chaperone_create_body(&no_image, "mystack", SELF).is_err());

        // A bridge-networked old container: the chaperone needs no network of
        // its own (it talks to the daemon through the socket mount), so only
        // "host" is meaningful to inherit — "bridge" must be dropped.
        let bridged = bollard::models::ContainerInspectResponse {
            image: Some("sha256:oldimageid".to_string()),
            host_config: Some(HostConfig {
                network_mode: Some("bridge".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = chaperone_create_body(&bridged, "mystack", SELF).expect("builds");
        assert_eq!(
            body.host_config
                .as_ref()
                .and_then(|h| h.network_mode.as_deref()),
            None
        );
        // Absent binds/mounts stay absent — no panic, no empty vectors.
        assert!(
            body.host_config
                .as_ref()
                .and_then(|h| h.binds.as_ref())
                .is_none()
        );
        assert!(
            body.host_config
                .as_ref()
                .and_then(|h| h.mounts.as_ref())
                .is_none()
        );
    }
}
