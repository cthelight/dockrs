use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::Stream;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, sleep_until};

use crate::ansi;

pub const COMPOSE_FILENAMES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// A compose stack discovered on disk.
#[derive(Debug, Clone)]
pub struct Stack {
    /// Compose project name, normalized the way `docker compose` derives
    /// default project names (lowercased, invalid characters dropped).
    /// Derived from the directory name, or the file stem for top-level files.
    pub name: String,
    /// Working directory; relative paths in the compose file resolve against this.
    pub dir: PathBuf,
    /// Compose files, relative to `dir`.
    pub files: Vec<String>,
}

/// Normalizes a name for use as a compose project name (`--project-name`),
/// mirroring how compose normalizes directory-derived names: lowercase,
/// drop everything outside `[a-z0-9_-]`, strip leading separators so the
/// name starts alphanumeric. Verified against the real thing:
/// `My Stack!` → `mystack`, `!-foo` → `foo`, `_bar` → `bar`,
/// `9lives` → `9lives`. An explicit `--project-name` that violates these
/// rules is rejected by compose, so stacks with punctuation/uppercase in
/// their directory names would otherwise be uncontrollable.
fn normalize_project_name(raw: &str) -> String {
    let lowered: String = raw.chars().map(|c| c.to_ascii_lowercase()).collect();
    let kept: String = lowered
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    // Compose requires the first character to be alphanumeric.
    let start = kept
        .find(|c: char| c.is_ascii_alphanumeric())
        .unwrap_or(kept.len());
    let name = &kept[start..];
    if name.is_empty() {
        return "stack".to_string(); // nothing usable left
    }
    name.to_string()
}

/// Scans `stacks_dir` for stacks: subdirectories containing a compose file,
/// plus top-level `*.yml|yaml` files. Names are normalized to valid compose
/// project names; stacks that normalize to the same name would control the
/// same compose project, so only one is kept — directories win over loose
/// files, and among directories the lexicographically first path wins
/// (keeping discovery deterministic).
pub fn discover(stacks_dir: &Path) -> Vec<Stack> {
    let entries = match std::fs::read_dir(stacks_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut dirs: Vec<Stack> = Vec::new();
    let mut loose: Vec<Stack> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with('.') {
            continue;
        }

        if path.is_dir() {
            let files: Vec<String> = COMPOSE_FILENAMES
                .iter()
                .filter(|f| path.join(f).is_file())
                .map(|f| f.to_string())
                .collect();
            if files.is_empty() {
                continue;
            }
            dirs.push(Stack {
                name: normalize_project_name(&file_name),
                dir: path,
                files,
            });
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            let rel = path.file_name().unwrap().to_string_lossy().to_string();
            // `file_stem` strips only the final extension, so a dotted
            // stem like `api.v2` survives; normalization then drops the
            // dot exactly as compose does for a directory of that name
            // (`api.v2` → project `apiv2`, verified against compose).
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            loose.push(Stack {
                name: normalize_project_name(&stem),
                dir: stacks_dir.to_path_buf(),
                files: vec![rel],
            });
        }
    }

    // One stack per normalized project name; directories first so they win
    // collisions, sorted by path so the winner is deterministic.
    dirs.sort_by(|a, b| a.dir.cmp(&b.dir));
    let mut taken = std::collections::BTreeSet::new();
    let mut stacks: Vec<Stack> = Vec::new();
    for s in dirs.into_iter().chain(loose) {
        if taken.insert(s.name.clone()) {
            stacks.push(s);
        }
    }
    stacks.sort_by(|a, b| a.name.cmp(&b.name));
    stacks
}

/// How to invoke compose: `docker compose …` (plugin) or `docker-compose …` (standalone).
#[derive(Debug, Clone)]
pub struct ComposeCmd {
    bin: String,
    /// Args inserted before the subcommand, e.g. `["compose"]` for the plugin form.
    prefix: Vec<String>,
    version: String,
}

impl ComposeCmd {
    /// Detect a usable compose: prefer the `docker compose` plugin, fall back to `docker-compose`.
    pub async fn detect() -> Result<Self> {
        let candidates = [
            ("docker", vec!["compose".to_string()]),
            ("docker-compose", Vec::new()),
        ];
        for (bin, prefix) in candidates {
            let mut probe = prefix.clone();
            probe.push("version".to_string());
            if let Ok(out) = run_cmd(bin, &probe, None, Duration::from_secs(5)).await
                && out.ok
            {
                let version = out.stdout.lines().next().unwrap_or("").trim().to_string();
                return Ok(Self {
                    bin: bin.to_string(),
                    prefix,
                    version,
                });
            }
        }
        Err(anyhow!(
            "no docker compose found (tried `docker compose` and `docker-compose`) — is Docker installed?"
        ))
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Test-only constructor: points dockrs at an arbitrary binary. The
    /// router integration tests use a fake compose script instead of the
    /// real `docker compose`.
    #[cfg(test)]
    pub fn new(bin: &str, prefix: Vec<String>, version: &str) -> Self {
        Self {
            bin: bin.to_string(),
            prefix,
            version: version.to_string(),
        }
    }

    async fn run(
        &self,
        stack: &Stack,
        args: &[String],
        timeout: Duration,
    ) -> Result<CommandOutput> {
        let mut full = self.prefix.clone();
        full.push("--project-name".into());
        full.push(stack.name.clone());
        for f in &stack.files {
            full.push("-f".into());
            full.push(f.clone());
        }
        full.extend(args.iter().cloned());
        run_cmd(&self.bin, &full, Some(&stack.dir), timeout).await
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub ok: bool,
    pub code: i32,
    /// stdout and stderr combined (stderr appended) — what the user sees in
    /// job output. Compose puts errors and progress on stderr, and those
    /// belong in the display.
    pub output: String,
    /// stdout alone, ANSI-stripped and trimmed. Output dockrs *parses*
    /// (`config --services`, `ps --format json`, the `ps -q` probe) comes
    /// from here, never from `output`: compose writes warnings and log
    /// lines (`WARN[0000] …`, `time=… level=… msg=…`) to stderr, and
    /// mixing them into parsed output made a log line look like a service.
    pub stdout: String,
}

async fn run_cmd(
    bin: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<CommandOutput> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to run `{bin} {}`", args.join(" ")))?;
    let result = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("timed out after {}s", timeout.as_secs()))?
        .context("failed to read command output")?;

    let stdout = ansi::strip_ansi(&String::from_utf8_lossy(&result.stdout));
    let stderr = ansi::strip_ansi(&String::from_utf8_lossy(&result.stderr));
    // Display output: stdout with stderr appended (see `CommandOutput`).
    let mut output = stdout.clone();
    if !stderr.trim().is_empty() {
        if !output.trim().is_empty() {
            output.push('\n');
        }
        output.push_str(&stderr);
    }
    Ok(CommandOutput {
        ok: result.status.success(),
        code: result.status.code().unwrap_or(-1),
        output: output.trim().to_string(),
        stdout: stdout.trim().to_string(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Stop,
    Restart,
    Update,
    Down,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            "update" => Some(Self::Update),
            "down" => Some(Self::Down),
            _ => None,
        }
    }

    pub async fn run(self, cmd: &ComposeCmd, stack: &Stack) -> Result<CommandOutput> {
        let up_args = [
            "up".to_string(),
            "-d".to_string(),
            "--remove-orphans".to_string(),
        ];
        match self {
            Self::Start => cmd.run(stack, &up_args, Duration::from_secs(180)).await,
            Self::Stop => {
                cmd.run(stack, &["stop".to_string()], Duration::from_secs(180))
                    .await
            }
            Self::Restart => {
                // `docker compose restart` exits 0 having done nothing when
                // the project has zero containers (never started), so the
                // exit-code fallback below would never fire for such stacks.
                // Probe for containers first (`ps -q --all` prints nothing
                // and exits 0 when there are none); none → bring it up.
                // The probe reads stdout only: a stderr warning would
                // otherwise look like a container ID and skip the fallback.
                let probe = cmd
                    .run(
                        stack,
                        &["ps".to_string(), "-q".to_string(), "--all".to_string()],
                        Duration::from_secs(15),
                    )
                    .await?;
                if probe.ok && probe.stdout.trim().is_empty() {
                    let up = cmd.run(stack, &up_args, Duration::from_secs(180)).await?;
                    return Ok(CommandOutput {
                        ok: up.ok,
                        code: up.code,
                        // Display-only synthesis; nothing parses `stdout`.
                        stdout: String::new(),
                        output: format!(
                            "restart:\n(no containers yet — nothing to restart)\n\n--- up -d ---\n{}",
                            up.output
                        ),
                    });
                }
                // Containers exist (or the probe failed — let `restart`
                // report whatever is actually wrong).
                let r = cmd
                    .run(stack, &["restart".to_string()], Duration::from_secs(180))
                    .await?;
                if r.ok {
                    return Ok(r);
                }
                // Nothing running to restart — bring it up instead.
                let up = cmd.run(stack, &up_args, Duration::from_secs(180)).await?;
                Ok(CommandOutput {
                    ok: up.ok,
                    code: up.code,
                    // Display-only synthesis; nothing parses `stdout`.
                    stdout: String::new(),
                    output: format!(
                        "restart:\n{}\n\n--- fallback up -d ---\n{}",
                        r.output, up.output
                    ),
                })
            }
            Self::Update => {
                // Best-effort pull (build-only services have nothing to pull),
                // then rebuild buildable services and recreate what changed.
                let pull = cmd
                    .run(stack, &["pull".to_string()], Duration::from_secs(600))
                    .await;
                let up = cmd
                    .run(
                        stack,
                        &[
                            "up".to_string(),
                            "-d".to_string(),
                            "--build".to_string(),
                            "--remove-orphans".to_string(),
                        ],
                        Duration::from_secs(900),
                    )
                    .await?;
                let pull_txt = match pull {
                    Ok(o) => o.output,
                    Err(e) => e.to_string(),
                };
                Ok(CommandOutput {
                    ok: up.ok,
                    code: up.code,
                    // Display-only synthesis; nothing parses `stdout`.
                    stdout: String::new(),
                    output: format!("pull:\n{pull_txt}\n\n--- up -d --build ---\n{}", up.output),
                })
            }
            Self::Down => {
                cmd.run(
                    stack,
                    &["down".to_string(), "--remove-orphans".to_string()],
                    Duration::from_secs(180),
                )
                .await
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StackState {
    Running,
    Partial,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub name: String,
    pub defined: bool,
    pub containers: u32,
    pub running: u32,
    /// One entry per container: "running", "exited", "unhealthy", …
    pub states: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StackStatus {
    pub name: String,
    pub state: StackState,
    pub services: Vec<ServiceStatus>,
    pub running: u32,
    pub containers: u32,
    /// Per-container CPU/memory usage, overlaid from the background
    /// collector's cache (empty when it has no fresh sample). Feeds the
    /// overview cards' usage row; the detail page's usage charts use the
    /// stats endpoint, which serves the collector's sample history.
    pub stats: Vec<ContainerStats>,
}

/// Resource usage of one container, parsed from
/// `docker compose stats --no-stream --format json`.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerStats {
    /// Full container name (e.g. `mystack-web-1`).
    pub name: String,
    /// CPU usage in percent; 0.0 when compose reported `--` (unavailable).
    pub cpu_pct: f64,
    /// Memory used in bytes; `None` when compose reported `--`.
    pub mem_used: Option<u64>,
    /// Memory limit in bytes; `None` when compose reported `--` or the
    /// container has no limit.
    pub mem_limit: Option<u64>,
    /// Memory usage in percent; 0.0 when compose reported `--`.
    pub mem_pct: f64,
}

struct ParsedContainer {
    service: String,
    state: String,
}

/// Parses `docker compose ps --all --format json` output. Tolerates both a
/// JSON array and newline-delimited objects, plus case-variant field names.
fn nonempty(v: Option<&str>) -> Option<&str> {
    // Compose v5 emits empty strings for absent fields; treat those as missing.
    v.map(str::trim).filter(|s| !s.is_empty())
}

fn parse_ps(output: &str) -> Vec<ParsedContainer> {
    let text = output.trim();
    if text.is_empty() {
        return Vec::new();
    }

    let mut objects: Vec<serde_json::Value> = Vec::new();
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v) if v.is_array() => objects = v.as_array().unwrap().clone(),
        Ok(v) if v.is_object() => objects.push(v),
        Ok(_) => {}
        Err(_) => objects.extend(
            text.lines()
                .filter_map(|l| serde_json::from_str(l.trim()).ok()),
        ),
    }

    objects
        .into_iter()
        .filter_map(|o| {
            let service = field(&o, "Service", "service")?.to_string();
            let mut state = nonempty(field(&o, "State", "state"))
                .or_else(|| nonempty(field(&o, "Status", "status")))
                .unwrap_or("unknown")
                .to_string();
            let health = nonempty(field(&o, "Health", "health"))
                .unwrap_or("none")
                .to_string();
            if state == "running" && health != "none" && health != "healthy" {
                state = health; // "starting" or "unhealthy"
            }
            Some(ParsedContainer { service, state })
        })
        .collect()
}

/// True when `s` has the shape compose accepts as a service name: its own
/// validated charset, `[A-Za-z0-9._-]+`. Anything else on a line (spaces,
/// `=`, `[`, `:` …) means the line is not a service name.
fn is_service_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// Parses `docker compose config --services` output: one service name per
/// line. The stdout-only capture in [`run_cmd`] already keeps compose's
/// stderr diagnostics out; the charset filter is the second belt — even a
/// line logged to stdout (a `time=… level=… msg=…` record, a `WARN[…]`
/// note) can never become a phantom service in the UI.
fn parse_services(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| is_service_name(l))
        .map(str::to_string)
        .collect()
}

fn field<'a>(o: &'a serde_json::Value, a: &str, b: &str) -> Option<&'a str> {
    o.get(a)
        .and_then(|v| v.as_str())
        .or_else(|| o.get(b).and_then(|v| v.as_str()))
}

/// Parses a docker size string (`10MiB`, `1.5GiB`, `512B`, `300kB`) into
/// bytes. Docker's humanizer emits decimal suffixes (kB/MB/…, base 1000)
/// and binary ones (KiB/MiB/…, base 1024); both are accepted. `--` (compose's
/// "unavailable" marker) and anything unparseable give `None`.
fn parse_docker_size(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() || s == "--" {
        return None;
    }
    // Split the numeric prefix from the unit suffix at the first letter.
    let cut = s.find(|c: char| c.is_ascii_alphabetic())?;
    let (num, unit) = s.split_at(cut);
    let value: f64 = num.trim().parse().ok()?;
    let mult = match unit.trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" | "k" => 1_000.0,
        "mb" | "m" => 1_000.0f64.powi(2),
        "gb" | "g" => 1_000.0f64.powi(3),
        "tb" | "t" => 1_000.0f64.powi(4),
        "pb" | "p" => 1_000.0f64.powi(5),
        "kib" => 1_024.0,
        "mib" => 1_024.0f64.powi(2),
        "gib" => 1_024.0f64.powi(3),
        "tib" => 1_024.0f64.powi(4),
        "pib" => 1_024.0f64.powi(5),
        _ => return None,
    };
    Some((value * mult) as u64)
}

/// Parses a compose percentage (`1.50%`, `0.00%`) into a float; `--` and
/// garbage give `None`.
fn parse_docker_pct(s: &str) -> Option<f64> {
    let s = s.trim().strip_suffix('%')?.trim();
    if s.is_empty() || s == "--" {
        return None;
    }
    s.parse().ok()
}

/// Parses `docker compose stats --no-stream --format json` output: NDJSON,
/// one object per running container (a JSON array is tolerated too). Same
/// belt-and-braces as [`parse_ps`] — only lines that are JSON objects with
/// a `Name` field count, so stray output can never become a phantom row.
fn parse_stats(output: &str) -> Vec<ContainerStats> {
    let text = output.trim();
    if text.is_empty() {
        return Vec::new();
    }

    let mut objects: Vec<serde_json::Value> = Vec::new();
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v) if v.is_array() => objects = v.as_array().unwrap().clone(),
        Ok(v) if v.is_object() => objects.push(v),
        Ok(_) => {}
        Err(_) => objects.extend(
            text.lines()
                .filter_map(|l| serde_json::from_str(l.trim()).ok()),
        ),
    }

    objects
        .into_iter()
        .filter_map(|o| {
            let name = nonempty(field(&o, "Name", "name"))?.to_string();
            let cpu_pct = field(&o, "CPUPerc", "cpuperc")
                .and_then(parse_docker_pct)
                .unwrap_or(0.0);
            let mem_pct = field(&o, "MemPerc", "memperc")
                .and_then(parse_docker_pct)
                .unwrap_or(0.0);
            // "10MiB / 2GiB" = used / limit; either side may be `--`.
            let (mem_used, mem_limit) = field(&o, "MemUsage", "memusage")
                .map(|s| {
                    let mut parts = s.split('/');
                    (
                        parts.next().and_then(parse_docker_size),
                        parts.next().and_then(parse_docker_size),
                    )
                })
                .unwrap_or((None, None));
            Some(ContainerStats {
                name,
                cpu_pct,
                mem_used,
                mem_limit,
                mem_pct,
            })
        })
        .collect()
}

/// Compose-file fingerprint: each file's relative path and mtime in ms,
/// sorted. Unchanged fingerprint ⇒ a cached `config --services` list is
/// still valid.
pub type Fingerprint = Vec<(String, u64)>;

/// Cheap fingerprint of a stack's compose file(s). When unchanged, the
/// `config --services` result computed for it is still valid and can be
/// reused instead of spawning another compose process on every status poll.
pub fn compose_fingerprint(stack: &Stack) -> Fingerprint {
    let mut v: Fingerprint = stack
        .files
        .iter()
        .map(|f| {
            let mtime = std::fs::metadata(stack.dir.join(f))
                .ok()
                .map(|m| crate::files::mtime_ms(&m))
                .unwrap_or(0);
            (f.clone(), mtime)
        })
        .collect();
    v.sort();
    v
}

/// Live per-container CPU/memory usage for a stack, via
/// `docker compose stats --no-stream --format json` (needs compose ≥ v2.21).
/// `Err` when compose could not be run at all or exited non-zero — older
/// compose versions reject the `--format` flag, and callers degrade
/// gracefully instead of failing the whole request.
///
/// Only the background usage collector calls this: a stats run takes a
/// second or two, so it must never sit on a request's critical path.
pub async fn stack_stats(cmd: &ComposeCmd, stack: &Stack) -> Result<Vec<ContainerStats>> {
    let args = [
        "stats".to_string(),
        "--no-stream".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    let out = cmd.run(stack, &args, Duration::from_secs(10)).await?;
    if !out.ok {
        let detail = out.output.trim();
        let detail = detail.lines().next().unwrap_or("");
        anyhow::bail!("`{} stats` failed: {}", cmd.bin, detail);
    }
    Ok(parse_stats(&out.stdout))
}

/// Status of a stack for the UI. `defined` may carry a cached list of
/// service names (from `docker compose config --services`, see
/// [`compose_fingerprint`]); when `Some`, the config call is skipped.
/// Returns the status plus the freshly computed service list to cache —
/// `Some` only when the config call succeeded; failed calls are not cached
/// so a transient error doesn't stick around until the file changes.
///
/// Usage is deliberately *not* part of this: the slow `compose stats` run
/// belongs to the background collector (see `api::collect_usage`), and the
/// list endpoint overlays its cached sample onto the status.
pub async fn stack_status(
    cmd: &ComposeCmd,
    stack: &Stack,
    defined: Option<Vec<String>>,
) -> (StackStatus, Option<Vec<String>>) {
    let ps_args = [
        "ps".to_string(),
        "--all".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];

    let (defined, to_cache) = match defined {
        Some(d) => (d, None),
        None => {
            let cfg_args = ["config".to_string(), "--services".to_string()];
            let cfg = cmd.run(stack, &cfg_args, Duration::from_secs(15)).await;
            let computed = match cfg {
                Ok(o) if o.ok => Some(parse_services(&o.stdout)),
                _ => None,
            };
            let defined = computed.clone().unwrap_or_default();
            (defined, computed)
        }
    };

    let ps = cmd.run(stack, &ps_args, Duration::from_secs(15)).await;
    let containers = parse_ps(ps.as_ref().map(|o| o.stdout.as_str()).unwrap_or(""));

    let mut services: Vec<ServiceStatus> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for name in &defined {
        let i = slot(&mut services, &mut index, name, true);
        services[i].defined = true;
    }
    for c in &containers {
        let i = slot(&mut services, &mut index, &c.service, false);
        services[i].containers += 1;
        if c.state == "running" {
            services[i].running += 1;
        }
        services[i].states.push(c.state.clone());
    }

    let running: u32 = services.iter().map(|s| s.running).sum();
    let total: u32 = services.iter().map(|s| s.containers).sum();
    let state = if services.is_empty() {
        StackState::Unknown
    } else if total > 0 && running == total {
        StackState::Running
    } else if running == 0 {
        StackState::Stopped
    } else {
        StackState::Partial
    };

    let status = StackStatus {
        name: stack.name.clone(),
        state,
        services,
        running,
        containers: total,
        // Filled in by the list endpoint from the collector's cache; see
        // the field docs and `stack_status`'s own.
        stats: Vec::new(),
    };
    (status, to_cache)
}

fn slot(
    services: &mut Vec<ServiceStatus>,
    index: &mut BTreeMap<String, usize>,
    name: &str,
    defined: bool,
) -> usize {
    if let Some(&i) = index.get(name) {
        return i;
    }
    let i = services.len();
    services.push(ServiceStatus {
        name: name.to_string(),
        defined,
        containers: 0,
        running: 0,
        states: Vec::new(),
    });
    index.insert(name.to_string(), i);
    i
}

/// Spawns `docker compose logs --follow` for a stack (optionally one service)
/// and returns the child; stdout is piped for streaming.
pub fn spawn_logs(
    cmd: &ComposeCmd,
    stack: &Stack,
    service: Option<&str>,
    tail: u32,
) -> Result<tokio::process::Child> {
    let mut args = cmd.prefix.clone();
    args.push("--project-name".into());
    args.push(stack.name.clone());
    for f in &stack.files {
        args.push("-f".into());
        args.push(f.clone());
    }
    args.push("logs".into());
    args.push("--no-color".into());
    args.push("--timestamps".into());
    args.push("--tail".into());
    args.push(tail.to_string());
    if let Some(s) = service {
        args.push(s.to_string());
    }
    args.push("-f".into());

    let mut c = tokio::process::Command::new(&cmd.bin);
    c.args(&args)
        .current_dir(&stack.dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    c.spawn()
        .with_context(|| format!("failed to start `{}` logs", cmd.bin))
}

/// Cap on bytes buffered without a newline. A single unterminated line grows
/// the buffer past this and gets flushed rather than buffered forever.
const MAX_PENDING: usize = 1024 * 1024;

/// SSE body for a spawned logs process: one `data:` event per log line, an
/// `event: done` when the process exits (so clients stop reconnecting and
/// respawning it), and `: ping` comments while idle so a dead client is
/// noticed and the process is killed (the child is dropped when the stream
/// ends).
pub fn sse_logs(
    mut child: tokio::process::Child,
) -> impl Stream<Item = Result<Vec<u8>, Infallible>> + Send {
    const PING_EVERY: Duration = Duration::from_secs(15);

    let stdout = child.stdout.take().expect("stdout is piped");
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }

    futures_util::stream::unfold(
        (
            Some(child),
            Some(stdout),
            Vec::new(),
            Instant::now() + PING_EVERY,
        ),
        |(mut child_opt, mut stdout_opt, mut pending, mut next_ping)| {
            async move {
                let stdout = match stdout_opt.as_mut() {
                    Some(s) => s,
                    None => return None,
                };
                let mut buf = [0u8; 8192];
                tokio::select! {
                    res = stdout.read(&mut buf) => match res {
                        Ok(n) if n > 0 => {
                            next_ping = Instant::now() + PING_EVERY;
                            pending.extend_from_slice(&buf[..n]);
                            match take_complete_lines(&mut pending) {
                                Some(frame) => {
                                    Some((Ok(frame), (child_opt, stdout_opt, pending, next_ping)))
                                }
                                None => {
                                    if pending.len() > MAX_PENDING {
                                        // One unterminated line grew past the cap:
                                        // flush it instead of buffering forever.
                                        let frame = encode_lines(&String::from_utf8_lossy(&pending));
                                        pending.clear();
                                        Some((Ok(frame), (child_opt, stdout_opt, pending, next_ping)))
                                    } else {
                                        Some((Ok(Vec::new()), (child_opt, stdout_opt, pending, next_ping)))
                                    }
                                }
                            }
                        }
                        _ => {
                            // EOF: flush a trailing partial line, tell the client
                            // the stream ended so it stops reconnecting, and reap.
                            let mut frame = take_complete_lines(&mut pending).unwrap_or_default();
                            if !pending.is_empty() {
                                frame.extend(encode_lines(&String::from_utf8_lossy(&pending)));
                                pending.clear();
                            }
                            frame.extend_from_slice(b"event: done\ndata: stream ended\n\n");
                            if let Some(mut c) = child_opt.take() {
                                let _ = c.wait().await;
                            }
                            Some((Ok(frame), (None, None, Vec::new(), next_ping)))
                        }
                    },
                    _ = sleep_until(next_ping) => {
                        next_ping = Instant::now() + PING_EVERY;
                        Some((Ok(b": ping\n\n".to_vec()), (child_opt, stdout_opt, pending, next_ping)))
                    }
                }
            }
        },
    )
}

/// Drains all complete (newline-terminated) lines off the front of `pending`
/// and encodes them as `data:` events; `None` if nothing is complete yet.
/// Splitting only on `\n` can never cut a multibyte UTF-8 sequence in half,
/// since 0x0A never appears inside one.
fn take_complete_lines(pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    let end = pending.iter().rposition(|&b| b == b'\n')?;
    let complete: Vec<u8> = pending.drain(..=end).collect();
    Some(encode_lines(&String::from_utf8_lossy(&complete)))
}

fn encode_lines(lines: &str) -> Vec<u8> {
    let mut out = String::with_capacity(lines.len() + 16 * lines.lines().count());
    for line in lines.lines() {
        out.push_str("data: ");
        out.push_str(line);
        out.push_str("\n\n");
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_project_name_matches_compose() {
        // Cases verified against `docker compose config` on this host.
        assert_eq!(normalize_project_name("example"), "example");
        assert_eq!(normalize_project_name("My Stack!"), "mystack");
        assert_eq!(normalize_project_name("!-foo"), "foo");
        assert_eq!(normalize_project_name("_bar"), "bar");
        assert_eq!(normalize_project_name("9lives"), "9lives");
        assert_eq!(normalize_project_name("my_app-2"), "my_app-2");
        // Non-ASCII is dropped, like compose.
        assert_eq!(normalize_project_name("Ünicode"), "nicode");
        // Dots are not valid in project names; compose drops them
        // (directory `api.v2` → project `apiv2`, verified on this host).
        assert_eq!(normalize_project_name("api.v2"), "apiv2");
        // Nothing usable left → deterministic fallback.
        assert_eq!(normalize_project_name("!!!"), "stack");
        assert_eq!(normalize_project_name(""), "stack");
    }

    #[test]
    fn discover_normalizes_and_dedupes_names() {
        let dir = std::env::temp_dir().join(format!("dockrs-discover-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Directory with characters compose would reject in --project-name.
        std::fs::create_dir_all(dir.join("My Stack")).unwrap();
        std::fs::write(dir.join("My Stack/compose.yml"), "services: {}\n").unwrap();
        // Collides with the directory after normalization; dir must win.
        std::fs::write(dir.join("mystack.yml"), "services: {}\n").unwrap();
        // Normal loose stack.
        std::fs::create_dir_all(dir.join("api")).unwrap();
        std::fs::write(dir.join("api/compose.yml"), "services: {}\n").unwrap();
        // Loose file with a dotted stem: the whole stem `api.v2` must
        // survive truncation-at-the-first-dot and normalize to `apiv2`.
        std::fs::write(dir.join("api.v2.yml"), "services: {}\n").unwrap();

        let stacks = discover(&dir);
        let names: Vec<&str> = stacks.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "apiv2", "mystack"]);
        let v2 = stacks.iter().find(|s| s.name == "apiv2").unwrap();
        assert_eq!(v2.files, ["api.v2.yml"]);
        // The directory won the collision.
        let m = stacks.iter().find(|s| s.name == "mystack").unwrap();
        assert!(m.dir.ends_with("My Stack"), "got {:?}", m.dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_fingerprint_tracks_file_changes() {
        let dir =
            std::env::temp_dir().join(format!("dockrs-fingerprint-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stack = Stack {
            name: "fp".into(),
            dir: dir.clone(),
            files: vec!["compose.yml".into(), "compose.override.yml".into()],
        };
        std::fs::write(dir.join("compose.yml"), "services: {}\n").unwrap();
        std::fs::write(dir.join("compose.override.yml"), "services: {}\n").unwrap();

        let fp = compose_fingerprint(&stack);
        // Sorted by path, mtime recorded for both files.
        assert_eq!(
            fp.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(),
            ["compose.override.yml", "compose.yml"]
        );
        assert!(fp.iter().all(|(_, m)| *m > 0));

        // Pinning one file's mtime changes the fingerprint (deterministic,
        // unlike rewriting, which can land in the same millisecond).
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("compose.yml"))
            .unwrap();
        file.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
        )
        .unwrap();
        drop(file);
        let fp2 = compose_fingerprint(&stack);
        assert_ne!(fp2, fp);
        assert_eq!(
            fp2.iter().find(|(f, _)| f == "compose.yml").unwrap().1,
            1_000_000
        );

        // A missing file fingerprints as mtime 0, distinct from a real file.
        std::fs::remove_file(dir.join("compose.override.yml")).unwrap();
        let fp3 = compose_fingerprint(&stack);
        assert_eq!(
            fp3.iter()
                .find(|(f, _)| f == "compose.override.yml")
                .unwrap()
                .1,
            0
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_ps_array() {
        let json = r#"[
            {"Name":"a-1","Service":"web","State":"running","Health":"healthy"},
            {"Name":"db-1","Service":"db","State":"exited","Health":"none"}
        ]"#;
        let v = parse_ps(json);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].service, "web");
        assert_eq!(v[0].state, "running");
        assert_eq!(v[1].state, "exited");
    }

    #[test]
    fn parse_ps_ndjson_and_unhealthy() {
        let text = "{\"Service\":\"a\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n{\"Service\":\"b\",\"State\":\"running\",\"Health\":\"healthy\"}";
        let v = parse_ps(text);
        assert_eq!(v[0].state, "unhealthy");
        assert_eq!(v[1].state, "running");
    }

    #[test]
    fn parse_ps_empty_fields_treated_as_missing() {
        // Compose v5 emits "" for absent Health/State fields.
        let json = r#"{"Service":"web","State":"running","Health":""}"#;
        let v = parse_ps(json);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].state, "running");
    }

    #[test]
    fn parse_services_keeps_only_real_service_names() {
        // Plain output: one name per line, blanks ignored.
        assert_eq!(parse_services("web\ndb\n\n"), ["web", "db"]);
        // Structured log lines (newer compose logging) and the classic
        // `WARN[…]` note must not become phantom services — this is the
        // "time=…" entry that showed up in stack summaries.
        let noisy = concat!(
            "time=2026-12-04T09:00:00.000Z level=info msg=\"container started\"\n",
            "web\n",
            "WARN[0000] /stacks/example/compose.yml: the attribute `version` is obsolete\n",
            "time=\"2026-12-04T09:00:00Z\" level=warning msg=\"nope\"\n",
            "db\n",
        );
        assert_eq!(parse_services(noisy), ["web", "db"]);
        // Dots, underscores and dashes are legal in service names; a name
        // with anything else (a space, a colon) is not.
        assert_eq!(
            parse_services("  my_svc.v2 \nbad name\na:b\n"),
            ["my_svc.v2"]
        );
    }

    #[test]
    fn parse_ps_ignores_log_lines_mixed_with_ndjson() {
        // Even if a log line rides along with the NDJSON output, only the
        // JSON objects with a Service field count as containers.
        let text = concat!(
            "time=2026-12-04T09:00:00.000Z level=info msg=\"starting\"\n",
            "{\"Service\":\"web\",\"State\":\"running\"}\n",
        );
        let v = parse_ps(text);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].service, "web");
    }

    #[test]
    fn parse_docker_size_handles_decimal_and_binary_units() {
        // Binary (KiB/MiB/…): base 1024.
        assert_eq!(parse_docker_size("10MiB"), Some(10 * 1024 * 1024));
        assert_eq!(parse_docker_size("2GiB"), Some(2 * 1024 * 1024 * 1024));
        // Decimal (kB/MB/…): base 1000, fractions allowed.
        assert_eq!(parse_docker_size("300kB"), Some(300_000));
        assert_eq!(parse_docker_size("1.5GB"), Some(1_500_000_000));
        assert_eq!(parse_docker_size("512B"), Some(512));
        // Whitespace is tolerated; unavailable/missing markers are None.
        assert_eq!(parse_docker_size("  10MiB "), Some(10 * 1024 * 1024));
        assert_eq!(parse_docker_size("--"), None);
        assert_eq!(parse_docker_size(""), None);
        assert_eq!(parse_docker_size("garbage"), None);
        assert_eq!(parse_docker_size("10XB"), None);
    }

    #[test]
    fn parse_docker_pct_parses_plain_percents() {
        assert_eq!(parse_docker_pct("1.50%"), Some(1.5));
        assert_eq!(parse_docker_pct("0.00%"), Some(0.0));
        assert_eq!(parse_docker_pct("  42% "), Some(42.0));
        // Compose's "unavailable" marker and malformed input give None.
        assert_eq!(parse_docker_pct("--"), None);
        assert_eq!(parse_docker_pct("1.50"), None); // missing %
        assert_eq!(parse_docker_pct("abc%"), None);
    }

    #[test]
    fn parse_stats_parses_ndjson_rows() {
        let text = concat!(
            "{\"Name\":\"mystack-web-1\",\"CPUPerc\":\"1.50%\",\"MemUsage\":\"10MiB / 2GiB\",\"MemPerc\":\"0.49%\"}\n",
            "{\"Name\":\"mystack-db-1\",\"CPUPerc\":\"0.00%\",\"MemUsage\":\"512MiB / 1GiB\",\"MemPerc\":\"50.00%\"}\n",
        );
        let v = parse_stats(text);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].name, "mystack-web-1");
        assert!((v[0].cpu_pct - 1.5).abs() < 1e-9);
        assert_eq!(v[0].mem_used, Some(10 * 1024 * 1024));
        assert_eq!(v[0].mem_limit, Some(2 * 1024 * 1024 * 1024));
        assert!((v[0].mem_pct - 0.49).abs() < 1e-9);
        // Second row: same shape, different numbers.
        assert_eq!(v[1].mem_used, Some(512 * 1024 * 1024));
        assert_eq!(v[1].mem_limit, Some(1024 * 1024 * 1024));
    }

    #[test]
    fn parse_stats_handles_unavailable_and_malformed() {
        // `--` (compose's "stats not available yet") must not panic: cpu
        // falls back to 0.0, memory to None.
        let text = "{\"Name\":\"web-1\",\"CPUPerc\":\"--\",\"MemUsage\":\"-- / --\",\"MemPerc\":\"--\"}";
        let v = parse_stats(text);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].cpu_pct, 0.0);
        assert_eq!(v[0].mem_pct, 0.0);
        assert_eq!(v[0].mem_used, None);
        assert_eq!(v[0].mem_limit, None);

        // A JSON array is tolerated too (some compose versions).
        let arr = "[{\"Name\":\"a-1\",\"CPUPerc\":\"2%\",\"MemUsage\":\"1MB / 10MB\",\"MemPerc\":\"10%\"}]";
        assert_eq!(parse_stats(arr).len(), 1);

        // Stray non-JSON lines and rows without a Name are skipped.
        let noisy = concat!(
            "WARN[0000] something\n",
            "{\"Name\":\"web-1\",\"CPUPerc\":\"1%\",\"MemUsage\":\"1MB / 10MB\",\"MemPerc\":\"10%\"}\n",
            "not json\n",
            "{\"CPUPerc\":\"1%\"}\n",
        );
        let v = parse_stats(noisy);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].name, "web-1");

        // Empty output → no rows.
        assert!(parse_stats("").is_empty());
        assert!(parse_stats("   \n ").is_empty());
    }

    #[test]
    fn encode_lines_is_sse() {
        let out = String::from_utf8(encode_lines("a\nb")).unwrap();
        assert_eq!(out, "data: a\n\ndata: b\n\n");
    }

    #[test]
    fn take_complete_lines_splits_on_newlines() {
        let mut pending = b"ab".to_vec();
        assert!(take_complete_lines(&mut pending).is_none()); // no newline yet
        pending.extend_from_slice(b"cd\nef");
        let frame = take_complete_lines(&mut pending).unwrap();
        assert_eq!(String::from_utf8(frame).unwrap(), "data: abcd\n\n");
        assert_eq!(pending, b"ef"); // partial line kept for later
    }

    #[test]
    fn take_complete_lines_keeps_multibyte_chars_intact() {
        // 0x0A never appears inside a multibyte UTF-8 sequence, so splitting
        // on newlines can't corrupt characters split across reads.
        let mut pending = "héllo\nwörld\n".as_bytes().to_vec();
        let frame = take_complete_lines(&mut pending).unwrap();
        assert_eq!(
            String::from_utf8(frame).unwrap(),
            "data: héllo\n\ndata: wörld\n\n"
        );
        assert!(pending.is_empty());
    }
}
