# dockrs — multi-arch image builds and releases.
#
#   make                 show this help
#   make version         print the image version/tag set for this checkout
#   make doctor          check prerequisites; print instructions, change nothing
#   make build           build all PLATFORMS into an OCI tarball under dist/
#   make push            build all PLATFORMS and push them to the registry
#   make push-docs       publish DOCKERHUB.md as the Docker Hub repo description
#                        (reuses the `docker login` credential; needs curl + jq)
#   make dev             build for this machine's arch only, load into docker
#   make check           verify locally: fmt, clippy, tests, release build
#   make e2e             UI end-to-end tests (needs node + a Chromium; see below)
#   make login           docker login (needed once before `make push`)
#   make clean           remove dist/
#
# Overridable variables (command line wins):
#   IMAGE      image name/repo            (default cthelight/dockrs)
#   VERSION    image version tag          (default: derived from git, below)
#   PLATFORMS  comma-separated platforms  (default linux/amd64,linux/arm64,linux/arm/v7)
#   BUILDER    buildx builder name        (default dockrs-multi)
#   DIST       artifact directory         (default dist)
#
# Version derivation:
#   * HEAD is exactly on a tag vA.B.C  ->  vA.B.C (plus a :latest tag)
#   * otherwise                        ->  most recent vX.Y.Z + "-" + current
#                                          sha (v0.0.0-<sha> if no tags exist)
#
# This Makefile does NOT change the host system. It creates Docker objects
# (a buildx builder, pulled images) and writes artifacts under dist/ — the
# usual things a build does. `push` / `push-docs` change remote state (the
# registry, the Hub repo description) and nothing else. No QEMU/binfmt
# handlers are needed: the Dockerfile cross-compiles every target natively
# on the build machine (only x86_64 hosts can cross-build the arm targets;
# `make doctor` checks).

IMAGE     ?= cthelight/dockrs
PLATFORMS ?= linux/amd64,linux/arm64,linux/arm/v7
BUILDER   ?= dockrs-multi
DIST      ?= dist

# What this machine runs natively, for the "native" shortcut in messages.
# (No `case` here: a `)` in the pattern would end make's $(shell ...) early.)
NATIVE := $(shell m=$$(uname -m); \
	if [ "$$m" = x86_64 ]; then echo linux/amd64; \
	elif [ "$$m" = aarch64 ]; then echo linux/arm64; \
	elif [ "$$m" = armv7l ]; then echo linux/arm/v7; \
	else echo unknown; fi)

# ------------------------------------------------------------- versioning --
GIT_SHA := $(shell git rev-parse --short HEAD 2>/dev/null || echo unknown)
# Exact tag of the form vA.B.C, if HEAD sits on one.
EXACT_TAG := $(shell t=$$(git describe --tags --exact-match 2>/dev/null); \
	echo "$$t" | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$$')
# Most recent vX.Y.Z tag reachable from HEAD.
LATEST_TAG := $(shell git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || echo v0.0.0)

ifeq ($(strip $(EXACT_TAG)),)
VERSION ?= $(LATEST_TAG)-$(GIT_SHA)
else
VERSION ?= $(EXACT_TAG)
endif

TAGS := $(IMAGE):$(VERSION)
# :latest only moves on an exact version tag, never on a sha build.
ifneq ($(strip $(EXACT_TAG)),)
TAGS += $(IMAGE):latest
endif

.DEFAULT_GOAL := help

.PHONY: help
help:
	@echo "dockrs multi-arch build — current settings:"
	@echo "  IMAGE     = $(IMAGE)"
	@echo "  VERSION   = $(VERSION)"
	@echo "  TAGS      = $(TAGS)"
	@echo "  PLATFORMS = $(PLATFORMS)"
	@echo "  BUILDER   = $(BUILDER)   (dist = $(DIST))"
	@echo ""
	@echo "targets:"
	@echo "  make version   print the computed version and tags"
	@echo "  make doctor    check prerequisites; print instructions, change nothing"
	@echo "  make build     build all platforms -> $(DIST)/ OCI tarball"
	@echo "  make push      build all platforms and push (needs: make login)"
	@echo "  make push-docs publish DOCKERHUB.md as the Hub repo description"
	@echo "  make dev       build+load for this machine only (fast iteration)"
	@echo "  make check     verify locally: fmt, clippy, tests, release build"
	@echo "  make clean     remove $(DIST)/"
	@echo ""
	@echo "override any setting on the command line, e.g.:"
	@echo "  make IMAGE=ghcr.io/me/dockrs VERSION=1.2.3 push"

.PHONY: version
version:
	@echo "$(VERSION)"

# The docker driver can only build the host's own architecture, so
# multi-arch needs a docker-container builder. This is an object inside
# Docker (like a pulled image), not a host change; it is created on demand.
.PHONY: builder
builder:
	@if ! docker buildx inspect $(BUILDER) >/dev/null 2>&1 ; then \
		echo "creating buildx builder '$(BUILDER)' (docker-container driver)..." ; \
		docker buildx create --name $(BUILDER) --driver docker-container --bootstrap ; \
	fi

.PHONY: doctor
doctor:
	@echo "image:     $(IMAGE)"
	@echo "version:   $(VERSION)"
	@echo "tags:      $(TAGS)"
	@echo "platforms: $(PLATFORMS)"
	@echo ""
	@command -v docker >/dev/null 2>&1 && echo "ok      docker" || echo "MISSING docker"
	@docker buildx version >/dev/null 2>&1 && echo "ok      docker buildx" || echo "MISSING docker buildx"
	@if docker buildx inspect $(BUILDER) >/dev/null 2>&1 ; then \
		echo "ok      buildx builder '$(BUILDER)' exists" ; \
	else \
		echo "note    buildx builder '$(BUILDER)' not created yet (build/push create it on demand)" ; \
	fi
	@echo "cross-build support (the Dockerfile compiles natively; no QEMU needed):"
	@for p in $$(echo $(PLATFORMS) | tr ',' ' ') ; do \
		case "$$p" in \
			linux/amd64|linux/arm64|linux/arm/*) ;; \
			*) echo "  ????    $$p (unrecognized)"; continue ;; \
		esac ; \
		if [ "$$p" = "$(NATIVE)" ] ; then \
			echo "  ok      $$p (native)" ; \
		elif [ "$(NATIVE)" = "linux/amd64" ] ; then \
			echo "  ok      $$p (cross-compiled from x86_64)" ; \
		else \
			echo "  MISS    $$p — only x86_64 build hosts can cross-build it" ; \
		fi ; \
	done

.PHONY: build
build: builder
	@mkdir -p $(DIST)
	docker buildx build --builder $(BUILDER) \
		--platform $(PLATFORMS) \
		$(addprefix --tag ,$(TAGS)) \
		--output type=oci,dest=$(DIST)/$(notdir $(IMAGE))-$(VERSION).tar \
		.
	@echo "wrote $(DIST)/$(notdir $(IMAGE))-$(VERSION).tar"

.PHONY: push
push: builder
	docker buildx build --builder $(BUILDER) \
		--platform $(PLATFORMS) \
		$(addprefix --tag ,$(TAGS)) \
		--push \
		.

.PHONY: dev
dev:
	docker buildx build --platform $(NATIVE) --load \
		--tag $(IMAGE):dev .

# Local verification — everything a change should pass before it ships.
# The release check is the point: debug builds compile out the
# #[cfg(not(debug_assertions))] paths (the asset ETag cache, for one), so
# only a release-mode check proves they still build — debug-only runs are
# blind to them, which once let a release-only break go unnoticed.
.PHONY: check
check:
	cargo fmt -- --check
	cargo clippy --all-targets -- -D warnings
	cargo test
	cargo check --release

# UI end-to-end tests (e2e/): a real server against the repo's stacks/,
# driven in a real Chromium. First run needs `npm install` in e2e/; see
# the README's Tests section for the browser setup. `make e2e SPEC=routing`
# runs a single spec; no SPEC runs them all.
SPEC ?=
.PHONY: e2e
e2e:
	cargo build
	cd e2e && { [ -d node_modules ] || npm install --no-audit --no-fund; } && node run.mjs $(SPEC)

.PHONY: login
login:
	docker login

# Publish DOCKERHUB.md as the Docker Hub repo description. The Hub readme is
# repo metadata, not image content, so `make push` never updates it. Reuses
# the credential from `docker login` (~/.docker/config.json, or its
# credsStore helper) — no extra configuration. Needs curl and jq. The
# credential goes to curl on stdin, never as an argument: argv is
# world-visible via ps/proc, the environment is not (same-user caveat aside,
# nothing else on the box can read it).
# (No '#' comment lines inside the recipe: a line not ending in '\' splits
# the recipe into separate shells and loses every variable — that broke this
# target once.)
.PHONY: push-docs
push-docs:
	@set -e; \
	repo='$(IMAGE)'; \
	case "$$repo" in \
		*/*/*) echo "IMAGE=$$repo is not a Docker Hub repo (want namespace/name)" >&2; exit 1 ;; \
	esac; \
	ns=$${repo%%/*}; \
	case "$$ns" in \
		*.*) echo "IMAGE=$$repo names a registry host — push-docs is for Docker Hub only" >&2; exit 1 ;; \
	esac; \
	command -v curl >/dev/null 2>&1 || { echo "push-docs needs curl" >&2; exit 1; }; \
	command -v jq >/dev/null 2>&1 || { echo "push-docs needs jq" >&2; exit 1; }; \
	cfg="$${DOCKER_CONFIG:-$$HOME/.docker}/config.json"; \
	user=; pass=; \
	if [ -f "$$cfg" ]; then \
		auth=$$(jq -r '.auths["https://index.docker.io/v1/"].auth // empty' "$$cfg"); \
		if [ -n "$$auth" ]; then \
			cred=$$(printf '%s' "$$auth" | base64 -d); \
			user=$${cred%%:*}; pass=$${cred#*:}; \
		else \
			store=$$(jq -r '.credsStore // empty' "$$cfg"); \
			if [ -n "$$store" ]; then \
				cred=$$(echo "https://index.docker.io/v1/" | "docker-credential-$$store" get); \
				user=$$(printf '%s' "$$cred" | jq -r '.Username // empty'); \
				pass=$$(printf '%s' "$$cred" | jq -r '.Secret // empty'); \
			fi; \
		fi; \
	fi; \
	if [ -z "$$user" ] || [ -z "$$pass" ]; then \
		echo "no Docker Hub login found — run 'make login' (docker login) first" >&2; \
		exit 1; \
	fi; \
	echo "authenticating to Docker Hub as '$$user' (from docker login)..."; \
	token=$$(jq -n --arg u "$$user" --arg p "$$pass" \
		'{username: $$u, password: $$p}' \
		| curl -sf -X POST https://hub.docker.com/v2/users/login \
			-H 'Content-Type: application/json' \
			--data @- \
		| jq -r '.token // empty'); \
	if [ -z "$$token" ]; then \
		echo "Docker Hub rejected the stored credential — re-run 'make login'" >&2; \
		exit 1; \
	fi; \
	resp=$$(mktemp); \
	code=$$(jq -n --rawfile md DOCKERHUB.md '{full_description: $$md}' \
		| curl -s -o "$$resp" -w '%{http_code}' -X PATCH \
			"https://hub.docker.com/v2/repositories/$$repo/" \
			-H "Authorization: JWT $$token" \
			-H 'Content-Type: application/json' \
			--data @-); \
	rm -f "$$resp"; \
	if [ "$$code" = 200 ]; then \
		echo "updated $$repo description from DOCKERHUB.md"; \
	else \
		echo "Hub API returned HTTP $$code — repo missing or token lacks permission?" >&2; \
		exit 1; \
	fi

.PHONY: clean
clean:
	rm -rf $(DIST)