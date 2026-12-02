//! Plain `df`-style numbers for non-btrfs block-device mounts (e.g. `/boot`),
//! and the non-btrfs filesystems that hold the system or home folders.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::btrfs::{BtrfsFs, Space};
use crate::host::Host;
use crate::mounts::{self, Mount};
use crate::users::User;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub mount_point: PathBuf,
    pub source: String,
    pub fs_type: String,
    pub size: u64,
    pub used: u64,
    pub available: u64,
}

/// Block-device mounts other than btrfs and the filesystems in `skip`.
pub fn other_volumes(host: &Host, mounts: &[Mount], skip: &[(u32, u32)]) -> Vec<Volume> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for m in mounts {
        if !m.source.starts_with("/dev/")
            || m.fs_type == "btrfs"
            || skip.contains(&m.dev)
            || seen.contains(&m.source)
        {
            continue;
        }
        seen.push(m.source.clone());
        let Ok(st) = rustix::fs::statvfs(host.path(&m.mount_point)) else {
            continue;
        };
        let bs = st.f_frsize;
        out.push(Volume {
            mount_point: m.mount_point.clone(),
            source: m.source.clone(),
            fs_type: m.fs_type.clone(),
            size: st.f_blocks * bs,
            used: (st.f_blocks - st.f_bfree) * bs,
            available: st.f_bavail * bs,
        });
    }
    out
}

/// A non-btrfs filesystem that holds the system or someone's home folder
/// (e.g. ext4 or xfs on a regular distro). It gets the folder walk, but not
/// btrfs's exact sizes or snapshots.
#[derive(Debug, Clone)]
pub struct PlainFs {
    /// Size and usage in btrfs's terms: all of it counts as file contents
    /// (`data`); metadata, system and reserve are 0.
    pub fs: BtrfsFs,
    pub fs_type: String,
    pub mount_point: PathBuf,
    /// Free space normal users can write to (`df`'s "Avail").
    pub available: u64,
}

/// Network filesystems: walking them can take very long and they aren't
/// this computer's disk.
const NETWORK_FS: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "9p",
    "afs",
    "glusterfs",
    "fuse.sshfs",
    "fuse.rclone",
];

/// The non-btrfs filesystems behind `/`, `/sysroot`, `/var` and the users'
/// home folders. Overlays (containers, composefs on atomic systems), RAM
/// disks and network shares are left out.
pub fn plain_filesystems(host: &Host, all_mounts: &[Mount], users: &[User]) -> Vec<PlainFs> {
    let mut wanted: Vec<PathBuf> = vec!["/".into(), "/sysroot".into(), "/var".into()];
    wanted.extend(users.iter().map(|u| u.home.clone()));
    let mut out: Vec<PlainFs> = Vec::new();
    for p in &wanted {
        if !host.path(p).exists() {
            continue;
        }
        let Some(m) = mounts::mount_of(p, all_mounts) else {
            continue;
        };
        if m.fs_type == "btrfs"
            || !mounts::holds_files(m)
            || NETWORK_FS.contains(&m.fs_type.as_str())
            || m.source == "composefs"
            || out.iter().any(|f| f.fs.dev == m.dev)
        {
            continue;
        }
        let Ok(st) = rustix::fs::statvfs(host.path(&m.mount_point)) else {
            continue;
        };
        let bs = st.f_frsize;
        let size = st.f_blocks * bs;
        let used = (st.f_blocks - st.f_bfree) * bs;
        let mount_point = mounts::main_mount_point(
            &all_mounts
                .iter()
                .filter(|x| x.dev == m.dev)
                .cloned()
                .collect::<Vec<_>>(),
        );
        let device = m
            .source
            .starts_with('/')
            .then(|| fs::canonicalize(host.path(Path::new(&m.source))).ok())
            .flatten();
        let by_uuid = host.path(Path::new("/dev/disk/by-uuid"));
        let by_label = host.path(Path::new("/dev/disk/by-label"));
        out.push(PlainFs {
            fs: BtrfsFs {
                uuid: device
                    .as_deref()
                    .and_then(|d| link_to(&by_uuid, d))
                    .unwrap_or_else(|| m.source.clone()),
                label: device
                    .as_deref()
                    .and_then(|d| link_to(&by_label, d))
                    .map(|l| unescape_label(&l)),
                devices: device
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|n| vec![n.to_string_lossy().into_owned()])
                    .unwrap_or_default(),
                device_size: size,
                data: Space {
                    total: size,
                    used,
                    disk_total: size,
                    disk_used: used,
                },
                metadata: Space::default(),
                system: Space::default(),
                global_reserve: 0,
                dev: m.dev,
                mounts: all_mounts
                    .iter()
                    .filter(|x| x.dev == m.dev)
                    .cloned()
                    .collect(),
            },
            fs_type: m.fs_type.clone(),
            mount_point,
            available: st.f_bavail * bs,
        });
    }
    out
}

/// Name of the symlink in `dir` that points to `device` (udev's
/// `/dev/disk/by-uuid` and `by-label`).
fn link_to(dir: &Path, device: &Path) -> Option<String> {
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        (fs::canonicalize(e.path()).ok()? == device)
            .then(|| e.file_name().to_string_lossy().into_owned())
    })
}

/// udev escapes unsafe characters in labels as `\xNN` (e.g. a space).
fn unescape_label(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(v) = s
                .get(i + 2..i + 4)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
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

    fn mount(dev: (u32, u32), point: &str, fs_type: &str, source: &str) -> Mount {
        Mount {
            id: 0,
            parent_id: 0,
            dev,
            root: "/".into(),
            mount_point: point.into(),
            fs_type: fs_type.into(),
            source: source.into(),
            options: String::new(),
            super_options: String::new(),
        }
    }

    #[test]
    fn plain_filesystems_skip_btrfs_overlays_and_network_and_avoid_double_counting() {
        let root = std::env::temp_dir().join(format!("gigamap-vol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["var", "home/alice", "boot", "net"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let host = Host::new(&root);
        let users = vec![User {
            name: "alice".into(),
            uid: 1000,
            home: "/home/alice".into(),
        }];
        let mounts = vec![
            mount((8, 2), "/", "ext4", "/dev/sda2"),
            mount((8, 1), "/boot", "ext4", "/dev/sda1"),
            mount((0, 40), "/home", "fuse.ext4", "/var/tmp/home.img"),
            mount((0, 50), "/var", "fuse.fuse-overlayfs", "fuse-overlayfs"),
            mount((0, 60), "/net", "nfs4", "nas:/export"),
        ];
        let plain = plain_filesystems(&host, &mounts, &users);
        let pts: Vec<_> = plain.iter().map(|p| p.mount_point.as_path()).collect();
        assert_eq!(pts, [Path::new("/"), Path::new("/home")]);

        // Walked filesystems aren't repeated in other_volumes; /boot stays.
        let walked: Vec<_> = plain.iter().map(|p| p.fs.dev).collect();
        let other = other_volumes(&host, &mounts, &walked);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].mount_point, Path::new("/boot"));

        assert_eq!(unescape_label(r"My\x20Disk"), "My Disk");
        fs::remove_dir_all(root).unwrap();
    }
}
