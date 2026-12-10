# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026
# shellcheck shell=sh

read_project_version() {
  awk '/^\[package\]$/ { package = 1; next } /^\[/ { package = 0 }
    package && /^version = "[0-9]+\.[0-9]+\.[0-9]+"$/ { split($0, part, "\""); print part[2]; exit }' \
    "$1"
}
