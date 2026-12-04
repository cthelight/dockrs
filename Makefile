# dockrs — multi-arch image builds and releases.
#
#   make                 show this help
#   make version         print the image version/tag set for this checkout
#   make doctor          check prerequisites; print instructions, change nothing
#   make build           build all PLATFORMS into an OCI tarball under dist/
#   make push            build all PLATFORMS and push them to the registry
#   make dev             build for this machine's arch only, load into docker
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
# usual things a build does. Cross-arch builds additionally need QEMU binfmt
# handlers registered on the host; when those are missing, `build`/`push`
# print the one-liner to register them and stop rather than doing it for you.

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
	@echo "  make dev       build+load for this machine only (fast iteration)"
	@echo "  make clean     remove $(DIST)/"
	@echo ""
	@echo "override any setting on the command line, e.g.:"
	@echo "  make IMAGE=ghcr.io/me/dockrs VERSION=1.2.3 push"

.PHONY: version
version:
	@echo "$(VERSION)"

# Fail fast (before any builder is created) when a requested non-native
# platform has no QEMU binfmt handler. Registers nothing — prints the
# command and exits.
.PHONY: check
check:
	@missing="" ; \
	for p in $$(echo $(PLATFORMS) | tr ',' ' ') ; do \
		case "$$p" in \
			linux/amd64) a=x86_64 ;; \
			linux/arm64) a=aarch64 ;; \
			linux/arm*)  a=arm ;; \
			*) echo "note: ignoring unrecognized platform $$p" ; continue ;; \
		esac ; \
		[ "$$p" = "$(NATIVE)" ] && continue ; \
		ls /proc/sys/fs/binfmt_misc 2>/dev/null | grep -q "^qemu-$$a$$" || missing="$$missing $$p" ; \
	done ; \
	if [ -n "$$missing" ] ; then \
		echo "error: cross-arch builds requested for:$$missing" ; \
		echo "" ; \
		echo "but no QEMU binfmt handlers are registered, and this Makefile" ; \
		echo "does not change the host system. To enable them yourself:" ; \
		echo "" ; \
		echo "    docker run --privileged --rm tonistiigi/binfmt --install all" ; \
		echo "" ; \
		echo "Or restrict this build to what the host runs natively:" ; \
		echo "" ; \
		echo "    make PLATFORMS=$(NATIVE) build" ; \
		exit 1 ; \
	fi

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
	@echo "binfmt (needed for non-native platforms; never changed by this Makefile):"
	@for p in $$(echo $(PLATFORMS) | tr ',' ' ') ; do \
		case "$$p" in \
			linux/amd64) a=x86_64 ;; \
			linux/arm64) a=aarch64 ;; \
			linux/arm*)  a=arm ;; \
			*) echo "  ????    $$p (unrecognized)"; continue ;; \
		esac ; \
		if [ "$$p" = "$(NATIVE)" ] ; then \
			echo "  ok      $$p (native)" ; \
		elif ls /proc/sys/fs/binfmt_misc 2>/dev/null | grep -q "^qemu-$$a$$" ; then \
			echo "  ok      $$p (qemu-$$a)" ; \
		else \
			echo "  MISS    $$p — register with:" ; \
			echo "          docker run --privileged --rm tonistiigi/binfmt --install all" ; \
		fi ; \
	done

.PHONY: build
build: check builder
	@mkdir -p $(DIST)
	docker buildx build --builder $(BUILDER) \
		--platform $(PLATFORMS) \
		$(addprefix --tag ,$(TAGS)) \
		--output type=oci,dest=$(DIST)/$(notdir $(IMAGE))-$(VERSION).tar \
		.
	@echo "wrote $(DIST)/$(notdir $(IMAGE))-$(VERSION).tar"

.PHONY: push
push: check builder
	docker buildx build --builder $(BUILDER) \
		--platform $(PLATFORMS) \
		$(addprefix --tag ,$(TAGS)) \
		--push \
		.

.PHONY: dev
dev:
	docker buildx build --platform $(NATIVE) --load \
		--tag $(IMAGE):dev .

.PHONY: login
login:
	docker login

.PHONY: clean
clean:
	rm -rf $(DIST)