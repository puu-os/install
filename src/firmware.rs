// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use nix::{ioctl_read, ioctl_write_ptr, libc};
use uuid::{Uuid, uuid};

use crate::disk::Layout;

const ROOT: &str = "/sys/firmware/efi/efivars";
pub(crate) const GLOBAL: Uuid = uuid!("8be4df61-93ca-11d2-aa0d-00e098032b8c");
const BOOT_ATTRIBUTES: u32 = 7;
const IMMUTABLE: libc::c_int = 0x10;

ioctl_read!(get_flags, b'f', 1, libc::c_long);
ioctl_write_ptr!(set_flags, b'f', 2, libc::c_long);

fn path(name: &str, guid: Uuid) -> PathBuf {
    PathBuf::from(ROOT).join(format!("{name}-{guid}"))
}

pub(crate) fn read(name: &str, guid: Uuid) -> Result<Option<Vec<u8>>> {
    let path = path(name, guid);
    let mut raw = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    ensure!(raw.len() >= 4, "truncated firmware variable {name}");
    raw.drain(..4);
    Ok(Some(raw))
}

pub(crate) fn write(name: &str, guid: Uuid, attributes: u32, payload: &[u8]) -> Result<()> {
    let path = path(name, guid);
    let mut buffer = Vec::with_capacity(4 + payload.len());
    buffer.extend(attributes.to_le_bytes());
    buffer.extend_from_slice(payload);
    (|| {
        clear_immutable(name, guid)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let count = file.write(&buffer)?;
        ensure!(count == buffer.len(), "short firmware variable write");
        Ok(())
    })()
    .with_context(|| format!("write firmware variable {name}"))
}

fn clear_immutable(name: &str, guid: Uuid) -> Result<()> {
    let file = match File::open(path(name, guid)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut flags: libc::c_long = 0;
    // SAFETY: the live descriptor and flags storage remain valid across both ioctls.
    unsafe {
        get_flags(file.as_raw_fd(), &mut flags)?;
        if flags & libc::c_long::from(IMMUTABLE) != 0 {
            flags &= !libc::c_long::from(IMMUTABLE);
            set_flags(file.as_raw_fd(), &flags)?;
        }
    }
    Ok(())
}

pub(crate) fn setup_mode() -> Result<Option<bool>> {
    read("SetupMode", GLOBAL)?
        .map(|bytes| match bytes.as_slice() {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => anyhow::bail!("invalid SetupMode firmware variable"),
        })
        .transpose()
}

pub(crate) fn reboot_to_setup() -> Result<()> {
    let previous = read("OsIndications", GLOBAL)?
        .map(|bytes| -> Result<u64> {
            Ok(u64::from_le_bytes(
                bytes
                    .as_slice()
                    .try_into()
                    .context("invalid OsIndications size")?,
            ))
        })
        .transpose()?
        .unwrap_or_default();
    write(
        "OsIndications",
        GLOBAL,
        BOOT_ATTRIBUTES,
        &(previous | 1).to_le_bytes(),
    )
}

pub(crate) fn register(branding: &str, layout: &Layout) -> Result<()> {
    let previous = read("BootOrder", GLOBAL)?;
    let mut ids = BTreeSet::new();
    if let Some(order) = &previous {
        let (values, remainder) = order.as_chunks::<2>();
        ensure!(remainder.is_empty(), "invalid BootOrder firmware variable");
        ids.extend(values.iter().copied().map(u16::from_le_bytes));
    }
    for entry in fs::read_dir(ROOT).context("list EFI boot entries")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((id, _)) = name
            .to_str()
            .and_then(|name| name.strip_prefix("Boot"))
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        if id.len() == 4
            && let Ok(id) = u16::from_str_radix(id, 16)
        {
            ids.insert(id);
        }
    }
    let id = (0..=u16::MAX)
        .find(|id| !ids.contains(id))
        .context("no free EFI boot entry")?;
    let name = format!("Boot{id:04X}");
    let file = match std::env::consts::ARCH {
        "x86_64" => r"\EFI\systemd\systemd-bootx64.efi",
        "aarch64" => r"\EFI\systemd\systemd-bootaa64.efi",
        other => anyhow::bail!("unsupported EFI architecture {other}"),
    };
    let utf16 = |text: &str| {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let file = utf16(file);
    let mut device = vec![4, 1, 42, 0];
    device.extend(1_u32.to_le_bytes());
    device.extend(layout.esp_start.to_le_bytes());
    device.extend(layout.esp_size.to_le_bytes());
    device.extend(layout.esp_id.to_bytes_le());
    device.extend([2, 2, 4, 4]);
    device.extend(u16::try_from(file.len() + 4)?.to_le_bytes());
    device.extend(file);
    device.extend([0x7f, 0xff, 4, 0]);
    let mut option = 1_u32.to_le_bytes().to_vec();
    option.extend(u16::try_from(device.len())?.to_le_bytes());
    option.extend(utf16(branding));
    option.extend(device);
    write(&name, GLOBAL, BOOT_ATTRIBUTES, &option)?;
    let mut order = id.to_le_bytes().to_vec();
    order.extend(previous.as_deref().unwrap_or_default());
    if let Err(error) = write("BootOrder", GLOBAL, BOOT_ATTRIBUTES, &order) {
        let rollback = clear_immutable(&name, GLOBAL).and_then(|()| {
            fs::remove_file(path(&name, GLOBAL)).context("remove incomplete boot entry")
        });
        if let Err(rollback) = rollback {
            return Err(error).context(format!("rollback {name}: {rollback:#}"));
        }
        return Err(error);
    }
    if let Err(error) = write("BootNext", GLOBAL, BOOT_ATTRIBUTES, &id.to_le_bytes()) {
        eprintln!("puu-install: could not set BootNext: {error:#}");
    }
    Ok(())
}
