#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=project-version.sh
source "$script_dir/project-version.sh"
# shellcheck source=sha256.sh
source "$script_dir/sha256.sh"
# shellcheck source=static-elf.sh
source "$script_dir/static-elf.sh"

CARGO_ZIGBUILD="${CARGO_ZIGBUILD:-cargo-zigbuild}"
NODE="${NODE:-node}"
for command in "$CARGO_ZIGBUILD" "$NODE" "$READELF" zig git tar perl make; do
  command -v "$command" >/dev/null || { printf 'required command not found: %s\n' "$command" >&2; exit 1; }
done
command -v sha256sum >/dev/null || command -v shasum >/dev/null || {
  printf 'required command not found: sha256sum or shasum\n' >&2
  exit 1
}

cd "$script_dir/.."
root="$PWD"
build="${CARGO_TARGET_DIR:-$root/build/rust}"
[[ "$build" == /* ]] || build="$root/$build"
output="${PACKAGE_OUTPUT_ROOT:-$root}"
[[ "$output" == /* ]] || output="$root/$output"
mkdir -p "$build"
work="$(mktemp -d "$build/package.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT

commit=""
if [[ "${1:-}" == --working-tree ]]; then
  shift
  src="$root"
else
  [[ -z "$(git status --porcelain)" ]] || {
    printf 'working tree must be clean (use --working-tree for an unattested build)\n' >&2
    exit 1
  }
  commit="$(git rev-parse HEAD)"
  src="$work/src"
  mkdir "$src"
  git archive "$commit" | tar -xf - -C "$src"
fi

version="$(read_project_version "$src/Cargo.toml")"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
platforms=("$@")
if (($# == 0)); then platforms=(linux-x64 linux-arm64); fi
for platform in "${platforms[@]}"; do
  case "$platform" in
    linux-x64) arch=x86_64 ;;
    linux-arm64) arch=aarch64 ;;
    *) printf 'unsupported platform: %s\n' "$platform" >&2; exit 1 ;;
  esac
  target="$arch-unknown-linux-musl"
  "$NODE" -e '
    const [mainPath, platformPath, version] = process.argv.slice(1);
    const main = require(mainPath);
    const platform = require(platformPath);
    if (main.version !== version || platform.version !== version ||
        main.optionalDependencies[platform.name] !== version) {
      throw new Error("npm versions do not match Cargo.toml (" + version + ")");
    }
  ' "$src/package.json" "$src/npm/$platform/package.json" "$version"
  (
    cd "$src"
    "$CARGO_ZIGBUILD" zigbuild --locked --release --target "$target" --target-dir "$build"
  )
  binary="$build/$target/release/puu-install"
  check_static_elf "$platform" "$binary"
  asset="puu-install-$version-$platform.elf"
  install -Dm755 "$binary" "$work/artifacts/$asset"
  write_sha256_sidecar "$work/artifacts/$asset"
  if [[ -n "$commit" ]]; then printf '%s\n' "$commit" >"$work/artifacts/$asset.commit"; fi
done

for platform in "${platforms[@]}"; do
  asset="puu-install-$version-$platform.elf"
  install -Dm755 "$work/artifacts/$asset" "$output/npm/$platform/bin/puu-install"
  install -Dm755 "$work/artifacts/$asset" "$output/artifacts/$asset"
  install -m644 "$work/artifacts/$asset.sha256" "$output/artifacts/$asset.sha256"
  if [[ -n "$commit" ]]; then
    install -m644 "$work/artifacts/$asset.commit" "$output/artifacts/$asset.commit"
  else
    rm -f -- "$output/artifacts/$asset.commit"
  fi
done
(
  cd "$output/artifacts"
  sort -k2 puu-install-"$version"-linux-*.elf.sha256 > SHA256SUMS
)
