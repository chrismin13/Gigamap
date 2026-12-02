//! Size of one directory tree, for providers that measure specific things
//! (a Flatpak deployment, a container layer) outside the main scan.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use dashmap::DashSet;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::host::Host;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Allocated bytes, each inode counted once.
    pub bytes: u64,
    /// Bytes in files with no hard links outside the expected ones, i.e. what
    /// deleting this tree would free (ignoring reflinks/snapshots).
    pub exclusive_bytes: u64,
    pub files: u64,
    pub unreadable_dirs: u64,
}

impl Usage {
    pub fn complete(&self) -> bool {
        self.unreadable_dirs == 0
    }
}

#[derive(Default)]
struct Acc {
    bytes: AtomicU64,
    exclusive: AtomicU64,
    files: AtomicU64,
    unreadable: AtomicU64,
}

/// Measure `path` without crossing into other filesystems/subvolumes.
///
/// `own_links` is how many hard links a file has when nothing outside this
/// tree shares it: 1 normally, 2 for Flatpak deployments (the deployed file
/// plus its object in the repo).
pub fn usage(path: &Path, own_links: u64) -> Usage {
    let Ok(md) = fs::symlink_metadata(path) else {
        return Usage::default();
    };
    let acc = Acc::default();
    let seen = DashSet::new();
    if md.is_dir() {
        walk(path, md.dev(), own_links, &acc, &seen, &AtomicU64::new(0));
    } else {
        add(&md, own_links, &acc, &seen);
    }
    Usage {
        bytes: acc.bytes.load(Relaxed),
        exclusive_bytes: acc.exclusive.load(Relaxed),
        files: acc.files.load(Relaxed),
        unreadable_dirs: acc.unreadable.load(Relaxed),
    }
}

fn add(md: &fs::Metadata, own_links: u64, acc: &Acc, seen: &DashSet<(u64, u64)>) {
    if md.nlink() > 1 && !seen.insert((md.dev(), md.ino())) {
        return;
    }
    let b = md.blocks() * 512;
    acc.bytes.fetch_add(b, Relaxed);
    if md.nlink() <= own_links {
        acc.exclusive.fetch_add(b, Relaxed);
    }
    acc.files.fetch_add(1, Relaxed);
}

fn walk(
    dir: &Path,
    dev: u64,
    own_links: u64,
    acc: &Acc,
    seen: &DashSet<(u64, u64)>,
    progress: &AtomicU64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        acc.unreadable.fetch_add(1, Relaxed);
        return;
    };
    let mut subdirs = Vec::new();
    let mut n = 0;
    for entry in entries.flatten() {
        n += 1;
        let Ok(md) = entry.metadata() else { continue };
        if md.is_dir() {
            if md.dev() == dev {
                acc.bytes.fetch_add(md.blocks() * 512, Relaxed);
                subdirs.push(entry.path());
            }
        } else {
            add(&md, own_links, acc, seen);
        }
    }
    progress.fetch_add(n, Relaxed);
    subdirs
        .par_iter()
        .for_each(|d| walk(d, dev, own_links, acc, seen, progress));
}

/// One folder's contents, each with its total size, for browsing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Listing {
    /// Host path of the folder.
    pub path: PathBuf,
    /// Largest first.
    pub entries: Vec<Entry>,
    /// False if the folder itself couldn't be opened.
    pub readable: bool,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    /// Another disk or storage area is mounted here: not looked into (like
    /// `du -x`), so its size is 0.
    pub mount: bool,
    /// Allocated bytes; a file with several names in this folder counts once.
    pub bytes: u64,
    pub files: u64,
    pub unreadable_dirs: u64,
    /// Last change of the entry itself, Unix seconds.
    pub modified: i64,
}

/// List `path` (a host path) with the size of everything in it. Doesn't
/// cross into other filesystems; `progress` counts entries looked at.
pub fn list(host: &Host, path: &Path, progress: &AtomicU64) -> Listing {
    let start = Instant::now();
    let local = host.path(path);
    // Follow a symlink on `path` itself (e.g. `/home` -> `var/home` on atomic
    // Fedora) so children aren't misread as being on another filesystem.
    let dev = fs::metadata(&local).map(|m| m.dev()).ok();
    let read = fs::read_dir(&local).ok();
    let readable = read.is_some() && dev.is_some();
    let children: Vec<(String, PathBuf, fs::Metadata)> = read
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            Some((e.file_name().to_string_lossy().into_owned(), e.path(), md))
        })
        .collect();
    // Shared across entries so a hard-linked file counts once in total.
    let seen = DashSet::new();
    let mut entries: Vec<Entry> = children
        .par_iter()
        .map(|(name, p, md)| {
            let acc = Acc::default();
            let mount = md.is_dir() && Some(md.dev()) != dev;
            if md.is_dir() && !mount {
                acc.bytes.fetch_add(md.blocks() * 512, Relaxed);
                walk(p, md.dev(), 1, &acc, &seen, progress);
            } else if !md.is_dir() {
                add(md, 1, &acc, &seen);
            }
            progress.fetch_add(1, Relaxed);
            Entry {
                name: name.clone(),
                dir: md.is_dir(),
                mount,
                bytes: acc.bytes.load(Relaxed),
                files: acc.files.load(Relaxed),
                unreadable_dirs: acc.unreadable.load(Relaxed),
                modified: md.mtime(),
            }
        })
        .collect();
    entries.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.name.cmp(&b.name)));
    Listing {
        path: path.to_path_buf(),
        entries,
        readable,
        elapsed: start.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_counts_hard_links_once_and_stays_on_one_filesystem() {
        let root = std::env::temp_dir().join(format!("gigamap-du-list-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/deep")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("a/deep/big"), vec![1u8; 200_000]).unwrap();
        fs::hard_link(root.join("a/deep/big"), root.join("b/same")).unwrap();
        fs::write(root.join("loose"), vec![1u8; 10_000]).unwrap();
        let l = list(&Host::default(), &root, &AtomicU64::new(0));
        assert!(l.readable);
        let total: u64 = l.entries.iter().map(|e| e.bytes).sum();
        let one = |n: &str| l.entries.iter().find(|e| e.name == n).unwrap();
        let big = fs::metadata(root.join("a/deep/big")).unwrap().blocks() * 512;
        // The shared file is in exactly one of the two folders' totals.
        assert!(one("a").bytes.min(one("b").bytes) < big);
        assert!(total < 2 * big);
        assert_eq!(one("a").files + one("b").files, 1);
        assert!(!one("loose").dir);
        fs::remove_dir_all(root).unwrap();
    }
}
