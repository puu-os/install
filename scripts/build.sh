#!/usr/bin/env bash

# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026
#
# Builds and tests both Linux architectures in containers. CONTAINER selects
# the engine: Apple container on macOS, Docker elsewhere, or an explicit override.

set -euo pipefail

if [[ "$(uname -s)" == Darwin ]]; then
  CONTAINER=${CONTAINER:-container}
else
  CONTAINER=${CONTAINER:-docker}
fi
CONTAINER_CPUS=${CONTAINER_CPUS:-8}
CONTAINER_MEMORY=${CONTAINER_MEMORY:-16G}

if ! command -v "${CONTAINER}" >/dev/null 2>&1; then
  printf 'Install the required container engine: %s\n' "${CONTAINER}" >&2
  exit 1
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

engine=$(basename -- "${CONTAINER}")
build_args=(build)
if (($#)); then
  action=appimage
  mounts=(--volume "$PWD:/workspace:ro" --volume "$1:/out")
  shift
else
  action=ci
  mounts=(--volume "$PWD:/workspace")
  set -- linux-arm64 linux-x64
fi
run_args=(--rm "${mounts[@]}"
  --cpus "${CONTAINER_CPUS}" --memory "${CONTAINER_MEMORY}"
  --user "$(id -u):$(id -g)"
  --env CARGO_HOME=/tmp/cargo)

if [[ "$engine" == container ]]; then
  "${CONTAINER}" system status >/dev/null 2>&1 || "${CONTAINER}" system start
  build_args+=(--cpus "${CONTAINER_CPUS}" --memory "${CONTAINER_MEMORY}")
fi

status=0
for target in "$@"; do
  case "$target" in
    linux-arm64) arch=arm64 ;;
    linux-x64) arch=amd64 ;;
    *) echo "unsupported platform: $target" >&2; exit 1 ;;
  esac
  platform="linux/$arch"
  image="puu-install-builder:$arch"
  platform_args=(--platform "$platform")
  if [[ "$engine" == container && "$arch" == amd64 ]]; then
    platform_args+=(--rosetta --env PUU_ROSETTA=1)
  fi

  printf '==> build container for %s\n' "$platform"
  if ! "${CONTAINER}" "${build_args[@]}" --platform "$platform" --tag "$image" .; then
    printf 'Container build failed for %s\n' "$platform" >&2
    status=1
    continue
  fi

  printf '==> run %s for %s\n' "$action" "$platform"
  if ! "${CONTAINER}" run "${run_args[@]}" "${platform_args[@]}" \
    --env "CARGO_TARGET_DIR=/workspace/build/rust-$arch" \
    "$image" "scripts/$action.sh" "$target"; then
    printf '%s failed for %s\n' "$action" "$platform" >&2
    status=1
  fi
done

exit "$status"
