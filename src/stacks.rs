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
use crate::engine;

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
pub fn normalize_project_name(raw: &str) -> String {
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

/// Longest name accepted for a new stack (matches the input's maxlength).
pub const MAX_NEW_STACK_NAME_LEN: usize = 64;

/// Validates a proposed name for a new stack directory and returns it
/// trimmed. The charset keeps the name a sane directory name *and* one
/// that survives normalization into a valid compose project name:
/// alphanumeric first (so the project name starts cleanly), then
/// `[A-Za-z0-9._-]`. Returns `Err(message)` for anything else — the
/// caller turns it into a 400.
pub fn check_new_stack_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("name must not be empty".to_string());
    }
    if name.len() > MAX_NEW_STACK_NAME_LEN {
        return Err(format!(
            "name must be at most {MAX_NEW_STACK_NAME_LEN} characters"
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_alphanumeric() {
        return Err("name must start with a letter or digit".to_string());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(
            "name may only contain letters, digits, dots, underscores and dashes".to_string(),
        );
    }
    Ok(name.to_string())
}

/// The minimal valid compose file a new stack is seeded with. An empty
/// (or comment-only) file makes `docker compose config` fail with
/// "empty compose file", and failures are never cached — every status
/// poll would then spawn a failing compose process. `services: {}` is
/// valid (verified against compose v5.8.0), so the seed starts the
/// stack cleanly at zero services until it gets real content.
pub fn seed_compose(dir_name: &str) -> String {
    format!(
        "# {dir_name} — replace `services: {{}}` with your services, then press Start.\nservices: {{}}\n"
    )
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
            if let Ok(out) = run_cmd(bin, &probe, None, Duration::from_secs(5), None).await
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

    /// `progress`, when given, receives the command's output lines as they
    /// arrive (see [`ProgressSink`]) — used for stack actions, which the UI
    /// shows live progress for. Probes and parsed calls pass `None`.
    async fn run(
        &self,
        stack: &Stack,
        args: &[String],
        timeout: Duration,
        progress: Option<ProgressSink>,
    ) -> Result<CommandOutput> {
        let mut full = self.prefix.clone();
        full.push("--project-name".into());
        full.push(stack.name.clone());
        for f in &stack.files {
            full.push("-f".into());
            full.push(f.clone());
        }
        full.extend(args.iter().cloned());
        run_cmd(&self.bin, &full, Some(&stack.dir), timeout, progress).await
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
    /// (`config --format json`, `ps --format json`, the `ps -q` probe)
    /// comes from here, never from `output`: compose writes warnings and
    /// log lines (`WARN[0000] …`, `time=… level=… msg=…`) to stderr, and
    /// mixing them into parsed output made a log line look like a service.
    pub stdout: String,
}

/// Bytes kept per stream (stdout and stderr separately) of a command's
/// output. Everything dockrs *parses* out of compose (`config --format
/// json`, the `ps -q` probe) is tiny, so the tail cap can never break
/// parsing — it bounds only the human-readable job output. A chatty or runaway
/// command (a build log in the hundreds of MiB) can no longer grow the
/// job map's memory without limit.
const OUTPUT_CAP: usize = 64 * 1024;

/// Live progress sink: receives each complete stdout/stderr line of a
/// command as it arrives (ANSI-stripped and trimmed), so the API layer can
/// show what a long-running action is doing while it runs. Delivery is
/// best-effort — a full or closed channel skips the line — and the final
/// [`CommandOutput`] still carries the complete tail.
pub type ProgressSink = tokio::sync::mpsc::Sender<String>;

/// Longest progress line kept. Compose's non-TTY output is line-based, so
/// a "line" that never ends is pathological; capping the accumulation
/// bounds the sink's memory without affecting real output.
const PROGRESS_LINE_CAP: usize = 400;

/// One complete line into the progress sink: ANSI-stripped, trimmed, and
/// dropped when blank (compose pads progress lines and separates phases
/// with empty lines — neither says anything). `try_send`: a full or closed
/// channel skips the line rather than blocking the pipe drain, which would
/// back the command up.
fn send_progress_line(sink: &ProgressSink, bytes: &[u8]) {
    let text = ansi::strip_ansi(&String::from_utf8_lossy(bytes));
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let text = if text.len() > PROGRESS_LINE_CAP {
        let cut: String = text.chars().take(PROGRESS_LINE_CAP).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    };
    let _ = sink.try_send(text);
}

/// Drains a pipe, keeping only its last `cap` bytes: the buffer is allowed
/// to grow to 2×cap before the front is drained back down to cap, so the
/// front copy is amortized — one memmove per doubling instead of one per
/// chunk. A cut escape or UTF-8 sequence at the boundary is cosmetic (the
/// job output is display-only; parsing reads whole commands' output, which
/// is far below the cap).
///
/// With a `sink`, complete lines are also forwarded to it as they arrive
/// (see [`send_progress_line`]); a trailing partial line — the child exited
/// without a final newline — is flushed at EOF.
async fn tail_read<R>(mut pipe: R, cap: usize, mut sink: Option<ProgressSink>) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    // Bytes of the line being assembled for the sink; complete lines are
    // cut out as they arrive, so this stays short for real output.
    let mut line: Vec<u8> = Vec::new();
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() >= 2 * cap {
                    buf.drain(..buf.len() - cap);
                }
                if let Some(sink) = sink.as_mut() {
                    line.extend_from_slice(&chunk[..n]);
                    while let Some(pos) = line.iter().position(|&b| b == b'\n') {
                        let complete: Vec<u8> = line.drain(..=pos).collect();
                        send_progress_line(sink, &complete);
                    }
                    // Pathological guard: a "line" with no newline for far
                    // longer than any real progress line is emitted (truncated)
                    // and the accumulation restarted.
                    if line.len() > 16 * PROGRESS_LINE_CAP {
                        send_progress_line(sink, &line);
                        line.clear();
                    }
                }
            }
        }
    }
    if let Some(sink) = sink.as_mut() {
        send_progress_line(sink, &line);
    }
    buf
}

async fn run_cmd(
    bin: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    progress: Option<ProgressSink>,
) -> Result<CommandOutput> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run `{bin} {}`", args.join(" ")))?;

    // Both pipes are drained by tasks that keep only the last OUTPUT_CAP
    // bytes each (`wait_with_output` would buffer the whole output). The
    // tasks also prevent the deadlock a full pipe buffer would cause. With
    // a progress sink, each task also forwards its stream's lines as they
    // arrive; on the timeout path the tasks are detached and keep the
    // sink clones alive only until the killed child's pipes hit EOF.
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let stdout_task = tokio::spawn(tail_read(stdout, OUTPUT_CAP, progress.clone()));
    let stderr_task = tokio::spawn(tail_read(stderr, OUTPUT_CAP, progress));

    // On timeout the future — with the child handle inside it — is dropped:
    // `kill_on_drop` terminates the process, the pipes hit EOF, and the
    // detached drain tasks finish and drop their buffers.
    let status = tokio::time::timeout(timeout, child.wait())
        .await
        .map_err(|_| anyhow!("timed out after {}s", timeout.as_secs()))?
        .context("failed to wait for the command")?;
    let stdout = stdout_task.await.context("stdout reader failed")?;
    let stderr = stderr_task.await.context("stderr reader failed")?;

    let stdout = ansi::strip_ansi(&String::from_utf8_lossy(&stdout));
    let stderr = ansi::strip_ansi(&String::from_utf8_lossy(&stderr));
    // Display output: stdout with stderr appended (see `CommandOutput`).
    let mut output = stdout.clone();
    if !stderr.trim().is_empty() {
        if !output.trim().is_empty() {
            output.push('\n');
        }
        output.push_str(&stderr);
    }
    Ok(CommandOutput {
        ok: status.success(),
        code: status.code().unwrap_or(-1),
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
    Build,
    Down,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            "update" => Some(Self::Update),
            "build" => Some(Self::Build),
            "down" => Some(Self::Down),
            _ => None,
        }
    }

    /// `progress`, when given, receives every command's output lines as
    /// they arrive (see [`ProgressSink`]). The restart container probe is
    /// excluded — its container-ID output would be noise in the strip.
    pub async fn run(
        self,
        cmd: &ComposeCmd,
        stack: &Stack,
        progress: Option<ProgressSink>,
    ) -> Result<CommandOutput> {
        let up_args = [
            "up".to_string(),
            "-d".to_string(),
            "--remove-orphans".to_string(),
        ];
        match self {
            Self::Start => {
                cmd.run(stack, &up_args, Duration::from_secs(180), progress)
                    .await
            }
            Self::Stop => {
                cmd.run(
                    stack,
                    &["stop".to_string()],
                    Duration::from_secs(180),
                    progress,
                )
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
                        // No progress sink: the probe prints container IDs,
                        // which would be noise in the action's strip.
                        None,
                    )
                    .await?;
                if probe.ok && probe.stdout.trim().is_empty() {
                    let up = cmd
                        .run(stack, &up_args, Duration::from_secs(180), progress.clone())
                        .await?;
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
                    .run(
                        stack,
                        &["restart".to_string()],
                        Duration::from_secs(180),
                        progress.clone(),
                    )
                    .await?;
                if r.ok {
                    return Ok(r);
                }
                // Nothing running to restart — bring it up instead.
                let up = cmd
                    .run(stack, &up_args, Duration::from_secs(180), progress.clone())
                    .await?;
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
                // Both commands feed the same progress sink: the strip shows
                // whichever phase is running.
                let pull = cmd
                    .run(
                        stack,
                        &["pull".to_string()],
                        Duration::from_secs(600),
                        progress.clone(),
                    )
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
                        progress,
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
            Self::Build => {
                // Builds every buildable service (cached layers make a
                // no-change rebuild fast); on an image-only stack compose
                // exits 0 with a "No services to build" warning, so the
                // action is a clean no-op there too. Same 900 s budget as
                // Update's `up --build`: a cold build of a big image can
                // take a while.
                cmd.run(
                    stack,
                    &["build".to_string()],
                    Duration::from_secs(900),
                    progress,
                )
                .await
            }
            Self::Down => {
                cmd.run(
                    stack,
                    &["down".to_string(), "--remove-orphans".to_string()],
                    Duration::from_secs(180),
                    progress,
                )
                .await
            }
        }
    }
}

/// An action on a single service within a stack — deliberately narrow:
/// start/stop/restart of one service, no down or remove. Dependencies are
/// never touched: `--no-deps` on every `up` path means a stopped
/// `depends_on` service stays stopped (probe-verified against real compose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

impl ServiceAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            _ => None,
        }
    }

    /// `progress`, when given, receives every command's output lines as
    /// they arrive (see [`ProgressSink`]). The restart container probe is
    /// excluded — its container-ID output would be noise in the strip.
    pub async fn run(
        self,
        cmd: &ComposeCmd,
        stack: &Stack,
        service: &str,
        progress: Option<ProgressSink>,
    ) -> Result<CommandOutput> {
        let up_args = [
            "up".to_string(),
            "-d".to_string(),
            "--no-deps".to_string(),
            service.to_string(),
        ];
        match self {
            Self::Start => {
                // `up -d --no-deps` creates and starts just this service —
                // a service that is already up is a clean no-op (exit 0).
                cmd.run(stack, &up_args, Duration::from_secs(180), progress)
                    .await
            }
            Self::Stop => {
                cmd.run(
                    stack,
                    &["stop".to_string(), service.to_string()],
                    Duration::from_secs(180),
                    progress,
                )
                .await
            }
            Self::Restart => {
                // Same trap as [`Action::Restart`]: `restart <svc>` exits 0
                // having done nothing when the service has no containers
                // (never created), so the exit-code fallback below would
                // never fire. Probe for the service's containers first
                // (`ps -q --all <svc>` prints nothing, exits 0, when there
                // are none); none → bring it up. The probe reads stdout
                // only: a stderr warning would otherwise look like a
                // container ID and skip the fallback.
                let probe = cmd
                    .run(
                        stack,
                        &[
                            "ps".to_string(),
                            "-q".to_string(),
                            "--all".to_string(),
                            service.to_string(),
                        ],
                        Duration::from_secs(15),
                        // No progress sink: the probe prints container IDs,
                        // which would be noise in the action's strip.
                        None,
                    )
                    .await?;
                if probe.ok && probe.stdout.trim().is_empty() {
                    let up = cmd
                        .run(stack, &up_args, Duration::from_secs(180), progress.clone())
                        .await?;
                    return Ok(CommandOutput {
                        ok: up.ok,
                        code: up.code,
                        // Display-only synthesis; nothing parses `stdout`.
                        stdout: String::new(),
                        output: format!(
                            "restart {service}:\n(no containers yet — nothing to restart)\n\n--- up -d ---\n{}",
                            up.output
                        ),
                    });
                }
                // Containers exist (or the probe failed — let `restart`
                // report whatever is actually wrong).
                let r = cmd
                    .run(
                        stack,
                        &["restart".to_string(), service.to_string()],
                        Duration::from_secs(180),
                        progress.clone(),
                    )
                    .await?;
                if r.ok {
                    return Ok(r);
                }
                // Nothing running to restart — bring it up instead.
                let up = cmd
                    .run(stack, &up_args, Duration::from_secs(180), progress.clone())
                    .await?;
                Ok(CommandOutput {
                    ok: up.ok,
                    code: up.code,
                    // Display-only synthesis; nothing parses `stdout`.
                    stdout: String::new(),
                    output: format!(
                        "restart {service}:\n{}\n\n--- fallback up -d ---\n{}",
                        r.output, up.output
                    ),
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StackState {
    Running,
    Partial,
    /// Up, but not (fully) healthy: every container runs while its health
    /// check is still settling or failing. The amber intermediate between
    /// launching a stack and having it running — without it such stacks
    /// read as stopped until the first healthy poll.
    Starting,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub name: String,
    pub defined: bool,
    /// True when the service defines a `build:` section — the UI marks
    /// such rows. Only defined rows can know; observed-but-undefined rows
    /// report false.
    pub builds: bool,
    /// The image the compose file resolves the service to (compose's own
    /// `config` output — an image-only service's `image:`, or the implicit
    /// `<project>-<service>` a `build:` section gets). A hint for the UI
    /// ("which container is this?"), so only defined rows carry it;
    /// observed-but-undefined rows report null.
    pub image: Option<String>,
    pub containers: u32,
    pub running: u32,
    /// Containers Docker reports as running — `running` plus the up-but-
    /// not-healthy `starting`/`unhealthy` ones. Actions that make sense
    /// while a container is up (stop, terminal) gate on this count.
    pub up: u32,
    /// One entry per container: "running", "exited", "unhealthy", …
    pub states: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StackStatus {
    pub name: String,
    pub state: StackState,
    pub services: Vec<ServiceStatus>,
    pub running: u32,
    /// Containers Docker reports as running — `running` plus the up-but-
    /// not-healthy `starting`/`unhealthy` ones (see `ServiceStatus::up`).
    pub up: u32,
    pub containers: u32,
    /// True when any service defines a `build:` section — the detail page
    /// shows a Build action for such stacks.
    pub buildable: bool,
    /// Per-container CPU/memory usage, overlaid from the background
    /// collector's cache (empty when it has no fresh sample). Feeds the
    /// overview cards' usage row; the detail page's usage charts use the
    /// stats endpoint, which serves the collector's sample history.
    pub stats: Vec<engine::ContainerStats>,
}

/// One service a stack defines, as reported by `docker compose config
/// --format json`.
#[derive(Debug, Clone)]
pub struct ServiceDef {
    pub name: String,
    /// True when the service carries a `build:` section — the UI marks
    /// such rows, and the detail page offers a Build action for the stack.
    pub builds: bool,
    /// The image the service resolves to (see [`ServiceStatus::image`]).
    pub image: Option<String>,
}

/// A stack's parsed compose definitions: one `config --format json` call
/// yields both the service list and which services build. Cached per
/// fingerprint (see [`compose_fingerprint`]); `Default` is the empty
/// definition that stands in for "unknown" while a load has failed.
#[derive(Debug, Clone, Default)]
pub struct StackConfig {
    pub services: Vec<ServiceDef>,
    /// True when at least one service defines a `build:` section.
    pub buildable: bool,
}

/// Parses `docker compose config --format json` stdout: service names are
/// the `services` object's keys (serde_json iterates them sorted, so the
/// list is deterministic), a service builds when its entry carries a
/// non-null `build` key, and its `image` is whatever the resolved config
/// says (compose normalizes build-only services to `<project>-<service>`).
/// All-or-nothing: malformed JSON or a missing `services` map is `None`,
/// and the caller does not cache the result.
///
/// The stdout-only capture in [`run_cmd`] already keeps compose's stderr
/// diagnostics out; unlike the old line-based `--services` parse there is
/// nothing to filter per line — a stray log record can't parse as JSON, so
/// it fails the whole call instead of becoming a phantom service.
fn parse_config_json(output: &str) -> Option<StackConfig> {
    let v: serde_json::Value = serde_json::from_str(output).ok()?;
    let services = v.get("services")?.as_object()?;
    let defs: Vec<ServiceDef> = services
        .iter()
        .map(|(name, def)| ServiceDef {
            name: name.clone(),
            builds: def.get("build").is_some_and(|b| !b.is_null()),
            image: def
                .get("image")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        })
        .collect();
    let buildable = defs.iter().any(|d| d.builds);
    Some(StackConfig {
        services: defs,
        buildable,
    })
}

/// Compose-file fingerprint: each file's relative path and mtime in ms,
/// sorted. Unchanged fingerprint ⇒ a cached `config --format json` result
/// is still valid.
pub type Fingerprint = Vec<(String, u64)>;

/// Cheap fingerprint of a stack's compose file(s). When unchanged, the
/// `config --format json` result computed for it is still valid and can be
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

/// A stack's service definitions via `docker compose config --format
/// json` — one call yields both the service names and which ones build.
/// `None` when the call failed (compose missing, bad file, timeout, or
/// unparseable output) — callers treat that as "unknown" and do not cache
/// it, so a transient error doesn't stick around until the compose file
/// changes.
pub async fn load_config(cmd: &ComposeCmd, stack: &Stack) -> Option<StackConfig> {
    let cfg_args = [
        "config".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    let cfg = cmd
        .run(stack, &cfg_args, Duration::from_secs(15), None)
        .await
        .ok()?;
    if !cfg.ok {
        return None;
    }
    parse_config_json(&cfg.stdout)
}

/// Status of a stack for the UI, aggregated from the engine's container
/// list: `config` carries the stack's service definitions (from
/// [`load_config`], usually cached), `containers` the engine-reported
/// containers of this stack (already filtered by project by the caller).
///
/// A container counts toward `running` only when its display state is
/// exactly `running` — `unhealthy` and `starting` containers are up but
/// not healthy; they count toward `up` instead. A stack whose containers
/// are all up but none healthy reports the intermediate `starting` state
/// rather than `stopped`. Containers without a service label are skipped
/// (they cannot be placed on a service row).
///
/// Usage is deliberately *not* part of this: it belongs to the background
/// collector (see `api::collect_tick`), and the list endpoint overlays
/// its cached sample onto the status.
pub fn aggregate_status(
    name: &str,
    config: &StackConfig,
    containers: &[engine::ContainerInfo],
) -> StackStatus {
    let mut services: Vec<ServiceStatus> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for svc in &config.services {
        let i = slot(&mut services, &mut index, &svc.name, true);
        services[i].defined = true;
        services[i].builds = svc.builds;
        services[i].image = svc.image.clone();
    }
    for c in containers {
        let Some(service) = c.service.as_deref() else {
            continue; // no service label: cannot place it on a row
        };
        let i = slot(&mut services, &mut index, service, false);
        services[i].containers += 1;
        if c.state == "running" {
            services[i].running += 1;
        }
        if c.running {
            services[i].up += 1;
        }
        services[i].states.push(c.state.clone());
    }

    let running: u32 = services.iter().map(|s| s.running).sum();
    let up: u32 = services.iter().map(|s| s.up).sum();
    let total: u32 = services.iter().map(|s| s.containers).sum();
    let state = if services.is_empty() {
        StackState::Unknown
    } else if total > 0 && running == total {
        StackState::Running
    } else if running == 0 && up > 0 {
        // Up, but no container has passed its health check yet — the
        // intermediate state, not "stopped".
        StackState::Starting
    } else if running == 0 {
        StackState::Stopped
    } else {
        StackState::Partial
    };

    StackStatus {
        name: name.to_string(),
        state,
        services,
        running,
        up,
        containers: total,
        buildable: config.buildable,
        // Filled in by the list endpoint from the collector's cache; see
        // the field docs.
        stats: Vec::new(),
    }
}

/// Status for a stack the engine cannot report on right now (no engine
/// connection, list call failed): "unknown" with no service detail. The
/// status cache is *not* written for these, so the next poll re-samples
/// and recovers as soon as the engine answers again.
pub fn unknown_status(name: &str) -> StackStatus {
    StackStatus {
        name: name.to_string(),
        state: StackState::Unknown,
        services: Vec::new(),
        running: 0,
        up: 0,
        containers: 0,
        buildable: false,
        stats: Vec::new(),
    }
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
        builds: false,
        image: None,
        containers: 0,
        running: 0,
        up: 0,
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

/// SSE body for a spawned logs process: one `data:` event per log line,
/// `event: stderr` for lines compose writes to its own stderr (warnings
/// and fatal errors — surfaced instead of silently discarded), an
/// `event: done` when the process exits (so clients stop reconnecting and
/// respawning it), and `: ping` comments while idle so a dead client is
/// noticed and the process is killed (the child is dropped when the stream
/// ends).
pub fn sse_logs(
    mut child: tokio::process::Child,
) -> impl Stream<Item = Result<Vec<u8>, Infallible>> + Send {
    const PING_EVERY: Duration = Duration::from_secs(15);

    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take();

    futures_util::stream::unfold(
        (
            Some(child),
            Some(stdout),
            stderr,
            Vec::new(),
            Vec::new(),
            Instant::now() + PING_EVERY,
        ),
        |(
            mut child_opt,
            mut stdout_opt,
            mut stderr_opt,
            mut pending,
            mut stderr_pending,
            mut next_ping,
        )| {
            async move {
                let stdout = match stdout_opt.as_mut() {
                    Some(s) => s,
                    None => return None,
                };
                let mut buf = [0u8; 8192];
                let mut sbuf = [0u8; 8192];
                tokio::select! {
                    res = stdout.read(&mut buf) => match res {
                        Ok(n) if n > 0 => {
                            next_ping = Instant::now() + PING_EVERY;
                            pending.extend_from_slice(&buf[..n]);
                            match take_complete_lines(&mut pending) {
                                Some(frame) => {
                                    Some((Ok(frame), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                                }
                                None => {
                                    if pending.len() > MAX_PENDING {
                                        // One unterminated line grew past the cap:
                                        // flush it instead of buffering forever.
                                        let frame = encode_lines(&String::from_utf8_lossy(&pending));
                                        pending.clear();
                                        Some((Ok(frame), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                                    } else {
                                        Some((Ok(Vec::new()), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                                    }
                                }
                            }
                        }
                        _ => {
                            // stdout EOF: flush a trailing partial line, reap,
                            // then drain whatever is left on stderr and tell
                            // the client the stream ended.
                            let mut frame = take_complete_lines(&mut pending).unwrap_or_default();
                            if !pending.is_empty() {
                                frame.extend(encode_lines(&String::from_utf8_lossy(&pending)));
                                pending.clear();
                            }
                            if let Some(mut c) = child_opt.take() {
                                let _ = c.wait().await;
                            }
                            // Reaped, so stderr is at EOF — unless an orphaned
                            // grandchild inherited the write end, hence the
                            // grace timeout. compose writes fatal errors to
                            // stderr right before exiting; those can race with
                            // stdout's EOF, and this drain catches them.
                            if let Some(mut pipe) = stderr_opt.take() {
                                let drain = async {
                                    loop {
                                        match pipe.read(&mut sbuf).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                stderr_pending.extend_from_slice(&sbuf[..n]);
                                                if stderr_pending.len() > MAX_PENDING {
                                                    frame.extend(encode_stderr_lines(&String::from_utf8_lossy(&stderr_pending)));
                                                    stderr_pending.clear();
                                                }
                                            }
                                        }
                                    }
                                };
                                let _ = tokio::time::timeout(Duration::from_millis(250), drain).await;
                            }
                            if let Some(f) = take_stderr_lines(&mut stderr_pending) {
                                frame.extend(f);
                            }
                            if !stderr_pending.is_empty() {
                                frame.extend(encode_stderr_lines(&String::from_utf8_lossy(&stderr_pending)));
                                stderr_pending.clear();
                            }
                            frame.extend_from_slice(b"event: done\ndata: stream ended\n\n");
                            Some((Ok(frame), (None, None, None, Vec::new(), Vec::new(), next_ping)))
                        }
                    },
                    res = async {
                        match stderr_opt.as_mut() {
                            Some(s) => s.read(&mut sbuf).await,
                            // Gone: never ready — select! must not spin on a
                            // permanently-ready arm.
                            None => std::future::pending::<std::io::Result<usize>>().await,
                        }
                    } => match res {
                        Ok(n) if n > 0 => {
                            next_ping = Instant::now() + PING_EVERY;
                            stderr_pending.extend_from_slice(&sbuf[..n]);
                            if let Some(frame) = take_stderr_lines(&mut stderr_pending) {
                                Some((Ok(frame), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                            } else if stderr_pending.len() > MAX_PENDING {
                                // Same runaway-line policy as the stdout side.
                                let frame = encode_stderr_lines(&String::from_utf8_lossy(&stderr_pending));
                                stderr_pending.clear();
                                Some((Ok(frame), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                            } else {
                                Some((Ok(Vec::new()), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                            }
                        }
                        _ => {
                            // stderr exhausted: stop reading it; the stdout-EOF
                            // flush still emits any buffered partial line.
                            stderr_opt = None;
                            Some((Ok(Vec::new()), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
                        }
                    },
                    _ = sleep_until(next_ping) => {
                        next_ping = Instant::now() + PING_EVERY;
                        Some((Ok(b": ping\n\n".to_vec()), (child_opt, stdout_opt, stderr_opt, pending, stderr_pending, next_ping)))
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

/// Like [`take_complete_lines`], but encodes each line as a named
/// `event: stderr`, so the client can tell compose's own diagnostics apart
/// from container output.
fn take_stderr_lines(pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    let end = pending.iter().rposition(|&b| b == b'\n')?;
    let complete: Vec<u8> = pending.drain(..=end).collect();
    Some(encode_stderr_lines(&String::from_utf8_lossy(&complete)))
}

fn encode_stderr_lines(lines: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines.len() + 32 * lines.lines().count());
    for line in lines.lines() {
        out.extend_from_slice(b"event: stderr\ndata: ");
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\n\n");
    }
    out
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
    fn check_new_stack_name_accepts_sane_names() {
        // Trimming is applied.
        assert_eq!(check_new_stack_name("my-api").unwrap(), "my-api");
        assert_eq!(check_new_stack_name("  My_API.v2  ").unwrap(), "My_API.v2");
        assert_eq!(check_new_stack_name("9lives").unwrap(), "9lives");
        assert_eq!(
            check_new_stack_name(&"a".repeat(MAX_NEW_STACK_NAME_LEN))
                .unwrap()
                .len(),
            MAX_NEW_STACK_NAME_LEN
        );
        // Everything the charset allows, in both cases the first char.
        assert!(check_new_stack_name("a.b_c-d0").is_ok());
        // The normalized project name starts alphanumeric.
        let project = normalize_project_name(&check_new_stack_name("api.v2").unwrap());
        assert!(project.starts_with(|c: char| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn check_new_stack_name_rejects_bad_names() {
        for bad in [
            "",
            "   ",
            "../evil",
            "..",
            "a/b",
            "My Stack",
            "-lead",
            "_lead",
            ".lead",
            "ünïcode",
            &"a".repeat(MAX_NEW_STACK_NAME_LEN + 1),
        ] {
            assert!(check_new_stack_name(bad).is_err(), "should reject {bad:?}");
        }
        // Whitespace inside is rejected (it survives the charset check
        // only if the trim missed it — trim only strips the ends).
        assert!(check_new_stack_name("my stack").is_err());
    }

    #[test]
    fn service_action_parse() {
        assert_eq!(ServiceAction::parse("start"), Some(ServiceAction::Start));
        assert_eq!(ServiceAction::parse("stop"), Some(ServiceAction::Stop));
        assert_eq!(
            ServiceAction::parse("restart"),
            Some(ServiceAction::Restart)
        );
        // Stack-only actions are not per-service actions.
        assert_eq!(ServiceAction::parse("update"), None);
        assert_eq!(ServiceAction::parse("build"), None);
        assert_eq!(ServiceAction::parse("down"), None);
        assert_eq!(ServiceAction::parse(""), None);
        assert_eq!(ServiceAction::parse("STOP"), None);
    }

    #[test]
    fn seed_compose_is_valid_and_self_documenting() {
        let seed = seed_compose("webapp");
        assert!(
            seed.contains("webapp"),
            "header should name the dir: {seed:?}"
        );
        assert!(
            seed.contains("services: {}"),
            "must be a valid empty service map: {seed:?}"
        );
        // `services: {}` is the part compose accepts (an empty or
        // comment-only file fails `config --services`); the header is a
        // comment, so the file stays valid with it.
        assert!(seed.lines().last() == Some("services: {}"));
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
    fn parse_config_json_reads_services_and_builds() {
        // Names are the `services` keys — iterated sorted, so the order is
        // deterministic — and a `build` section marks a buildable service.
        let c = parse_config_json(
            r#"{"name":"ft","services":{"db":{"build":{"context":".","dockerfile":"Dockerfile"},"image":"db:latest"},"web":{"image":"web:latest"}}}"#,
        )
        .unwrap();
        let names: Vec<&str> = c.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["db", "web"]);
        assert!(c.services[0].builds);
        assert!(!c.services[1].builds);
        assert!(c.buildable);
        // The resolved image rides along, when the config carries one.
        assert_eq!(c.services[0].image.as_deref(), Some("db:latest"));
        assert_eq!(c.services[1].image.as_deref(), Some("web:latest"));

        // No builds anywhere: not buildable.
        let c = parse_config_json(r#"{"services":{"web":{"image":"web:latest"}}}"#).unwrap();
        assert!(!c.buildable);
        assert!(!c.services[0].builds);

        // A service entry without an image (compose always emits one, but
        // the parse must not insist): no image, still a valid definition.
        let c = parse_config_json(r#"{"services":{"web":{"build":{}}}}"#).unwrap();
        assert_eq!(c.services[0].image, None);

        // Empty stack: valid, no services.
        let c = parse_config_json(r#"{"services":{}}"#).unwrap();
        assert!(c.services.is_empty());
        assert!(!c.buildable);

        // A null `build` (compose never emits one; the guard is
        // belt-and-braces) does not mark the service buildable.
        let c = parse_config_json(r#"{"services":{"web":{"build":null}}}"#).unwrap();
        assert!(!c.services[0].builds);
        assert!(!c.buildable);

        // Malformed or missing pieces: None — the caller retries, never
        // caches. Stderr-style noise that somehow reached stdout can't
        // parse as JSON, so it fails the whole call instead of becoming a
        // phantom service (the old `--services` line filter's job).
        assert!(parse_config_json("").is_none());
        assert!(parse_config_json("not json at all").is_none());
        assert!(parse_config_json("time=2026-12-04T09:00:00Z level=info msg=\"x\"\n{}").is_none());
        assert!(parse_config_json(r#"{"name":"ft"}"#).is_none()); // no services key
    }

    /// An engine-reported container of the `ft` project. The `running`
    /// flag mirrors `engine::from_summary`: Docker-level up-ness, true for
    /// `running` as well as the up-but-unhealthy `starting`/`unhealthy`.
    fn info(service: Option<&str>, state: &str) -> engine::ContainerInfo {
        engine::ContainerInfo {
            id: format!("id-{}", service.unwrap_or("none")),
            name: format!("ft-{}-1", service.unwrap_or("x")),
            service: service.map(str::to_string),
            project: Some("ft".to_string()),
            state: state.to_string(),
            running: matches!(state, "running" | "starting" | "unhealthy"),
        }
    }

    /// A config with the given service names, none of them building —
    /// the shape most aggregation tests need.
    fn config_of(names: &[&str]) -> StackConfig {
        StackConfig {
            services: names
                .iter()
                .map(|n| ServiceDef {
                    name: n.to_string(),
                    builds: false,
                    image: None,
                })
                .collect(),
            buildable: false,
        }
    }

    #[test]
    fn aggregate_counts_running_and_partial() {
        let cfg = config_of(&["web", "db"]);
        let containers = [info(Some("web"), "running"), info(Some("db"), "exited")];
        let s = aggregate_status("ft", &cfg, &containers);
        assert_eq!(s.state, StackState::Partial);
        assert_eq!(s.running, 1);
        assert_eq!(s.up, 1); // the exited container is not up
        assert_eq!(s.containers, 2);
        // Defined services keep their slots even with no container.
        assert_eq!(s.services.len(), 2);
        assert!(s.services.iter().all(|sv| sv.defined));
        assert_eq!(s.services[0].states, ["running"]);
        assert_eq!(s.services[1].states, ["exited"]);
    }

    #[test]
    fn aggregate_defined_but_absent_is_stopped() {
        let cfg = config_of(&["web"]);
        let s = aggregate_status("ft", &cfg, &[]);
        assert_eq!(s.state, StackState::Stopped);
        assert_eq!(s.containers, 0);
        assert_eq!(s.services[0].name, "web");
        assert!(s.services[0].defined);
    }

    #[test]
    fn aggregate_observed_service_without_definition_gets_a_slot() {
        // A container whose service is not in the (possibly stale) defined
        // list still shows up — as an undefined row.
        let containers = [info(Some("ghost"), "running")];
        let s = aggregate_status("ft", &config_of(&[]), &containers);
        assert_eq!(s.state, StackState::Running); // 1 of 1 running
        assert_eq!(s.services.len(), 1);
        assert!(!s.services[0].defined);
        assert_eq!(s.services[0].name, "ghost");
    }

    #[test]
    fn aggregate_skips_containers_without_a_service() {
        let cfg = config_of(&["web"]);
        let mut orphan = info(Some("web"), "running");
        orphan.service = None;
        let s = aggregate_status("ft", &cfg, &[orphan]);
        // The only container has no service label: nothing observed, so the
        // stack reads as stopped — no phantom row is created for it.
        assert_eq!(s.state, StackState::Stopped);
        assert_eq!(s.containers, 0);
        assert_eq!(s.services.len(), 1);
        assert!(s.services[0].states.is_empty());
    }

    #[test]
    fn aggregate_unhealthy_and_starting_report_the_starting_state() {
        let cfg = config_of(&["web", "db"]);
        let containers = [info(Some("web"), "unhealthy"), info(Some("db"), "starting")];
        let s = aggregate_status("ft", &cfg, &containers);
        // Up but not healthy: nothing counts as running, yet the stack is
        // far from stopped — the amber intermediate state.
        assert_eq!(s.state, StackState::Starting);
        assert_eq!(s.containers, 2);
        assert_eq!(s.running, 0);
        assert_eq!(s.up, 2);
        assert_eq!(s.services[0].up, 1);
        assert_eq!(s.services[1].up, 1);
        assert_eq!(s.services[0].states, ["unhealthy"]);
        assert_eq!(s.services[1].states, ["starting"]);
    }

    #[test]
    fn aggregate_healthy_plus_starting_is_partial_with_both_up() {
        let cfg = config_of(&["web"]);
        let containers = [info(Some("web"), "running"), info(Some("web"), "starting")];
        let s = aggregate_status("ft", &cfg, &containers);
        // One healthy, one still settling: partial — but both count up,
        // so stop/terminal stay available for the settling one.
        assert_eq!(s.state, StackState::Partial);
        assert_eq!(s.running, 1);
        assert_eq!(s.up, 2);
        assert_eq!(s.services[0].up, 2);
    }

    #[test]
    fn aggregate_without_services_is_unknown() {
        let s = aggregate_status("ft", &config_of(&[]), &[]);
        assert_eq!(s.state, StackState::Unknown);
        assert_eq!(s.services.len(), 0);
    }

    #[test]
    fn aggregate_carries_build_flags_and_images() {
        let cfg = StackConfig {
            services: vec![
                ServiceDef {
                    name: "db".into(),
                    builds: true,
                    image: Some("db:latest".into()),
                },
                ServiceDef {
                    name: "web".into(),
                    builds: false,
                    image: None,
                },
            ],
            buildable: true,
        };
        let s = aggregate_status("ft", &cfg, &[]);
        assert!(s.buildable);
        assert!(s.services[0].builds);
        assert!(!s.services[1].builds);
        // The image rides along with the definition — a UI hint, so a
        // service whose config carried none simply reports none.
        assert_eq!(s.services[0].image.as_deref(), Some("db:latest"));
        assert_eq!(s.services[1].image, None);
        // An observed-but-undefined row can't know: not buildable, and the
        // stack itself is only buildable per its definitions.
        let s = aggregate_status("ft", &config_of(&[]), &[info(Some("ghost"), "running")]);
        assert!(!s.buildable);
        assert!(!s.services[0].builds);
        assert_eq!(s.services[0].image, None);
    }

    #[test]
    fn unknown_status_is_unknown_without_detail() {
        let s = unknown_status("ft");
        assert_eq!(s.name, "ft");
        assert_eq!(s.state, StackState::Unknown);
        assert!(s.services.is_empty());
        assert_eq!(s.running, 0);
        assert_eq!(s.up, 0);
        assert_eq!(s.containers, 0);
        assert!(!s.buildable);
        assert!(s.stats.is_empty());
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

    #[test]
    fn take_stderr_lines_encodes_named_events() {
        // Each complete line becomes its own `event: stderr`; a trailing
        // partial line stays buffered for the next read (or the EOF flush).
        let mut pending = b"warn one\nwarn two\npartial".to_vec();
        let frame = take_stderr_lines(&mut pending).unwrap();
        assert_eq!(
            String::from_utf8(frame).unwrap(),
            "event: stderr\ndata: warn one\n\nevent: stderr\ndata: warn two\n\n"
        );
        assert_eq!(pending, b"partial");
        assert!(take_stderr_lines(&mut pending).is_none());
    }

    /// The job output is tail-capped per stream: a command that emits far
    /// more than `OUTPUT_CAP` still completes, keeps the *newest* bytes of
    /// each stream, and drops the head — display output stays bounded.
    #[tokio::test]
    async fn run_cmd_caps_output_at_the_tail() {
        // ~1 MiB per stream (20k lines × ~46 B), each ending in a marker.
        let script = "i=0; while [ $i -lt 20000 ]; do \
            printf 'line %07d xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' $i; \
            printf 'err %07d xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' $i >&2; \
            i=$((i+1)); done; echo STDOUT-END; echo STDERR-END >&2";
        let out = run_cmd(
            "/bin/sh",
            &["-c".into(), script.into()],
            None,
            Duration::from_secs(30),
            None,
        )
        .await
        .unwrap();
        assert!(out.ok);
        assert_eq!(out.code, 0);
        // Bounded independently of the command's verbosity: each stream
        // keeps at most 2×cap + one chunk (a chunk may straddle the drain
        // point), so the display output can't approach the ~1.8 MiB the
        // script actually emitted.
        assert!(
            out.output.len() <= 2 * (2 * OUTPUT_CAP + 8192) + 64,
            "output too big: {} bytes",
            out.output.len()
        );
        assert!(out.output.len() < 300_000, "got {} bytes", out.output.len());
        // The tail survives: the last line of each stream is the newest.
        assert!(out.stdout.ends_with("STDOUT-END"), "{:?}", out.stdout);
        assert!(
            out.output.ends_with("STDERR-END"),
            "{:?}",
            &out.output[out.output.len().saturating_sub(60)..]
        );
        // The head is gone: the first emitted lines were dropped.
        assert!(!out.output.contains("line 0000000"));
        assert!(!out.output.contains("err 0000000"));

        // Under the cap, output passes through untouched (the parsed
        // subcommands — service lists, container IDs — all live here).
        let out = run_cmd(
            "/bin/sh",
            &["-c".into(), "echo web; echo db".into()],
            None,
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "web\ndb");
        assert_eq!(out.output, "web\ndb");
    }

    /// With a progress sink, every complete line of both streams arrives as
    /// it is emitted: ANSI-stripped and trimmed, blank lines skipped, and a
    /// trailing partial line (no final newline) flushed at EOF.
    #[tokio::test]
    async fn run_cmd_streams_progress_lines() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        // One stdout line (color-wrapped and padded, as compose writes its
        // progress lines), one blank line, one stderr line, and a final line
        // without a newline. The ESC bytes are literal (`\x1b` in the script
        // text) — printf passes them through in any shell.
        let script = "printf '  \x1b[32mImage x Pulled\x1b[0m  \\n\\n'; \
                      printf 'warn: something\\n' >&2; printf 'no trailing newline'";
        let out = run_cmd(
            "/bin/sh",
            &["-c".into(), script.to_string()],
            None,
            Duration::from_secs(10),
            Some(tx),
        )
        .await
        .unwrap();
        assert!(out.ok);
        // Every sender is gone once `run_cmd` returned: the channel closes
        // after the last line.
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        assert!(
            lines.contains(&"Image x Pulled".to_string()),
            "expected a stripped, trimmed line, got {lines:?}"
        );
        assert!(
            lines.contains(&"warn: something".to_string()),
            "got {lines:?}"
        );
        assert!(
            lines.contains(&"no trailing newline".to_string()),
            "the trailing partial line must be flushed, got {lines:?}"
        );
        // Blank lines say nothing and are skipped.
        assert!(!lines.iter().any(|l| l.is_empty()), "got {lines:?}");
        assert_eq!(lines.len(), 3, "got {lines:?}");
        // Within one stream the order is preserved (stdout here: the two
        // streams interleave arbitrarily, so only this pair is ordered).
        let pulled = lines.iter().position(|l| l == "Image x Pulled").unwrap();
        let tail = lines
            .iter()
            .position(|l| l == "no trailing newline")
            .unwrap();
        assert!(pulled < tail, "got {lines:?}");
    }

    /// The action timeout still fires with the pipes drained by detached
    /// tasks, and the child is killed on the drop of the wait future
    /// (`kill_on_drop`): a hung compose cannot outlive its job.
    #[tokio::test]
    async fn run_cmd_times_out_and_kills_the_child() {
        let base =
            std::env::temp_dir().join(format!("dockrs-run-cmd-timeout-{}", std::process::id()));
        let out_file = base.with_extension("out");
        let _ = std::fs::remove_file(&out_file);
        // Writes a line every second, forever.
        let script = format!(
            "while true; do echo tick >> '{}'; sleep 1; done",
            out_file.display()
        );
        let err = run_cmd(
            "/bin/sh",
            &["-c".into(), script],
            None,
            Duration::from_millis(300),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");

        // The kill was sent when the timed-out future dropped; once the
        // dust settles the file must stop growing.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let size = std::fs::metadata(&out_file).map(|m| m.len()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let size_later = std::fs::metadata(&out_file).map(|m| m.len()).unwrap_or(0);
        assert_eq!(size_later, size, "the child is still running");

        let _ = std::fs::remove_file(&out_file);
    }
}
