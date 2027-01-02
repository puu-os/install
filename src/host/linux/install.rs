// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::{BTreeMap, btree_map::Entry};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::sys::statvfs::statvfs;
use nix::unistd::{chdir, chroot, setsid, sync};
use serde::Serialize;
use walkdir::WalkDir;
use zeroize::Zeroizing;

use crate::host::linux::config::{Cluster, Config, HomeStorage, RootFs, Seed};
use crate::host::linux::crypto;
use crate::host::linux::disk::{Disk, Layout};
use crate::host::linux::firmware;
use crate::host::linux::image::{ImageSource, VerifiedImage};
use crate::host::linux::password;
use crate::host::linux::system::{self, Log, Mounts};

const TARGET: &str = "/run/puu-install/target";
const DEPLOYMENT: &str = "/run/puu-install/deployment";
const ESP_MOUNT_OPTIONS: &str = "fmask=0177,dmask=0077";
const VAR_TMP: &str = "/var/tmp";
const HEARTBEAT: Duration = Duration::from_secs(30);
pub(crate) const BOOTC_CHILD: &str = "--internal-bootc-child";

fn format_ext4(mke2fs: &Path, label: &str, uuid: uuid::Uuid) -> Command {
    let mut command = Command::new(mke2fs);
    command.args([
        "-t",
        "ext4",
        "-O",
        "encrypt",
        "-F",
        "-L",
        label,
        "-U",
        &uuid.to_string(),
    ]);
    command
}

pub(crate) struct Options {
    pub(crate) disk: Disk,
    pub(crate) root_fs: RootFs,
    pub(crate) swap: Option<NonZeroU64>,
    pub(crate) secure_boot: bool,
    pub(crate) username: String,
    pub(crate) shell: &'static str,
    pub(crate) password: Zeroizing<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Dependencies,
    SetupMode,
    VerifyImage,
    Partition,
    FormatEfi,
    FormatRoot,
    FormatSwap,
    Mount,
    Deploy,
    ConfigureMounts,
    Firstboot,
    K3s,
    Homed,
    Seed,
    Sign,
    Enroll,
    Nvram,
    Cleanup,
}

impl Step {
    pub(crate) const ALL: [Self; 18] = [
        Self::Dependencies,
        Self::SetupMode,
        Self::VerifyImage,
        Self::Partition,
        Self::FormatEfi,
        Self::FormatRoot,
        Self::FormatSwap,
        Self::Mount,
        Self::Deploy,
        Self::ConfigureMounts,
        Self::Firstboot,
        Self::K3s,
        Self::Homed,
        Self::Seed,
        Self::Sign,
        Self::Enroll,
        Self::Nvram,
        Self::Cleanup,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Dependencies => "Verify dependencies",
            Self::SetupMode => "Verify Secure Boot setup",
            Self::VerifyImage => "Verify image integrity",
            Self::Partition => "Partition drive",
            Self::FormatEfi => "Format EFI system partition",
            Self::FormatRoot => "Format root filesystem",
            Self::FormatSwap => "Format swap partition",
            Self::Mount => "Mount target filesystems",
            Self::Deploy => "Install bootc image",
            Self::ConfigureMounts => "Configure persistent mounts",
            Self::Firstboot => "Configure firstboot identity",
            Self::K3s => "Configure k3s cluster",
            Self::Homed => "Stage homed user identity",
            Self::Seed => "Pre-stage stores",
            Self::Sign => "Sign EFI binaries",
            Self::Enroll => "Enroll Secure Boot keys",
            Self::Nvram => "Manage NVRAM boot entry",
            Self::Cleanup => "Unmount target filesystems",
        }
    }

    pub(crate) fn enabled(
        self,
        config: &Config,
        options: &Options,
        cluster: Option<&Cluster>,
    ) -> bool {
        match self {
            Self::SetupMode | Self::Sign | Self::Enroll => options.secure_boot,
            Self::FormatSwap => options.swap.is_some(),
            Self::K3s => cluster.is_some(),
            Self::Seed => !config.seeds.is_empty(),
            _ => true,
        }
    }

    pub(crate) fn weight(self) -> u64 {
        match self {
            Self::Deploy => 30,
            Self::Seed => 15,
            _ => 1,
        }
    }

    fn start(self, log: &mut Log, observer: &mut impl Observer) -> Result<()> {
        observer.started(self);
        log.line(self.title())
    }
}

pub(crate) trait Observer {
    fn started(&mut self, step: Step);
    fn progress(&mut self, percent: u64);
    // The UI must acknowledge this before the first destructive operation.
    fn commit(&mut self) -> Result<()>;
}

pub(crate) fn run(
    config: &Config,
    image: &ImageSource,
    cluster: Option<&Cluster>,
    options: Options,
    mut log: Log,
    mut observer: impl Observer,
) -> Result<()> {
    Step::Dependencies.start(&mut log, &mut observer)?;
    let bootc = system::resolve_program("bootc")?;
    system::resolve_program("bootctl")?;
    let mkfs_fat = system::resolve_program("mkfs.fat")?;
    let root_fs = options.root_fs;
    let mkfs_root = system::resolve_program(match root_fs {
        RootFs::Ext4 => "mke2fs",
        RootFs::Xfs => "mkfs.xfs",
    })?;
    let mkswap = options
        .swap
        .map(|_| system::resolve_program("mkswap"))
        .transpose()?;
    if options.secure_boot {
        Step::SetupMode.start(&mut log, &mut observer)?;
        ensure!(
            firmware::setup_mode()? == Some(true),
            "firmware is not in Secure Boot Setup Mode"
        );
    }
    Step::VerifyImage.start(&mut log, &mut observer)?;
    let verified = image.verify(&config.image, &mut log)?;
    let esp_volume_id = hex::encode(crypto::random::<4>()?);
    observer.commit()?;
    Step::Partition.start(&mut log, &mut observer)?;
    let layout = options
        .disk
        .partition(config, options.swap, image.local_path())?;
    Step::FormatEfi.start(&mut log, &mut observer)?;
    log.run(
        Command::new(mkfs_fat)
            .args(["-F32", "-n", "EFI", "-i", &esp_volume_id])
            .arg(&layout.esp.path),
    )?;
    Step::FormatRoot.start(&mut log, &mut observer)?;
    let root_uuid = layout.root.fs_uuid;
    let mut format_root = match root_fs {
        RootFs::Xfs => {
            let mut command = Command::new(mkfs_root);
            command.args([
                "-f",
                "-L",
                &config.labels.root,
                "-m",
                &format!("uuid={root_uuid}"),
            ]);
            command
        }
        RootFs::Ext4 => format_ext4(&mkfs_root, &config.labels.root, root_uuid),
    };
    log.run(format_root.arg(&layout.root.path))?;
    if let Some(swap) = &layout.swap {
        Step::FormatSwap.start(&mut log, &mut observer)?;
        log.run(
            Command::new(mkswap.context("missing mkswap for swap partition")?)
                .args(["-L", &config.labels.swap, "-U", &swap.fs_uuid.to_string()])
                .arg(&swap.path),
        )?;
    }
    Step::Mount.start(&mut log, &mut observer)?;
    let mut mounts = Mounts::default();
    let target = Path::new(TARGET);
    mounts.mount(
        &layout.root.path,
        target,
        Some(root_fs.name()),
        MsFlags::empty(),
        None,
    )?;
    let esp = target.join("boot");
    mounts.mount(
        &layout.esp.path,
        &esp,
        Some("vfat"),
        MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some(ESP_MOUNT_OPTIONS),
    )?;
    Step::Deploy.start(&mut log, &mut observer)?;
    let swap_id = layout.swap.as_ref().map(|swap| swap.fs_uuid);
    install_image(&mut log, &bootc, config, &verified, swap_id, |percent| {
        observer.progress(percent)
    })?;
    drop(verified);
    let deployment = resolve_deployment(&mut mounts, &mut log, &bootc)?;
    Step::ConfigureMounts.start(&mut log, &mut observer)?;
    configure_mounts(&deployment.join("etc"), &layout)?;
    Step::Firstboot.start(&mut log, &mut observer)?;
    firstboot(deployment, config)?;
    if let Some(cluster) = cluster {
        Step::K3s.start(&mut log, &mut observer)?;
        stage_k3s(deployment, cluster)?;
    }
    Step::Homed.start(&mut log, &mut observer)?;
    stage_homed(deployment, config, &options)?;
    drop(options.password);
    let seeds = &config.seeds;
    if !seeds.is_empty() {
        Step::Seed.start(&mut log, &mut observer)?;
        let mut last_percent = 0;
        for (index, seed) in seeds.iter().enumerate() {
            log.line(&format!("Pre-stage {}", seed.name))?;
            seed_store(&mut log, deployment, seed, image.copy_live_stores)?;
            let percent = ((index + 1) * 100 / seeds.len()) as u64;
            if percent != last_percent {
                observer.progress(percent);
                last_percent = percent;
            }
        }
    }
    if options.secure_boot {
        Step::Sign.start(&mut log, &mut observer)?;
        let key_store = system::checked_dir(deployment, Path::new("var/lib/sbctl"))?;
        let signed = crate::host::linux::secure_boot::SignedEsp::sign(&key_store, &esp)?;
        Step::Enroll.start(&mut log, &mut observer)?;
        signed.enroll()?;
    }
    Step::Nvram.start(&mut log, &mut observer)?;
    firmware::register(&config.branding.name, &layout.esp)?;
    Step::Cleanup.start(&mut log, &mut observer)?;
    sync();
    mounts.cleanup()
}

fn install_image(
    log: &mut Log,
    bootc: &Path,
    config: &Config,
    image: &VerifiedImage<'_>,
    swap: Option<uuid::Uuid>,
    progress: impl FnMut(u64),
) -> Result<()> {
    let scratch_parent = Path::new(TARGET).join("var/tmp");
    fs::create_dir_all(&scratch_parent)?;
    let scratch = system::tempdir(&scratch_parent, "puu-bootc-")?;
    let mut binds = Mounts::default();
    binds.bind(scratch.as_path(), Path::new(VAR_TMP))?;
    let storage_config = scratch.join("bootc-storage.conf");
    let graphroot = scratch.join("containers/storage");
    let runroot = "/run/containers/storage";
    fs::create_dir_all(&graphroot)?;
    fs::create_dir_all(runroot)?;
    system::write_text(
        &storage_config,
        &format!(
            "[storage]\ndriver = \"overlay\"\ngraphroot = \"{}\"\nrunroot = \"{runroot}\"\n",
            graphroot.display()
        ),
        0o644,
    )?;
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(BOOTC_CHILD)
        .arg(bootc)
        .args(["install", "to-filesystem"])
        .env("CONTAINERS_STORAGE_CONF", storage_config)
        .env("TMPDIR", VAR_TMP);
    if let Some(source) = image.source.as_deref() {
        command.args(["--source-imgref", source]);
    }
    if image.enforce_policy {
        command.arg("--enforce-container-sigpolicy");
    }
    command.args([
        "--target-imgref",
        image.target,
        "--skip-fetch-check",
        "--bootloader",
        "systemd",
        "--composefs-backend",
        "--allow-missing-verity",
        "--skip-finalize",
    ]);
    if let Some(swap) = swap {
        command.args([
            "--karg",
            &format!("resume=UUID={swap}"),
            "--karg",
            "systemd.zram=0",
        ]);
    }
    for arg in config
        .kernel_args
        .iter()
        .chain(config.serial_console.get(std::env::consts::ARCH))
    {
        command.args(["--karg", arg]);
    }
    run_bootc_deploy(
        log,
        command.arg(TARGET),
        Path::new(TARGET),
        image.estimated_bytes,
        progress,
    )
    .context("bootc install to-filesystem")?;
    binds.cleanup()?;
    fs::remove_dir_all(scratch.as_path()).context("remove bootc scratch directory")?;
    Ok(())
}

fn run_bootc_deploy(
    log: &mut Log,
    command: &mut Command,
    target: &Path,
    estimated_bytes: Option<NonZeroU64>,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    let mut estimate = None;
    if let Some(bytes) = estimated_bytes {
        match target_free_bytes(target) {
            Ok(free) => estimate = Some((free, bytes)),
            Err(error) => log.line(&format!("Cannot estimate bootc progress: {error}"))?,
        }
    }
    let mut heartbeat = Duration::ZERO;
    let mut peak = 0;
    log.run_monitored(command, |log, elapsed| {
        if elapsed - heartbeat >= HEARTBEAT {
            log.line(&format!(
                "bootc install still running; deploying image ({}s elapsed)",
                elapsed.as_secs()
            ))?;
            heartbeat = elapsed;
        }
        if let Some((before, total)) = estimate {
            match target_free_bytes(target) {
                Ok(free) => {
                    let used = u128::from(before.saturating_sub(free));
                    let percent = (used * 100 / u128::from(total.get())).min(98) as u64;
                    if percent > peak {
                        peak = percent;
                        progress(peak);
                    }
                }
                Err(error) => {
                    log.line(&format!("Cannot estimate bootc progress: {error}"))?;
                    estimate = None;
                }
            }
        }
        Ok(())
    })
}

fn target_free_bytes(target: &Path) -> nix::Result<u64> {
    let fs = statvfs(target)?;
    Ok(fs.blocks_available().saturating_mul(fs.fragment_size()))
}

pub(crate) fn bootc_child(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let program = args.next().context("missing bootc binary")?;
    ensure!(
        Path::new(&program).is_absolute()
            && Path::new(&program).file_name() == Some(OsStr::new("bootc")),
        "invalid bootc binary"
    );
    unshare(CloneFlags::CLONE_NEWPID | CloneFlags::CLONE_NEWNS)
        .context("create bootc PID and mount namespace")?;
    system::make_mounts_private()?;
    let mut command = Command::new(program);
    command.args(args);
    // SAFETY: this callback only sets the session and mounts /proc via libc before exec.
    unsafe {
        command.pre_exec(|| {
            setsid()?;
            mount(
                Some(c"proc"),
                c"/proc",
                Some(c"proc"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
                None::<&std::ffi::CStr>,
            )?;
            Ok(())
        });
    }
    let status = command.status().context("start bootc as namespace PID 1")?;
    ensure!(status.success(), "bootc failed ({status})");
    Ok(())
}

fn resolve_deployment(mounts: &mut Mounts, log: &mut Log, bootc: &Path) -> Result<&'static Path> {
    let target = Path::new(TARGET);
    let parent = target.join("state/deploy");
    let mut entries =
        fs::read_dir(&parent).with_context(|| format!("read {}", parent.display()))?;
    let entry = entries
        .next()
        .transpose()?
        .context("no Composefs deployment")?;
    ensure!(
        entries.next().transpose()?.is_none(),
        "expected one fresh Composefs deployment"
    );
    let name = entry.file_name();
    let id = name.to_str().context("invalid Composefs deployment ID")?;
    ensure!(
        id.len() == 128
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && entry.file_type()?.is_dir(),
        "invalid Composefs deployment {id}"
    );
    let state = entry.path();
    ensure!(
        state.join("etc").symlink_metadata()?.is_dir(),
        "invalid Composefs /etc state"
    );
    ensure!(
        state
            .join(format!("{id}.origin"))
            .symlink_metadata()?
            .is_file(),
        "invalid Composefs origin"
    );
    let var = state.join("var").canonicalize()?;
    let shared = target.join("state/os/default/var").canonicalize()?;
    ensure!(
        var == shared && var.starts_with(target),
        "unexpected Composefs /var state"
    );
    let root = Path::new(DEPLOYMENT);
    fs::create_dir_all(root)?;
    log.run(
        Command::new(bootc)
            .args(["internals", "cfs", "--repo"])
            .arg(target.join("composefs"))
            .args(["mount", "--fuse", "no", id])
            .arg(root),
    )?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    ensure!(
        mountinfo
            .lines()
            .any(|line| line.split_ascii_whitespace().nth(4) == Some(DEPLOYMENT)),
        "bootc did not mount Composefs at {DEPLOYMENT}"
    );
    mounts.record(root);
    for dir in ["etc", "var"] {
        ensure!(
            root.join(dir).symlink_metadata()?.is_dir(),
            "image /{dir} is not a directory"
        );
    }
    mounts.bind(&state.join("etc"), &root.join("etc"))?;
    mounts.bind(&var, &root.join("var"))?;
    Ok(root)
}

fn configure_mounts(etc: &Path, layout: &Layout) -> Result<()> {
    let fstab = etc.join("fstab");
    let existing = match File::open(&fstab) {
        Ok(file) => Some(BufReader::new(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("open target fstab"),
    };
    system::write_file(&fstab, 0o644, |out| {
        if let Some(mut reader) = existing {
            let mut line = String::new();
            while reader.read_line(&mut line).context("read target fstab")? != 0 {
                let mut fields = line.split_ascii_whitespace();
                let source = fields.next();
                let mountpoint = fields.next();
                let filesystem = fields.next();
                let managed = source.is_some_and(|field| !field.starts_with('#'))
                    && (matches!(mountpoint, Some("/" | "/boot" | "/home" | "/var/home"))
                        || filesystem == Some("swap"));
                if !managed {
                    out.write_all(line.as_bytes())?;
                    if !line.ends_with('\n') {
                        writeln!(out)?;
                    }
                }
                line.clear();
            }
        }
        writeln!(
            out,
            "PARTUUID={} /boot vfat {ESP_MOUNT_OPTIONS},noexec,nosuid,nodev 0 2",
            layout.esp.part_uuid,
        )?;
        if let Some(swap) = &layout.swap {
            writeln!(out, "UUID={} none swap defaults 0 0", swap.fs_uuid)?;
        }
        Ok(())
    })?;
    let zram = checked_path(
        etc,
        Path::new("systemd/zram-generator.conf.d/99-puu-install.conf"),
    )?;
    if layout.swap.is_some() {
        system::remove_file(&zram)
    } else {
        system::write_text(
            &zram,
            "[zram0]\nzram-size = ceil(ram / 1024 + (ram / 1024) ^ 0.5) * 1024\n",
            0o644,
        )
    }
}

fn firstboot(deployment: &Path, config: &Config) -> Result<()> {
    let identity = &config.identity;
    let zone = Path::new("usr/share/zoneinfo").join(&identity.timezone);
    ensure!(
        deployment.join(&zone).is_file(),
        "timezone {} not found in target image",
        identity.timezone
    );
    let etc = deployment.join("etc");
    system::write_text(
        &etc.join("hostname"),
        &format!("{}\n", identity.hostname),
        0o644,
    )?;
    for (name, key, value) in [
        ("locale.conf", "LANG", &identity.locale),
        ("vconsole.conf", "KEYMAP", &identity.keymap),
    ] {
        if !value.is_empty() {
            system::write_text(&etc.join(name), &format!("{key}={value}\n"), 0o644)?;
        }
    }
    replace_link(&Path::new("..").join(zone), &etc.join("localtime"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Homed<'a> {
    user_name: &'a str,
    real_name: &'a str,
    shell: &'a str,
    member_of: &'a [String],
    home_directory: String,
    image_path: String,
    storage: HomeStorage,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_session_launcher: Option<&'a str>,
    enforce_password_policy: bool,
    secret: Secret<'a>,
    privileged: Privileged<'a>,
}

#[derive(Serialize)]
struct Secret<'a> {
    password: [&'a str; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Privileged<'a> {
    hashed_password: [&'a str; 1],
}

fn stage_homed(deployment: &Path, config: &Config, options: &Options) -> Result<()> {
    let name = &options.username;
    let password = options.password.as_str();
    let hash = password::hash(password).context("hash homed password")?;
    let record = Homed {
        user_name: name,
        real_name: name,
        shell: options.shell,
        member_of: &config.homed.groups,
        home_directory: format!("/var/home/{name}"),
        image_path: format!("/var/home/{name}.homedir"),
        storage: options.root_fs.home_storage(),
        preferred_session_launcher: config.homed.session_launcher.as_deref(),
        enforce_password_policy: false,
        secret: Secret {
            password: [password],
        },
        privileged: Privileged {
            hashed_password: [&hash],
        },
    };
    let path = checked_path(
        &deployment.join("var"),
        config.homed.identity_path.strip_prefix("/var")?,
    )?;
    system::write_file(&path, 0o600, |file| {
        Ok(serde_json::to_writer_pretty(file, &record)?)
    })
}

fn stage_k3s(deployment: &Path, config: &Cluster) -> Result<()> {
    let defaults = checked_path(
        &deployment.join("usr"),
        Path::new("lib/systemd/system/k3s.service.env"),
    )?;
    let metadata = defaults.symlink_metadata()?;
    ensure!(metadata.is_file(), "expected regular k3s image defaults");
    ensure!(
        metadata.len() <= 1024 * 1024,
        "k3s image defaults are too large"
    );
    let defaults = fs::read_to_string(defaults)?;
    let etc = deployment.join("etc");
    let cluster = checked_path(&etc, Path::new("rancher/k3s/cluster.env"))?;
    let service = checked_path(&etc, Path::new("systemd/system/k3s.service.env"))?;
    let dir = cluster.parent().context("k3s environment has no parent")?;
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let current = match cluster.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file() && meta.len() <= 1024 * 1024,
                "invalid existing k3s environment"
            );
            Some(Zeroizing::new(fs::read_to_string(&cluster)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("inspect existing k3s environment"),
    };
    system::write_file(&cluster, 0o600, |out| {
        let node_name = match config {
            Cluster::Server { node_name } => {
                out.write_all(defaults.as_bytes())?;
                if !defaults.is_empty() && !defaults.ends_with('\n') {
                    writeln!(out)?;
                }
                Some(node_name.as_str())
            }
            Cluster::Agent {
                server_url,
                token,
                node_name,
            } => {
                let path = defaults
                    .lines()
                    .rev()
                    .find_map(|line| line.trim_start().strip_prefix("PATH="))
                    .context("k3s image defaults require PATH")?;
                ensure!(
                    !path.trim().is_empty() && !path.contains('\0'),
                    "invalid k3s PATH"
                );
                writeln!(out, "PATH={path}")?;
                write_assignment(out, "K3S_EXEC", "agent")?;
                write_assignment(out, "K3S_URL", server_url)?;
                write_assignment(out, "K3S_TOKEN", token)?;
                node_name.as_deref()
            }
        };
        if let Some(name) = node_name {
            write_assignment(out, "K3S_NODE_NAME", name)?;
        }
        Ok(())
    })?;
    if let Err(error) = replace_link(Path::new("/etc/rancher/k3s/cluster.env"), &service) {
        let restore = match current {
            Some(previous) => system::write_text(&cluster, &previous, 0o600),
            None => system::remove_file(&cluster),
        };
        if let Err(restore) = restore {
            return Err(error).context(format!("restore previous k3s environment: {restore:#}"));
        }
        return Err(error);
    }
    Ok(())
}

fn write_assignment(out: &mut File, key: &str, value: &str) -> Result<()> {
    ensure!(
        !value.chars().any(char::is_control),
        "invalid control character in {key}"
    );
    write!(out, "{key}=\"")?;
    for part in value.split_inclusive(['\\', '"', '$', '`']) {
        let tail = part.as_bytes().last();
        if matches!(tail, Some(b'\\' | b'"' | b'$' | b'`')) {
            let (literal, escape) = part.split_at(part.len() - 1);
            write!(out, "{literal}\\{escape}")?;
        } else {
            out.write_all(part.as_bytes())?;
        }
    }
    Ok(writeln!(out, "\"")?)
}

fn replace_link(source: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("symlink has no parent")?;
    fs::create_dir_all(parent)?;
    let temp = system::tempdir(parent, ".puu-")?;
    let link = temp.join("link");
    symlink(source, &link)?;
    fs::rename(link, target).with_context(|| format!("replace {}", target.display()))?;
    Ok(())
}

fn checked_path(base: &Path, relative: &Path) -> Result<PathBuf> {
    let parent = relative.parent().context("missing target directory")?;
    let name = relative.file_name().context("missing target file name")?;
    Ok(system::checked_dir(base, parent)?.join(name))
}

fn seed_store(log: &mut Log, root: &Path, seed: &Seed, copy_live_store: bool) -> Result<()> {
    if copy_live_store && let Some(source) = &seed.live_store {
        match source.metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "not a live store directory: {}",
                    source.display()
                );
                let target =
                    system::checked_dir(&root.join("var"), seed.target.strip_prefix("/var")?)?;
                return copy_tree(source, &target);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", source.display()));
            }
        }
    }
    if let Some(manifest) = &seed.manifest_path {
        let manifest = checked_path(root, manifest.strip_prefix("/")?)?;
        let file = match File::open(&manifest) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("open {}", manifest.display()));
            }
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            if reader
                .read_line(&mut line)
                .with_context(|| format!("read {}", manifest.display()))?
                == 0
            {
                return Ok(());
            }
            let entry = line.split_once('#').map_or(line.as_str(), |(text, _)| text);
            if !entry.trim().is_empty() {
                break;
            }
            line.clear();
        }
    }
    let Some(helper) = &seed.sync_helper else {
        return Ok(());
    };
    if !checked_path(root, helper.strip_prefix("/")?)?.is_file() {
        return Ok(());
    }
    let mut mounts = Mounts::default();
    mounts.mount(
        Path::new("tmpfs"),
        &root.join("tmp"),
        Some("tmpfs"),
        MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=1777"),
    )?;
    for name in ["/proc", "/sys", "/dev", "/run"] {
        mounts.bind(Path::new(name), &root.join(name.trim_start_matches('/')))?;
    }
    let root = std::ffi::CString::new(root.as_os_str().as_encoded_bytes())?;
    let mut command = Command::new(helper);
    // SAFETY: the pre-exec callback uses only libc's setsid, chroot and chdir; paths are prepared in the parent.
    unsafe {
        command.pre_exec(move || {
            setsid()?;
            chroot(root.as_c_str())?;
            chdir(c"/")?;
            Ok(())
        });
    }
    log.run(&mut command)?;
    mounts.cleanup()
}

fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    let source = source.canonicalize()?;
    ensure!(
        !target.starts_with(&source) && !source.starts_with(target),
        "store source and target overlap"
    );
    let mut hard_links = BTreeMap::new();
    fs::create_dir_all(target)?;
    let mut directories = vec![(target.to_owned(), source.metadata()?.permissions())];
    for entry in WalkDir::new(&source).min_depth(1) {
        let entry = entry?;
        // WalkDir is depth-first: restore each directory as soon as we leave it.
        for (path, permissions) in directories.drain(entry.depth()..).rev() {
            fs::set_permissions(path, permissions)?;
        }
        let destination = target.join(entry.path().strip_prefix(&source)?);
        let meta = entry.metadata()?;
        if meta.is_dir() {
            match fs::create_dir(&destination) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    ensure!(
                        destination.symlink_metadata()?.is_dir(),
                        "not a directory: {}",
                        destination.display()
                    );
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("create {}", destination.display()));
                }
            }
            directories.push((destination, meta.permissions()));
            continue;
        }
        ensure!(
            meta.is_symlink() || meta.is_file(),
            "unsupported store entry {}",
            entry.path().display()
        );
        system::remove_file(&destination)?;
        if meta.is_symlink() {
            symlink(fs::read_link(entry.path())?, destination)?;
        } else {
            if meta.nlink() > 1 {
                match hard_links.entry((meta.dev(), meta.ino())) {
                    Entry::Occupied(mut first) => {
                        let (path, remaining) = first.get_mut();
                        fs::hard_link(&*path, destination)?;
                        *remaining -= 1;
                        if *remaining == 0 {
                            first.remove();
                        }
                        continue;
                    }
                    Entry::Vacant(slot) => {
                        slot.insert((destination.clone(), meta.nlink() - 1));
                    }
                }
            }
            fs::copy(entry.path(), destination)?;
        }
    }
    for (path, permissions) in directories.into_iter().rev() {
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}
