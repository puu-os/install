#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ "$(uname -s)" == Darwin ]]; then
  exec ./scripts/build.sh
fi

CARGO="${CARGO:-cargo}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/build/rust}"
for tool in "$CARGO" shellcheck; do
  command -v "$tool" >/dev/null || { printf 'required command not found: %s\n' "$tool" >&2; exit 1; }
done

"$CARGO" fmt --all -- --check
"$CARGO" clippy --locked --all-targets -- -D warnings
"$CARGO" test --locked
"$CARGO" build --locked
shellcheck -x -P SCRIPTDIR scripts/*.sh appimage/AppRun
awk 'length > 80 { print FILENAME ":" FNR ": line exceeds 80 columns"; err = 1 }
     END { exit err }' README.md npm/*/README.md

# CLI smoke checks must not reach drive discovery or writes.
# shellcheck source=project-version.sh
source scripts/project-version.sh
binary="$CARGO_TARGET_DIR/debug/puu-install"
[[ "$("$binary" --version)" == "puu-install $(read_project_version Cargo.toml)" ]]
"$binary" --help >/dev/null
status=0
output=$("$binary" --config-path /dev/null/puu-install.yaml --k3s-role invalid 2>&1) || status=$?
if [[ $status != 2 || $output != *"invalid value 'invalid' for '--k3s-role"* ]]; then
  printf 'expected an invalid k3s role error (exit 2), got exit %s:\n%s\n' "$status" "$output" >&2
  exit 1
fi
