# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026
# shellcheck shell=bash

# AppImage/type2-runtime release 20251108. Verify the entire ELF prefix,
# including its architecture, before accepting a packaged image.
runtime_info() {
  case "$1" in
    linux-arm64)
      echo 'aarch64 936456 00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444'
      ;;
    linux-x64)
      echo 'x86_64 944632 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d'
      ;;
    *) echo "Unsupported platform: $1" >&2; return 1 ;;
  esac
}
