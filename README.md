<!-- SPDX-License-Identifier: GPL-2.0-or-later -->
<!-- Copyright (C) Opinsys Oy 2026 -->

# puu-install

`puu-install` installs a bootc image from a live or installed Linux system onto
another drive on a UEFI machine. It partitions the drive, deploys the image,
and stages the first user for `systemd-homed`. It does not dual-boot, preserve
partitions, or migrate an existing installation.

**Starting the installation erases the entire selected drive.** Back up its
contents and check the drive path and capacity on the review screen.

## Run the installer

Boot a Linux host in UEFI mode and use a terminal at least 64 columns wide and
20 rows tall. Install `bootc`, `bootctl`, and `mkfs.fat`, plus `mke2fs` for ext4
or `mkfs.xfs` for XFS. Hibernation requires `mkswap`.

Download the x64 or arm64 AppImage from the
[release page](https://github.com/puu-os/install/releases) and verify its
SHA-256 checksum before running it. See
[standalone AppImages](#standalone-appimages) for an example. With Node.js
18 or later, you can also use npm:

```sh
npm install -g @puu/install
sudo puu-install
```

The installer reads `/usr/share/puu-install/config.yaml`. If that file is
absent, the AppImage and npm launcher use bundled defaults. Set
`PUU_INSTALL_CONFIG` to choose another file or pass `--config-path FILE` to
override both. See the
[configuration reference](#configuration-reference).

### Live or offline source

Use a trusted OCI archive. Save this example configuration as `install.yaml`:

```yaml
partitions:
  rootFs: ext4
image:
  targetImgRef: registry.example.org/os/workstation:stable
  expectedDigest: "sha256:REPLACE_WITH_MANIFEST_DIGEST"
```

Set `expectedDigest` to the image manifest's digest. Then run:

```sh
sudo ./puu-install --config-path install.yaml --source-image /path/to/image.tar
```

For a containers-image `dir:` source, pass its directory path to
`--source-image`. An `image.manifest` JSON file beside either source can
override the update reference (`target_imgref`), set a display version
(`version`), or select an image from a multi-image OCI archive (`imgref`). If
verification fails, the installer stops without trying another source.

Without `--source-image` or `editions`, the installer looks for `image.tar` in
`image.sourceMount`. If the archive is missing and the installer is running
outside a container, it looks for media labeled `image.sourceLabel` and mounts
it read-only.

### Bundled editions

To offer a choice before drive selection, configure at least two editions.
Place each `image.tar` in its own directory under the mounted
`image.sourceMount`. For example, on x64:

```yaml
editions:
  - name: Puu OS Core
    description: Minimal system without a desktop
    directory: core
    targetImgRef: quay.io/puu/puu-core-x64:latest
    expectedDigest: "sha256:REPLACE_WITH_CORE_MANIFEST_DIGEST"
  - name: Puu OS GNOME
    description: Graphical desktop environment
    directory: gnome
    targetImgRef: quay.io/puu/puu-gnome-x64:latest
    expectedDigest: "sha256:REPLACE_WITH_GNOME_MANIFEST_DIGEST"
    sessionLauncher: gnome
```

Use distinct names and directory names. Set each digest from the trusted
manifest for that edition. A sibling `image.manifest` may select the archive
entry, but its `target_imgref`, if present, must match `targetImgRef`.

Set `targetImgRef`, `expectedDigest`, and any `sessionLauncher` or `seeds` on
each edition instead of in the shared settings. The installer verifies the
selected manifest before partitioning. It does not search for labeled media,
download an image, or accept `--source-image` in this mode.

### Chained install from a booted host

On an installed host without a local source, the installer reads the running
deployment's manifest digest from `bootc status`. It needs registry access,
`skopeo`, and space in `/var/cache` for a temporary image copy. It applies the
host's containers image policy, verifies the copy before writing the destination
GPT, then installs from the copy. If fetching or verification fails, use a
[trusted OCI archive](#live-or-offline-source).

Updates follow the booted image's tracking reference. If pinned to a digest,
set `image.targetImgRef` to a registry tracking reference. The running and
source drives are unavailable as targets. No users, settings, or data are
copied from the host. A container without a local source uses its own image.

### Review and confirm

Select the drive and confirm its path. Enter the first user's details and
choose the time zone. In System Options, choose ext4 or XFS and adjust other
settings. Secure Boot key enrollment requires firmware Setup Mode. Hibernation
reserves disk swap and disables zram. Smaller drives may lack room for swap.

On the review screen, press Esc to go back or select **Start installation**
to begin preflight. Esc can still prevent writes until partitioning begins.

Page Up and Page Down scroll the recent output. Left and Right scroll long
lines. The full log is at `/run/puu-install/install.log` on the host. Copy it
before rebooting if installation fails. On success, remove any installation
media when rebooting. Press any key to stop the automatic reboot countdown.

## Configuration reference

The YAML file is limited to 1 MiB. Omitted fields use the defaults below;
unknown fields are rejected.

```yaml
branding:
  name: Linux
partitions:
  efi: 512M
  rootMin: 64G
  rootFs: null
labels:
  root: root
  swap: swap
image:
  targetImgRef: null
  expectedDigest: null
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
  sessionLauncher: null
seeds: []
k3s: null
kernelArgs: []
serialConsole: {}
```

- Use positive integer sizes with binary units `K`, `M`, `G`, `T`, or `P`.
  Partition 1 is the FAT32 EFI System Partition (`/boot`). Partition 3 is
  swap, present only with hibernation. Root (partition 2) takes the remaining
  space and includes `/var/home`, where the image's `/home` points.
- `partitions.rootFs` preselects `ext4` or `xfs`. Omit it or use `null` for
  no preselection.
- Separate home partitions are unsupported. Omit `partitions.home` or use
  `null`; other values are rejected before disk writes. The legacy
  `labels.home` key does not affect the layout.
- `image.expectedDigest` is required for a local source. Use `sha256:` followed
  by 64 hexadecimal digits.
- Each entry in `seeds` needs `name`, `target` (below `/var`), and either
  `liveStore` or `syncHelper`. The installer copies an existing `liveStore`
  only in a live or container session. On an installed host, the installer can
  run `syncHelper` inside the new deployment. If set, `manifestPath` must point
  to a manifest in the deployment with at least one non-comment entry for the
  helper to run.
- `k3s` accepts `role` (`server` or `agent`), `nodeName`, and `serverUrl`.
  `--k3s-role` overrides the YAML role. An agent needs `serverUrl` and
  `--k3s-token-file`. The token is read from the first line (up to 16 KiB);
  surrounding ASCII whitespace is ignored. Don't pass the token on the command
  line or put it in the YAML.
- `kernelArgs` adds arguments to the installed system. `serialConsole` adds
  one argument for the matching architecture (`x86_64` or `aarch64`).

### First-boot home provisioning

The installer writes a mode-`0600` `systemd-homed` identity record to
`homed.identityPath`, including the `homeDirectory` (`/var/home/<user>`),
`imagePath` (`/var/home/<user>.homedir`), and an explicit `storage` value:

| Root                            | `storage`   | Home protection     |
| ------------------------------- | ----------- | ------------------- |
| ext4 with the `encrypt` feature | `fscrypt`   | Per-user fscrypt v2 |
| XFS                             | `directory` | Unencrypted         |

The image's first-boot service must pass this record to `homectl create
--identity=-` without overriding `storage`. For ext4, ship a kernel and
`systemd-homed` that create fscrypt v2 homes. If the policy is missing or is
not v2, report a provisioning failure and do not retry with `directory`.
Remove the staged credentials once consumed. `fscrypt` protects home contents,
not the full root filesystem or optional disk swap.

## Build and test

Building on Linux requires Rust 1.95 or newer, Make, a C toolchain,
`pkg-config` and the OpenSSL 3 development files. Install ShellCheck and run
`make ci` to check formatting, run Clippy and tests, build the binary and
smoke-test the CLI without accessing drives. Run `make help` for all targets.

On macOS, use `gmake` instead of `make`. Run `gmake ci` to check Linux arm64
and x64 in containers. CI and packaging use Apple container by default. Set
`CONTAINER=docker` to use Docker instead.

On macOS, `cargo publish --dry-run` verifies the crate but does not test the
Linux installer. The native binary exits with `puu-install requires Linux`.

### Standalone AppImages

Run `make package` from a clean checkout with Git, Node.js and Docker or
Apple container. The engine must run both Linux architectures.
For local edits, run `make package PACKAGE_ARGS=--working-tree`. These builds
have no commit attestation and cannot be published.

The build downloads and checks the pinned Type 2 runtime for each platform.
Each AppImage contains the installer, shared OpenSSL 3 libraries and
`libgcc_s`. The host supplies glibc. The build checks library resolution and
runs the packaged installer with `--version`.

`artifacts/` contains versioned x64 and arm64 AppImages, SHA-256 checksums
and, for clean builds, the source commit IDs. The npm packages stage the
same images in `npm/*/bin/`. For a local x64 build, run:

```sh
(cd artifacts && sha256sum -c SHA256SUMS)
sudo ./artifacts/puu-install-linux-x64.AppImage --config-path install.yaml
```

Without FUSE, put `--appimage-extract-and-run` before the installer options.
The npm launcher uses extraction mode. When running as root, use a private,
root-owned `TMPDIR` for extraction.

## License

[GPL-2.0-or-later](LICENSE)
