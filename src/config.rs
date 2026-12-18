// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use path_clean::PathClean;
use serde::{Deserialize, Deserializer, de::Error};

pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const GIB: u64 = 1024 * MIB;

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Config {
    pub(crate) branding: Branding,
    pub(crate) partitions: Partitions,
    pub(crate) labels: Labels,
    pub(crate) image: Image,
    pub(crate) identity: Identity,
    pub(crate) seeds: Vec<Seed>,
    pub(crate) k3s: Option<K3s>,
    pub(crate) homed: Homed,
    pub(crate) kernel_args: Vec<String>,
    pub(crate) serial_console: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Branding {
    pub(crate) name: String,
}

impl Default for Branding {
    fn default() -> Self {
        Self {
            name: "Linux".into(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Partitions {
    #[serde(deserialize_with = "size")]
    pub(crate) efi: u64,
    #[serde(deserialize_with = "size")]
    pub(crate) root_min: u64,
    #[serde(deserialize_with = "size")]
    pub(crate) home: u64,
}

impl Default for Partitions {
    fn default() -> Self {
        Self {
            efi: 512 * MIB,
            root_min: 64 * GIB,
            home: 256 * GIB,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Labels {
    pub(crate) root: String,
    pub(crate) swap: String,
    pub(crate) home: String,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            root: "root".into(),
            swap: "swap".into(),
            home: "home".into(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Image {
    pub(crate) target_img_ref: Option<String>,
    pub(crate) expected_digest: Option<String>,
    pub(crate) source_label: Option<String>,
    pub(crate) source_mount: PathBuf,
}

impl Default for Image {
    fn default() -> Self {
        Self {
            target_img_ref: None,
            expected_digest: None,
            source_label: Some("PAYLOAD".into()),
            source_mount: "/run/puu-install/payload".into(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Identity {
    pub(crate) keymap: String,
    pub(crate) locale: String,
    pub(crate) timezone: String,
    pub(crate) hostname: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            keymap: "us".into(),
            locale: "C.UTF-8".into(),
            timezone: "UTC".into(),
            hostname: "localhost".into(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Seed {
    pub(crate) name: String,
    pub(crate) target: PathBuf,
    pub(crate) live_store: Option<PathBuf>,
    pub(crate) sync_helper: Option<PathBuf>,
    pub(crate) manifest_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    #[default]
    Server,
    Agent,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct K3s {
    pub(crate) role: Role,
    pub(crate) server_url: Option<String>,
    pub(crate) node_name: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Homed {
    pub(crate) groups: Vec<String>,
    pub(crate) identity_path: PathBuf,
    pub(crate) session_launcher: Option<String>,
}

impl Default for Homed {
    fn default() -> Self {
        Self {
            groups: Vec::new(),
            identity_path: "/var/lib/firstboot/homed-identity.json".into(),
            session_launcher: None,
        }
    }
}

impl Config {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        (|| -> Result<Self> {
            const MAX_CONFIG: u64 = 1024 * 1024;
            let mut data = Vec::new();
            File::open(path)?
                .take(MAX_CONFIG + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() as u64 <= MAX_CONFIG,
                "configuration exceeds {MAX_CONFIG} bytes"
            );
            let mut config = serde_norway::from_slice::<Option<Self>>(&data)?.unwrap_or_default();
            config.validate()?;
            Ok(config)
        })()
        .with_context(|| format!("read configuration {}", path.display()))
    }

    pub(crate) fn minimum_bytes(&self) -> Result<u64> {
        let sizes = &self.partitions;
        sizes
            .efi
            .checked_add(sizes.root_min)
            .and_then(|bytes| bytes.checked_add(sizes.home))
            .and_then(|bytes| bytes.checked_add(GIB))
            .context("partition sizes overflow")
    }

    fn validate(&mut self) -> Result<()> {
        self.minimum_bytes()?;
        let brand = &self.branding.name;
        ensure!(
            !brand.is_empty() && brand.chars().all(|c| c <= '\u{ffff}' && !c.is_control()),
            "branding.name must contain only printable Basic Multilingual Plane characters"
        );
        for (field, label, max) in [
            ("labels.root", &self.labels.root, 12),
            ("labels.swap", &self.labels.swap, 15),
            ("labels.home", &self.labels.home, 16),
        ] {
            valid_label(field, label, max)?;
        }
        normalize_optional(&mut self.image.source_label);
        if let Some(label) = &self.image.source_label {
            valid_label("image.sourceLabel", label, 16)?;
        }
        absolute_path("image.sourceMount", &mut self.image.source_mount)?;
        normalize_optional(&mut self.image.target_img_ref);
        if let Some(reference) = &self.image.target_img_ref {
            image_ref(reference)?;
        }
        normalize_optional(&mut self.image.expected_digest);
        if let Some(expected) = &self.image.expected_digest {
            digest_hex(expected)?;
        }
        validate_hostname(&self.identity.hostname)?;
        single_line("identity.keymap", &self.identity.keymap)?;
        single_line("identity.locale", &self.identity.locale)?;
        validate_timezone(&self.identity.timezone)?;
        absolute_path("homed.identityPath", &mut self.homed.identity_path)?;
        under_var("homed.identityPath", &self.homed.identity_path)?;
        for group in &self.homed.groups {
            validate_username(group).context("homed.groups")?;
        }
        normalize_optional(&mut self.homed.session_launcher);
        if let Some(launcher) = &self.homed.session_launcher {
            single_line("homed.sessionLauncher", launcher)?;
        }
        for (index, seed) in self.seeds.iter_mut().enumerate() {
            seed.validate().with_context(|| format!("seeds[{index}]"))?;
        }
        if let Some(k3s) = &mut self.k3s {
            normalize_optional(&mut k3s.server_url);
            normalize_optional(&mut k3s.node_name);
            if let Some(url) = &k3s.server_url {
                token("k3s.serverUrl", url)?;
            }
            if let Some(name) = &k3s.node_name {
                validate_hostname(name).context("k3s.nodeName")?;
            }
        }
        for (arch, arg) in &self.serial_console {
            ensure!(
                matches!(arch.as_str(), "x86_64" | "aarch64"),
                "unknown serialConsole architecture {arch}"
            );
            kernel_arg(arg)?;
        }
        self.kernel_args.iter().try_for_each(|arg| kernel_arg(arg))
    }
}

impl Seed {
    fn validate(&mut self) -> Result<()> {
        ensure!(!self.name.is_empty(), "name must not be empty");
        single_line("name", &self.name)?;
        absolute_path("target", &mut self.target)?;
        under_var("target", &self.target)?;
        for (field, path) in [
            ("liveStore", &mut self.live_store),
            ("syncHelper", &mut self.sync_helper),
            ("manifestPath", &mut self.manifest_path),
        ] {
            if let Some(value) = path {
                let mut trimmed = PathBuf::from(value.as_os_str().to_string_lossy().trim_ascii());
                if trimmed.as_os_str().is_empty() {
                    *path = None;
                } else {
                    absolute_path(field, &mut trimmed)?;
                    *value = trimmed;
                }
            }
        }
        ensure!(
            self.live_store.is_some() || self.sync_helper.is_some(),
            "requires liveStore or syncHelper"
        );
        Ok(())
    }
}

fn size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = String::deserialize(deserializer)?;
    let (unit, digits) = value
        .split_at_checked(value.len().saturating_sub(1))
        .and_then(|(digits, unit)| Some((unit.as_bytes().first().copied()?, digits)))
        .ok_or_else(|| D::Error::custom("expected a size such as 512M or 64G"))?;
    let multiplier = match unit {
        b'K' => 1 << 10,
        b'M' => MIB,
        b'G' => GIB,
        b'T' => 1 << 40,
        b'P' => 1 << 50,
        _ => return Err(D::Error::custom("size must use K, M, G, T or P")),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(multiplier))
        .filter(|&bytes| bytes != 0)
        .ok_or_else(|| D::Error::custom("invalid partition size"))
}

fn normalize_optional(value: &mut Option<String>) {
    *value = value
        .take()
        .map(|value| value.trim_ascii().to_owned())
        .filter(|value| !value.is_empty());
}

fn absolute_path(field: &str, path: &mut PathBuf) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0),
        "{field} must be an absolute path"
    );
    *path = path.clean();
    Ok(())
}

fn under_var(field: &str, path: &Path) -> Result<()> {
    ensure!(
        path.starts_with("/var") && path != Path::new("/var"),
        "{field} must be beneath /var"
    );
    Ok(())
}

fn valid_label(field: &str, label: &str, max: usize) -> Result<()> {
    ensure!(
        !label.is_empty() && label.len() <= max,
        "{field} must be 1–{max} bytes"
    );
    single_line(field, label)
}

fn single_line(field: &str, text: &str) -> Result<()> {
    ensure!(
        !text.bytes().any(|byte| byte.is_ascii_control()),
        "{field} must not contain control characters"
    );
    Ok(())
}

fn token(field: &str, text: &str) -> Result<()> {
    single_line(field, text)?;
    ensure!(
        !text.is_empty() && !text.bytes().any(|byte| byte.is_ascii_whitespace()),
        "{field} must be a single nonempty token"
    );
    Ok(())
}

fn kernel_arg(arg: &str) -> Result<()> {
    token("kernel argument", arg)?;
    let key = arg
        .split_once('=')
        .map_or(arg, |(key, _)| key)
        .replace('-', "_");
    ensure!(
        !matches!(
            key.as_str(),
            "resume" | "resume_offset" | "noresume" | "systemd.zram"
        ),
        "kernel argument {arg:?} conflicts with installer-managed swap; use Hibernate instead"
    );
    Ok(())
}

pub(crate) fn validate_hostname(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }),
        "invalid hostname {name:?}"
    );
    Ok(())
}

pub(crate) fn validate_username(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    ensure!(
        bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-')),
        "invalid POSIX name {name:?}"
    );
    Ok(())
}

pub(crate) fn validate_timezone(timezone: &str) -> Result<()> {
    single_line("timezone", timezone)?;
    ensure!(
        timezone
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..")),
        "invalid timezone {timezone:?}"
    );
    Ok(())
}

pub(crate) fn image_ref(reference: &str) -> Result<()> {
    token("image reference", reference)?;
    ensure!(
        !matches!(reference, "dir:" | "oci:" | "oci-archive:")
            && !reference.starts_with(['/', ':', '@', '-'])
            && reference.bytes().any(|byte| byte.is_ascii_alphanumeric()),
        "invalid image reference {reference:?}"
    );
    Ok(())
}

pub(crate) fn digest_hex(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .context("expected a sha256: digest with 64 hexadecimal digits")
}
