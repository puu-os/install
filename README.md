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

Use the static Linux executable for x86-64 or ARM64. With Node.js 18 or later,
`npm install -g @puu/install` installs the launcher and matching executable.

Run `sudo puu-install`. The default configuration file is
`/usr/share/puu-install/config.yaml`. Set `PUU_INSTALL_CONFIG` to use another
file, or pass `--config-path FILE` to override both. See the
[configuration reference](#configuration-reference) for defaults.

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

Without `--source-image`, the installer looks for `image.tar` in
`image.sourceMount`. If the archive is missing and the installer is running
outside a container, it looks for media labeled `image.sourceLabel` and mounts
it read-only.

### Chained install from a booted host

If there is no local source on an installed host, the installer gets the
running deployment's manifest digest from `bootc status`. This requires
registry access, `skopeo`, and space for a temporary image copy in `/var/cache`.
The installer applies the host's containers image policy and verifies the copy
before writing the destination GPT, then installs from that copy. If the image
cannot be fetched or verified, use a
[trusted OCI archive](#live-or-offline-source).

The installer keeps the booted image's tracking reference for updates. If that
reference is digest-pinned, set `image.targetImgRef` to a registry tracking
reference for updates. The running and source drives cannot be selected. The
installer does not copy users, settings, or data from the installed host. A
container without a local source uses its own image.

### Review and confirm

Select the drive and confirm its path. Enter the first user's details and
choose the time zone. In System Options, select ext4 or XFS, toggle any other
options, then continue to review. Press Esc to go back. Selecting **Start
installation** on the review screen starts preflight. Esc can still prevent
writes until the installer begins partitioning. Secure Boot key enrollment
requires firmware Setup Mode. Hibernation reserves disk swap and disables zram.
Smaller drives may not have enough room for swap.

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

- Partition sizes use positive integers with `K`, `M`, `G`, `T`, or `P`
  binary units. Partition 1 is the FAT32 EFI System Partition (`/boot`),
  partition 2 is root, and partition 3 is swap if hibernation is enabled. Root
  takes the remaining space and includes `/var/home`, where the image's
  `/home` points. Set `partitions.rootFs` to `ext4` or `xfs` to preselect it.
  If omitted or set to `null`, neither filesystem is preselected.
- Separate home partitions are unsupported. Remove `partitions.home` or set it
  to `null`; other values are rejected before disk writes. The legacy
  `labels.home` key does not affect the partition layout.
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

Build with Rust 1.95 or newer, Make, a C toolchain, and Perl for vendored
OpenSSL. With ShellCheck installed, run `make ci` to check formatting, run
Clippy and tests, build the binary, and smoke-test the CLI without accessing
drives. Run `make help` for the target list.

`make package` builds from a clean Git revision. Install Zig, `cargo-zigbuild`,
both `*-unknown-linux-musl` Rust targets (`x86_64` and `aarch64`), Node.js,
and GNU binutils. Static executables and checksum files go into `artifacts/`;
the npm packages stage their executables in `npm/*/bin/`. To package local
edits, run `make package PACKAGE_ARGS=--working-tree` (no commit attestation).

## License

[GPL-2.0-or-later](LICENSE)
