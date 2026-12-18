// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gpt::disk::LogicalBlockSize;
use gpt::mbr::ProtectiveMBR;
use gpt::partition::Partition;
use gpt::partition_types;
use nix::{ioctl_none_bad, ioctl_read_bad, libc};
use uuid::Uuid;

use crate::config::{Config, GIB, MIB};
use crate::crypto;

// Linux block ioctl numbers; BLKGETSIZE64 encodes the native size_t size.
ioctl_read_bad!(
    block_bytes,
    nix::request_code_read!(0x12, 114, size_of::<usize>()),
    u64
);
ioctl_read_bad!(block_sector, 0x1268, libc::c_int);
ioctl_none_bad!(reread_partitions, 0x125f);

#[derive(Clone)]
pub(crate) struct Disk {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) model: String,
    pub(crate) transport: Option<String>,
    pub(crate) unavailable: Option<String>,
    identity: Identity,
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    rdev: u64,
    sysfs: PathBuf,
    sequence: u64,
}

impl Identity {
    fn transport(&self, name: &str) -> Option<String> {
        let device = self.rdev as libc::dev_t;
        let major = nix::sys::stat::major(device);
        let minor = nix::sys::stat::minor(device);
        let udev_path = Path::new("/run/udev/data").join(format!("b{major}:{minor}"));
        let properties = fs::read_to_string(udev_path).ok();
        properties
            .as_deref()
            .and_then(|data| data.lines().find_map(|line| line.strip_prefix("E:ID_BUS=")))
            .filter(|bus| !bus.is_empty())
            .map(str::to_ascii_uppercase)
            .or_else(|| name.starts_with("nvme").then(|| "NVME".to_owned()))
    }
}

pub(crate) struct Layout {
    pub(crate) esp: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) swap: Option<SwapPartition>,
    pub(crate) esp_id: Uuid,
    pub(crate) esp_start: u64,
    pub(crate) esp_size: u64,
    pub(crate) home_id: Uuid,
}

pub(crate) struct SwapPartition {
    pub(crate) path: PathBuf,
    pub(crate) id: Uuid,
}

pub(crate) fn list() -> Result<Vec<Disk>> {
    let mut disks = Vec::new();
    for entry in fs::read_dir("/sys/block").context("list Linux block devices")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if ["loop", "ram", "zram", "sr", "fd", "md", "dm-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let path = Path::new("/dev").join(name);
        let meta = match path.metadata() {
            Ok(meta) if meta.file_type().is_block_device() => meta,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        };
        let identity = identity(meta.rdev())?;
        let size = number(&identity.sysfs.join("size"))?
            .checked_mul(512)
            .context("disk size overflows")?;
        let model = fs::read_to_string(identity.sysfs.join("device/model"))
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| name.into());
        let unavailable = available(&path, &identity)
            .err()
            .map(|error| error.to_string());
        disks.push(Disk {
            path,
            size,
            model,
            transport: identity.transport(name),
            unavailable,
            identity,
        });
    }
    disks.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(disks)
}

fn number(path: &Path) -> Result<u64> {
    (|| -> Result<u64> { Ok(fs::read_to_string(path)?.trim().parse()?) })()
        .with_context(|| format!("read numeric value from {}", path.display()))
}

fn sysfs_node(rdev: u64) -> Result<PathBuf> {
    let major = nix::sys::stat::major(rdev as libc::dev_t);
    let minor = nix::sys::stat::minor(rdev as libc::dev_t);
    let path = Path::new("/sys/dev/block").join(format!("{major}:{minor}"));
    path.canonicalize()
        .with_context(|| format!("resolve {}", path.display()))
}

fn identity(rdev: u64) -> Result<Identity> {
    let sysfs = sysfs_node(rdev)?;
    ensure!(
        !sysfs.join("partition").try_exists()?,
        "device is a partition, not a whole drive"
    );
    let sequence = number(&sysfs.join("diskseq"))?;
    Ok(Identity {
        rdev,
        sysfs,
        sequence,
    })
}

fn available(path: &Path, identity: &Identity) -> Result<()> {
    ensure!(number(&identity.sysfs.join("ro"))? == 0, "read-only drive");
    let mut nodes = vec![identity.sysfs.clone()];
    for entry in fs::read_dir(&identity.sysfs)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("partition").try_exists()? {
            nodes.push(entry.path());
        }
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let swaps = fs::read_to_string("/proc/swaps")?;
    for node in nodes {
        let device = fs::read_to_string(node.join("dev"))?;
        ensure!(
            !mounts
                .lines()
                .any(|line| line.split_ascii_whitespace().nth(2) == Some(device.trim())),
            "mounted filesystem"
        );
        ensure!(
            fs::read_dir(node.join("holders"))?
                .next()
                .transpose()?
                .is_none(),
            "held by another block device"
        );
        let devnode = Path::new("/dev").join(node.file_name().context("missing device name")?);
        ensure!(
            !swaps
                .lines()
                .skip(1)
                .filter_map(|line| line.split_ascii_whitespace().next())
                .any(|active| Path::new(active) == devnode),
            "active swap"
        );
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {} exclusively", path.display()))?;
    Ok(())
}

pub(crate) fn swap_bytes() -> Result<NonZeroU64> {
    let ram = nix::sys::sysinfo::sysinfo()?.ram_total();
    ensure!(ram != 0, "kernel reported no RAM");
    let gib = ram as f64 / GIB as f64;
    ((gib + gib.sqrt()).ceil() as u64)
        .checked_mul(GIB)
        .and_then(NonZeroU64::new)
        .context("swap size overflows")
}

impl Disk {
    pub(crate) fn partition(&self, config: &Config, swap: Option<NonZeroU64>) -> Result<Layout> {
        let swap_bytes = swap.map_or(0, NonZeroU64::get);
        let device = PartitionDevice::open(self)?;
        let bytes = self.size;
        let sector = u64::from(device.block_size);
        let minimum = config
            .minimum_bytes()?
            .checked_add(swap_bytes)
            .context("drive capacity requirement overflows")?;
        ensure!(
            bytes >= minimum,
            "drive is too small: {bytes} bytes, need {minimum}"
        );
        let count = device.sectors;
        let align = MIB / sector;
        let last = count
            .checked_sub((128_u64 * 128).div_ceil(sector) + 2)
            .context("drive has no room for backup GPT")?;
        let esp_start = align;
        let esp_size = config.partitions.efi.div_ceil(sector);
        let root_start = (esp_start + esp_size).div_ceil(align) * align;
        let home_start = ((last + 1)
            .checked_sub(config.partitions.home.div_ceil(sector))
            .context("no room for home partition")?
            / align)
            * align;
        let root_limit = (home_start
            .checked_sub(swap_bytes.div_ceil(sector))
            .context("no room for swap")?
            / align)
            * align;
        ensure!(
            root_limit.saturating_sub(root_start) >= config.partitions.root_min.div_ceil(sector),
            "no room for root partition"
        );
        let esp_id = crypto::uuid()?;
        let home_id = crypto::uuid()?;
        let part_path = |n: u32| -> Result<PathBuf> {
            let name = self
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid disk name")?;
            let sep = if name.as_bytes().last().is_some_and(u8::is_ascii_digit) {
                "p"
            } else {
                ""
            };
            Ok(self.path.with_file_name(format!("{name}{sep}{n}")))
        };
        let create = |name: &str, part_type, part_guid, first_lba, last_lba| Partition {
            part_type_guid: part_type,
            part_guid,
            first_lba,
            last_lba,
            flags: 0,
            name: name.into(),
        };
        let mut partitions = BTreeMap::from([
            (
                1,
                create(
                    "EFI",
                    partition_types::EFI,
                    esp_id,
                    esp_start,
                    esp_start + esp_size - 1,
                ),
            ),
            (
                2,
                create(
                    "root",
                    partition_types::LINUX_FS,
                    crypto::uuid()?,
                    root_start,
                    root_limit - 1,
                ),
            ),
        ]);
        let swap = if swap.is_some() {
            partitions.insert(
                3,
                create(
                    "swap",
                    partition_types::LINUX_SWAP,
                    crypto::uuid()?,
                    root_limit,
                    home_start - 1,
                ),
            );
            Some(SwapPartition {
                path: part_path(3)?,
                id: crypto::uuid()?,
            })
        } else {
            None
        };
        let home_n = if swap.is_some() { 4 } else { 3 };
        partitions.insert(
            home_n,
            create(
                "home",
                partition_types::LINUX_FS,
                crypto::uuid()?,
                home_start,
                last,
            ),
        );
        let layout = Layout {
            esp: part_path(1)?,
            root: part_path(2)?,
            home: part_path(home_n)?,
            swap,
            esp_id,
            esp_start,
            esp_size,
            home_id,
        };
        device.write_table(partitions)?;
        layout.wait_for_devices(&self.identity)?;
        Ok(layout)
    }
}

struct PartitionDevice {
    file: File,
    block_size: LogicalBlockSize,
    sectors: u64,
}

impl PartitionDevice {
    fn open(disk: &Disk) -> Result<Self> {
        available(&disk.path, &disk.identity)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_EXCL | libc::O_NOFOLLOW)
            .open(&disk.path)
            .with_context(|| format!("open {} exclusively", disk.path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.file_type().is_block_device() && identity(meta.rdev())? == disk.identity,
            "selected drive changed; select it again"
        );
        let fd = file.as_raw_fd();
        let mut disk_bytes = 0;
        let mut sector_bytes = 0;
        // SAFETY: the open block descriptor and both correctly typed outputs live through ioctl.
        unsafe {
            block_bytes(fd, &mut disk_bytes).context("get block device size")?;
            block_sector(fd, &mut sector_bytes).context("get logical sector size")?;
        }
        ensure!(disk_bytes == disk.size, "selected drive size changed");
        let block_size = LogicalBlockSize::try_from(u64::try_from(sector_bytes)?)
            .with_context(|| format!("unsupported logical sector size {sector_bytes}"))?;
        let sectors = disk_bytes / u64::from(block_size);
        Ok(Self {
            file,
            block_size,
            sectors,
        })
    }

    fn write_table(self, partitions: BTreeMap<u32, Partition>) -> Result<()> {
        let mut gpt = gpt::GptConfig::new()
            .writable(true)
            .logical_block_size(self.block_size)
            .create_from_device(self.file.try_clone()?, Some(crypto::uuid()?))?;
        gpt.update_partitions(partitions)?;
        let zeros = vec![0; usize::try_from(MIB)?];
        for part in gpt.partitions().values() {
            self.clear_partition_edges(part, &zeros)?;
        }
        let mbr_sectors = u32::try_from(self.sectors - 1).unwrap_or(u32::MAX);
        ProtectiveMBR::with_lb_size(mbr_sectors).overwrite_lba0(&mut &self.file)?;
        gpt.write()?;
        self.file.sync_all()?;
        // SAFETY: this ioctl takes no pointer; the block descriptor is still exclusive.
        unsafe { reread_partitions(self.file.as_raw_fd()) }
            .context("reread the new partition table")?;
        Ok(())
    }

    fn clear_partition_edges(&self, part: &Partition, zeros: &[u8]) -> Result<()> {
        let sector = u64::from(self.block_size);
        let start = part.first_lba * sector;
        let length = (part.last_lba - part.first_lba + 1) * sector;
        let edge_bytes = length.min(MIB);
        let edge = &zeros[..usize::try_from(edge_bytes)?];
        self.file.write_all_at(edge, start)?;
        if length > edge_bytes {
            self.file.write_all_at(edge, start + length - edge_bytes)?;
        }
        Ok(())
    }
}

impl Layout {
    fn wait_for_devices(&self, disk: &Identity) -> Result<()> {
        let until = Instant::now() + Duration::from_secs(30);
        let parts = [&self.esp, &self.root]
            .into_iter()
            .chain(self.swap.iter().map(|swap| &swap.path))
            .chain([&self.home]);
        for (index, part) in parts.enumerate() {
            loop {
                match part.symlink_metadata() {
                    Ok(meta) => {
                        let node = sysfs_node(meta.rdev())?;
                        ensure!(
                            meta.file_type().is_block_device()
                                && node.parent() == Some(&disk.sysfs)
                                && number(&node.join("partition"))? == index as u64 + 1,
                            "unexpected partition device {}",
                            part.display()
                        );
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => {
                        return Err(error).with_context(|| format!("inspect {}", part.display()));
                    }
                }
                ensure!(
                    Instant::now() < until,
                    "partition device {} did not appear",
                    part.display()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        ensure!(
            identity(disk.rdev)? == *disk,
            "selected drive changed after partitioning"
        );
        Ok(())
    }
}
