#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

READELF="${READELF:-readelf}"

check_static_elf() {
  local platform="$1" binary="$2" machine headers
  case "$platform" in
    linux-x64) machine='Advanced Micro Devices X86-64' ;;
    linux-arm64) machine='AArch64' ;;
    *) return 1 ;;
  esac
  headers="$(LC_ALL=C "$READELF" -W -h -l -d "$binary")" || return
  if [[ ! "$headers" =~ Class:[[:blank:]]+ELF64 ||
    ! "$headers" =~ Machine:[[:blank:]]+"$machine"$'\n' ||
    "$headers" =~ [[:blank:]]INTERP[[:blank:]] || "$headers" == *'(NEEDED)'* ]]; then
    printf '%s is not a static %s ELF binary\n' "$binary" "$platform" >&2
    return 1
  fi
}
