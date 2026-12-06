//! Native Docker Engine API access for live state and resource usage.
//!
//! The previous implementation shelled out to `docker compose ps` /
//! `docker compose stats --no-stream` every couple of seconds: each poll
//! forked a full compose process (hundreds of MB of I/O, ~100 ms–1 s of
//! wall time per stack), even though the Docker Engine exposes everything
//! needed over its HTTP API. [`Engine`] wraps [bollard] and replaces that
//! with two native calls:
//!
//! - one `GET /containers/json?all=1` for all container state (statuses), and
//! - a one-shot `GET /containers/{id}/stats` per running container for
//!   usage, fetched with bounded parallelism.
//!
//! `docker compose` is still used for what only compose knows: resolving
//! compose files and performing the real operations (`up`, `down`,
//! `build`, ...). Everything state-shaped — status, usage, logs, and the
//! restart/update container probes — comes from the Engine API.
//!
//! CPU percentages are computed from the delta between successive one-shot
//! stats samples — the same formula `docker stats` uses — so the very first
//! sample for a container has no baseline to diff against and reports 0.0,
//! exactly like the compose-based collector did on its first poll.
//!
//! Connection handling follows the Docker CLI: `DOCKER_HOST`, then
//! `DOCKER_CONTEXT`, then the CLI's context store ([`Engine::connect_with_defaults`]).
//! Note that `ssh://` hosts are not supported (bollard's `ssh` feature is
//! off). API version negotiation is deliberately skipped: the client sends
//! requests unversioned and the daemon answers with its own latest API
//! version.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bollard::Docker;
use bollard::errors::Error;
use bollard::models::{
    ContainerStatsResponse, ContainerSummary, ContainerSummaryHealthStatusEnum,
    ContainerSummaryStateEnum,
};
use bollard::query_parameters::{ListContainersOptionsBuilder, StatsOptionsBuilder};
use futures_util::{StreamExt, future::join_all};
use serde::Serialize;
use tokio::sync::Semaphore;

/// How many per-container stats requests may be in flight at once. The
/// daemon handles the requests quickly; the cap keeps a stack of stopped
/// or wedged containers from turning one collection pass into a stampede.
const STATS_CONCURRENCY: usize = 8;

/// Upper bound for any single Engine API request. A request still pending
/// after this is treated as a failure for that container (the same effect
/// the old per-call compose timeout had); it never blocks the whole pass.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Live state of one container, mapped for the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerInfo {
    /// Container id (Docker's long hex id, leading slash stripped).
    pub id: String,
    /// Container name, leading slash stripped (e.g. `mystack-web-1`).
    pub name: String,
    /// Compose service name, or `None` for containers without the label.
    pub service: Option<String>,
    /// Compose project name (the stack this container belongs to), or
    /// `None` for containers without the label.
    pub project: Option<String>,
    /// State string as the UI shows it: a Docker state (`running`, `exited`,
    /// ...) or, for a running container with a health check, the health
    /// (`unhealthy`, `starting`).
    pub state: String,
    /// True when the container is in Docker's `running` state — regardless
    /// of what the health check says. Drives which containers get sampled.
    pub running: bool,
}

/// One-shot resource usage of a container — a `stats` row in the UI. The
/// serialized shape is part of the API contract with the web client.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerStats {
    /// Full container name (e.g. `mystack-web-1`).
    pub name: String,
    /// CPU usage in percent of one core, rounded to 2 decimals; 0.0 for the
    /// first sample (no previous sample to diff against).
    pub cpu_pct: f64,
    /// Memory used in bytes; `None` when the daemon reported nothing.
    pub mem_used: Option<u64>,
    /// Memory limit in bytes; `None` when the daemon reported no limit.
    pub mem_limit: Option<u64>,
    /// Memory usage in percent of the limit, rounded to 2 decimals; 0.0
    /// when the limit is unknown or zero.
    pub mem_pct: f64,
}

/// A CPU counter pair from one stats sample, kept per container so the next
/// sample can compute a delta.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CpuSample {
    /// Cumulative CPU time consumed by the container, in nanoseconds.
    total: u64,
    /// Cumulative CPU time across the whole system, in nanoseconds.
    system: u64,
}

/// Native Docker Engine API client.
///
/// The underlying [bollard] client connects lazily, so constructing an
/// `Engine` never touches the daemon: a missing or dead socket surfaces as
/// an error from the call that needs it, which lets the engine heal itself
/// when Docker comes back without any re-probing. Constructing only fails
/// on an unparseable `DOCKER_HOST` URI.
///
/// Not `Clone`: the CPU-sample history and the stats concurrency cap are
/// per-connection state; share one engine via `Arc`.
pub struct Engine {
    docker: Docker,
    /// Previous CPU sample per container id, for delta-based CPU% between
    /// one-shot stats calls. Pruned to the listed containers on every pass
    /// so it cannot grow unboundedly.
    prev_cpu: Mutex<HashMap<String, CpuSample>>,
    /// Caps concurrent per-container stats requests.
    permits: Semaphore,
}

impl Engine {
    /// Build an engine from the default Docker connection: honors
    /// `DOCKER_HOST`, `DOCKER_CONTEXT` and the Docker CLI context store,
    /// just like the `docker` CLI (`ssh://` hosts are not supported).
    /// Does not contact the daemon.
    pub fn connect_with_defaults() -> Result<Self, Error> {
        Ok(Self::from_docker(Docker::connect_with_defaults()?))
    }

    /// Build an engine from an existing client — the test hook for pointing
    /// the engine at a fake Docker API server.
    pub fn from_docker(docker: Docker) -> Self {
        Self {
            docker,
            prev_cpu: Mutex::new(HashMap::new()),
            permits: Semaphore::new(STATS_CONCURRENCY),
        }
    }

    /// The underlying Engine API client, for the operations that need
    /// endpoints `Engine` does not wrap yet (the terminal's exec calls).
    /// `Docker` is `Clone` and cheap to clone; the client connects lazily.
    pub fn docker(&self) -> &Docker {
        &self.docker
    }

    /// All containers (running or not) via a single Engine API call.
    pub async fn list_containers(&self) -> Result<Vec<ContainerInfo>, Error> {
        let summaries: Vec<ContainerSummary> = self
            .docker
            .list_containers(Some(
                ListContainersOptionsBuilder::default().all(true).build(),
            ))
            .await?;
        Ok(summaries.iter().map(from_summary).collect())
    }

    /// One-shot stats for the running containers, with bounded parallelism.
    ///
    /// Infallible from the caller's view: a container whose sample fails
    /// (timeout, daemon error, container removed mid-pass) is silently
    /// dropped — it simply gets no `stats` row this tick, mirroring compose
    /// skipping what it cannot read. CPU% is computed against the previous
    /// sample for each container; the samples are stored for the next call
    /// and pruned to `containers` so vanished containers leak nothing.
    pub async fn sample_stats(&self, containers: &[ContainerInfo]) -> Vec<ContainerStats> {
        let sampled = join_all(containers.iter().filter(|c| c.running).map(|info| {
            let docker = self.docker.clone();
            let permits = &self.permits;
            async move {
                // The permit bounds in-flight requests and is held for the
                // whole (timed) request, so a wedged container can never
                // monopolise the cap.
                let _permit = permits.acquire().await.expect("stats semaphore closed");
                match one_shot_stats(&docker, &info.id).await {
                    Ok(stats) => Some((info, stats)),
                    Err(e) => {
                        tracing::debug!("stats for {} failed: {e}", info.id);
                        None
                    }
                }
            }
        }))
        .await;

        let mut out = Vec::with_capacity(sampled.len());
        for (info, stats) in sampled.into_iter().flatten() {
            out.push(self.usage_row(info, stats));
        }
        // Containers that disappeared stop carrying CPU baselines. Samples
        // of containers whose fetch failed this tick are kept (they are in
        // `containers`), so the next pass still has a baseline to diff.
        // A set, not a list: the retain checks membership per stored
        // sample, so a Vec would make the prune quadratic.
        let live: HashSet<&str> = containers.iter().map(|c| c.id.as_str()).collect();
        self.prev_cpu
            .lock()
            .expect("cpu sample mutex poisoned")
            .retain(|id, _| live.contains(id.as_str()));
        out
    }

    /// Turn a raw one-shot stats response into a [`ContainerStats`] row,
    /// updating the stored CPU sample so the next call can compute a delta.
    fn usage_row(&self, info: &ContainerInfo, stats: ContainerStatsResponse) -> ContainerStats {
        let cpu_stats = stats.cpu_stats.as_ref();
        let current = cpu_stats.and_then(|cs| {
            let usage = cs.cpu_usage.as_ref()?;
            Some(CpuSample {
                total: usage.total_usage?,
                system: cs.system_cpu_usage?,
            })
        });
        // The daemon reports the online CPU count with every sample; fall
        // back to the host's only when it says nothing (or zero).
        let online_cpus = cpu_stats
            .and_then(|cs| cs.online_cpus)
            .filter(|c| *c > 0)
            .map(|c| c as usize)
            .unwrap_or_else(host_cpus);
        // Diff against the stored baseline and store the new one under a
        // single mutex acquisition (an earlier version locked twice per
        // container per tick).
        let cpu_pct = match (current, self.prev_sample(&info.id, current)) {
            (Some(cur), Some(prev)) => cpu_percent(cur, prev, online_cpus),
            // First sample for this container (or an unreadable one): no
            // baseline to diff against yet.
            _ => 0.0,
        };

        let mem = stats.memory_stats.as_ref();
        let mem_used = mem.and_then(|m| m.usage);
        let mem_limit = mem.and_then(|m| m.limit).filter(|&l| l > 0);
        let mem_pct = match (mem_used, mem_limit) {
            (Some(used), Some(limit)) => round2(used as f64 / limit as f64 * 100.0),
            _ => 0.0,
        };

        ContainerStats {
            name: info.name.clone(),
            cpu_pct,
            mem_used,
            mem_limit,
            mem_pct,
        }
    }

    /// Reads the stored CPU baseline for a container, replaces it with
    /// `sample` when one is given, and returns the previous value — all in
    /// one mutex acquisition. `None` leaves the stored baseline untouched
    /// (a response without readable CPU stats must not erase the baseline
    /// the next tick diffs against).
    fn prev_sample(&self, id: &str, sample: Option<CpuSample>) -> Option<CpuSample> {
        let mut map = self.prev_cpu.lock().expect("cpu sample mutex poisoned");
        let prev = map.get(id).copied();
        if let Some(s) = sample {
            map.insert(id.to_string(), s);
        }
        prev
    }
}

/// One stats request with a hard timeout, so a wedged container can never
/// stall the whole collection pass.
async fn one_shot_stats(docker: &Docker, id: &str) -> Result<ContainerStatsResponse, Error> {
    let fetch = async {
        // Box::pin: the stream's opaque type doesn't advertise `Unpin`.
        let mut stream = Box::pin(
            docker.stats(
                id,
                Some(
                    StatsOptionsBuilder::default()
                        .stream(false)
                        // A single sample: the daemon answers once and closes.
                        // Without this it would wait for a second cycle.
                        .one_shot(true)
                        .build(),
                ),
            ),
        );
        stream
            .next()
            .await
            .transpose()?
            .ok_or_else(|| Error::IOError {
                err: std::io::Error::other("stats stream closed without a sample"),
            })
    };
    tokio::time::timeout(REQUEST_TIMEOUT, fetch)
        .await
        .map_err(|_| Error::RequestTimeoutError)?
}

/// CPU% between two successive samples: the container's CPU-time delta over
/// the system's, scaled by the number of online CPUs — the formula
/// `docker stats` uses. Counters moving backwards (daemon restart, cgroup
/// reset) saturate to zero rather than produce nonsense.
fn cpu_percent(current: CpuSample, previous: CpuSample, online_cpus: usize) -> f64 {
    let cpu_delta = current.total.saturating_sub(previous.total) as f64;
    let system_delta = current.system.saturating_sub(previous.system) as f64;
    if system_delta <= 0.0 || online_cpus == 0 {
        return 0.0;
    }
    round2(cpu_delta / system_delta * online_cpus as f64 * 100.0)
}

/// Host CPU count, used only when the stats response omits `online_cpus`.
/// A syscall on every call, so it's resolved once and cached.
fn host_cpus() -> usize {
    static CACHES: OnceLock<usize> = OnceLock::new();
    *CACHES.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    })
}

/// Rounds to 2 decimals — the precision `docker stats` prints at.
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Map an Engine API container summary to UI state, applying the same rules
/// the compose-based collector applied:
///
/// - a running container with a health check reports the health string
///   (`unhealthy`, `starting`) instead of `running`; `healthy`, `none` or
///   no health block keep `running`,
/// - an absent state (the API always sends one) reports `unknown`,
/// - names and ids lose Docker's leading slash,
/// - compose labels identify the stack (`project`) and service.
fn from_summary(s: &ContainerSummary) -> ContainerInfo {
    let state = s.state.unwrap_or(ContainerSummaryStateEnum::EMPTY);
    let running = state == ContainerSummaryStateEnum::RUNNING;
    let mut state_str = match state {
        ContainerSummaryStateEnum::EMPTY => "unknown",
        ContainerSummaryStateEnum::CREATED => "created",
        ContainerSummaryStateEnum::RUNNING => "running",
        ContainerSummaryStateEnum::PAUSED => "paused",
        ContainerSummaryStateEnum::RESTARTING => "restarting",
        ContainerSummaryStateEnum::EXITED => "exited",
        ContainerSummaryStateEnum::REMOVING => "removing",
        ContainerSummaryStateEnum::DEAD => "dead",
        ContainerSummaryStateEnum::STOPPING => "stopping",
        ContainerSummaryStateEnum::STOPPED => "stopped",
    }
    .to_string();
    if running {
        match s.health.as_ref().and_then(|h| h.status.as_ref()) {
            Some(ContainerSummaryHealthStatusEnum::UNHEALTHY) => state_str = "unhealthy".into(),
            Some(ContainerSummaryHealthStatusEnum::STARTING) => state_str = "starting".into(),
            // HEALTHY / NONE / EMPTY / absent → plain "running".
            _ => {}
        }
    }
    let label = |key: &str| {
        s.labels
            .as_ref()
            .and_then(|m| m.get(key))
            .filter(|v| !v.is_empty())
            .cloned()
    };
    ContainerInfo {
        id: s
            .id
            .as_deref()
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string(),
        name: s
            .names
            .as_ref()
            .and_then(|n| n.first())
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_default(),
        service: label("com.docker.compose.service"),
        project: label("com.docker.compose.project"),
        state: state_str,
        running,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{
        ContainerCpuStats, ContainerCpuUsage, ContainerMemoryStats, ContainerSummary,
        ContainerSummaryHealth, ContainerSummaryHealthStatusEnum,
    };

    /// An engine that never contacts a daemon (the URI is only parsed, and
    /// the tests below never issue a request).
    fn test_engine() -> Engine {
        Engine::from_docker(
            Docker::connect_with_host("unix:///var/run/docker.sock").expect("parse unix uri"),
        )
    }

    fn sample(total: u64, system: u64) -> CpuSample {
        CpuSample { total, system }
    }

    #[test]
    fn cpu_percent_uses_the_delta_and_online_cpus() {
        // 123456 ns of container CPU over 1 ms of system CPU on 4 CPUs:
        // 0.123456 × 4 × 100 = 49.3824 → 49.38.
        let cur = sample(1_123_456, 1_000_000 + 1_000_000);
        let prev = sample(1_000_000, 1_000_000);
        assert_eq!(cpu_percent(cur, prev, 4), 49.38);
        // A full core on a 4-CPU host reads as 100%.
        let cur = sample(2_000_000, 8_000_000);
        let prev = sample(1_000_000, 4_000_000);
        assert_eq!(cpu_percent(cur, prev, 4), 100.0);
    }

    #[test]
    fn cpu_percent_guards_zero_and_backwards_counters() {
        // No system movement: nothing to divide by.
        let s = sample(5, 5);
        assert_eq!(cpu_percent(s, s, 4), 0.0);
        // Backwards counters (daemon restart, cgroup reset): saturating
        // deltas give 0.0, never a negative or absurd percentage.
        assert_eq!(cpu_percent(sample(1, 2), sample(9, 8), 4), 0.0);
        // Zero online CPUs is treated as unreadable, not as division.
        assert_eq!(cpu_percent(sample(9, 8), sample(1, 2), 0), 0.0);
    }

    fn summary_with(state: ContainerSummaryStateEnum, health: Option<&str>) -> ContainerSummary {
        let health = health.map(|h| ContainerSummaryHealth {
            status: Some(match h {
                "unhealthy" => ContainerSummaryHealthStatusEnum::UNHEALTHY,
                "starting" => ContainerSummaryHealthStatusEnum::STARTING,
                "healthy" => ContainerSummaryHealthStatusEnum::HEALTHY,
                _ => ContainerSummaryHealthStatusEnum::NONE,
            }),
            ..Default::default()
        });
        ContainerSummary {
            id: Some("/abc123".to_string()),
            names: Some(vec!["/faketest-web-1".to_string()]),
            state: Some(state),
            health,
            labels: Some(HashMap::from([
                (
                    "com.docker.compose.project".to_string(),
                    "faketest".to_string(),
                ),
                ("com.docker.compose.service".to_string(), "web".to_string()),
            ])),
            ..Default::default()
        }
    }

    #[test]
    fn summary_maps_states_with_health_override() {
        // Running + unhealthy → the health string, still "running" for the
        // purposes of sampling.
        let info = from_summary(&summary_with(
            ContainerSummaryStateEnum::RUNNING,
            Some("unhealthy"),
        ));
        assert_eq!(info.state, "unhealthy");
        assert!(info.running);
        // Starting likewise; healthy/none/absent stay plain "running".
        assert_eq!(
            from_summary(&summary_with(
                ContainerSummaryStateEnum::RUNNING,
                Some("starting")
            ))
            .state,
            "starting"
        );
        for h in [Some("healthy"), Some("none"), None] {
            let info = from_summary(&summary_with(ContainerSummaryStateEnum::RUNNING, h));
            assert_eq!(info.state, "running");
            assert!(info.running);
        }
        // Not-running states pass through verbatim; health is irrelevant.
        assert_eq!(
            from_summary(&summary_with(
                ContainerSummaryStateEnum::EXITED,
                Some("unhealthy")
            ))
            .state,
            "exited"
        );
        assert!(!from_summary(&summary_with(ContainerSummaryStateEnum::EXITED, None)).running);
        assert_eq!(
            from_summary(&summary_with(ContainerSummaryStateEnum::RESTARTING, None)).state,
            "restarting"
        );
        // An absent state (never seen from a real daemon) is "unknown".
        let mut no_state = summary_with(ContainerSummaryStateEnum::RUNNING, None);
        no_state.state = None;
        let info = from_summary(&no_state);
        assert_eq!(info.state, "unknown");
        assert!(!info.running);
    }

    #[test]
    fn summary_maps_labels_and_strips_slashes() {
        let info = from_summary(&summary_with(ContainerSummaryStateEnum::RUNNING, None));
        assert_eq!(info.id, "abc123");
        assert_eq!(info.name, "faketest-web-1");
        assert_eq!(info.service.as_deref(), Some("web"));
        assert_eq!(info.project.as_deref(), Some("faketest"));

        // No compose labels → not mappable to a stack (the caller skips).
        let mut bare = summary_with(ContainerSummaryStateEnum::RUNNING, None);
        bare.labels = None;
        let info = from_summary(&bare);
        assert_eq!(info.service, None);
        assert_eq!(info.project, None);
        // An empty label value counts as absent.
        let mut empty = summary_with(ContainerSummaryStateEnum::RUNNING, None);
        empty.labels = Some(HashMap::from([(
            "com.docker.compose.service".to_string(),
            String::new(),
        )]));
        assert_eq!(from_summary(&empty).service, None);
    }

    #[test]
    fn cpu_samples_are_pruned_to_live_containers() {
        let engine = test_engine();
        engine.prev_sample("aaa", Some(sample(1, 2)));
        engine.prev_sample("bbb", Some(sample(3, 4)));
        let live = ["aaa".to_string()];
        let live_refs: Vec<&str> = live.iter().map(|s| s.as_str()).collect();
        engine
            .prev_cpu
            .lock()
            .unwrap()
            .retain(|id, _| live_refs.contains(&id.as_str()));
        assert!(engine.prev_sample("aaa", None).is_some());
        assert!(engine.prev_sample("bbb", None).is_none());
    }

    fn stats_response(total: u64, system: u64) -> ContainerStatsResponse {
        ContainerStatsResponse {
            cpu_stats: Some(ContainerCpuStats {
                cpu_usage: Some(ContainerCpuUsage {
                    total_usage: Some(total),
                    ..Default::default()
                }),
                system_cpu_usage: Some(system),
                online_cpus: Some(4),
                ..Default::default()
            }),
            memory_stats: Some(ContainerMemoryStats {
                usage: Some(10 * 1024 * 1024),
                limit: Some(2 * 1024 * 1024 * 1024),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn usage_rows_diff_successive_samples() {
        let engine = test_engine();
        let info = ContainerInfo {
            id: "x".to_string(),
            name: "ft-web-1".to_string(),
            service: Some("web".to_string()),
            project: Some("ft".to_string()),
            state: "running".to_string(),
            running: true,
        };

        // First sample: no baseline yet → 0.0, but the counters are stored.
        let row = engine.usage_row(&info, stats_response(1_000_000, 100_000_000));
        assert_eq!(row.cpu_pct, 0.0);
        assert_eq!(row.mem_used, Some(10 * 1024 * 1024));
        assert_eq!(row.mem_limit, Some(2 * 1024 * 1024 * 1024));
        // 10 MiB / 2 GiB = 0.488… → 0.49.
        assert!((row.mem_pct - 0.49).abs() < 1e-9);
        assert_eq!(row.name, "ft-web-1");

        // Second sample: deltas 1e6 / 1e8 on 4 online CPUs → 4.0%.
        let row2 = engine.usage_row(&info, stats_response(2_000_000, 200_000_000));
        assert_eq!(row2.cpu_pct, 4.0);

        // A response without CPU stats keeps the old baseline (no sample to
        // store) and reports 0.0 rather than panicking.
        let bare = ContainerStatsResponse::default();
        let row3 = engine.usage_row(&info, bare);
        assert_eq!(row3.cpu_pct, 0.0);
        assert_eq!(row3.mem_used, None);
        assert_eq!(row3.mem_limit, None);
        assert_eq!(row3.mem_pct, 0.0);
        // The baseline survived, so the next real sample still diffs.
        let row4 = engine.usage_row(&info, stats_response(3_000_000, 300_000_000));
        assert_eq!(row4.cpu_pct, 4.0);
    }
}
