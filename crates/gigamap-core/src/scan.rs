//! Parallel filesystem walk that attributes allocated bytes to categories.
//!
//! Sizes are *referenced* bytes (`st_blocks`): data shared between files via
//! reflinks or snapshots is counted once per file, and compression is not
//! reflected. Hard links are counted once. Exact exclusive sizes need root
//! and btrfs-specific queries; that comes later.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use dashmap::DashSet;
use rayon::prelude::*;
use serde::Serialize;

use crate::categories::{CATEGORIES, CategoryId, Rules, fallback};
use crate::host::Host;
use crate::mounts::Mount;

/// A mount point to walk from, and which path inside the filesystem it shows.
#[derive(Debug, Clone, Serialize)]
pub struct ScanRoot {
    pub mount_point: PathBuf,
    pub fs_root: PathBuf,
}

/// Pick the fewest mounts that together show everything mounted from one
/// filesystem. Bind mounts of a path already visible through another mount
/// (e.g. ostree's `/etc`, which lives inside the deployment under `/sysroot`)
/// are dropped so their contents are only walked once.
pub fn plan_roots(fs_mounts: &[Mount]) -> Vec<ScanRoot> {
    // If something is mounted over the same point twice, only the last is visible.
    let mut by_point: HashMap<&Path, &Mount> = HashMap::new();
    for m in fs_mounts {
        by_point.insert(&m.mount_point, m);
    }
    let mut sorted: Vec<&Mount> = by_point.into_values().collect();
    sorted.sort_by(|a, b| {
        (a.root.components().count(), &a.mount_point)
            .cmp(&(b.root.components().count(), &b.mount_point))
    });
    let mut kept: Vec<&Mount> = Vec::new();
    for m in sorted {
        if !kept.iter().any(|k| m.root.starts_with(&k.root)) {
            kept.push(m);
        }
    }
    kept.into_iter()
        .map(|m| ScanRoot {
            mount_point: m.mount_point.clone(),
            fs_root: m.root.clone(),
        })
        .collect()
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CategoryTotals {
    /// Allocated bytes (`st_blocks × 512`).
    pub bytes: u64,
    /// Sum of file lengths.
    pub apparent_bytes: u64,
    pub files: u64,
    /// Directories we could not open (usually permissions).
    pub unreadable_dirs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanResult {
    pub roots: Vec<ScanRoot>,
    pub categories: Vec<CategoryTotals>,
    pub files: u64,
    pub elapsed: Duration,
}

#[derive(Default)]
struct Acc {
    bytes: AtomicU64,
    apparent: AtomicU64,
    files: AtomicU64,
    unreadable: AtomicU64,
}

struct Walker<'a> {
    host: &'a Host,
    rules: &'a Rules,
    fs_dev: (u32, u32),
    /// Every mount point on the system, keyed by local path.
    mounts: HashMap<PathBuf, &'a Mount>,
    acc: Vec<Acc>,
    hardlinks: DashSet<(u64, u64)>,
    progress: &'a AtomicU64,
}

/// Walk one filesystem. `all_mounts` is the full mount table (needed to know
/// where to stop); `fs_dev` selects the filesystem. `progress` is bumped with
/// the number of files seen so a UI can show activity.
pub fn scan(
    host: &Host,
    rules: &Rules,
    all_mounts: &[Mount],
    fs_dev: (u32, u32),
    progress: &AtomicU64,
) -> ScanResult {
    let start = Instant::now();
    let fs_mounts: Vec<Mount> = all_mounts
        .iter()
        .filter(|m| m.dev == fs_dev)
        .cloned()
        .collect();
    let roots = plan_roots(&fs_mounts);
    let walker = Walker {
        host,
        rules,
        fs_dev,
        mounts: all_mounts
            .iter()
            .map(|m| (host.path(&m.mount_point), m))
            .collect(),
        acc: CATEGORIES.iter().map(|_| Acc::default()).collect(),
        hardlinks: DashSet::new(),
        progress,
    };

    // Metadata walks are latency-bound, so use more threads than cores.
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() * 2)
        .unwrap_or(8)
        .clamp(4, 32);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("failed to start scan threads");
    pool.install(|| {
        roots.par_iter().for_each(|root| {
            let local = host.path(&root.mount_point);
            let cat = rules.match_dir(&root.mount_point).unwrap_or(fallback());
            walker.walk(&local, cat, root);
        });
    });

    ScanResult {
        categories: walker
            .acc
            .iter()
            .map(|a| CategoryTotals {
                bytes: a.bytes.load(Relaxed),
                apparent_bytes: a.apparent.load(Relaxed),
                files: a.files.load(Relaxed),
                unreadable_dirs: a.unreadable.load(Relaxed),
            })
            .collect(),
        files: progress.load(Relaxed),
        roots,
        elapsed: start.elapsed(),
    }
}

impl Walker<'_> {
    fn walk(&self, dir: &Path, cat: CategoryId, root: &ScanRoot) {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => {
                self.acc[cat].unreadable.fetch_add(1, Relaxed);
                return;
            }
        };
        let (mut bytes, mut apparent, mut files) = (0u64, 0u64, 0u64);
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            // DirEntry::metadata does not follow symlinks.
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                bytes += md.blocks() * 512;
                subdirs.push(entry.path());
                continue;
            }
            if md.nlink() > 1 && !self.hardlinks.insert((md.dev(), md.ino())) {
                continue;
            }
            bytes += md.blocks() * 512;
            apparent += md.len();
            files += 1;
        }
        let a = &self.acc[cat];
        a.bytes.fetch_add(bytes, Relaxed);
        a.apparent.fetch_add(apparent, Relaxed);
        a.files.fetch_add(files, Relaxed);
        self.progress.fetch_add(files, Relaxed);

        subdirs.into_par_iter().for_each(|sub| {
            if let Some(m) = self.mounts.get(&sub) {
                if !self.is_self_bind(m, &sub, root) {
                    // Another filesystem, or covered by its own scan root.
                    return;
                }
            }
            let c = self
                .rules
                .match_dir(self.host.host_path(&sub))
                .unwrap_or(cat);
            self.walk(&sub, c, root);
        });
    }

    /// A mount that shows exactly what would be there anyway (same filesystem,
    /// same path) — ostree does this for `/sysroot/ostree/deploy/*/var`.
    fn is_self_bind(&self, m: &Mount, local: &Path, root: &ScanRoot) -> bool {
        if m.dev != self.fs_dev {
            return false;
        }
        let Ok(rel) = local.strip_prefix(self.host.path(&root.mount_point)) else {
            return false;
        };
        m.root == root.fs_root.join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(root: &str, point: &str) -> Mount {
        Mount {
            id: 0,
            parent_id: 0,
            dev: (0, 1),
            root: root.into(),
            mount_point: point.into(),
            fs_type: "btrfs".into(),
            source: "/dev/x".into(),
            options: String::new(),
            super_options: String::new(),
        }
    }

    #[test]
    fn plan_drops_binds_inside_other_mounts() {
        let mounts = vec![
            mount("/var", "/var"),
            mount("/home", "/var/home"),
            mount("/root/ostree/deploy/fedora/deploy/abc.0/etc", "/etc"),
            mount("/root", "/sysroot"),
            mount(
                "/root/ostree/deploy/fedora/var",
                "/sysroot/ostree/deploy/fedora/var",
            ),
        ];
        let mut pts: Vec<_> = plan_roots(&mounts)
            .into_iter()
            .map(|r| r.mount_point)
            .collect();
        pts.sort();
        assert_eq!(
            pts,
            vec![PathBuf::from("/sysroot"), "/var".into(), "/var/home".into()]
        );
    }
}
