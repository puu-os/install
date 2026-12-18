#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

sha256_digest() {
  local output

  if command -v sha256sum >/dev/null 2>&1; then
    output="$(sha256sum <"$1")" || return
  else
    output="$(shasum -a 256 <"$1")" || return
  fi
  printf '%s\n' "${output%% *}"
}

write_sha256_sidecar() {
  local path="$1"
  local digest

  digest="$(sha256_digest "$path")" || return
  printf '%s  %s\n' "$digest" "${path##*/}" >"$path.sha256"
}
