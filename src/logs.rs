//! The log hub: one live, shared tail per stack.
//!
//! dockrs renders compose output inline in a stack's log view (the way
//! Dockge does) and merges the two streams a stack produces — the
//! container logs, fetched natively from the Engine API, and the action
//! output (`docker compose up/down/…`, which runs server-side and has no
//! TTY to tee into) — into a single ordered stream:
//!
//! - **One fetch per stack.** A supervisor task owns the fetchers. When
//!   the first client connects it (re)scans the stack's containers, and
//!   each running container gets its own `GET /containers/{id}/logs`
//!   follow-stream read into a shared buffer — no matter how many webui
//!   clients watch the stack.
//! - **Resilience.** Containers restart and get replaced mid-action, and
//!   a daemon hiccup ends a follow-stream early. Fetchers retry errored
//!   streams with a backoff, and the supervisor re-scans periodically (and
//!   on demand, after an action) so replacements are picked up. A
//!   container's history is injected into the ring **once per hub
//!   generation**: a fetcher re-attaching after a restart follows only
//!   fresh lines, so a restart can't re-flood every pane with history it
//!   already carries (the reap re-arms the injection — a fresh generation
//!   has dropped the history, and a new client deserves the context).
//! - **One ring.** Every client sees the same buffer: a late joiner gets
//!   the last lines and then live output. Action output is pushed straight
//!   into the ring as it runs (the action layer holds a hub handle), so it
//!   interleaves with container logs in order and is never lost between
//!   fetchers.
//! - **Retention.** When the last client leaves, the fetchers keep running
//!   for `RETENTION` so a quick reopen resumes instead of re-tailing from
//!   scratch; past that the hub shuts down and drops the container lines
//!   (the next attach re-tails them from the containers). Action output is
//!   the exception: it is kept across the teardown and always seeds — a
//!   bounded amount of it, regardless of the tail window — because it has
//!   no source to re-tail from, so losing it would lose it for good.
//!
//! Wire format stays the SSE the webui already speaks: container stdout as
//! `data:` lines, container stderr as `event: stderr`, action output as
//! `event: action` (see the log pane in `static/app.js`). Every frame
//! carries its `seq` as the SSE `id`, so a reconnecting client sends it
//! back as `Last-Event-ID` and the hub resumes from there — the pane keeps
//! its buffer and the reconnect is invisible. A connect the ring can't
//! resume (fresh, or a gap it lost: wrap, reap, a restarted seq space)
//! leads with `event: reset` before the full seed. The stream never ends
//! on its own — a `: ping` comment every [`PING_EVERY`] of quiet keeps
//! proxies (and the client's liveness check) honest.

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::query_parameters::LogsOptionsBuilder;
use futures_util::{Stream, StreamExt, stream::unfold};
use tokio::sync::{Notify, broadcast, watch};

use crate::ansi;
use crate::engine::Engine;
use crate::stacks;

/// Lines kept in the replay ring: what a client gets when it (re)connects.
/// Past this the ring wraps (in bulk), and the webui's own 5000-line buffer
/// takes over anyway.
const RING_LINES: usize = 8000;

/// Cap on the bytes a fetcher will accumulate for one not-yet-terminated
/// line. A writer that never emits a newline — a CR-only progress bar, a
/// giant single-line dump — must not grow the buffer without bound: past
/// the cap the partial line is emitted truncated and the accumulation
/// restarts (mirrors the action reader's pathological guard). 16 KiB is
/// generous for real log lines (the container runtimes truncate at the
/// same size).
const MAX_PARTIAL_LINE: usize = 16 * 1024;

/// How much action output a fresh client seeds, on top of the tail window.
/// Action output has no source to re-tail from (the compose run is over and
/// its output is stored nowhere but the ring), so the seed always carries
/// the most recent of it — a window that slid past it would drop it from
/// the pane for good. Bounded because a long-lived hub accumulates plenty
/// of it (builds); the webui's own buffer takes over from there.
const ACTION_SEED_LINES: usize = 1000;

/// How long a hub survives without clients before its fetchers are torn
/// down and the ring cleared. Generous enough that a page reload or a view
/// switch resumes the same streams; the next connect after that pays one
/// fresh scan.
const RETENTION: Duration = Duration::from_secs(120);

/// How often the supervisor checks the retention clock.
const REAP_TICK: Duration = Duration::from_secs(5);

/// How often the supervisor re-lists the stack's containers, so a container
/// replaced mid-action is picked up even if the action layer's notify raced
/// a stream end.
const RESCAN: Duration = Duration::from_secs(3);

/// A fetcher's backoff after its stream *errored* (a dropped connection, a
/// daemon hiccup). A stream that ended *cleanly* is not retried here — that
/// means the container stopped, and re-tailing would replay its history
/// into the ring as duplicates; the rescan reconciles instead.
const RETRY: Duration = Duration::from_secs(1);

/// Initial tail for a fresh follow-stream. Bounded so a chatty container's
/// history can't blow up the ring on join; the webui's tail request is the
/// UX knob for "how much history do I want".
const TAIL: &str = "500";

/// Tail for a re-attach of a container whose history this hub generation
/// has already injected: follow-only. Re-tailing the history would push
/// the very lines already in the ring — and already on every open pane —
/// a second time, flooding the stream with stale duplicates the moment a
/// container restarts.
const TAIL_FOLLOW_ONLY: &str = "0";

/// Capacity of the live broadcast. Receivers that fall this far behind
/// refill from the ring (which keeps far more) rather than showing a gap.
const BROADCAST_CAP: usize = 1024;

/// Idle keepalive: a `: ping` comment this often when nothing else flowed.
const PING_EVERY: Duration = Duration::from_secs(15);

/// The first frame of a fresh or gap-reseeded stream: tells the client to
/// drop its buffer, because the seed that follows is the whole story
/// again. (SSE never dispatches an event with empty data, so the payload
/// is a non-empty placeholder.)
const RESET_FRAME: &str = "event: reset\ndata: reseed\n\n";

/// One line in the hub's shared buffer. `seq` orders the whole stream;
/// `service` is `None` for action output (and container lines whose labels
/// are missing — the Engine's labels are advisory).
#[derive(Clone, Debug)]
struct HubLine {
    seq: u64,
    service: Option<String>,
    stderr: bool,
    /// True for action output (`docker compose` progress), false for
    /// container logs. Drives both the wire event name and the pane's
    /// styling.
    action: bool,
    text: String,
}

impl HubLine {
    /// The wire representation: the SSE frame the webui parses. Container
    /// stdout is a bare `data:` frame; container stderr and action output
    /// are named events so the client can style them apart. Every frame
    /// carries the line's `seq` as its SSE `id`: a reconnecting client
    /// sends it back as `Last-Event-ID` and the hub resumes exactly where
    /// it left off instead of re-seeding under the client's buffer.
    fn sse_frame(&self) -> String {
        let mut out = String::with_capacity(self.text.len() + 48);
        if self.action {
            out.push_str("event: action\n");
        } else if self.stderr {
            out.push_str("event: stderr\n");
        }
        out.push_str("id: ");
        out.push_str(&self.seq.to_string());
        out.push('\n');
        out.push_str("data: ");
        out.push_str(&self.text);
        out.push_str("\n\n");
        out
    }
}

/// Make one line safe and sane for the shared buffer. The pane is plain
/// text, so ANSI escapes (which only the terminal path honors, over its
/// own WebSocket) are stripped; and a bare CR becomes a space — the SSE
/// spec ends a `data:` line at CR, so a progress-style writer's
/// `"10%\r20%\r"` would otherwise be silently truncated on the wire (the
/// browser's parser reads the first CR as the frame's end). Clean lines
/// pass through borrowed; only lines that need it allocate.
fn sanitize_line(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\u{1b}') && !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    let stripped = ansi::strip_ansi(text);
    if stripped.contains('\r') {
        std::borrow::Cow::Owned(stripped.replace('\r', " "))
    } else {
        std::borrow::Cow::Owned(stripped)
    }
}

/// A one-shot cancellation signal built on a `watch` channel: the value
/// stays `true` once set, so a receiver that subscribes late still sees it
/// (a bare `Notify` would lose the wakeup if it lands between polls).
#[derive(Clone)]
struct Cancel {
    tx: watch::Sender<bool>,
}

impl Cancel {
    fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self { tx }
    }

    fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Resolves once cancelled — or once every sender is gone (the fetcher
    /// was dropped), which is treated as cancelled too.
    async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// One running per-container fetch task, kept in the hub's map so a rescan
/// can tell which containers already have one.
struct Fetcher {
    cancel: Cancel,
    /// The task's handle: a rescan treats a *finished* task like a missing
    /// fetcher (the container may have been restarted under the same id),
    /// which avoids the fetcher having to remove its own entry — and the
    /// race that would create with a rescan that replaced it.
    task: tokio::task::JoinHandle<()>,
}

/// The shared per-stack state. Behind one `Arc` so every clone of the
/// [LogHub] — fetchers, the supervisor, client streams — works on the same
/// counters and buffers.
struct HubState {
    /// The normalized compose project name: containers are matched to this
    /// hub by their `com.docker.compose.project` label.
    project: String,
    /// `None` only when the Engine connection could not be constructed at
    /// all; the hub still works (action output flows), it just has no
    /// container logs to fetch.
    engine: Option<Arc<Engine>>,
    /// The live fan-out. The ring carries replay; this carries live.
    tx: broadcast::Sender<HubLine>,
    /// The shared buffer. Lock order: `ring` before `fetchers` (only
    /// [`HubState::shutdown`] holds both).
    ring: Mutex<VecDeque<HubLine>>,
    seq: AtomicU64,
    /// Clients currently attached. Bumped by `LogHub::serve` before its
    /// seed and dropped by the stream's `ClientGuard` — the retention
    /// reaper's trigger.
    clients: AtomicU64,
    /// Last time a client attached — the retention clock's start.
    last_client: Mutex<Option<Instant>>,
    /// Wakes the supervisor for an immediate re-scan (after an action).
    wake: Notify,
    fetchers: Mutex<HashMap<String, Fetcher>>,
    /// Containers whose history this hub generation has already injected
    /// into the ring. A fetcher re-attaching one of these follows only
    /// fresh lines ([`TAIL_FOLLOW_ONLY`]) instead of re-tailing history
    /// every open pane has already seen. Cleared by the reap: a fresh
    /// generation has dropped the container lines, and its next attach is
    /// the only path back to the context.
    tailed: Mutex<HashSet<String>>,
    /// True when no supervisor is running. CAS'd dead→alive by
    /// `LogHub::ensure_supervisor` so racing connects start exactly one.
    supervisor_dead: AtomicBool,
    /// Bumped every time a supervisor generation is spawned; the
    /// generation guard only clears `supervisor_dead` if it's still the
    /// newest generation, so a late old generation can't clobber a freshly
    /// respawned one.
    generation: AtomicU64,
}

/// The per-stack log hub. Cheap to clone; all state is shared. One hub per
/// stack lives in `AppState::hubs`, evicted there once the stack is gone
/// and the hub is dormant (see [`LogHub::is_dormant`]) — the ring bounds
/// its memory in the meantime.
#[derive(Clone)]
pub struct LogHub {
    inner: Arc<HubState>,
}

impl LogHub {
    /// A hub for the stack `name` (normalized to a compose project name for
    /// label matching). `engine` may be `None` (no container logs, but
    /// action output still flows).
    pub fn new(name: &str, engine: Option<Arc<Engine>>) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            inner: Arc::new(HubState {
                project: stacks::normalize_project_name(name),
                engine,
                tx,
                ring: Mutex::new(VecDeque::with_capacity(RING_LINES)),
                seq: AtomicU64::new(0),
                clients: AtomicU64::new(0),
                last_client: Mutex::new(None),
                wake: Notify::new(),
                fetchers: Mutex::new(HashMap::new()),
                tailed: Mutex::new(HashSet::new()),
                supervisor_dead: AtomicBool::new(true), // nothing running yet
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// Whether the hub is fully dormant: no attached clients, no running
    /// fetchers, and no supervisor — the registry entry (`AppState::hubs`)
    /// is the only thing keeping its state alive. The registry evicts such
    /// hubs (see `AppState::prune_caches`), so a stack that was deleted or
    /// renamed doesn't leak its ring and buffers for the app's lifetime;
    /// the same name used again simply starts a fresh generation.
    pub fn is_dormant(&self) -> bool {
        let inner = &self.inner;
        inner.supervisor_dead.load(Ordering::Relaxed)
            && inner.clients.load(Ordering::Relaxed) == 0
            && inner
                .fetchers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    /// Push one container log line (stdout or stderr), labelled with the
    /// service it came from.
    pub fn push_container(&self, service: Option<&str>, stderr: bool, text: &str) {
        self.push(service, stderr, false, text);
    }

    /// Push one line of action output (`docker compose` progress). The
    /// action layer calls this from its progress drain, so compose output
    /// interleaves with the container logs in seq order.
    pub fn push_action(&self, text: &str) {
        self.push(None, false, true, text);
    }

    /// Append one line to the shared buffer and broadcast it. This is the
    /// only write path — fetchers and action output both funnel through
    /// here, so the ring and the live fan-out can never disagree.
    ///
    /// Seq assignment, the ring insert, and the broadcast all happen under
    /// the one ring lock, giving the whole stream a single total order:
    /// ring order == seq order == broadcast order. Without that, two
    /// concurrent fetchers could interleave the three steps (ring order
    /// diverging from seq order), and a client seeding from the ring would
    /// then re-receive a line the broadcast delivers again. `send` is
    /// non-blocking (bounded, lagged receivers skip), so holding the lock
    /// across it is safe.
    fn push(&self, service: Option<&str>, stderr: bool, action: bool, text: &str) {
        if text.is_empty() {
            return;
        }
        // One write path for every source, so the sanitization here covers
        // container logs and action output alike (see [`sanitize_line`]).
        let text = sanitize_line(text);
        if text.is_empty() {
            // Nothing but escapes: nothing to show.
            return;
        }
        let mut ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        let line = HubLine {
            seq: self.inner.seq.fetch_add(1, Ordering::Relaxed),
            service: service.map(str::to_string),
            stderr,
            action,
            text: text.into_owned(),
        };
        if ring.len() == RING_LINES {
            // Make room in bulk, not per line.
            ring.drain(0..RING_LINES / 8);
        }
        ring.push_back(line.clone());
        // A receiver too slow to read simply misses lines — the ring keeps
        // the copy, and the stream refills from it on `Lagged`.
        let _ = self.inner.tx.send(line);
    }

    /// Tell the supervisor to re-scan the stack's containers now (after an
    /// action changed what's running). Cheap: wakes the loop, which does
    /// the (idempotent) listing.
    pub fn notify_changed(&self) {
        self.inner.wake.notify_one();
    }

    /// Attach a client: (re)start the supervisor if needed, seed the stream,
    /// and return the SSE body. The stream lives until the client drops —
    /// its `ClientGuard` is what takes this client back off the retention
    /// clock.
    ///
    /// `last_event_id` is the client's `Last-Event-ID` (the `seq` of the
    /// last line it saw, or `None` on a fresh connect). When the ring can
    /// prove contiguity from it, the stream *resumes*: only the missed
    /// lines are sent and the client keeps its buffer — a reconnect that
    /// the pane never notices. Otherwise (fresh connect, or a gap the ring
    /// can't cover: wrap, reap, or a seq space that restarted with the
    /// app) the stream reseeds — a leading `event: reset` tells the client
    /// to drop its buffer first.
    pub fn serve(
        &self,
        tail: usize,
        service: Option<&str>,
        last_event_id: Option<u64>,
    ) -> LogStream {
        let inner = &self.inner;
        // Attach before anything else: two connects racing must both count.
        inner.clients.fetch_add(1, Ordering::Relaxed);
        *inner.last_client.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        // Subscribe *before* reading the ring: lines pushed in between are
        // delivered by the receiver too, and the seq dedup below collapses
        // the overlap (they're either already in the seed or skipped).
        let rx = inner.tx.subscribe();
        let mut pending: VecDeque<String> = VecDeque::new();
        // `None` = nothing delivered yet (an empty ring): every live line
        // must pass. Seeding sets it to the ring's newest seq so a later
        // `Lagged` refill and the live feed don't re-send what the seed
        // already carried — in resume mode too, where it also dedups the
        // missed lines against the receiver's copy.
        let mut last_sent: Option<u64> = None;
        {
            // Seeding and the supervisor check happen under the ring lock:
            // `shutdown` rewrites the ring under the same lock, so a client
            // can never seed an already-reaped hub and then stream from a
            // dead supervisor.
            let ring = inner.ring.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_supervisor();
            if let Some(last) = ring.back() {
                last_sent = Some(last.seq);
            }
            // Resume iff the client is current (nothing missed) or the ring
            // still holds the line right after the one it saw. An id ahead
            // of the ring (the seq space restarted with the app, or the
            // client died long enough for the ring to wrap past it) is a
            // gap: reseeding re-syncs the pane instead of filtering the
            // new lines against a stale cursor.
            let resumes = match last_event_id {
                Some(id) => {
                    ring.is_empty() // nothing to miss; keep the client's pane
                        || ring.back().is_some_and(|last| id == last.seq) // current
                        || ring.iter().any(|l| l.seq == id + 1) // contiguous resume
                }
                None => false,
            };
            if resumes {
                // Just the missed lines, in order; no `reset` — the
                // client's buffer is the story so far and stays.
                for line in ring.iter().filter(|l| l.seq > last_event_id.unwrap_or(0)) {
                    if service_matches(line, service) {
                        pending.push_back(line.sse_frame());
                    }
                }
            } else {
                pending.push_back(RESET_FRAME.to_string());
                // The seed is the last `tail` lines plus the most recent
                // action output, wherever it sits in the ring: action
                // output has no source to re-tail from, so the window
                // sliding past it (or a reap dropping the container lines
                // around it) must not lose it from the pane — see
                // `shutdown` and `ACTION_SEED_LINES`.
                let window = ring.len().saturating_sub(tail);
                let actions = ring.iter().filter(|l| l.action).count();
                let skip_actions = actions.saturating_sub(ACTION_SEED_LINES);
                let mut seen_actions = 0usize;
                for (i, line) in ring.iter().enumerate() {
                    let keep = if line.action {
                        let keep = seen_actions >= skip_actions;
                        seen_actions += 1;
                        keep
                    } else {
                        i >= window
                    };
                    if keep && service_matches(line, service) {
                        pending.push_back(line.sse_frame());
                    }
                }
            }
        }
        LogStream {
            hub: self.clone(),
            live: Box::pin(live_feed(rx)),
            service: service.map(str::to_string),
            last_sent,
            pending,
            ping: Box::pin(tokio::time::sleep(PING_EVERY)),
            _client: ClientGuard(self.clone()),
        }
    }

    /// Everything in the ring after `after` (exclusive), in order — the
    /// refill source for a lagged stream. `None` (nothing delivered yet)
    /// refills the whole ring.
    fn ring_since(&self, after: Option<u64>) -> Vec<HubLine> {
        let ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        ring.iter()
            .filter(|l| match after {
                Some(a) => l.seq > a,
                None => true,
            })
            .cloned()
            .collect()
    }

    /* ---------- supervisor ---------- */

    /// Start the supervisor if none is running (idempotent: the CAS makes
    /// it a no-op while one is alive). Called on every connect.
    fn ensure_supervisor(&self) {
        let inner = &self.inner;
        if !inner.supervisor_dead.load(Ordering::Acquire) {
            return;
        }
        if inner
            .supervisor_dead
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let generation = inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let hub = self.clone();
        tokio::spawn(async move {
            // Generation guard: only the newest generation may mark the hub
            // dead again, so a late old generation can't clobber a freshly
            // respawned one. Runs on panic (unwind) too, so a panicking
            // supervisor can't wedge the hub "alive" forever.
            struct GenGuard<'a> {
                dead: &'a AtomicBool,
                generation: &'a AtomicU64,
                id: u64,
            }
            impl Drop for GenGuard<'_> {
                fn drop(&mut self) {
                    if self.generation.load(Ordering::Acquire) == self.id {
                        self.dead.store(true, Ordering::Release);
                    }
                }
            }
            let _guard = GenGuard {
                dead: &hub.inner.supervisor_dead,
                generation: &hub.inner.generation,
                id: generation,
            };
            hub.supervise().await;
        });
    }

    /// The supervisor loop: keep the fetchers in sync with what's running,
    /// and shut down (fetchers included) once the hub has been idle past
    /// retention.
    async fn supervise(&self) {
        let mut rescan = tokio::time::interval(RESCAN);
        rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut reap = tokio::time::interval(REAP_TICK);
        reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Each interval's first tick fires immediately: the supervisor
        // re-scans as soon as it starts (so a fresh client doesn't wait a
        // full RESCAN for its first lines), and checks retention right away
        // too — a no-op unless the hub is already past it, which it can't
        // be: a client just attached to spawn this generation.
        loop {
            tokio::select! {
                _ = rescan.tick() => self.rescan().await,
                _ = self.inner.wake.notified() => self.rescan().await,
                _ = reap.tick() => {
                    // `shutdown` re-checks the client count under the ring
                    // lock; a false means a client attached in the meantime
                    // and the supervisor stays.
                    if self.reap_due() && self.shutdown() {
                        return;
                    }
                }
            }
        }
    }

    /// Whether the hub has been clientless long enough to reap.
    fn reap_due(&self) -> bool {
        let inner = &self.inner;
        inner.clients.load(Ordering::Relaxed) == 0
            && inner
                .last_client
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map(|t| t.elapsed() >= RETENTION)
                .unwrap_or(true)
    }

    /// Tear the generation down: cancel every fetcher and drop the
    /// container lines — the next attach re-tails them from the containers.
    /// Action output is kept: it has no source to re-tail from, so clearing
    /// it here would lose it from every future view for good (the seed
    /// carries it back, bounded — see `ACTION_SEED_LINES`). Returns false —
    /// and changes nothing — if a client attached since the reap check (its
    /// counter bump happens before its seed, so a nonzero count here means
    /// the hub is in use).
    ///
    /// Runs under the ring lock, which is what makes reaping and connecting
    /// atomic with respect to each other (see `serve`): the supervisor is
    /// marked dead *before* the ring is rewritten, so a connect that grabs
    /// the lock right after sees the supervisor gone and respawns it.
    fn shutdown(&self) -> bool {
        let inner = &self.inner;
        let mut ring = inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        if inner.clients.load(Ordering::Relaxed) != 0 {
            return false;
        }
        inner.supervisor_dead.store(true, Ordering::Release);
        let mut fetchers = inner.fetchers.lock().unwrap_or_else(|e| e.into_inner());
        for f in fetchers.values() {
            f.cancel.cancel();
        }
        fetchers.clear();
        drop(fetchers);
        // The seq counter is deliberately *not* reset: the kept action lines
        // hold their old seqs, and `accept`/`ring_since` compare seqs — a
        // reset would make the new lines look older than the kept ones.
        ring.retain(|l| l.action);
        // Re-arm the history injection: the ring just dropped the container
        // lines, so the next generation's attaches are the only way back to
        // the context — a re-attach must re-inject it, not follow-only.
        self.inner
            .tailed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        true
    }

    /// Re-list the stack's containers and reconcile the fetchers: start one
    /// for each running container that lacks a live one, cancel the others.
    /// Containers are matched by their `com.docker.compose.project` label
    /// against this hub's normalized project name.
    async fn rescan(&self) {
        let Some(engine) = self.inner.engine.as_ref() else {
            return; // no engine: nothing to reconcile (action output still flows)
        };
        let containers = match engine.list_containers().await {
            Ok(list) => list,
            Err(_) => return, // engine unreachable: keep the old fetchers
        };
        let want: HashMap<String, Option<String>> = containers
            .iter()
            .filter(|c| c.project.as_deref() == Some(self.inner.project.as_str()))
            .filter(|c| c.running)
            .map(|c| (c.id.clone(), c.service.clone()))
            .collect();
        // Cancel fetchers whose container stopped or vanished, and drop the
        // entries of tasks that ended on their own (a clean stream end
        // means the container stopped; a rescan restarts it only if it's
        // somehow still running).
        {
            let mut fetchers = self
                .inner
                .fetchers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            fetchers.retain(|id, f| {
                let keep = want.contains_key(id) && !f.task.is_finished();
                if !keep {
                    f.cancel.cancel();
                }
                keep
            });
        }
        // Start fetchers for running containers that don't have one.
        for (id, service) in want {
            let mut fetchers = self
                .inner
                .fetchers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if fetchers.contains_key(&id) {
                continue;
            }
            let cancel = Cancel::new();
            let hub = self.clone();
            let fid = id.clone();
            // First attach of this container in this generation injects its
            // history; a re-attach (the container restarted) follows only
            // fresh lines — the history is already in the ring and on every
            // open pane.
            let mut tailed = self.inner.tailed.lock().unwrap_or_else(|e| e.into_inner());
            let tail = if tailed.insert(id.clone()) {
                TAIL
            } else {
                TAIL_FOLLOW_ONLY
            };
            drop(tailed);
            // The task owns the original `cancel` (to await cancellation);
            // the map keeps a clone — both drive the same watch channel,
            // so a rescan cancel reaches the running fetcher.
            let fetcher_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                hub.follow(&fid, service.as_deref(), tail, &cancel).await;
            });
            fetchers.insert(
                id,
                Fetcher {
                    cancel: fetcher_cancel,
                    task,
                },
            );
        }
    }

    /// Follow one container's log stream into the hub until it ends or is
    /// cancelled, retrying errored streams with a backoff. `tail` is the
    /// history window the rescan picked for this attach (see its comment).
    async fn follow(&self, id: &str, service: Option<&str>, tail: &str, cancel: &Cancel) {
        loop {
            match self.tail_one(id, service, tail, cancel).await {
                TailOutcome::Retry => {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(RETRY) => {}
                    }
                }
                TailOutcome::Stop => return,
            }
        }
    }

    /// Read one container's log stream into the hub. `tail` is the history
    /// window for this attach (`"0"` = follow-only): a retry re-reads with
    /// the same window, so it never duplicates what the hub already pushed
    /// either.
    async fn tail_one(
        &self,
        id: &str,
        service: Option<&str>,
        tail: &str,
        cancel: &Cancel,
    ) -> TailOutcome {
        let Some(engine) = self.inner.engine.as_ref() else {
            return TailOutcome::Stop;
        };
        let opts = LogsOptionsBuilder::default()
            .follow(true)
            .stdout(true)
            .stderr(true)
            .timestamps(false)
            .tail(tail)
            .build();
        let mut stream = engine.docker().logs(id, Some(opts));
        // Log writes can split a line across chunks (or pack several into
        // one), and a chunk can split a UTF-8 sequence — so bytes are
        // buffered per stream (stdout/stderr separately: a stderr chunk
        // must not join a half-read stdout line) and only decoded once a
        // newline completes the line. A trailing partial line at stream end
        // is dropped, not flushed: a retry with a history window re-tails
        // it, and flushing here would duplicate it when the re-tail
        // delivers the completed line.
        let mut stdout_buf: Vec<u8> = Vec::new();
        let mut stderr_buf: Vec<u8> = Vec::new();
        loop {
            tokio::select! {
                item = stream.next() => {
                    let Some(item) = item else {
                        // Clean end: the container stopped (a follow stream
                        // ends after the history when it exits) or the
                        // daemon closed the connection. Don't re-tail
                        // blindly — the rescan decides.
                        return TailOutcome::Stop;
                    };
                    let (stderr, bytes) = match item {
                        Ok(out) => match out {
                            LogOutput::StdOut { message } => (false, message),
                            LogOutput::StdErr { message } => (true, message),
                            LogOutput::StdIn { message } => (false, message),
                            LogOutput::Console { message } => (false, message),
                        },
                        Err(e) => {
                            // A 404 means the container is gone for good;
                            // anything else (a stream reset) is retryable.
                            let gone = matches!(
                                e,
                                DockerError::DockerResponseServerError { status_code: 404, .. }
                            );
                            return if gone {
                                TailOutcome::Stop
                            } else {
                                TailOutcome::Retry
                            };
                        }
                    };
                    let buf = if stderr { &mut stderr_buf } else { &mut stdout_buf };
                    buf.extend_from_slice(&bytes);
                    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                        let mut line: Vec<u8> = buf.drain(..=nl).collect();
                        // Strip the newline (and a preceding CR, for \r\n
                        // writers).
                        line.truncate(nl);
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        let text = String::from_utf8_lossy(&line);
                        self.push_container(service, stderr, &text);
                    }
                    // Pathological guard (mirrors the action reader's): a
                    // "line" with no newline for longer than any real log
                    // line is emitted truncated and the accumulation
                    // restarts, so a CR-only progress writer or a giant
                    // single-line dump cannot grow the buffer without
                    // bound. The cut can land mid-character; the lossy
                    // decode papers over it (display-only, cosmetic).
                    if buf.len() > MAX_PARTIAL_LINE {
                        let cut: Vec<u8> = buf.drain(..MAX_PARTIAL_LINE).collect();
                        let mut text = String::from_utf8_lossy(&cut).into_owned();
                        text.push_str("… [truncated]");
                        self.push_container(service, stderr, &text);
                    }
                }
                () = cancel.cancelled() => return TailOutcome::Stop,
            }
        }
    }
}

enum TailOutcome {
    /// The stream errored unexpectedly: retry after a backoff.
    Retry,
    /// The stream ended cleanly, the container is gone, or the fetcher was
    /// cancelled: stop (the rescan decides whether a replacement is
    /// needed).
    Stop,
}

/// One client's SSE body: seeded from the ring, then follows the hub's live
/// broadcast, refilling from the ring if it ever falls behind. The
/// [ClientGuard] takes the client back off the hub's count when the stream
/// is dropped (the client went away) — that count is what the retention
/// reaper watches.
pub struct LogStream {
    hub: LogHub,
    /// The hub's live feed, bridged onto a pollable stream (it owns the
    /// broadcast receiver — see [`live_feed`]).
    live: Pin<Box<dyn Stream<Item = Feed> + Send>>,
    /// The `?service=` filter: `None` passes everything; a filter passes
    /// only lines labelled with it — action output (no service) always
    /// passes, being the stack's own output.
    service: Option<String>,
    /// The highest seq delivered to this client; lines at or below it were
    /// already sent (dedupes the ring seed against the live feed). `None`
    /// until the first line goes out.
    last_sent: Option<u64>,
    /// Encoded frames waiting to be written (the ring seed, live lines,
    /// and lag refills all queue here).
    pending: VecDeque<String>,
    /// Idle keepalive: fires a `: ping` comment after PING_EVERY of quiet.
    /// Boxed+pinned because [`tokio::time::Sleep`] is not `Unpin`.
    ping: Pin<Box<tokio::time::Sleep>>,
    _client: ClientGuard,
}

/// One event from the hub's live broadcast. `Lagged` tells the stream this
/// client fell behind the broadcast buffer and must refill from the ring;
/// the feed ending (the stream yielding nothing more) means the hub's
/// sender closed — app shutdown.
enum Feed {
    Line(HubLine),
    Lagged,
}

/// Bridges the hub's broadcast receiver onto a pollable [`Stream`].
///
/// A bare [`broadcast::Receiver`] has no public poll interface — only
/// `recv().await`, which registers the waker that wakes it on the next
/// line (`try_recv` never registers one, so a manual `poll_next` over it
/// would never be woken). `unfold` owns the receiver and awaits `recv()`
/// internally, so polling the returned stream does the registration; each
/// poll yields at most one event, which [`LogStream::poll_next`] fans out.
fn live_feed(rx: broadcast::Receiver<HubLine>) -> impl Stream<Item = Feed> + Send {
    unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(line) => Some((Feed::Line(line), rx)),
            Err(broadcast::error::RecvError::Lagged(_)) => Some((Feed::Lagged, rx)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    })
}

impl Stream for LogStream {
    type Item = Result<String, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        // Drain anything already queued (the seed, or frames a live line
        // just produced) before touching the feed.
        if let Some(frame) = this.pending.pop_front() {
            return Poll::Ready(Some(Ok(frame)));
        }
        loop {
            // Poll the feed into an owned value first: the borrow of
            // `this.live` must end before the match body mutates the rest
            // of the stream (`accept`, the ping timer, …).
            let event = this.live.as_mut().poll_next(cx);
            match event {
                Poll::Ready(Some(Feed::Line(line))) => {
                    this.ping = Box::pin(tokio::time::sleep(PING_EVERY));
                    this.accept(line);
                }
                Poll::Ready(Some(Feed::Lagged)) => {
                    // Fell behind the broadcast buffer: refill from the
                    // ring (which keeps far more) instead of showing a gap.
                    this.ping = Box::pin(tokio::time::sleep(PING_EVERY));
                    let missed = this.hub.ring_since(this.last_sent);
                    for line in missed {
                        this.accept(line);
                    }
                }
                // The sender lives as long as the hub (which lives as long
                // as the app): a closed feed means shutdown — end.
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => break,
            }
            if let Some(frame) = this.pending.pop_front() {
                return Poll::Ready(Some(Ok(frame)));
            }
        }
        // Quiet: arm the keepalive. A fired timer sends a `: ping` comment
        // (and resets); otherwise pend until the feed or the timer wakes us.
        if this.ping.as_mut().poll(cx).is_ready() {
            this.ping = Box::pin(tokio::time::sleep(PING_EVERY));
            return Poll::Ready(Some(Ok(": ping\n\n".to_string())));
        }
        Poll::Pending
    }
}

impl LogStream {
    /// Deliver one live line: skip anything already sent (the seed and the
    /// feed overlap by design), advance the cursor, and queue the frame
    /// when it passes the service filter.
    fn accept(&mut self, line: HubLine) {
        if self.last_sent.is_some_and(|sent| line.seq <= sent) {
            return;
        }
        self.last_sent = Some(line.seq);
        if service_matches(&line, self.service.as_deref()) {
            self.pending.push_back(line.sse_frame());
        }
    }
}

/// Decrements the hub's client count when dropped: the stream (and its
/// guard) lives as long as the client's connection, so the count hits zero
/// exactly when the last client goes away.
struct ClientGuard(LogHub);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.inner.clients.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The per-connection service filter. Action output has no service and
/// always passes (filtering it out would hide action results); container
/// lines without a service label can't be placed on one and are filtered
/// out like a mismatch.
fn service_matches(line: &HubLine, service: Option<&str>) -> bool {
    match service {
        None => true,
        Some(_) if line.action => true,
        Some(svc) => line.service.as_deref() == Some(svc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect the seed frames a stream yields: everything the ring hands
    /// over before going quiet. The live feed pends once the seed is
    /// drained (the keepalive is `PING_EVERY` away), so the timeout ends
    /// the drain deterministically.
    async fn seed_frames(hub: &LogHub, tail: usize, last_event_id: Option<u64>) -> Vec<String> {
        let mut stream = hub.serve(tail, None, last_event_id);
        let mut frames = Vec::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_millis(150), stream.next()).await
        {
            frames.push(frame);
        }
        frames
    }

    /// The `data:` payload of one SSE frame (named events carry the frame
    /// kind on a preceding `event:` line).
    fn payload(frame: &str) -> &str {
        frame
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .unwrap_or("")
    }

    /// Action output older than the tail window still seeds: it has no
    /// source to re-tail from, so the window sliding past it must not drop
    /// it from the pane. Container lines outside the window do drop — the
    /// containers still hold their history.
    #[tokio::test]
    async fn seed_keeps_action_output_beyond_the_tail_window() {
        let hub = LogHub::new("seedtest", None);
        hub.push_action("old compose output");
        for i in 0..100 {
            hub.push_container(Some("web"), false, &format!("container line {i}"));
        }
        let frames = seed_frames(&hub, 10, None).await;
        let payloads: Vec<&str> = frames.iter().map(|f| payload(f)).collect();
        assert!(
            payloads.contains(&"old compose output"),
            "the action line must seed even past the window: {frames:?}"
        );
        // The window holds the last 10 container lines (90..=99); older
        // ones are dropped.
        assert!(payloads.contains(&"container line 90"));
        assert!(payloads.contains(&"container line 99"));
        assert!(!payloads.contains(&"container line 0"));
        assert!(!payloads.contains(&"container line 89"));
        // The action line keeps its event name (the pane styles it apart).
        let action_frame = frames
            .iter()
            .find(|f| f.contains("old compose output"))
            .unwrap();
        assert!(
            action_frame.starts_with("event: action\n"),
            "action output must keep its wire event: {action_frame:?}"
        );
    }

    /// A reap drops the container lines but keeps the action output, so the
    /// next generation's first client still sees it — and the seq counter
    /// stays monotonic across the teardown.
    #[tokio::test]
    async fn shutdown_keeps_action_output_for_the_next_generation() {
        let hub = LogHub::new("reaptest", None);
        hub.push_action("compose output survives a reap");
        hub.push_container(Some("web"), false, "container line does not");
        assert!(hub.shutdown(), "no clients attached: the reap may proceed");
        let frames = seed_frames(&hub, 300, None).await;
        let payloads: Vec<&str> = frames.iter().map(|f| payload(f)).collect();
        assert!(
            payloads.contains(&"compose output survives a reap"),
            "action output must survive the reap: {frames:?}"
        );
        assert!(
            !payloads.contains(&"container line does not"),
            "container lines are re-tailable and drop on reap: {frames:?}"
        );
        // New lines keep flowing after the teardown, ordered after the kept
        // ones (the seq counter was not reset).
        hub.push_action("new action after the reap");
        let frames = seed_frames(&hub, 300, None).await;
        let payloads: Vec<&str> = frames.iter().map(|f| payload(f)).collect();
        let kept = payloads
            .iter()
            .position(|p| *p == "compose output survives a reap")
            .unwrap();
        let fresh = payloads
            .iter()
            .position(|p| *p == "new action after the reap")
            .unwrap();
        assert!(
            kept < fresh,
            "the kept line must stay ordered ahead: {payloads:?}"
        );
    }

    /// A fresh hub is dormant — the state that makes it safe for the
    /// registry to evict it — and an attached client takes it out of that
    /// state. Pushing lines is not activity: only clients and fetchers
    /// keep a hub alive.
    #[tokio::test]
    async fn dormancy_tracks_clients_not_pushes() {
        let hub = LogHub::new("dormanttest", None);
        assert!(hub.is_dormant());
        hub.push_container(Some("web"), false, "hello");
        hub.push_action("compose output");
        assert!(
            hub.is_dormant(),
            "a push alone must not keep a hub out of dormancy"
        );
        let stream = hub.serve(10, None, None);
        assert!(
            !hub.is_dormant(),
            "an attached client makes the hub live (and spawns its supervisor)"
        );
        drop(stream);
    }

    /// An exact reconnect resumes: no reset frame, only the lines the
    /// client missed — its buffer is the story so far and stays. The
    /// missed frames carry their seq as the SSE id, so the next reconnect
    /// can resume from them in turn.
    #[tokio::test]
    async fn serve_resumes_an_exact_reconnect_without_reset() {
        let hub = LogHub::new("resumetest", None);
        hub.push_container(Some("web"), false, "seen before");
        hub.push_container(Some("web"), false, "missed one");
        // The cursor is the first line's seq: everything after it was
        // missed.
        let frames = seed_frames(&hub, 300, Some(0)).await;
        assert!(
            !frames.iter().any(|f| f.starts_with("event: reset")),
            "an exact resume must not reset the pane: {frames:?}"
        );
        let payloads: Vec<&str> = frames.iter().map(|f| payload(f)).collect();
        assert!(payloads.contains(&"missed one"), "{frames:?}");
        assert!(!payloads.contains(&"seen before"), "{frames:?}");
        let missed = frames
            .iter()
            .find(|f| f.contains("data: missed one"))
            .unwrap();
        assert!(
            missed.contains("id: 1\n"),
            "frames carry their seq as the id: {missed:?}"
        );
    }

    /// A reconnect the ring can't resume — the line after the client's
    /// cursor fell out (a wrap, a reap) — reseeds: the leading `reset`
    /// frame tells the client to drop its buffer, and the seed is the full
    /// window again.
    #[tokio::test]
    async fn serve_reseeds_when_the_cursor_has_a_gap() {
        let hub = LogHub::new("gaptest", None);
        hub.push_container(Some("web"), false, "one");
        hub.push_container(Some("web"), false, "two");
        hub.push_container(Some("web"), false, "three");
        // Drop the ring's first two lines, as a wrap would: a client whose
        // cursor was the first line now has a gap (its `id + 1` is gone),
        // and a resume would silently lose the dropped lines.
        hub.inner.ring.lock().unwrap().drain(0..2);
        let frames = seed_frames(&hub, 300, Some(0)).await;
        assert!(
            frames[0].starts_with("event: reset\n"),
            "a gap must lead with the reset frame: {frames:?}"
        );
        let payloads: Vec<&str> = frames.iter().skip(1).map(|f| payload(f)).collect();
        assert!(
            payloads.contains(&"three") && !payloads.contains(&"two"),
            "the reseed carries what the ring holds: {frames:?}"
        );
        assert!(!payloads.contains(&"one"), "{frames:?}");
    }

    /// Lines are sanitized on the one write path: ANSI escapes are stripped
    /// (the pane is plain text), bare CRs become spaces (a CR would end the
    /// SSE `data:` line early and silently truncate the frame), and a line
    /// that is nothing but escapes is dropped. Action output goes through
    /// the same path.
    #[tokio::test]
    async fn push_sanitizes_ansi_and_cr() {
        let hub = LogHub::new("sanitizetest", None);
        hub.push_container(Some("web"), false, "\u{1b}[31mred\u{1b}[0m");
        hub.push_container(Some("web"), false, "before\rafter");
        hub.push_container(Some("web"), false, "\u{1b}[0m");
        hub.push_action("step \u{1b}[1;32mDONE\u{1b}[0m 50%\r100%");
        let frames = seed_frames(&hub, 300, None).await;
        // A fresh connect reseeds: the leading reset frame carries no line.
        let payloads: Vec<&str> = frames.iter().skip(1).map(|f| payload(f)).collect();
        assert_eq!(
            payloads,
            vec!["red", "before after", "step DONE 50% 100%"],
            "sanitized lines seed in push order: {frames:?}"
        );
        for f in &frames {
            assert!(!f.contains('\r'), "a bare CR would cut the frame: {f:?}");
            assert!(!f.contains('\u{1b}'), "ESC must not reach the wire: {f:?}");
        }
    }
}
