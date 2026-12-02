use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mount {
    pub id: u32,
    pub parent_id: u32,
    /// Superblock device. For btrfs this is shared by every subvolume mount
    /// of the same filesystem, so it identifies the filesystem.
    pub dev: (u32, u32),
    /// Path inside the filesystem that is mounted here (e.g. `/home` for the
    /// `home` subvolume, or a deeper path for bind mounts).
    pub root: PathBuf,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub source: String,
    pub options: String,
    pub super_options: String,
}

/// Device and mount a path is on (a symlink itself, not its target). A
/// rename works only within one place, and a cleanup never deletes across
/// places.
pub type Place = (u32, u32, u64);

pub fn place(p: &Path) -> std::io::Result<Place> {
    use rustix::fs::{AtFlags, CWD, StatxFlags};
    let st = rustix::fs::statx(CWD, p, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID)?;
    Ok((st.stx_dev_major, st.stx_dev_minor, st.stx_mnt_id))
}

/// Filesystems that only show kernel state or devices; nothing on disk.
pub const VIRTUAL_FS: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "bpf",
    "configfs",
    "pstore",
    "efivarfs",
    "mqueue",
    "hugetlbfs",
    "fusectl",
    "binfmt_misc",
    "autofs",
    "selinuxfs",
    "rpc_pipefs",
    "nsfs",
];

/// A filesystem that stores files on a disk: not a virtual one, and not a
/// layer over others (overlay, composefs) or a RAM disk or read-only image.
pub fn holds_files(m: &Mount) -> bool {
    !VIRTUAL_FS.contains(&m.fs_type.as_str())
        && !matches!(
            m.fs_type.as_str(),
            "overlay"
                | "fuse.fuse-overlayfs"
                | "tmpfs"
                | "ramfs"
                | "squashfs"
                | "erofs"
                | "iso9660"
        )
}

/// The mount that shows `host_path` (the deepest one; the last one if
/// several are stacked on the same point).
pub fn mount_of<'a>(host_path: &Path, all_mounts: &'a [Mount]) -> Option<&'a Mount> {
    let mut best: Option<&Mount> = None;
    for m in all_mounts {
        if host_path.starts_with(&m.mount_point)
            && best.is_none_or(|b| {
                m.mount_point.components().count() >= b.mount_point.components().count()
            })
        {
            best = Some(m);
        }
    }
    best
}

/// The mount point that best names a filesystem mounted in several places:
/// `/` if it's there, else the one showing the top-most part of it.
pub fn main_mount_point(fs_mounts: &[Mount]) -> PathBuf {
    fs_mounts
        .iter()
        .min_by_key(|m| {
            (
                m.mount_point != Path::new("/"),
                m.root.components().count(),
                m.mount_point.components().count(),
                &m.mount_point,
            )
        })
        .map(|m| m.mount_point.clone())
        .unwrap_or_default()
}

pub fn read_mounts() -> Result<Vec<Mount>> {
    let text =
        std::fs::read_to_string("/proc/self/mountinfo").context("reading /proc/self/mountinfo")?;
    Ok(text.lines().filter_map(parse_line).collect())
}

fn parse_line(line: &str) -> Option<Mount> {
    let (pre, post) = line.split_once(" - ")?;
    let mut f = pre.split(' ');
    let id = f.next()?.parse().ok()?;
    let parent_id = f.next()?.parse().ok()?;
    let (maj, min) = f.next()?.split_once(':')?;
    let root = PathBuf::from(unescape(f.next()?));
    let mount_point = PathBuf::from(unescape(f.next()?));
    let options = f.next()?.to_string();
    let mut p = post.split(' ');
    let fs_type = p.next()?.to_string();
    let source = unescape(p.next()?);
    let super_options = p.next().unwrap_or("").to_string();
    Some(Mount {
        id,
        parent_id,
        dev: (maj.parse().ok()?, min.parse().ok()?),
        root,
        mount_point,
        fs_type,
        source,
        options,
        super_options,
    })
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo` octal.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo_line() {
        let l = r"97 1 0:37 /home /var/home/My\040Disk rw,relatime shared:5 - btrfs /dev/mapper/luks-x rw,subvol=/home";
        let m = parse_line(l).unwrap();
        assert_eq!(m.dev, (0, 37));
        assert_eq!(m.root, PathBuf::from("/home"));
        assert_eq!(m.mount_point, PathBuf::from("/var/home/My Disk"));
        assert_eq!(
            (m.fs_type.as_str(), m.source.as_str()),
            ("btrfs", "/dev/mapper/luks-x")
        );
    }
}
