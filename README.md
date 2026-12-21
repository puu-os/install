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

Use the static Linux executable for x86-64 or ARM64. With Node.js 18 or later,
`npm install -g @puu/install` installs the launcher and matching executable.

Run `sudo puu-install`. The default configuration is
`/usr/share/puu-install/config.yaml`. Set `PUU_INSTALL_CONFIG` to use another
file, or pass `--config-path FILE` to override both.

The host needs `bootc`, `bootctl`, and `mkfs.fat`, plus `mke2fs` for ext4 or
`mkfs.xfs` for XFS. Hibernation needs `mkswap`. Boot in UEFI mode and use a
terminal at least 64 columns wide and 20 rows tall.

### Live or offline source

Supply a trusted OCI archive and its YAML configuration. For example:

```yaml
partitions:
  rootFs: ext4
image:
  targetImgRef: registry.example.org/os/workstation:stable
  expectedDigest: "sha256:REPLACE_WITH_MANIFEST_DIGEST"
```

Use the digest of the image manifest, **not** of the archive file. Then run:

```sh
sudo ./puu-install --config-path install.yaml --source-image /path/to/image.tar
```

Without `--source-image`, the installer looks for `image.tar` in
`image.sourceMount` (default `/run/puu-install/payload`). If the archive is
missing, it looks for media labeled `image.sourceLabel` (default `PAYLOAD`)
and mounts it read-only. You can also pass a local containers-image `dir:`
directory. An `image.manifest` JSON file beside either source can override the
update reference (`target_imgref`), set a display version (`version`), or
select an image from a multi-image OCI archive (`imgref`). A local source that
fails to verify is an error, not a reason to try another source.

### Chained install from a booted host

With no explicit or live source, the installer reads the booted deployment
from `bootc status`, not the staged update. It downloads the exact booted
manifest digest using `skopeo`, applies the host's containers image policy,
and verifies the copy before writing the destination GPT. This requires
registry access, `skopeo`, and enough space for a temporary image copy in
`/var/cache`. The installation uses that copy, not a second registry pull.
If the digest is unavailable or untrusted, supply a trusted OCI archive and
its manifest digest as described above.

The booted image's tracking reference is retained for updates. If that
reference is already digest-pinned, set `image.targetImgRef` to a registry
tracking reference; this does not change the digest being installed. The
running and source drives cannot be selected. The installer does not copy
users, settings, or data from the installed host. Container-based installation
without an external source continues to use the container's own image.

### Review and confirm

Select the drive and confirm its path. Enter the first user's details and
choose the time zone. In System Options, select ext4 or XFS, toggle any other
options, then continue to review. Press Esc to go back. Selecting **Start
installation** on the review screen starts preflight. Esc can still prevent
writes until the installer begins partitioning. Secure Boot key enrollment
requires firmware Setup Mode. Hibernation reserves disk swap instead of using
zram and may be unavailable on smaller drives.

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
- Remove a legacy `partitions.home` size or set it to `null` to opt in to the
  unified layout. Non-null values are rejected before disk writes. The old
  `labels.home` key is accepted for compatibility but no longer used.
- `image.expectedDigest` is required for a local source. Use `sha256:` followed
  by 64 hexadecimal digits.
- Each entry in `seeds` needs `name`, `target` (below `/var`), and either
  `liveStore` or `syncHelper`. The installer copies an existing `liveStore`
  only in a live or container session. On an installed host, it may run
  `syncHelper` inside the new deployment but does not copy the host's store.
  Set `manifestPath` to run the helper only if the deployment already contains
  a manifest with at least one non-comment entry.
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

| Root | `storage` | Home protection |
| --- | --- | --- |
| ext4 with the `encrypt` feature | `fscrypt` | Per-user fscrypt v2 |
| XFS | `directory` | Unencrypted |

The image's first-boot service must pass this record to `homectl create
--identity=-` without overriding `storage`. For ext4, the image must ship a
kernel and `systemd-homed` that create fscrypt v2 homes. The consumer must
verify the v2 policy before marking provisioning successful and surface any
failure rather than retrying with `directory` or treating a v1 policy as
success. Remove the staged credentials once consumed. `fscrypt` protects home
contents, not the full root filesystem or optional disk swap.
## Build and test

Build with Rust 1.95 or newer, Make, a C toolchain, and Perl for vendored
OpenSSL. With ShellCheck installed, run `make ci` to check formatting, run
Clippy and tests, build the binary, and smoke-test the CLI without accessing
drives.

`make package` builds from a clean Git revision. Install Zig, `cargo-zigbuild`,
both `*-unknown-linux-musl` Rust targets (`x86_64` and `aarch64`), Node.js,
and GNU binutils. Static executables and checksum files go into `artifacts/`;
the npm packages stage their executables in `npm/*/bin/`. To package local
edits, run `make package PACKAGE_ARGS=--working-tree` (no commit attestation).

## License

[GPL-2.0-or-later](LICENSE)
