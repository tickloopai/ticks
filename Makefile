.DEFAULT_GOAL := build

# tickloopai/tickloop is private: fetch it with the user's Git credentials.
export CARGO_NET_GIT_FETCH_WITH_CLI := true

TICK_PACKAGES ?= $(notdir $(patsubst %/tick-package.json,%,$(wildcard packages/*/tick-package.json)))
TICKLOOP ?= tickloop
# The config root Tickloop's own `make dev` runs with, so the packages installed here are the ones
# a development Tickloop opens.
TICKLOOP_DEV_CONFIG_DIR ?= $(HOME)/.tickloop-dev
HOST_TARGET := $(shell scripts/package-ticks.sh --host-target)
# HARNESS=main on make release: pins Tickloop to the head of its main (make bump-tickloop VERSION=main) and commits the
# pin to this branch, then releases that commit. Command line only, so a leftover export cannot change a release.
HARNESS :=
ifneq ($(HARNESS),)
ifneq ($(HARNESS),main)
$(error HARNESS takes only main (HARNESS=main))
endif
ifeq ($(filter release,$(MAKECMDGOALS)),)
$(error HARNESS=main pins Tickloop for make release only; make bump-tickloop VERSION=main pins it on its own)
endif
endif
ifneq ($(filter bump-tickloop,$(MAKECMDGOALS)),)
ifeq ($(strip $(VERSION)),)
$(error Usage: make bump-tickloop VERSION=X.Y.Z, a full commit, or VERSION=main for the head of Tickloop's main)
endif
endif

.PHONY: build test check package-ticks dev-ticks bump-tickloop release

build:
	cargo build --locked --workspace --bins

test:
	@cargo nextest --version >/dev/null 2>&1 || { echo 'make test requires cargo-nextest; install it with: cargo install --locked cargo-nextest' >&2; exit 1; }
	node --test scripts/*.test.mjs
	@mkdir -p target/test-config
	TICKLOOP_CONFIG_DIR=$$(mktemp -d "$(CURDIR)/target/test-config/config.XXXXXX") \
	NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
	cargo nextest run --locked --workspace --no-fail-fast

check:
	cargo fmt --all --check
	cargo clippy --locked --workspace --all-targets -- -D warnings
	$(MAKE) test

## Build the Tick packages for this machine (or TICK_TARGETS) into dist/ticks and print their marketplace.json entries.
package-ticks:
	scripts/package-ticks.sh $(TICK_PACKAGES)

## Package the Tick packages, then install each with TICKLOOP (default: tickloop on PATH) into the
## development config root TICKLOOP_DEV_CONFIG_DIR (default: ~/.tickloop-dev).
dev-ticks:
	@command -v "$(TICKLOOP)" >/dev/null || { echo 'dev-ticks needs tickloop on PATH, or TICKLOOP=<path to tickloop>' >&2; exit 1; }
	@if [ -f "$(TICKLOOP_DEV_CONFIG_DIR)/plugins/installed.json" ] && ! "$(TICKLOOP)" plugin --help >/dev/null 2>&1; then \
		echo "$(TICKLOOP_DEV_CONFIG_DIR) keeps Ticks as plugins, which $(TICKLOOP) cannot install; pass TICKLOOP=<the development build of tickloop>" >&2; \
		exit 1; \
	fi
	@TICK_PACKAGE_QUIET=1 scripts/package-ticks.sh $(TICK_PACKAGES)
	@for package in $(TICK_PACKAGES); do \
		TICKLOOP_CONFIG_DIR="$(TICKLOOP_DEV_CONFIG_DIR)" \
			"$(TICKLOOP)" tick install --path "dist/ticks/$(HOST_TARGET)/$$package" || exit 1; \
	done

## Pin the Tickloop crates in Cargo.toml and Cargo.lock and commit both: VERSION=X.Y.Z (its vX.Y.Z tag), a full
## commit pushed to GitHub, or VERSION=main for the head of Tickloop's main (its release tag when one names it).
bump-tickloop:
	node scripts/bump-tickloop.mjs '$(VERSION)'

## Release each selected Tick package: build every target on this Mac and the OrbStack Linux machines
## (no tests: run scripts/release-local.sh check . first), then commit the versions, push one
## <package>-vX.Y.Z tag each, publish and update the marketplace from here. REMOTE=1 pushes the tags and lets GitHub Actions check, build and publish.
## HARNESS=main first pins and commits the head of Tickloop's main.
## Select with TICK_PACKAGES="longbridge futu"; preview with: node scripts/release.mjs --check
release:
	$(if $(HARNESS),node scripts/bump-tickloop.mjs main)
	@node scripts/release.mjs $(if $(filter 1,$(REMOTE)),--remote,--local)
