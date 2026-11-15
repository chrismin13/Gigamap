//! Size of one directory tree, for providers that measure specific things
//! (a Flatpak deployment, a container layer) outside the main scan.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use dashmap::DashSet;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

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
        walk(path, md.dev(), own_links, &acc, &seen);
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

fn walk(dir: &Path, dev: u64, own_links: u64, acc: &Acc, seen: &DashSet<(u64, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        acc.unreadable.fetch_add(1, Relaxed);
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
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
    subdirs
        .par_iter()
        .for_each(|d| walk(d, dev, own_links, acc, seen));
}
