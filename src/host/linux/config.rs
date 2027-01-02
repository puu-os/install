// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use path_clean::PathClean;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, IgnoredAny},
};
use zeroize::Zeroizing;

pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const GIB: u64 = 1024 * MIB;

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Config {
    pub(crate) branding: Branding,
    pub(crate) partitions: Partitions,
    pub(crate) labels: Labels,
    pub(crate) image: Image,
    pub(crate) editions: Option<Vec<Edition>>,
    pub(crate) identity: Identity,
    pub(crate) seeds: Vec<Seed>,
    k3s: Option<K3s>,
    pub(crate) homed: Homed,
    pub(crate) kernel_args: Vec<String>,
    pub(crate) serial_console: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Edition {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: String,
    pub(crate) directory: String,
    pub(crate) target_img_ref: String,
    #[serde(deserialize_with = "Edition::digest")]
    expected_digest: [u8; 32],
    session_launcher: Option<String>,
    #[serde(default)]
    seeds: Vec<Seed>,
}

impl Edition {
    fn digest<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
        expected_digest(deserializer)?.ok_or_else(|| D::Error::custom("expectedDigest is required"))
    }

    fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        ensure!(!self.name.is_empty(), "edition name is empty");
        single_line("name", &self.name)?;
        single_line("description", &self.description)?;
        token("directory", &self.directory)?;
        ensure!(
            !matches!(self.directory.as_str(), "." | "..") && !self.directory.contains(['/', ':']),
            "directory must be a single path component"
        );
        image_ref(&self.target_img_ref)?;
        validate_provisioning(&mut self.session_launcher, &mut self.seeds)
    }

    pub(crate) fn apply(&self, config: &mut Config) {
        config.image.expected_digest = Some(self.expected_digest);
        config.image.target_img_ref = Some(self.target_img_ref.clone());
        config
            .homed
            .session_launcher
            .clone_from(&self.session_launcher);
        config.seeds.clone_from(&self.seeds);
    }
}

fn validate_provisioning(launcher: &mut Option<String>, seeds: &mut [Seed]) -> Result<()> {
    normalize_optional(launcher);
    if let Some(launcher) = launcher {
        single_line("homed.sessionLauncher", launcher)?;
    }
    for (index, seed) in seeds.iter_mut().enumerate() {
        seed.validate().with_context(|| format!("seeds[{index}]"))?;
    }
    Ok(())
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

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Partitions {
    pub(crate) efi: PartitionSize,
    pub(crate) root_min: PartitionSize,
    pub(crate) root_fs: Option<RootFs>,
    #[serde(rename = "home", deserialize_with = "legacy_home")]
    _legacy_home: (),
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RootFs {
    Xfs,
    Ext4,
}

impl RootFs {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Xfs => "xfs",
            Self::Ext4 => "ext4",
        }
    }

    pub(crate) const fn home_storage(self) -> HomeStorage {
        match self {
            Self::Ext4 => HomeStorage::Fscrypt,
            Self::Xfs => HomeStorage::Directory,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HomeStorage {
    Fscrypt,
    Directory,
}

fn legacy_home<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    if Option::<IgnoredAny>::deserialize(deserializer)?.is_some() {
        return Err(D::Error::custom(
            "separate home partitions are no longer supported; remove partitions.home or set it to null",
        ));
    }
    Ok(())
}

impl Default for Partitions {
    fn default() -> Self {
        Self {
            efi: PartitionSize(const { NonZeroU64::new(512 * MIB).unwrap() }),
            root_min: PartitionSize(const { NonZeroU64::new(64 * GIB).unwrap() }),
            root_fs: None,
            _legacy_home: (),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PartitionSize(NonZeroU64);

impl PartitionSize {
    pub(crate) const fn bytes(self) -> u64 {
        self.0.get()
    }
}

impl<'de> Deserialize<'de> for PartitionSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = String::deserialize(deserializer)?;
        let multiplier = match value.pop() {
            Some('K') => 1 << 10,
            Some('M') => MIB,
            Some('G') => GIB,
            Some('T') => 1 << 40,
            Some('P') => 1 << 50,
            _ => return Err(D::Error::custom("size must use K, M, G, T or P")),
        };
        value
            .parse::<u64>()
            .ok()
            .and_then(|count| count.checked_mul(multiplier))
            .and_then(NonZeroU64::new)
            .map(Self)
            .ok_or_else(|| D::Error::custom("invalid partition size"))
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Labels {
    pub(crate) root: String,
    pub(crate) swap: String,
    #[serde(rename = "home")]
    legacy_home: Option<String>,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            root: "root".into(),
            swap: "swap".into(),
            legacy_home: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Image {
    pub(crate) target_img_ref: Option<String>,
    #[serde(deserialize_with = "expected_digest")]
    pub(crate) expected_digest: Option<[u8; 32]>,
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
struct K3s {
    role: Role,
    server_url: Option<String>,
    node_name: Option<String>,
}

pub(crate) enum Cluster {
    Server {
        node_name: String,
    },
    Agent {
        server_url: String,
        token: Zeroizing<String>,
        node_name: Option<String>,
    },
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

    pub(crate) fn take_cluster(
        &mut self,
        role: Option<Role>,
        token_file: Option<&Path>,
    ) -> Result<Option<Cluster>> {
        if let Some(role) = role {
            self.k3s.get_or_insert_default().role = role;
        }
        let token = token_file
            .map(crate::host::linux::system::read_secret)
            .transpose()?;
        let Some(K3s {
            role,
            server_url,
            node_name,
        }) = self.k3s.take()
        else {
            return Ok(None);
        };
        match role {
            Role::Server => Ok(node_name.map(|node_name| Cluster::Server { node_name })),
            Role::Agent => Ok(Some(Cluster::Agent {
                server_url: server_url.context("k3s agent role requires k3s.serverUrl")?,
                token: token
                    .filter(|token| !token.is_empty())
                    .context("k3s agent role requires a nonempty --k3s-token-file")?,
                node_name,
            })),
        }
    }
    pub(crate) fn minimum_bytes(&self) -> Result<u64> {
        let sizes = &self.partitions;
        sizes
            .efi
            .bytes()
            .checked_add(sizes.root_min.bytes())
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
        ] {
            valid_label(field, label, max)?;
        }
        if let Some(label) = &self.labels.legacy_home {
            valid_label("labels.home", label, 16)?;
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
        validate_hostname(&self.identity.hostname)?;
        single_line("identity.keymap", &self.identity.keymap)?;
        single_line("identity.locale", &self.identity.locale)?;
        validate_timezone(&self.identity.timezone)?;
        absolute_path("homed.identityPath", &mut self.homed.identity_path)?;
        under_var("homed.identityPath", &self.homed.identity_path)?;
        for group in &self.homed.groups {
            validate_username(group).context("homed.groups")?;
        }
        validate_provisioning(&mut self.homed.session_launcher, &mut self.seeds)?;
        if let Some(editions) = &mut self.editions {
            ensure!(editions.len() >= 2, "configure at least two editions");
            ensure!(
                self.image.expected_digest.is_none()
                    && self.image.target_img_ref.is_none()
                    && self.homed.session_launcher.is_none()
                    && self.seeds.is_empty(),
                "configure expectedDigest, targetImgRef, sessionLauncher and seeds per edition"
            );
            let mut names = BTreeSet::new();
            let mut directories = BTreeSet::new();
            for (index, edition) in editions.iter_mut().enumerate() {
                edition
                    .validate()
                    .with_context(|| format!("editions[{index}]"))?;
                ensure!(
                    names.insert(&edition.name),
                    "duplicate edition name: {}",
                    edition.name
                );
                ensure!(
                    directories.insert(&edition.directory),
                    "duplicate edition directory: {}",
                    edition.directory
                );
            }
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

fn normalize_optional(value: &mut Option<String>) {
    if let Some(text) = value {
        let trimmed = text.trim_ascii();
        if trimmed.is_empty() {
            *value = None;
        } else if trimmed.len() != text.len() {
            *text = trimmed.to_owned();
        }
    }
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
        !text.chars().any(char::is_control),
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
    let key = arg.split_once('=').map_or(arg, |(key, _)| key);
    ensure!(
        !matches!(
            key,
            "resume" | "resume_offset" | "resume-offset" | "noresume" | "systemd.zram"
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

fn expected_digest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[u8; 32]>, D::Error> {
    let mut value = Option::<String>::deserialize(deserializer)?;
    normalize_optional(&mut value);
    value
        .as_deref()
        .map(parse_digest)
        .transpose()
        .map_err(D::Error::custom)
}

pub(crate) fn parse_digest(digest: &str) -> Result<[u8; 32]> {
    use hex::FromHex;
    let hex = digest
        .strip_prefix("sha256:")
        .context("expected a sha256: digest")?;
    <[u8; 32]>::from_hex(hex).context("expected a sha256: digest with 64 hexadecimal digits")
}
