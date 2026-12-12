# dockrs

A small Rust web app for managing a set of docker compose stacks from a
browser: **start, stop, restart, update, build, down, live logs, an
interactive terminal, live CPU/memory charts, and a built-in file
editor** for the stack directories — plus a Docker-wide **cleanup page**
that shows disk usage and prunes it in one click.
No auth, no build step — the UI is plain HTML/CSS/JS embedded in the binary.

The server drives `docker compose` (falls back to a standalone
`docker-compose` binary) for stack mapping and actions, and reads live
state and usage straight from the Docker Engine API — full compose
semantics without a compose process per poll.
If no compose is found at startup the UI still loads (with actions disabled)
and dockrs keeps re-checking in the background, so installing Docker later
doesn't require a restart.

## Requirements

- Rust (stable) to build
- Docker with the compose v2+ plugin (`docker compose`) or a
  `docker-compose` binary on the host
- Access to the Docker daemon (run as a user in the `docker` group, etc.)

## Run

```sh
cargo run
# open http://localhost:8080
```

`cargo run` builds in debug mode, where the UI is served straight from
`static/` on disk — edit those files and reload, no recompile needed. Release
builds (`cargo build --release`) embed them into the binary instead.

## Tests

Two layers:

- **Rust** — `cargo test`: API routing (driven in-process), the terminal
  bridge (over a real WebSocket listener), stacks/compose parsing, ANSI
  handling. `make check` runs it together with fmt and clippy.
- **UI end-to-end** — `make e2e`: starts a real server against the repo's
  `stacks/` and drives the UI in a real Chromium (plain
  [playwright-core](https://playwright.dev/docs/browsers) scripts, no test
  runner). It guards the things a unit test cannot see: the unsaved-editor
  routing guard (every exit path, browser back included), the terminal's
  byte-exact stdin and the connect race, the logs pane (filter note, reading
  position across a collapse), the responsive layout matrix, and the app
  chrome. Needs node 18+ and a Chromium: run `npm install` once in `e2e/`,
  then either `npx playwright install chromium` from there or point
  `E2E_CHROME` at a system Chrome. Specs that need a running example stack
  (`docker compose up -d` inside `stacks/example`) skip themselves when
  there is none, so the suite is useful without Docker too. `make e2e
  SPEC=routing` runs one spec (`routing`, `chrome`, `logs-panes`, `layout`,
  `terminal`).

## Configuration (env vars)

| Variable          | Default | Meaning                                          |
|-------------------|---------|--------------------------------------------------|
| `DOCKRS_HOST`     | `127.0.0.1` | Bind address. Local-only by default; set `0.0.0.0` to expose (no auth!). |
| `DOCKRS_PORT`     | `8080`  | Port                                             |
| `DOCKRS_STACKS_DIR` | `stacks` | Directory scanned for stacks                   |
| `DOCKER_HOST`     | unset (local socket) | Engine API endpoint, honored like the Docker CLI (`unix://`, `tcp://`); `ssh://` targets are not supported. |
| `RUST_LOG`        | `info`  | e.g. `RUST_LOG=dockrs=debug,info`                |

## Adding stacks

New stacks can be created from the UI: the **+** button in the header (or
the `n` shortcut) asks for a name and creates `stacks/<name>/` with a seeded
`compose.yaml`, then opens the stack's detail page — edit the file in the
built-in editor and press Start.

Otherwise the scanner looks in `DOCKRS_STACKS_DIR` for:

- `stacks/<name>/` directories containing `compose.yml`, `compose.yaml`,
  `docker-compose.yml`, or `docker-compose.yaml` — stack name = directory name
- top-level `stacks/<name>.yml` / `.yaml` files — stack name = file stem

Stack names are normalized to valid compose project names the same way
compose normalizes directory-derived ones (lowercased, punctuation dropped:
`My Stack` → `mystack`), and stacks that normalize identically are deduped
(directories win). `.env` files in a stack directory are picked up by
compose as usual. Stacks are re-scanned continuously — the scan itself is
cached for a few hundred milliseconds, since every endpoint needs it — so
dropping in a new directory works with no restart. A stack is always run
with an explicit `--project-name`, so multiple compose files never collide.

Stack status is sampled by a **background collector** too: one Docker
Engine API container list every 2s covers every stack, so `GET /api/stacks`
answers from memory (~0.5 ms) instead of spawning a compose process per
stack per poll. Compose is only consulted for the stack→service mapping
(`docker compose config --services`), cached per compose file (keyed by
each file's path + mtime): while the compose files are unchanged, status
polls skip the config call entirely. The config output is filtered to real
service names only — compose's stderr diagnostics (warnings, `time=…` log
lines) can't leak into the service list. Editing a compose file invalidates
the caches automatically — service names can't change via
`.env` (compose doesn't interpolate variable names), and profiles live in
the compose file itself, so the mtime covers every way the list can change.
The cache is self-healing — a stack that was never sampled, had its
compose files edited, or whose entry aged out is sampled inline, and every
action resamples its stack before the job finishes, so the client's
post-job refresh sees the new state immediately.

Container usage is sampled by a **background collector**, not on request
paths: one-shot Engine API stats for every running container, kept as a
2-minute sliding window of samples per stack, so the status and stats
endpoints answer from memory (about a millisecond) no matter how busy the
daemon is. CPU% is computed from the daemon's own CPU counters across
consecutive samples. A client that opens (or reconnects to) the Usage tab
immediately sees the recent past instead of a chart that fills up over two
minutes.

The collector backs off when nobody is watching: with no API request for
a few seconds, status sampling slows to every 10s and usage sampling stops
entirely; the first request resumes full-rate sampling within a tick.

## UI

- **Overview** — a card grid, one card per stack, with a per-stack state
  pill, per-service status, and a live **CPU / memory usage row** (the
  background collector's latest sample, so cards never wait on the
  daemon). Service rows are interactive too: hovering reveals the
  per-service **start / stop / restart / terminal** icons, and clicking
  the row itself opens a menu of the same controls plus a **Logs of …**
  entry that deep-links to the detail page with the log filter preset
  to that service. **Down** asks for confirmation before removing
  containers; the **+** button (or `n`) creates a new stack from the UI
- **Stack states** — the pill and the sidebar's status dot read
  `running` (green), `partial` (amber, "n/m up" — some containers
  healthy), `starting` (amber and pulsing — up, but health checks
  haven't settled yet), `stopped` (red), or `unknown` (gray); service
  rows carry the per-container state underneath (`running`, `starting`,
  `unhealthy`, `exited`, …). Actions gate on what's actually up: Start
  stays disabled while every container is up — starting included — and
  Stop / Terminal work whenever anything is up
- **Detail page** — click a card (or its **Logs** / **Files** button) to
  open it: a sidebar lists all stacks (status dot + name), while the right
  side holds the action buttons (ending in a **Terminal** button), a
  service strip whose chips carry per-service **start / stop / restart**
  controls and a **terminal** button, **live logs / usage charts**, and
  the **file browser/editor** as inline panes. The logs/files split is
  draggable (double-click the handle to reset it). `Esc` (or the "all
  stacks" link) goes back to the overview
- **Interactive terminal** — two ways in: the **Terminal** button in the
  detail page's action bar (asks which service to attach to when the
  stack has several containers up — one card per service, labelled
  with the image it resolves to — and goes straight in when there is
  only one), or the small terminal button on an up service's chip.
  Either way the dialog first probes the container and suggests the
  shells that actually exist in it (a manual path is always accepted),
  then runs [xterm.js](https://xtermjs.org/) themed to match the page;
  when the shell exits the dialog closes and a toast reports the exit
  code
- **Usage charts** — the logs pane carries a **Usage** tab: per-container
  **CPU and memory charts** over a sliding 2-minute window. The server
  samples the Docker Engine API in the background (every 2s) and keeps the
  window, so the tab just reads the cached history — it opens full even
  mid-session, and every client shares one sampling rate instead of each
  poll spawning compose. With the daemon unreachable the app degrades
  gracefully — an explicit banner says status is unavailable and the grid
  explains why, instead of pretending there are no stacks
- **Cleanup page** — the header's **Cleanup** button (or `d`) opens a
  Docker-wide disk-usage view: one card per category — images,
  containers, volumes, build cache, networks — with the size in use,
  what a prune would reclaim, and the active/total counts, over
  per-object tables whose badges mark exactly what each prune would
  remove (a row's project chip links back to that stack). Each card
  carries its category's prune buttons with the CLI's own semantics —
  stopped containers (`docker container prune`), dangling images
  (`docker image prune`), every unused image (`docker image prune -a`),
  unreferenced volumes with their data (`docker volume prune -a`),
  unused networks (`docker network prune`), and unused build cache
  (`docker builder prune -a`) — each behind a confirmation. The figures
  are one `/system/df` pass (the daemon's own arithmetic), fetched on
  entry and by hand (`r`) and never polled, since the endpoint is
  expensive; daemons too old for usage summaries (Engine API < 1.52)
  fall back to the list endpoints and say so on the page — one caveat:
  Engine 29.0–29.3.x over-reports the images "reclaimable" figure
  (moby#51775, fixed in 29.4.1), though the prune itself is safe
- **Light / dark themes** — follows `prefers-color-scheme` on first visit;
  the header toggle switches and remembers your choice
- **Stack filter** — type in the header box (or press `/`) to filter the
  cards and the detail sidebar by name; `r` refreshes, `n` opens the
  new-stack dialog, `d` opens the cleanup page, `Esc` closes dialogs /
  clears the filter / leaves the detail page
- The log viewer supports **line filtering**, a wrap toggle, a
  jump-to-latest button with a count of new lines while you're scrolled up,
  and copy-to-clipboard
- Running actions show **live progress inline**: the compose output of
  every job streams into the stack's log pane, interleaved with the
  container logs in arrival order as accent-tinted blocks — a big pull
  or build is visible where it happens instead of a silent spinner, and
  a failure's compose error renders inline too
- Stacks with `build:` sections are **buildable**: their service rows
  carry a small hammer marker, and the detail page offers a **Build**
  action (`docker compose build`) — the build log streams into the log
  pane like any other action output
- The editor has **line numbers**, current-line highlighting, Tab-indent,
  and Ctrl/Cmd+S save
- Loading, empty, and error states are all covered (skeleton cards, an
  explicit "server unreachable" banner vs. a missing compose binary vs. an
  unreachable Docker daemon — each says which it is, and the banner's Retry
  re-checks both halves, and per-type icons in the file list)

## Actions

| Button  | Command                                             |
|---------|-----------------------------------------------------|
| Start   | `docker compose up -d --remove-orphans`             |
| Stop    | `docker compose stop`                               |
| Restart | `docker compose restart` (falls back to `up -d`)    |
| Update  | `docker compose pull`, then `up -d --build --remove-orphans`; pull-only when nothing is running (never starts a stopped stack). The stack dockrs itself runs in updates through a [chaperone](#self-update) instead |
| Build   | `docker compose build` (detail page, buildable stacks only) |
| Down    | `docker compose down --remove-orphans` (volumes kept; UI confirms first) |

Actions run as background jobs: `POST` returns `202 Accepted` with a job
object, and the UI polls `GET /api/jobs/{id}` until it finishes (compose
commands can take minutes). Job status is one of `queued`, `running`, `ok`,
`failed`, or `detached` (the [self-update](#self-update) handoff — the work
deliberately left the process), and the finished job carries the command
output — but the output doesn't ride in the toast: it streams into the
stack's log pane while the action runs (see below), so a big pull or build
is visible, and copyable with the pane's Copy button, exactly where it
happened. The toast only reports the outcome.

Every service also has its own **start / stop / restart** controls on the
detail page (small icons on its chip):

| Service action | Command                                        |
|----------------|------------------------------------------------|
| Start          | `docker compose up -d --no-deps <svc>`         |
| Stop           | `docker compose stop <svc>`                    |
| Restart        | `docker compose restart <svc>` (falls back to `up -d --no-deps <svc>` when the service has no containers) |

`--no-deps` keeps the scope tight: dependencies and the rest of the stack
are never touched — a stopped dependency stays stopped. Like the
stack-level actions, these run as jobs and their output — success or
failure — streams into the same log pane.

Every service with a container up also has an interactive terminal,
reachable through the stack's action bar (**Terminal** — when the stack
has a choice it asks which service to attach to, one card per up
service labelled with the image it resolves to, and goes straight in
when there is exactly one up container) or through the small prompt
icon on an up service's chip. Up counts the still-starting and
unhealthy containers too — the server execs into anything Docker
reports as running. It never touches compose: it execs into the
service's container over the Docker Engine API and bridges the shell's
TTY to the browser over a WebSocket. Opening the dialog asks
which shell to run — the server probes the container (`command -v` over a
candidate list) and offers the shells that **actually exist in it** as
suggestions, while the field always accepts a manual path. When the shell
exits the dialog closes straight away and a toast reports the exit code —
a terminal that lingers after its shell is gone only invites typing into
a dead connection.

Logs stream **live** to the browser (SSE) from a shared per-stack log
hub: one fetcher per running container tails it natively through the
Docker Engine API (no `docker compose logs` fork), and the hub merges
container stdout, container stderr (`stderr` events), and stack-action
output (`action` events — the compose progress of running jobs) into a
single ordered stream, so compose output reads inline exactly where it
happened. The stream never ends on its own — it carries action output
even with no containers up, with a `: ping` comment keeping idle
stretches honest — and clients are seeded from a bounded replay ring,
so a reconnect (or a late joiner) resumes instead of re-tailing from
scratch. Action output is seeded even when it has aged out of the tail
window (and survives the idle teardown that drops container logs): it
has no source to re-tail from, so the hub keeps the most recent of it
rather than let a long-running stream scroll an action's output out of
reach. Each container's history is injected once per hub generation —
a fetcher re-attaching after a restart follows only fresh lines — so a
restart can't flood every pane with a wall of stale duplicates.
Reconnects resume instead of resetting: every frame carries its sequence
number as the SSE id, the browser sends it back as `Last-Event-ID`, and
the hub sends only the missed lines — the pane keeps its buffer and the
blip is invisible. A client whose gap fell out of the ring (wrap, reap,
or a server restart) is told so with a `reset` frame and re-seeded.
`?service=` narrows the stream to one service; action output
always passes, being the stack's own output.

## Self-update

dockrs can update **itself** from its own UI — but only when it runs as a
stack it maintains (its own directory under the stacks dir, managed by
itself), because updating a stack normally recreates the container that is
running the update: the compose subprocess lives *inside* that container
and dies before the replacement is created. Everything else about the
Update action stays exactly the same.

When the Update action targets the stack dockrs is running in, it splits
in two:

1. **Pull, in-process** — `docker compose pull` runs like any action's,
   with its output streaming into the log pane.
2. **Chaperone** — a short-lived container (`dockrs-selfupdate-<id>`) is
   started from dockrs's own image (by image id, so it is guaranteed to be
   present) with dockrs's own env, socket mount, and stacks-directory
   mount. It runs the same `docker compose up -d --build
   --remove-orphans` from *outside* the container being recreated, so the
   recreate survives dockrs's death. The job goes `detached`; the UI then
   polls `/api/health` — which the old instance answers with **503** while
   the update is in flight — until the new instance responds.

The chaperone then health-gates the new container (the daemon's
`HEALTHCHECK` verdict when the service has an active health check, or
"stays running" when it defines none or has disabled it) and **rolls back
automatically** if it never comes up healthy: it re-tags the old image back
onto its original reference, recreates with `--force-recreate`, and gates
again. The chaperone's exit code records the outcome — `0` success or
no-op, `1` rolled back, `2` aborted untouched, `3` manual intervention
needed — and its logs (`docker logs dockrs-selfupdate-*`) keep the whole
story; it is never auto-removed.

The chaperone's name is scoped to this dockrs instance's container id, so a
second **Update** while one is still in flight is refused ("a self-update is
already in progress") instead of racing it — let the first finish, or
`docker rm -f dockrs-selfupdate-<id>` to clear it.

While a self-update is in flight, **any** action on any stack is refused
too ("dockrs is restarting to apply an update — this action was not
started"): the update is about to replace the very process that would run
the action's compose command, so starting it would only get it killed
mid-flight — possibly half-applying the action's stack. Retry once dockrs
is back.

The UI's part ends when dockrs answers again ("dockrs is back") — that
moment is deliberately before the chaperone's final verdict, which can
still land (a rollback recreates dockrs once more). The **definitive
record of an update's outcome is the chaperone's logs**; when dockrs never
went away (no-op, or a failure before the recreate), the verdict is pushed
into the stack's log pane instead.

Self-detection is best-effort: the container id from `/proc/self/cgroup`
first, the hostname only inside a container (gated on `/.dockerenv`, so a
bare-metal host whose name coincidentally matches a container never
matches), id matches ranking over name matches. When nothing matches —
bare metal, a runtime without a recognizable identity — the feature stays
inert and updates behave like any other stack's.

Because dockrs can take itself offline, actions that would do so ask
before running (only when dockrs is known to run in that stack): stack
**Stop**/**Restart**, **Down**, and per-service **Stop**/**Restart** on
dockrs's own service. **Update** deliberately doesn't warn — restarting
dockrs is its whole point, and the handoff above survives it.

## File editor

The **files** pane on a stack's detail page is a browser for everything in
the stack's directory:

- it defaults to a **read-only, syntax-highlighted render of the stack's
  compose file** — hit **Edit** to start editing (Tab indents,
  Ctrl/Cmd+S saves, unsaved changes are guarded)
- compose/YAML files and `.env*` files are syntax highlighted (keys, strings,
  numbers, comments, `${VAR}` interpolation, block scalars, anchors) by a
  tiny built-in highlighter — no external libraries
- files that don't look like text (NUL bytes / invalid UTF-8) are flagged
  `binary`, can't be previewed, and **cannot be overwritten** by the editor
- saves are atomic (temp file + rename) and preserve file permissions
- saves use **optimistic locking**: the editor sends the file's mtime with
  the save, and the server rejects (409) a save whose mtime no longer
  matches — so an edit made elsewhere on disk is never silently clobbered
- entries can be **created, renamed, and deleted** from the files pane:
  new names create missing parent directories (a trailing `/` creates a
  directory), renaming a directory moves it with its contents, and
  directories are only deleted when empty — recursive deletion is never
  offered
- the sidebar lists the stack's directory as a **tree**, collapsed by
  default: directories — empty ones included — fold open and shut, so
  deep stacks stay scannable; the directories on the open file's path
  stay tinted
- paths are sandboxed to the stack directory: `..`, absolute paths, and
  symlinks escaping the directory are rejected
- files are capped at 1 MiB for editing (request bodies at 4 MiB); recursive
  listing is capped at depth 6 / 500 entries

## Vendored third-party assets

The terminal runs on **[xterm.js](https://xtermjs.org/) 6.0.0** and its
**fit addon 0.11.0**, vendored **unmodified** from the official npm
tarballs into [`static/vendor/`](static/vendor/) — no npm dependency, no
build step, nothing fetched at build or run time (the release build embeds
them into the binary like every other asset).
[`static/vendor/VENDOR.md`](static/vendor/VENDOR.md) records the exact
provenance: upstream repository and commit, package versions, tarball
URLs, and their sha1/sha256 sums; the upstream MIT licenses ship next to
the assets. The client lazy-loads them the first time the terminal dialog
opens, so the rest of the page never pays for them.

## API

```
GET  /api/health                                     (compose availability +
                                                      self-placement: which
                                                      stack/service dockrs
                                                      itself runs in, for the
                                                      UI's offline-action
                                                      warnings; 503 while a
                                                      self-update is in
                                                      flight)
GET  /api/stacks
POST /api/stacks                              (create; body {name}; 201, or 400
                                              on an invalid name, 409 on a
                                              collision — seeds compose.yaml)
POST /api/stacks/{name}/{start|stop|restart|update|build|down}   (202 + job)
POST /api/stacks/{name}/services/{service}/{start|stop|restart}
                                               (202 + job; one service —
                                               400 on an unknown action or
                                               an invalid service name,
                                               404 on an unknown service)
GET  /api/stacks/{name}/services/{service}/shells   (which shells exist in
                                                     the running container;
                                                     200 with an empty list
                                                     + note when nothing was
                                                     found, 404 when the
                                                     service has no container)
GET  /api/stacks/{name}/services/{service}/attach?shell=<path>
                                               (WebSocket upgrade — bridges
                                               the shell's TTY; binary
                                               frames are terminal bytes in
                                               both directions, text frames
                                               are JSON control: resize from
                                               the client, exit/error from
                                               the server; the Origin
                                               header, when present, must
                                               match the Host)
GET  /api/jobs/{id}                                        (job status; the
                                                     finished job carries
                                                     its output)
GET  /api/stacks/{name}/logs?tail=300&service=foo    (SSE, live)
GET  /api/stacks/{name}/stats                       (cached usage: latest rows
                                                     + 2-min sample history;
                                                     ?since=<ms> for just the
                                                     samples after that point)
GET  /api/disk                                       (the cleanup page's
                                                      snapshot: per-category
                                                      usage summaries +
                                                      per-object rows; one
                                                      /system/df pass — an
                                                      expensive call, so the
                                                      UI fetches it on entry
                                                      and by hand, never polls)
POST /api/disk/prune                                 (body {target}: containers,
                                                      images, all-images,
                                                      volumes, networks,
                                                      build-cache; runs the
                                                      prune synchronously and
                                                      reports what it removed
                                                      and reclaimed)
GET  /api/stacks/{name}/files                        (list — files & directories,
                                                       flags binary)
POST /api/stacks/{name}/files                        (create; body {name}; 201 —
                                                      a trailing `/` creates a
                                                      directory, 409 on a
                                                      collision)
PATCH /api/stacks/{name}/files                       (rename/move; body {from, to};
                                                      target parents are created,
                                                      409 on an existing target)
DELETE /api/stacks/{name}/files?path=<rel>           (delete a file or an empty
                                                      directory; 409 otherwise)
GET  /api/stacks/{name}/file?path=<rel>              (read; includes mtime_ms)
PUT  /api/stacks/{name}/file                    (save; body {path, content, mtime_ms?};
                                                 409 code=mtime_conflict if stale)
```

## Security

There is **no authentication by design**. The app talks to the Docker daemon
directly, so anyone who can reach it can control your containers (and, via
the daemon, effectively your host). It therefore binds to `127.0.0.1` by
default; set `DOCKRS_HOST=0.0.0.0` only on a trusted network or behind your
own auth proxy. Mutating API calls additionally require a custom `x-dockrs`
header, which blocks classic CSRF from other websites (the bundled UI sets
it; `curl -X POST` needs `-H 'x-dockrs: 1'`). The terminal's WebSocket
upgrades check the `Origin` header against the `Host` when one is present
(browsers always send it), so a page on another origin can't drive a shell.

## Roadmap

- [x] First-class `build:` support — an explicit **Build** action for
      buildable stacks (`docker compose build`), a hammer marker on
      buildable services, and build output streaming inline in the log
      pane
- [x] Deployment as a `FROM scratch` Docker image bundling the static
      `docker compose` binary (shipped — see `Dockerfile` and `DOCKERHUB.md`)
- [x] Per-service actions (start/stop/restart a single service)
- [x] Interactive terminal — exec into a running service's container from
      the browser (shell suggestions from the container, vendored xterm.js,
      WebSocket exec bridge)
- [ ] Scale controls (`docker compose up -d --scale svc=N`)
- [x] File manager operations: create, rename, delete files in a stack dir
- [x] Self-update: the stack dockrs runs in updates through a chaperone
      container with automatic rollback, plus confirmations for actions
      that would take dockrs offline
