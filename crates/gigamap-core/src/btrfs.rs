//! btrfs filesystem-level accounting from sysfs (works unprivileged).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::mounts::Mount;

/// One block-group type (data, metadata or system) as reported in
/// `/sys/fs/btrfs/<uuid>/allocation/<type>/`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Space {
    /// Logical size of the chunks allocated for this type.
    pub total: u64,
    /// Logical bytes in use inside those chunks.
    pub used: u64,
    /// Raw device bytes the chunks occupy (total × profile copies).
    pub disk_total: u64,
    /// Raw device bytes in use (used × profile copies).
    pub disk_used: u64,
}

impl Space {
    /// How many raw bytes each logical byte costs (1 for single, 2 for DUP/RAID1…).
    pub fn ratio(&self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            self.disk_total as f64 / self.total as f64
        }
    }

    pub fn fill(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.used as f64 / self.total as f64
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtrfsFs {
    pub uuid: String,
    pub label: Option<String>,
    /// Block devices backing the filesystem (e.g. `dm-0`).
    pub devices: Vec<String>,
    pub device_size: u64,
    pub data: Space,
    pub metadata: Space,
    pub system: Space,
    pub global_reserve: u64,
    /// Superblock device id as seen in mountinfo.
    pub dev: (u32, u32),
    #[serde(skip)]
    pub mounts: Vec<Mount>,
}

impl BtrfsFs {
    pub fn allocated(&self) -> u64 {
        self.data.disk_total + self.metadata.disk_total + self.system.disk_total
    }

    pub fn unallocated(&self) -> u64 {
        self.device_size.saturating_sub(self.allocated())
    }

    pub fn used_on_disk(&self) -> u64 {
        self.data.disk_used + self.metadata.disk_used + self.system.disk_used
    }

    /// Free space for new file data: room left in existing data chunks plus
    /// what unallocated space would give as new data chunks.
    pub fn free_estimate(&self) -> u64 {
        let in_chunks = self.data.total.saturating_sub(self.data.used);
        in_chunks + (self.unallocated() as f64 / self.data.ratio()) as u64
    }
}

const SYSFS: &str = "/sys/fs/btrfs";

/// Find every mounted btrfs filesystem and read its allocation from sysfs.
pub fn discover(mounts: &[Mount]) -> Vec<BtrfsFs> {
    let mut out: Vec<BtrfsFs> = Vec::new();
    for m in mounts.iter().filter(|m| m.fs_type == "btrfs") {
        if let Some(fs) = out.iter_mut().find(|f| f.dev == m.dev) {
            fs.mounts.push(m.clone());
            continue;
        }
        let Some(uuid) = uuid_for_source(&m.source) else {
            continue;
        };
        if let Some(mut fs) = read_fs(&uuid, m.dev) {
            fs.mounts.push(m.clone());
            out.push(fs);
        }
    }
    out
}

/// Map a mount source like `/dev/mapper/luks-…` to the filesystem UUID by
/// finding which `/sys/fs/btrfs/<uuid>/devices/` lists that block device.
fn uuid_for_source(source: &str) -> Option<String> {
    let dev = fs::canonicalize(source).ok()?;
    let name = dev.file_name()?.to_owned();
    for entry in fs::read_dir(SYSFS).ok()?.flatten() {
        if entry.path().join("devices").join(&name).exists() {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

/// The same filesystem's allocation, read again (e.g. while a balance runs).
pub fn reread(fs: &BtrfsFs) -> Option<BtrfsFs> {
    let mut new = read_fs(&fs.uuid, fs.dev)?;
    new.mounts = fs.mounts.clone();
    Some(new)
}

/// What btrfs is busy with right now that excludes a balance (e.g.
/// `balance`, `device remove`), or `None` when it's free. Kernels before
/// 5.10 don't say, and count as free.
pub fn exclusive_operation(uuid: &str) -> Option<String> {
    let op =
        fs::read_to_string(PathBuf::from(SYSFS).join(uuid).join("exclusive_operation")).ok()?;
    let op = op.trim();
    (!op.is_empty() && op != "none").then(|| op.to_string())
}

/// Whether the filesystem keeps block group items in their own tree.
pub fn has_block_group_tree(uuid: &str) -> bool {
    PathBuf::from(SYSFS)
        .join(uuid)
        .join("features/block_group_tree")
        .exists()
}

fn read_u64(p: &Path) -> Option<u64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn read_space(base: &Path, kind: &str) -> Space {
    let d = base.join("allocation").join(kind);
    Space {
        total: read_u64(&d.join("total_bytes")).unwrap_or(0),
        used: read_u64(&d.join("bytes_used")).unwrap_or(0),
        disk_total: read_u64(&d.join("disk_total")).unwrap_or(0),
        disk_used: read_u64(&d.join("disk_used")).unwrap_or(0),
    }
}

fn read_fs(uuid: &str, dev: (u32, u32)) -> Option<BtrfsFs> {
    let base = PathBuf::from(SYSFS).join(uuid);
    let mut devices = Vec::new();
    let mut device_size = 0;
    for entry in fs::read_dir(base.join("devices")).ok()?.flatten() {
        // Each entry links to the block device's sysfs dir; `size` is in 512-byte sectors.
        device_size += read_u64(&entry.path().join("size")).unwrap_or(0) * 512;
        devices.push(entry.file_name().to_string_lossy().into_owned());
    }
    let label = fs::read_to_string(base.join("label"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(BtrfsFs {
        uuid: uuid.to_string(),
        label,
        devices,
        device_size,
        data: read_space(&base, "data"),
        metadata: read_space(&base, "metadata"),
        system: read_space(&base, "system"),
        global_reserve: read_u64(&base.join("allocation/global_rsv_size")).unwrap_or(0),
        dev,
        mounts: Vec::new(),
    })
}
