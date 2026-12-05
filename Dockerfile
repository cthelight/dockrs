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
# Multi-arch release builds are driven by the Makefile (`make help`). The
# build stage always runs on the build machine's own architecture and
# cross-compiles each target — the official rust image has no linux/arm/v7
# variant, so the armv7 leg cannot be built from an armv7 base image at all.
# Cross-compiling also means the whole build runs natively: no QEMU emulation
# and no binfmt handlers are needed on the host.
#
# Run (mount your stacks dir and the Docker socket):
#   docker run -d --name dockrs -p 8080:8080 \
#     -v /var/run/docker.sock:/var/run/docker.sock \
#     -v ./stacks:/stacks \
#     dockrs

############################################################
# Stage 1: build dockrs (static musl binary)
#
# $BUILDPLATFORM-pinned so the toolchain always runs natively on the build
# machine; TARGETARCH decides what we compile for.
############################################################
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1-alpine AS build

# Cross-linker toolchains (gcc + musl) for targets the build machine cannot
# compile for natively, from https://musl.cc (gcc 11.2.1 / musl 1.2.x as of
# the pins below). musl.cc publishes no checksums, so the tarballs are pinned
# by sha256; if upstream rotates one, the build fails here and the pin must
# be refreshed (see DOCKERHUB.md).
ARG ARMV7_TOOLCHAIN_SHA256=f49f1a15ec62364ef5e4edb4e3990c0e1d2d1a54c90153b8f3869dad63328a10
ARG AARCH64_TOOLCHAIN_SHA256=c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38
ARG TARGETARCH
ARG TARGETVARIANT

# Resolve the rustc target triple (empty = build natively for the host arch)
# and fetch the cross-toolchain when one is needed. The choices are written to
# small env files so the dependency-cache and final build steps can reuse them
# without repeating the mapping.
RUN set -eux; \
    host=$(uname -m); \
    triple=""; toolchain=""; \
    case "$TARGETARCH" in \
      amd64) \
        [ "$host" = x86_64 ] || { echo "amd64 target needs an x86_64 build host (got $host)" >&2; exit 1; } ;; \
      arm64) \
        if [ "$host" = aarch64 ]; then : ; \
        elif [ "$host" = x86_64 ]; then \
          triple=aarch64-unknown-linux-musl; toolchain=aarch64-linux-musl-cross; \
        else \
          echo "arm64 target needs an x86_64 or aarch64 build host (got $host)" >&2; exit 1; \
        fi ;; \
      arm) \
        [ "$TARGETVARIANT" = v7 ] || { echo "only arm/v7 is supported (got $TARGETARCH/$TARGETVARIANT)" >&2; exit 1; }; \
        if [ "$host" = armv7l ]; then : ; \
        elif [ "$host" = x86_64 ]; then \
          triple=armv7-unknown-linux-musleabihf; toolchain=armv7l-linux-musleabihf-cross; \
        else \
          echo "armv7 target needs an x86_64 or armv7l build host (got $host)" >&2; exit 1; \
        fi ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    if [ -n "$toolchain" ]; then \
      case "$toolchain" in \
        aarch64-linux-musl-cross)      want="$AARCH64_TOOLCHAIN_SHA256" ;; \
        armv7l-linux-musleabihf-cross) want="$ARMV7_TOOLCHAIN_SHA256" ;; \
        *) exit 1 ;; \
      esac; \
      rustup target add "$triple"; \
      wget -q "https://musl.cc/$toolchain.tgz" -O /tmp/toolchain.tgz; \
      echo "$want  /tmp/toolchain.tgz" | sha256sum -c -; \
      tar -xzf /tmp/toolchain.tgz -C /opt; \
      rm -f /tmp/toolchain.tgz; \
      ln -s "/opt/$toolchain" /opt/cross; \
    fi; \
    printf 'TRIPLE=%s\n' "$triple" > /opt/dockrs-build-env; \
    if [ -n "$triple" ]; then \
      up=$(printf '%s' "$triple" | tr 'a-z-' 'A-Z_'); \
      printf 'export CARGO_TARGET_%s_LINKER=%s-gcc\n' "$up" "${toolchain%-cross}" \
        > /opt/dockrs-linker-env; \
    else \
      : > /opt/dockrs-linker-env; \
    fi; \
    cat /opt/dockrs-build-env /opt/dockrs-linker-env

# The cross-toolchain's bin/ goes on PATH for every later step (a no-op when
# no toolchain was installed, i.e. native builds).
ENV PATH=/opt/cross/bin:$PATH

# Dependency cache: build once against a stub binary — with the same target
# triple as the real build, so dependency objects land in the same place — so
# a source-only change doesn't recompile the whole dependency tree.
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN set -eux; \
    . /opt/dockrs-build-env; . /opt/dockrs-linker-env; \
    if [ -n "$TRIPLE" ]; then args="--target $TRIPLE"; else args=""; fi; \
    mkdir src; \
    echo 'fn main() {}' > src/main.rs; \
    cargo build --release $args; \
    rm -rf src

COPY src ./src
COPY static ./static
# rust-embed bakes static/ into the release binary; touch so the stub's
# mtime doesn't make cargo think nothing changed. The binary is normalized to
# /dockrs-out so the final stage's COPY path doesn't depend on the triple.
RUN set -eux; \
    . /opt/dockrs-build-env; . /opt/dockrs-linker-env; \
    if [ -n "$TRIPLE" ]; then args="--target $TRIPLE"; else args=""; fi; \
    touch src/main.rs; \
    cargo build --release $args; \
    if [ -n "$TRIPLE" ]; then \
      cp "target/$TRIPLE/release/dockrs" /dockrs-out; \
    else \
      cp target/release/dockrs /dockrs-out; \
    fi

# Empty dirs for the final image: /stacks is the mount point for compose
# projects, /tmp is compose's scratch space (HOME points there).
RUN mkdir -p /empty/stacks /empty/tmp

############################################################
# Stage 2: fetch the docker compose release binary
############################################################
# Also $BUILDPLATFORM-pinned: this stage only downloads a file, and which
# file depends on TARGETARCH alone — so it runs natively for every target
# instead of under emulation.
FROM --platform=$BUILDPLATFORM docker.io/library/alpine:3.21 AS compose

# Pinned release; the upstream Linux binaries are static (CGO off), which
# is what lets the final stage be scratch. sha256-verified.
#
# TARGETARCH for linux/arm/v7 is "arm" with TARGETVARIANT=v7; compose
# publishes both armv6 and armv7 binaries, so pick the matching one.
ARG COMPOSE_VERSION=5.8.1
ARG TARGETARCH
ARG TARGETVARIANT
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      arm) \
        if [ "$TARGETVARIANT" = "v7" ]; then arch=armv7; else arch=armv6; fi ;; \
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

COPY --from=build /dockrs-out /dockrs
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