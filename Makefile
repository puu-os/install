# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

CARGO ?= cargo
CONTAINER ?= $(if $(filter Darwin,$(shell uname -s)),container,docker)
CARGO_TARGET_DIR ?= $(CURDIR)/build/rust
export CARGO CARGO_TARGET_DIR CONTAINER

.PHONY: default help all check clippy test ci format package appimage container-build publish clean

default: help

help: ## Show this help
	@awk -F ':[^#]*## ?' '/^[a-z_-]+:[^#]*##/{printf "  make %-20s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

all: ## Build the project
	$(CARGO) build --locked

clippy: ## Lint the installer
	$(CARGO) clippy --locked --all-targets -- -D warnings

check: clippy ## Check formatting and lint the installer
	$(CARGO) fmt --all -- --check

test: ## Test the installer
	$(CARGO) test --locked

ci: ## Run the local CI script
	./scripts/ci.sh

format: ## Reformat the Rust sources
	$(CARGO) fmt --all

package: ## Package Linux x64 and arm64 AppImages from clean HEAD
	./scripts/package.sh $(PACKAGE_ARGS)

appimage: package ## Build the standalone installer AppImages

container-build: ## Build and check the installer in Linux containers
	CONTAINER="$(CONTAINER)" ./scripts/build.sh

publish: ## Publish a GitHub release
	./scripts/publish.sh "$(VERSION)"

clean: ## Remove Cargo build artifacts
	$(CARGO) clean
