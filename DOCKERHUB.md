# dockrs

A fast, self-contained web UI for [Docker Compose](https://docs.docker.com/compose/) stacks — one card per stack, live container status, resource usage charts, log streaming, an interactive terminal for any running container, an in-browser file editor for compose files, and a disk-usage cleanup page that prunes images, containers, volumes, networks, and build cache in one click.

This repository's container image runs **dockrs + docker compose and nothing else**: a [`FROM scratch`](https://scratch.build) image with two statically linked binaries. No libc, no shell, no package manager — the smallest possible thing that can run it.

## Highlights

- **Scratch image, ~50 MB** — no base OS layer at all.
- **Everything statically linked** — dockrs is built against musl; the compose binary is upstream's static Go build (sha256-verified at image build time). Nothing is dlopen'd, so there are no runtime library surprises.
- **No shell inside** — the Docker `HEALTHCHECK` uses dockrs's own built-in probe (`dockrs health`, a one-shot HTTP GET to `/api/health`), so no curl/shell needs to be added just for health checks.
- **Fast by design** — background collectors read live state and usage straight from the Docker Engine API, so the UI polls in-memory state instead of spawning compose processes per request. With no browser open, the collectors back off to near-zero activity.
- **Single binary server** — the UI (HTML/CSS/JS) is embedded in the binary at compile time; there are no asset files to mount.

## Quick start

```sh
docker run -d --name dockrs \
  -p 8080:8080 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v ./stacks:/stacks \
  cthelight/dockrs:latest
```

Then open <http://localhost:8080>.

Put one directory per stack under your `stacks` folder, each containing a `compose.yaml` (or `docker-compose.yml`); top-level `*.yml` files work too. Stacks appear on the overview within seconds — no restart needed. New stacks can also be created right in the UI: the **+** button asks for a name and seeds the stack directory with a `compose.yaml` to edit.

### docker compose

```yaml
services:
  dockrs:
    image: cthelight/dockrs:latest
    ports:
      - "8080:8080"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - ./stacks:/stacks
    restart: unless-stopped
```

## Volumes

| Path | Purpose |
| --- | --- |
| `/stacks` | Your compose projects (one dir per stack). Mount it; changes are picked up live. |

The Docker socket is **not** baked in — mount `/var/run/docker.sock` yourself (see Quick start). dockrs talks to the daemon through it twice over: natively (Engine API) for live status and usage, and through `docker compose` for stack mapping and actions.

## Environment variables

| Variable | Default | Description |
| --- | --- | --- |
| `DOCKRS_HOST` | `127.0.0.1` (image sets `0.0.0.0`) | Bind address. |
| `DOCKRS_PORT` | `8080` | Listen port. |
| `DOCKRS_STACKS_DIR` | `stacks` (image sets `/stacks`) | Directory scanned for stacks. |
| `DOCKER_HOST` | unset (local socket) | Engine API endpoint, honored like the Docker CLI (`unix://`, `tcp://`). `ssh://` targets are not supported. |
| `DOCKER_CONTEXT` | unset | Docker context to use, honored like the CLI. |
| `RUST_LOG` | `info` | Log filter (tracing-subscriber syntax). |

## Health check

The image ships a Docker `HEALTHCHECK` that runs `/dockrs health` — a probe compiled into the same binary (no shell or curl required). It exits 0 only when `GET /api/health` returns HTTP 200:

```sh
docker inspect --format '{{.State.Health.Status}}' dockrs
```

The endpoint itself reports the detected compose version as JSON:

```sh
curl -s http://localhost:8080/api/health
# {"compose":"Docker Compose version v5.8.1"}
```

## Security notes

- **dockrs has no authentication by design.** It is meant to run on a trusted network or behind your own reverse proxy with auth. Mounting the Docker socket grants root-equivalent control of the host — the container can start, stop, and inspect any container.
- The image binds `0.0.0.0` inside the container so the published port works; control what you publish (`-p 127.0.0.1:8080:8080` for local-only).
- Mutating API requests require an `x-dockrs` header (CSRF mitigation); the bundled UI sets it automatically.

## Building from source

`make` prints help; `make doctor` checks prerequisites and prints instructions
for anything missing (it never changes the host itself).

```sh
make build    # multi-arch (amd64, arm64, armv7) -> dist/*.tar (OCI layout)
make push     # same, pushed to the registry (run `make login` first)
make dev      # build for this machine only and load into docker (fast iteration)
```

The image name defaults to `cthelight/dockrs` and the version is derived from
git: an exact `vA.B.C` tag produces that tag (plus `:latest`); otherwise the
most recent `vX.Y.Z` plus the current sha. Both are overridable:

```sh
make IMAGE=ghcr.io/me/dockrs VERSION=1.2.3 push
```

Cross-arch builds need no QEMU or binfmt handlers: the image build
cross-compiles every target natively on the build machine (the official rust
image has no arm/v7 variant, so emulation from that base isn't possible
anyway). The arm cross-linkers come from musl.cc and are pinned by sha256 in
the Dockerfile; if upstream rotates a toolchain the build fails loudly and
the `*_TOOLCHAIN_SHA256` build args need refreshing. Cross-builds are only
supported from an x86_64 build host — `make doctor` checks this. The Makefile
makes no host changes at all: it only builds Docker objects and writes
artifacts under `dist/`.

To pin a different compose version, edit `COMPOSE_VERSION` in the Dockerfile
(or build with `--build-arg COMPOSE_VERSION=...`). The compose binary is used
only for stack mapping and actions — live status and usage come from the
Engine API — so its version does not affect what the UI shows.

The build itself is multi-stage: `rust:1-alpine` (running on the build
machine's own architecture) compiles dockrs statically against musl for each
target (with a dependency-cache stage so source-only edits rebuild in
seconds), the pinned compose release binary is fetched and sha256-verified
per architecture, and the final stage is `FROM scratch` — exactly two
statically linked executables plus the empty `/stacks` mount point.

## How it works

Live data never touches compose: status and usage come straight from the
Docker Engine API over the mounted socket — one container list per tick,
plus one-shot stats for the running containers. The interactive terminal
never touches compose either: it execs into a service's running container
over the Engine API and bridges the shell's TTY to the browser over a
WebSocket. `docker compose` is invoked
only to map containers to stacks (`config --format json`, cached until the
compose files change) and to run real actions (stack start/stop/restart/
update/build/down, per-service start/stop/restart, log streaming). When no
client has hit the API for a few seconds the
collector backs off — status sampling slows to every 10 s and usage
sampling stops — so an unattended dockrs stays nearly silent; the first
request brings full-rate sampling back within a tick.

```
┌─────────────────────────── scratch image ───────────────────────────┐
│                                                                     │
│  /dockrs ────────────── static Rust binary (musl)                   │
│    ├── axum HTTP server + embedded UI                               │
│    ├── background collector: Engine API status + usage              │
│    └── `dockrs health` subcommand (container HEALTHCHECK)           │
│                                                                     │
│  /docker-compose ────── static Go binary (sha256-verified)          │
│    (stack → service mapping and actions only)                       │
│                                                                     │
│  /stacks ─────────────── mount point for your compose projects      │
└─────────────────────────────────────────────────────────────────────┘
           │
           ▼  /var/run/docker.sock (mounted by you)
      the Docker daemon → your other stacks
```