// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::num::NonZeroU64;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use nix::mount::MsFlags;
use nix::sys::stat::makedev;
use openssl::sha::sha256;
use serde::Deserialize;

use crate::config::{Image, image_ref, parse_digest};
use crate::system::Mounts;

const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

pub(crate) struct ImageSource {
    local: Option<LocalImage>,
    pub(crate) target: String,
    pub(crate) version: Option<String>,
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
    pub(crate) source: Option<&'a str>,
    pub(crate) target: &'a str,
    pub(crate) estimated_bytes: Option<NonZeroU64>,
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
        let path = match given {
            Some(path) => {
                let path = path
                    .canonicalize()
                    .with_context(|| format!("find source image {}", path.display()))?;
                Some(path)
            }
            None => default_source(config, mounts)?,
        };
        let sidecar = if let Some(path) = path.as_deref() {
            let sidecar = path.with_file_name("image.manifest");
            match File::open(&sidecar) {
                Ok(file) => serde_json::from_slice::<Sidecar>(&read_manifest(file)?)
                    .with_context(|| format!("parse {}", sidecar.display()))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Sidecar::default(),
                Err(error) => {
                    return Err(error).with_context(|| format!("open {}", sidecar.display()));
                }
            }
        } else {
            Sidecar::default()
        };
        let target = sidecar.target_imgref.or_else(|| config.target_img_ref.clone())
            .context("no target image reference: set image.targetImgRef or target_imgref in image.manifest")?;
        image_ref(&target)?;
        let local = path
            .map(|path| LocalImage::new(path, sidecar.imgref))
            .transpose()?;
        Ok(Self {
            local,
            target,
            version: sidecar.version.filter(|v| !v.is_empty()),
        })
    }

    pub(crate) fn local_path(&self) -> Option<&Path> {
        self.local.as_ref().map(|image| image.path.as_path())
    }

    pub(crate) fn verify(&self, config: &Image) -> Result<VerifiedImage<'_>> {
        let estimated_bytes = self
            .local
            .as_ref()
            .map(|source| source.verify(config))
            .transpose()?
            .flatten();
        Ok(VerifiedImage {
            source: self.local.as_ref().map(|local| local.reference.as_str()),
            target: &self.target,
            estimated_bytes,
        })
    }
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

fn default_source(config: &Image, mounts: &mut Mounts) -> Result<Option<PathBuf>> {
    let path = config.source_mount.join("image.tar");
    if path.is_file() {
        return Ok(Some(path));
    }
    let label = config
        .source_label
        .as_ref()
        .context("no local image found and image.sourceLabel is disabled")?;
    if Path::new("/run/.containerenv").exists()
        || Path::new("/.dockerenv").exists()
        || std::env::var_os("container").is_some_and(|value| !value.is_empty())
    {
        return Ok(None);
    }
    let device = Path::new("/dev/disk/by-label")
        .join(udev_label(label)?)
        .canonicalize()
        .with_context(|| format!("find filesystem labelled {label:?}"))?;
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
