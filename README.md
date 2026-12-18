<!-- SPDX-License-Identifier: GPL-2.0-or-later -->
<!-- Copyright (C) Opinsys Oy 2026 -->

# puu-install

`puu-install` is a standalone installer for bootc-based operating systems.

## Deployment configuration

Provide a YAML file of at most 1 MiB via `--config-path` or
`PUU_INSTALL_CONFIG`.

This is the default configuration:

```yaml
branding:
  name: Linux
partitions:
  efi: 512M
  rootMin: 64G
  home: 256G
labels:
  root: root
  swap: swap
  home: home
image:
  targetImgRef: ""         # required unless provided by image.manifest
  expectedDigest: ""       # sha256 of raw OCI manifest for local sources
  sourceLabel: PAYLOAD
  sourceMount: /run/puu-install/payload
identity:
  keymap: us
  locale: C.UTF-8
  timezone: UTC
  hostname: localhost
homed:
  groups: []
  identityPath: /var/lib/firstboot/homed-identity.json
  sessionLauncher: ""      # omitted from user record when empty
# Seed fields: name, target, liveStore, syncHelper, manifestPath.
seeds: []
k3s: null                  # optional {role, serverUrl, nodeName}
kernelArgs: []
serialConsole: {}          # map of machine name -> console
```

For the K3s agent role, set `k3s.serverUrl` and pass `--k3s-token-file`.
The installer reads the first line (up to 16 KiB) and trims surrounding ASCII
whitespace. The resulting token must not be empty or contain control characters.

## Installation

Download the statically linked musl executable for Linux x86-64 or ARM64, or
install the npm launcher with `npm install -g @puu/install`. The launcher
selects the same executable from the optional platform dependency.

Run as root on the live system with `bootc`, `bootctl`, `mkfs.fat`, `mkfs.xfs`,
`mke2fs`, and (for hibernation) `mkswap` installed. Discovery by filesystem
label uses udev metadata. On systems without udev, pass `--source-image` or
place `image.tar` in the configured source mount directory. Secure Boot
enrollment requires firmware Setup Mode. The full-screen installer needs a
terminal at least 64 columns wide and 20 rows tall. The installer writes to the
target disk only after you confirm the review screen and preflight checks pass.
Scroll the live log with Page Up and Page Down. The full log is saved to
`/run/puu-install/install.log`.

## Development

Use Rust 1.95 or newer, a C toolchain, Make, and Perl (for vendored OpenSSL).
Run `make ci` to format-check, lint, build, and smoke-test the CLI; it also
requires ShellCheck.

Install Zig, `cargo-zigbuild`, both `*-unknown-linux-musl` Rust targets
(`x86_64` and `aarch64`), Node.js, and GNU binutils for `make package`.
Packaging uses a clean Git revision and stages the verified static ELF files
and checksum sidecars in `artifacts/` and the binaries in `npm/*/bin/`.
For unattested local builds, run `make package PACKAGE_ARGS=--working-tree`.

## Licensing

`puu-install` has been licensed with the GNU General Public License 2.0, or a
newer version. Study [`LICENSE`](LICENSE) for further details.
