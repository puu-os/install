// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::borrow::Cow;
use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::num::NonZeroU64;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use nix::mount::MsFlags;
use nix::sys::stat::makedev;
use openssl::sha::sha256;
use serde::Deserialize;

use crate::host::linux::config::{Edition, Image, image_ref, parse_digest};
use crate::host::linux::system::{self, Log, Mounts, TempDir};

const MAX_MANIFEST: u64 = 64 * 1024 * 1024;
const OFFLINE_SOURCE: &str = "For offline installation, pass a trusted OCI archive with --source-image and configure image.expectedDigest";

pub(crate) struct ImageSource {
    source: Source,
    pub(crate) copy_live_stores: bool,
    pub(crate) target: String,
    pub(crate) version: Option<String>,
}

enum Source {
    Local(LocalImage),
    Registry(RegistryImage),
    Container,
}

struct RegistryImage {
    reference: String,
    digest: [u8; 32],
    enforce_policy: bool,
}

struct LocalImage {
    path: PathBuf,
    reference: String,
    format: LocalFormat,
}

enum LocalFormat {
    Directory,
    Archive(Option<String>),
}

pub(crate) struct VerifiedImage<'a> {
    pub(crate) source: Option<Cow<'a, str>>,
    pub(crate) target: &'a str,
    pub(crate) estimated_bytes: Option<NonZeroU64>,
    pub(crate) enforce_policy: bool,
    _staged: Option<TempDir>,
}

#[derive(Deserialize)]
struct HostStatus {
    status: Deployments,
}

#[derive(Deserialize)]
struct Deployments {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    booted: Option<Deployment>,
}

#[derive(Deserialize)]
struct Deployment {
    image: Option<BootedImage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BootedImage {
    image: RegistryReference,
    image_digest: String,
    version: Option<String>,
}

#[derive(Deserialize)]
struct RegistryReference {
    image: String,
    transport: String,
    signature: Option<Signature>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Signature {
    OstreeRemote(serde::de::IgnoredAny),
    ContainerPolicy,
    Insecure,
}

#[derive(Default, Deserialize)]
struct Sidecar {
    target_imgref: Option<String>,
    version: Option<String>,
    imgref: Option<String>,
}

#[derive(Deserialize)]
struct Index {
    manifests: Vec<Descriptor>,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    #[serde(default)]
    annotations: Annotations,
}

#[derive(Default, Deserialize)]
struct Annotations {
    #[serde(rename = "org.opencontainers.image.ref.name")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    size: Option<u64>,
}

impl ImageSource {
    pub(crate) fn discover(
        config: &Image,
        given: Option<PathBuf>,
        mounts: &mut Mounts,
    ) -> Result<Self> {
        let container = in_container();
        let live = in_live_environment();
        let path = match given {
            Some(path) => Some(path),
            None => default_source(config, mounts, container)?,
        };
        if let Some(path) = path {
            let path = path
                .canonicalize()
                .with_context(|| format!("find source image {}", path.display()))?;
            return Self::local(config.target_img_ref.as_deref(), path, live || container);
        }
        if container {
            let target = config
                .target_img_ref
                .clone()
                .context("set image.targetImgRef for a container install")?;
            return Ok(Self {
                source: Source::Container,
                copy_live_stores: true,
                target,
                version: None,
            });
        }
        if live {
            anyhow::bail!("no local image found on the live system. {OFFLINE_SOURCE}");
        }
        Self::booted(config).context(OFFLINE_SOURCE)
    }

    pub(crate) fn bundled(config: &Image, edition: &Edition) -> Result<Self> {
        let path = config
            .source_mount
            .join(&edition.directory)
            .join("image.tar");
        let archive = path
            .canonicalize()
            .with_context(|| format!("find source image {}", path.display()))?;
        ensure!(
            archive == path && archive.is_file(),
            "{} must be a regular archive without symlinks",
            path.display()
        );
        let image = Self::local(
            Some(&edition.target_img_ref),
            archive,
            in_live_environment() || in_container(),
        )?;
        ensure!(
            image.target == edition.target_img_ref,
            "image.manifest target_imgref does not match {}",
            edition.name
        );
        Ok(image)
    }

    fn local(target: Option<&str>, path: PathBuf, copy_live_stores: bool) -> Result<Self> {
        let sidecar = path.with_file_name("image.manifest");
        let sidecar = match File::open(&sidecar) {
            Ok(file) => serde_json::from_slice::<Sidecar>(&read_manifest(file)?)
                .with_context(|| format!("parse {}", sidecar.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Sidecar::default(),
            Err(error) => return Err(error).with_context(|| format!("open {}", sidecar.display())),
        };
        let target = sidecar.target_imgref.or_else(|| target.map(str::to_owned))
            .context("no target image reference: set image.targetImgRef or target_imgref in image.manifest")?;
        image_ref(&target)?;
        Ok(Self {
            source: Source::Local(LocalImage::new(path, sidecar.imgref)?),
            copy_live_stores,
            target,
            version: sidecar.version.filter(|v| !v.is_empty()),
        })
    }

    fn booted(config: &Image) -> Result<Self> {
        let booted = booted_deployment()?
            .context("no local source or booted bootc deployment found")?
            .image
            .context("booted deployment has no container image")?;
        let tracking = booted.image;
        ensure!(
            tracking.transport == "registry",
            "booted image is not from a registry"
        );
        ensure!(
            !matches!(tracking.signature, Some(Signature::OstreeRemote(_))),
            "booted image requires an unsupported OSTree remote verification policy"
        );
        let digest = parse_digest(&booted.image_digest).context("invalid booted image digest")?;
        let (tagged, pinned) = tracking
            .image
            .split_once('@')
            .map_or((tracking.image.as_str(), None), |(name, digest)| {
                (name, Some(digest))
            });
        if let Some(pinned) = pinned {
            ensure!(
                parse_digest(pinned)? == digest,
                "booted reference and manifest digest disagree"
            );
        }
        let (registry, name) = tagged
            .rsplit_once('/')
            .context("booted image has no registry repository")?;
        let name = name.split_once(':').map_or(name, |(name, _)| name);
        let repo = format!("{registry}/{name}");
        registry_reference(&repo)?;
        let reference = format!("{repo}@sha256:{}", hex::encode(digest));
        let target = if pinned.is_none() {
            tracking.image
        } else {
            config.target_img_ref.clone().context("booted reference is pinned; set image.targetImgRef to an update tracking reference")?
        };
        registry_reference(&target)?;
        ensure!(
            !target.contains('@'),
            "update tracking reference must not be pinned by digest"
        );
        Ok(Self {
            source: Source::Registry(RegistryImage {
                reference,
                digest,
                enforce_policy: matches!(tracking.signature, Some(Signature::ContainerPolicy)),
            }),
            copy_live_stores: false,
            target,
            version: booted.version,
        })
    }

    pub(crate) fn local_path(&self) -> Option<&Path> {
        match &self.source {
            Source::Local(image) => Some(&image.path),
            _ => None,
        }
    }

    pub(crate) fn display_reference(&self) -> &str {
        match &self.source {
            Source::Registry(image) => &image.reference,
            _ => &self.target,
        }
    }

    pub(crate) fn verify(&self, config: &Image, log: &mut Log) -> Result<VerifiedImage<'_>> {
        let mut verified = VerifiedImage {
            source: None,
            target: &self.target,
            estimated_bytes: None,
            enforce_policy: false,
            _staged: None,
        };
        match &self.source {
            Source::Local(image) => {
                verified.estimated_bytes = image.verify(config)?;
                verified.source = Some(Cow::Borrowed(&image.reference));
            }
            Source::Registry(image) => {
                let (staged, reference, estimate) = image.stage(log).context(OFFLINE_SOURCE)?;
                verified.source = Some(Cow::Owned(reference));
                verified.estimated_bytes = estimate;
                verified.enforce_policy = image.enforce_policy;
                verified._staged = Some(staged);
            }
            Source::Container => (),
        }
        Ok(verified)
    }
}

impl RegistryImage {
    fn stage(&self, log: &mut Log) -> Result<(TempDir, String, Option<NonZeroU64>)> {
        let skopeo = system::resolve_program("skopeo")?;
        let policy = containers_policy_path()?;
        if self.enforce_policy {
            let raw = read_manifest(File::open(&policy)?)?;
            let policy: ContainerPolicy =
                serde_json::from_slice(&raw).context("parse containers policy")?;
            ensure!(
                !matches!(policy.default.as_slice(), [rule] if rule.kind == "insecureAcceptAnything"),
                "booted image requires an explicit trust policy; containers policy accepts unsigned images by default"
            );
        }
        // Unlike `inspect`, `copy` checks the configured containers signature policy.
        // Install from the private copy so the registry is not fetched again after commit.
        let staged = system::tempdir(Path::new("/var/cache"), "puu-install-")?;
        let dest = format!("dir:{}", staged.display());
        log.line(&format!("Fetch and verify {}", self.reference))?;
        log.run(Command::new(skopeo).arg("--policy").arg(policy).args([
            "copy",
            "--preserve-digests",
            &format!("docker://{}", self.reference),
            &dest,
        ]))?;
        let manifest = read_manifest(File::open(staged.join("manifest.json"))?)?;
        ensure!(
            sha256(&manifest) == self.digest,
            "downloaded manifest does not match the booted digest"
        );
        let estimate = estimated_install_bytes(0, &manifest);
        Ok((staged, dest, estimate))
    }
}

#[derive(Deserialize)]
struct ContainerPolicy {
    default: Vec<PolicyRule>,
}

#[derive(Deserialize)]
struct PolicyRule {
    #[serde(rename = "type")]
    kind: String,
}

fn containers_policy_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CONTAINERS_POLICY_JSON").filter(|path| !path.is_empty()) {
        return Ok(path.into());
    }
    let user_config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    for path in user_config
        .into_iter()
        .map(|dir| dir.join("containers/policy.json"))
        .chain([
            PathBuf::from("/etc/containers/policy.json"),
            PathBuf::from("/usr/share/containers/policy.json"),
        ])
    {
        if entry_exists(&path).with_context(|| format!("inspect {}", path.display()))? {
            return Ok(path);
        }
    }
    anyhow::bail!("no configured containers image policy.json")
}

fn registry_reference(reference: &str) -> Result<()> {
    image_ref(reference)?;
    ensure!(
        reference.contains('/') && !reference.contains("://"),
        "expected a registry image reference, got {reference:?}"
    );
    Ok(())
}

fn in_container() -> bool {
    Path::new("/run/.containerenv").exists()
        || Path::new("/.dockerenv").exists()
        || std::env::var_os("container").is_some_and(|value| !value.is_empty())
}

fn in_live_environment() -> bool {
    std::fs::read_to_string("/proc/cmdline").is_ok_and(|cmdline| {
        cmdline
            .split_ascii_whitespace()
            .any(|arg| matches!(arg, "puu.live" | "boot=live") || arg.starts_with("root=live:"))
    })
}

fn booted_deployment() -> Result<Option<Deployment>> {
    let output = Command::new(system::resolve_program("bootc")?)
        .args(["status", "--json", "--format-version=1"])
        .output()
        .context("run bootc status")?;
    ensure!(
        output.status.success(),
        "bootc status failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let status: HostStatus =
        serde_json::from_slice(&output.stdout).context("parse bootc status")?;
    Ok(status.status.booted)
}

impl LocalImage {
    fn new(path: PathBuf, name: Option<String>) -> Result<Self> {
        let path_text = path.to_str().context("source image path is not UTF-8")?;
        let metadata = path.metadata()?;
        let (reference, format) = if metadata.is_dir() {
            (format!("dir:{path_text}"), LocalFormat::Directory)
        } else {
            ensure!(
                metadata.is_file(),
                "source image is not a regular file or directory"
            );
            let name = name
                .map(|name| match name.strip_prefix("oci:") {
                    Some(stripped) => stripped.to_owned(),
                    None => name,
                })
                .filter(|name| !name.is_empty());
            let reference = match &name {
                Some(name) => format!("oci-archive:{path_text}:{name}"),
                None => format!("oci-archive:{path_text}"),
            };
            (reference, LocalFormat::Archive(name))
        };
        image_ref(&reference)?;
        Ok(Self {
            path,
            reference,
            format,
        })
    }

    fn verify(&self, config: &Image) -> Result<Option<NonZeroU64>> {
        let expected = config
            .expected_digest
            .context("image.expectedDigest is required for a local source")?;
        let (raw, archive_size) = self
            .manifest(expected)
            .with_context(|| format!("read image manifest from {}", self.path.display()))?;
        let actual = sha256(&raw);
        ensure!(
            actual == expected,
            "image manifest digest mismatch: expected sha256:{}, got sha256:{}",
            hex::encode(expected),
            hex::encode(actual)
        );
        Ok(estimated_install_bytes(archive_size, &raw))
    }

    fn manifest(&self, expected: [u8; 32]) -> Result<(Vec<u8>, u64)> {
        match &self.format {
            LocalFormat::Directory => {
                let manifest = File::open(self.path.join("manifest.json"))?;
                Ok((read_manifest(manifest)?, 0))
            }
            LocalFormat::Archive(name) => {
                let mut file = File::open(&self.path)?;
                let metadata = file.metadata()?;
                ensure!(
                    metadata.is_file(),
                    "source archive is no longer a regular file"
                );
                let raw = archive_manifest(&mut file, name.as_deref(), expected)?;
                Ok((raw, metadata.len()))
            }
        }
    }
}

fn estimated_install_bytes(archive_size: u64, raw: &[u8]) -> Option<NonZeroU64> {
    let manifest: Manifest = serde_json::from_slice(raw).ok()?;
    let layers = manifest
        .layers
        .into_iter()
        .filter_map(|layer| layer.size)
        .try_fold(0_u64, u64::checked_add)?;
    if layers == 0 {
        return None;
    }
    NonZeroU64::new(layers.checked_add(archive_size)?)
}

fn default_source(config: &Image, mounts: &mut Mounts, container: bool) -> Result<Option<PathBuf>> {
    let path = config.source_mount.join("image.tar");
    if entry_exists(&path).with_context(|| format!("inspect {}", path.display()))? {
        return Ok(Some(path));
    }
    let Some(label) = config.source_label.as_ref().filter(|_| !container) else {
        return Ok(None);
    };
    let link = Path::new("/dev/disk/by-label").join(udev_label(label)?);
    if !entry_exists(&link).with_context(|| format!("find filesystem labelled {label:?}"))? {
        return Ok(None);
    }
    let device = link
        .canonicalize()
        .with_context(|| format!("resolve filesystem labelled {label:?}"))?;
    let metadata = device
        .metadata()
        .with_context(|| format!("inspect {}", device.display()))?;
    ensure!(
        metadata.file_type().is_block_device(),
        "{} is not a block device",
        device.display()
    );
    let devices = blockdev::get_devices().context("read block device metadata")?;
    let kind = devices
        .iter_all()
        .find(|entry| {
            let id = entry.maj_min;
            makedev(id.major.into(), id.minor.into()) == metadata.rdev()
        })
        .and_then(|entry| entry.fstype.as_deref())
        .with_context(|| {
            format!(
                "udev did not identify the filesystem on {}",
                device.display()
            )
        })?;
    mounts.mount(
        &device,
        &config.source_mount,
        Some(kind),
        MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None,
    )?;
    ensure!(path.is_file(), "payload has no {}", path.display());
    Ok(Some(path))
}

fn entry_exists(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn udev_label(label: &str) -> Result<String> {
    let mut encoded = String::with_capacity(label.len());
    for byte in label.bytes() {
        if byte.is_ascii_alphanumeric() || b"#+-.:=@_".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "\\x{byte:02x}")?;
        }
    }
    Ok(encoded)
}

fn read_manifest(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "manifest exceeds {MAX_MANIFEST} bytes"
    );
    Ok(bytes)
}

fn read_entry(file: &mut File, wanted: &Path) -> Result<Option<Vec<u8>>> {
    file.rewind()?;
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries_with_seek()? {
        let entry = entry?;
        let entry_path = entry.path()?;
        if entry_path.strip_prefix(".").unwrap_or(&entry_path) == wanted {
            ensure!(
                entry.header().entry_type().is_file(),
                "archive entry {} is not a file",
                wanted.display()
            );
            ensure!(
                entry.size() <= MAX_MANIFEST,
                "manifest exceeds {MAX_MANIFEST} bytes"
            );
            return read_manifest(entry).map(Some);
        }
    }
    Ok(None)
}

fn archive_manifest(source: &mut File, name: Option<&str>, expected: [u8; 32]) -> Result<Vec<u8>> {
    let Some(index) = read_entry(source, Path::new("index.json"))? else {
        ensure!(
            name.is_none(),
            "named OCI archive image requires index.json"
        );
        return read_entry(source, Path::new("manifest.json"))?
            .context("archive has neither index.json nor manifest.json");
    };
    let path = manifest_path(&index, name, expected)?;
    drop(index);
    read_entry(source, &path)?.with_context(|| format!("missing {}", path.display()))
}

// Release the index and its descriptors before loading the manifest blob.
fn manifest_path(index: &[u8], name: Option<&str>, expected: [u8; 32]) -> Result<PathBuf> {
    let index: Index = serde_json::from_slice(index).context("parse OCI index.json")?;
    let manifest = match name {
        Some(name) => index
            .manifests
            .iter()
            .find(|desc| desc.annotations.name.as_deref() == Some(name))
            .with_context(|| format!("OCI index has no image named {name:?}"))?,
        None => index
            .manifests
            .first()
            .context("OCI index has no manifests")?,
    };
    ensure!(
        parse_digest(&manifest.digest)? == expected,
        "OCI index digest {} does not match expected sha256:{}",
        manifest.digest,
        hex::encode(expected)
    );
    let hex = manifest
        .digest
        .strip_prefix("sha256:")
        .context("invalid OCI digest")?;
    Ok(Path::new("blobs/sha256").join(hex))
}
