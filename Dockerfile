# syntax=docker/dockerfile:1
#
# dockrs container: dockrs + docker compose, nothing else, in a scratch
# image. Everything is statically linked — the Rust binary is built against
# musl, and the compose release binary is a static Go build — so the final
# stage needs no libc, no shell, and no package manager.
#
# Build (single arch):
#   docker build -t dockrs .
#
# Multi-arch release builds are driven by the Makefile (`make help`); it
# needs no host changes and prints instructions when QEMU binfmt handlers
# are missing for cross-arch builds.
#
# Run (mount your stacks dir and the Docker socket):
#   docker run -d --name dockrs -p 8080:8080 \
#     -v /var/run/docker.sock:/var/run/docker.sock \
#     -v ./stacks:/stacks \
#     dockrs

############################################################
# Stage 1: build dockrs (static musl binary)
############################################################
FROM docker.io/library/rust:1-alpine AS build

# rust:alpine targets *-unknown-linux-musl natively, so the release binary
# is statically linked with no extra tooling.

# Dependency cache: build once against a stub binary so a source-only change
# doesn't recompile the whole dependency tree.
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src

COPY src ./src
COPY static ./static
# rust-embed bakes static/ into the release binary; touch so the stub's
# mtime doesn't make cargo think nothing changed.
RUN touch src/main.rs \
    && cargo build --release

# Empty dirs for the final image: /stacks is the mount point for compose
# projects, /tmp is compose's scratch space (HOME points there).
RUN mkdir -p /empty/stacks /empty/tmp

############################################################
# Stage 2: fetch the docker compose release binary
############################################################
FROM docker.io/library/alpine:3.21 AS compose

# Pinned release; the upstream Linux binaries are static (CGO off), which
# is what lets the final stage be scratch. sha256-verified.
ARG COMPOSE_VERSION=5.8.1
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      *) echo "unsupported architecture: $TARGETARCH" && exit 1 ;; \
    esac \
    && base="https://github.com/docker/compose/releases/download/v${COMPOSE_VERSION}/docker-compose-linux-${arch}" \
    && wget -q "$base" -O /docker-compose \
    && wget -q "$base.sha256" -O /docker-compose.sha256 \
    && echo "$(cut -d' ' -f1 /docker-compose.sha256)  /docker-compose" | sha256sum -c - \
    && chmod 755 /docker-compose

############################################################
# Final stage: scratch
############################################################
FROM scratch

COPY --from=build /src/target/release/dockrs /dockrs
COPY --from=compose /docker-compose /docker-compose
COPY --from=build /empty/stacks /stacks
COPY --from=build /empty/tmp /tmp

# PATH=/ so ComposeCmd::detect() finds /docker-compose (it tries `docker
# compose` first, then falls back to `docker-compose`). The app binds all
# interfaces inside the container by default; the port publish controls
# external exposure. HOME=/tmp gives compose a writable scratch dir.
ENV PATH=/ \
    DOCKRS_HOST=0.0.0.0 \
    DOCKRS_PORT=8080 \
    DOCKRS_STACKS_DIR=/stacks \
    HOME=/tmp

EXPOSE 8080
VOLUME /stacks

# No shell or curl in a scratch image, so the health check uses dockrs's
# own built-in probe (`dockrs health`): one HTTP GET to /api/health, exit
# code 0 on 200.
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/dockrs", "health"]

ENTRYPOINT ["/dockrs"]