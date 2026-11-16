//! The biggest and oldest single files under some folders.
//!
//! One parallel walk keeps only the current top N of each list, so memory
//! stays small however many files there are. The walk never leaves the
//! filesystem it starts on (like `du -x`), and never walks the same place
//! twice when one folder is also mounted somewhere else.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dashmap::DashSet;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::mounts::Mount;
use crate::scan::plan_roots;
use crate::users;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesOptions {
    /// Host paths to look under. Empty means the default: the whole system
    /// when running as root, otherwise the user's home folder.
    pub paths: Vec<PathBuf>,
    /// How many files each list keeps.
    pub count: usize,
    /// Leave out files smaller than this (by the size used for ranking).
    pub min_bytes: u64,
    /// Rank by apparent size (the length programs see) instead of space on disk.
    pub by_apparent: bool,
    pub largest: bool,
    pub oldest: bool,
    pub unused: bool,
    /// Change dates before this (Unix seconds) are treated as placeholders,
    /// not real dates: packaging tools set fixed old dates on purpose (npm
    /// uses 1985, zip files 1980, Flatpak 1970).
    pub real_dates_from: i64,
}

/// 1990-01-01: earlier change dates are almost always placeholders.
pub const PLACEHOLDER_DATES_BEFORE: i64 = 631_152_000;

impl Default for FilesOptions {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            count: 20,
            min_bytes: 1 << 20,
            by_apparent: false,
            largest: true,
            oldest: true,
            unused: false,
            real_dates_from: PLACEHOLDER_DATES_BEFORE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Host path. A file with several hard links is listed once, under the
    /// first name the walk found.
    pub path: PathBuf,
    /// Space on disk (`st_blocks × 512`). Smaller than `apparent_bytes` for
    /// sparse files (holes take no space), e.g. virtual machine disks.
    pub bytes: u64,
    /// Length of the file as programs see it (`st_size`).
    pub apparent_bytes: u64,
    /// Number of names (hard links) this file has. Above 1, deleting one name
    /// frees nothing until every other name is gone too.
    pub links: u64,
    pub uid: u32,
    /// Last change of the contents, Unix seconds.
    pub modified: i64,
    /// Last read, Unix seconds. See [`AccessTimes`] for how exact it is.
    pub accessed: i64,
    /// Last change to the file or its details (renamed, permissions…), or
    /// when it was put here; programs can't set this one.
    pub status_changed: i64,
}

impl FileEntry {
    /// Last time the file was read, changed, moved or put here. Errs on the
    /// recent side, so a file never looks unused for longer than it is.
    pub fn last_used(&self) -> i64 {
        self.modified.max(self.accessed).max(self.status_changed)
    }
}

/// How a mount keeps "last opened" times (`atime`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessTimes {
    /// `strictatime`: every read is recorded.
    Exact,
    /// `relatime` (the usual default): recorded on the first read after a
    /// change, then at most once a day.
    Daily,
    /// `noatime`: reads aren't recorded, so the time means nothing.
    NotKept,
}

impl AccessTimes {
    fn of(m: &Mount) -> Self {
        let has = |o: &str| m.options.split(',').any(|x| x == o);
        if has("noatime") {
            Self::NotKept
        } else if has("relatime") {
            Self::Daily
        } else {
            Self::Exact
        }
    }
}

/// A place the walk went into: a starting folder, or a mount inside one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Area {
    pub path: PathBuf,
    pub fs_type: String,
    pub access_times: AccessTimes,
}

/// A mount the walk did not go into because it is another filesystem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedMount {
    pub path: PathBuf,
    pub fs_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesResult {
    pub areas: Vec<Area>,
    /// Biggest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub largest: Option<Vec<FileEntry>>,
    /// Oldest change first. Files without a real date are left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest: Option<Vec<FileEntry>>,
    /// Longest unused (see [`FileEntry::last_used`]) first. Only files where
    /// read times are kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unused: Option<Vec<FileEntry>>,
    /// Every file looked at, each hard-linked file once.
    pub files: u64,
    pub bytes: u64,
    pub apparent_bytes: u64,
    /// Files whose change date is a placeholder (see
    /// [`FilesOptions::real_dates_from`]), left out of the "oldest" list.
    pub undated_files: u64,
    /// Folders that couldn't be opened (usually permissions).
    pub unreadable_dirs: u64,
    pub skipped_mounts: Vec<SkippedMount>,
    pub elapsed: Duration,
}

/// Filesystems that only show kernel state or devices; nothing on disk.
const VIRTUAL_FS: &[&str] = &[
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

/// Where to look when no path is given: everything on the disks that hold
/// the system and home folders when root (each place once, as `report`
/// walks it), otherwise the user's own home folder.
pub fn default_paths(host: &Host, all_mounts: &[Mount]) -> Result<Vec<PathBuf>> {
    let users = users::users(host);
    if rustix::process::geteuid().is_root() {
        let mut wanted: Vec<PathBuf> = vec!["/".into(), "/var".into()];
        wanted.extend(users.iter().map(|u| u.home.clone()));
        let mut devs: Vec<(u32, u32)> = Vec::new();
        for p in &wanted {
            if let Some(m) = mount_of(p, all_mounts)
                && !VIRTUAL_FS.contains(&m.fs_type.as_str())
                && !matches!(
                    m.fs_type.as_str(),
                    "overlay" | "tmpfs" | "squashfs" | "erofs"
                )
                && !devs.contains(&m.dev)
            {
                devs.push(m.dev);
            }
        }
        let mut out = Vec::new();
        for dev in devs {
            let ms: Vec<Mount> = all_mounts
                .iter()
                .filter(|m| m.dev == dev)
                .cloned()
                .collect();
            out.extend(plan_roots(&ms).into_iter().map(|r| r.mount_point));
        }
        out.sort();
        return Ok(out);
    }
    let uid = users::current_uid();
    if let Some(u) = users.iter().find(|u| u.uid == uid) {
        return Ok(vec![u.home.clone()]);
    }
    let home = std::env::var_os("HOME").context("can't tell where your home folder is")?;
    Ok(vec![PathBuf::from(home)])
}

/// The mount that shows `host_path` (the deepest one; the last one if
/// several are stacked on the same point).
fn mount_of<'a>(host_path: &Path, all_mounts: &'a [Mount]) -> Option<&'a Mount> {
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

/// One starting point, or a mount entered on the way: maps local paths under
/// `local_base` to paths inside the filesystem under `fs_base`.
struct Frame {
    dev: (u32, u32),
    local_base: PathBuf,
    fs_base: PathBuf,
    atime_ok: bool,
}

struct Ranked {
    key: i64,
    entry: FileEntry,
}

impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> Ordering {
        self.key
            .cmp(&o.key)
            .then_with(|| o.entry.path.cmp(&self.entry.path))
    }
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Ranked {}

/// The `n` entries with the highest keys seen so far. Shared by all walk
/// threads; the lock is only taken by files that would make the list.
struct Top {
    n: usize,
    /// Lowest key in the list once it is full; anything not above it is out.
    floor: AtomicI64,
    heap: Mutex<BinaryHeap<Reverse<Ranked>>>,
}

impl Top {
    fn new(n: usize) -> Self {
        Self {
            n,
            floor: AtomicI64::new(i64::MIN),
            heap: Mutex::new(BinaryHeap::with_capacity(n + 1)),
        }
    }

    fn wants(&self, key: i64) -> bool {
        self.n > 0 && key > self.floor.load(Relaxed)
    }

    fn offer(&self, key: i64, entry: FileEntry) {
        let mut h = self.heap.lock().unwrap_or_else(|e| e.into_inner());
        h.push(Reverse(Ranked { key, entry }));
        if h.len() > self.n {
            h.pop();
        }
        if h.len() == self.n
            && let Some(Reverse(min)) = h.peek()
        {
            self.floor.store(min.key, Relaxed);
        }
    }

    fn into_sorted(self) -> Vec<FileEntry> {
        let h = self.heap.into_inner().unwrap_or_else(|e| e.into_inner());
        // Ascending by Reverse = descending by key.
        h.into_sorted_vec()
            .into_iter()
            .map(|Reverse(r)| r.entry)
            .collect()
    }
}

struct Walker<'a> {
    host: &'a Host,
    opts: &'a FilesOptions,
    /// Every mount point on the system, keyed by local path.
    mounts: HashMap<PathBuf, &'a Mount>,
    /// (filesystem, path inside it) of every starting point: mounts showing
    /// something under these are walked through the starting point instead.
    covered: Vec<((u32, u32), PathBuf)>,
    largest: Top,
    oldest: Top,
    unused: Top,
    hardlinks: DashSet<(u64, u64)>,
    files: AtomicU64,
    bytes: AtomicU64,
    apparent: AtomicU64,
    undated: AtomicU64,
    unreadable: AtomicU64,
    areas: Mutex<Vec<Area>>,
    skipped: Mutex<Vec<SkippedMount>>,
    progress: &'a AtomicU64,
}

/// Walk `opts.paths` (or the defaults) and keep the top files of each list.
/// `progress` is bumped with the number of files seen.
pub fn find(
    host: &Host,
    opts: &FilesOptions,
    all_mounts: &[Mount],
    progress: &AtomicU64,
) -> Result<FilesResult> {
    let start = Instant::now();
    let paths = if opts.paths.is_empty() {
        default_paths(host, all_mounts)?
    } else {
        opts.paths.clone()
    };

    // Resolve each starting point to (host path, its mount, path inside the fs).
    let mut starts: Vec<(PathBuf, &Mount, PathBuf)> = Vec::new();
    for p in &paths {
        let local = fs::canonicalize(host.path(p))
            .with_context(|| format!("can't open {}", p.display()))?;
        let hp = Path::new("/").join(host.host_path(&local));
        let m = mount_of(&hp, all_mounts)
            .with_context(|| format!("no mount found for {}", hp.display()))?;
        if VIRTUAL_FS.contains(&m.fs_type.as_str()) {
            bail!(
                "{} only shows system information ({}), nothing stored on disk",
                hp.display(),
                m.fs_type
            );
        }
        let rel = hp.strip_prefix(&m.mount_point).unwrap_or(Path::new(""));
        starts.push((hp.clone(), m, m.root.join(rel)));
    }
    // Drop starting points another one already includes.
    starts.sort_by_key(|(_, _, fsp)| fsp.components().count());
    let mut kept: Vec<(PathBuf, &Mount, PathBuf)> = Vec::new();
    for s in starts {
        if !kept
            .iter()
            .any(|k| k.1.dev == s.1.dev && s.2.starts_with(&k.2))
        {
            kept.push(s);
        }
    }

    let w = Walker {
        host,
        opts,
        mounts: all_mounts
            .iter()
            .map(|m| (host.path(&m.mount_point), m))
            .collect(),
        covered: kept.iter().map(|k| (k.1.dev, k.2.clone())).collect(),
        largest: Top::new(if opts.largest { opts.count } else { 0 }),
        oldest: Top::new(if opts.oldest { opts.count } else { 0 }),
        unused: Top::new(if opts.unused { opts.count } else { 0 }),
        hardlinks: DashSet::new(),
        files: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        apparent: AtomicU64::new(0),
        undated: AtomicU64::new(0),
        unreadable: AtomicU64::new(0),
        areas: Mutex::new(Vec::new()),
        skipped: Mutex::new(Vec::new()),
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
        .context("starting walk threads")?;
    pool.install(|| {
        kept.par_iter().for_each(|(hp, m, fsp)| {
            let local = host.path(hp);
            w.enter_area(hp, m);
            let frame = Frame {
                dev: m.dev,
                local_base: local.clone(),
                fs_base: fsp.clone(),
                atime_ok: AccessTimes::of(m) != AccessTimes::NotKept,
            };
            match fs::symlink_metadata(&local) {
                Ok(md) if md.is_dir() => w.walk(&local, &frame),
                Ok(md) => w.file(&local, &md, &frame),
                Err(_) => {
                    w.unreadable.fetch_add(1, Relaxed);
                }
            }
        });
    });

    let mut areas = w.areas.into_inner().unwrap_or_default();
    areas.sort_by(|a, b| a.path.cmp(&b.path));
    let mut skipped_mounts = w.skipped.into_inner().unwrap_or_default();
    skipped_mounts.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(FilesResult {
        areas,
        largest: opts.largest.then(|| w.largest.into_sorted()),
        oldest: opts.oldest.then(|| w.oldest.into_sorted()),
        unused: opts.unused.then(|| w.unused.into_sorted()),
        files: w.files.into_inner(),
        bytes: w.bytes.into_inner(),
        apparent_bytes: w.apparent.into_inner(),
        undated_files: w.undated.into_inner(),
        unreadable_dirs: w.unreadable.into_inner(),
        skipped_mounts,
        elapsed: start.elapsed(),
    })
}

impl Walker<'_> {
    fn enter_area(&self, host_path: &Path, m: &Mount) {
        self.areas.lock().unwrap().push(Area {
            path: host_path.to_path_buf(),
            fs_type: m.fs_type.clone(),
            access_times: AccessTimes::of(m),
        });
    }

    fn walk(&self, dir: &Path, frame: &Frame) {
        let Ok(entries) = fs::read_dir(dir) else {
            self.unreadable.fetch_add(1, Relaxed);
            return;
        };
        let mut subdirs = Vec::new();
        let mut n = 0;
        for entry in entries.flatten() {
            // DirEntry::metadata does not follow symlinks.
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                subdirs.push(entry.path());
            } else {
                n += 1;
                self.file(&entry.path(), &md, frame);
            }
        }
        self.progress.fetch_add(n, Relaxed);

        subdirs.into_par_iter().for_each(|sub| {
            let Some(m) = self.mounts.get(&sub) else {
                return self.walk(&sub, frame);
            };
            let host_path = Path::new("/").join(self.host.host_path(&sub));
            if m.dev != frame.dev || VIRTUAL_FS.contains(&m.fs_type.as_str()) {
                self.skipped.lock().unwrap().push(SkippedMount {
                    path: host_path,
                    fs_type: m.fs_type.clone(),
                });
                return;
            }
            let rel = sub.strip_prefix(&frame.local_base).unwrap_or(Path::new(""));
            if m.root == frame.fs_base.join(rel) {
                // Shows exactly what would be here anyway (ostree does this).
                return self.walk(&sub, frame);
            }
            if self
                .covered
                .iter()
                .any(|(d, p)| *d == m.dev && m.root.starts_with(p))
            {
                // Another view of something walked from a starting point.
                return;
            }
            self.enter_area(&host_path, m);
            let inner = Frame {
                dev: m.dev,
                local_base: sub.clone(),
                fs_base: m.root.clone(),
                atime_ok: AccessTimes::of(m) != AccessTimes::NotKept,
            };
            self.walk(&sub, &inner);
        });
    }

    fn file(&self, path: &Path, md: &fs::Metadata, frame: &Frame) {
        if md.nlink() > 1 && !self.hardlinks.insert((md.dev(), md.ino())) {
            return;
        }
        let bytes = md.blocks() * 512;
        self.files.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        self.apparent.fetch_add(md.len(), Relaxed);
        let (mtime, atime, ctime) = (md.mtime(), md.atime(), md.ctime());
        let dated = mtime >= self.opts.real_dates_from.max(1);
        if !dated {
            self.undated.fetch_add(1, Relaxed);
        }
        if !md.is_file() {
            return;
        }
        let size = if self.opts.by_apparent {
            md.len()
        } else {
            bytes
        };
        if size < self.opts.min_bytes {
            return;
        }
        let size_key = size.min(i64::MAX as u64) as i64;
        let want_largest = self.largest.wants(size_key);
        let want_oldest = dated && self.oldest.wants(-mtime);
        let used = mtime.max(atime).max(ctime);
        let want_unused = frame.atime_ok && used > 0 && self.unused.wants(-used);
        if !(want_largest || want_oldest || want_unused) {
            return;
        }
        let entry = FileEntry {
            path: Path::new("/").join(self.host.host_path(path)),
            bytes,
            apparent_bytes: md.len(),
            links: md.nlink(),
            uid: md.uid(),
            modified: mtime,
            accessed: atime,
            status_changed: ctime,
        };
        if want_largest {
            self.largest.offer(size_key, entry.clone());
        }
        if want_oldest {
            self.oldest.offer(-mtime, entry.clone());
        }
        if want_unused {
            self.unused.offer(-used, entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_keeps_highest_and_skips_hardlink_duplicates() {
        let dir = std::env::temp_dir().join(format!("gigamap-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        for (name, kib) in [("a", 64), ("b", 256), ("sub/c", 128), ("d", 8)] {
            fs::write(dir.join(name), vec![1u8; kib * 1024]).unwrap();
        }
        // A second name for the biggest file must not show it twice.
        fs::hard_link(dir.join("b"), dir.join("sub/b2")).unwrap();
        let opts = FilesOptions {
            paths: vec![dir.clone()],
            count: 2,
            min_bytes: 16 * 1024,
            ..Default::default()
        };
        let mounts = crate::mounts::read_mounts().unwrap();
        let r = find(&Host::default(), &opts, &mounts, &AtomicU64::new(0)).unwrap();
        let names: Vec<_> = r
            .largest
            .unwrap()
            .iter()
            .map(|e| e.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names[0] == "b" || names[0] == "b2", "{names:?}");
        assert_eq!(names[1], "c");
        assert_eq!(r.files, 4);
        let _ = fs::remove_dir_all(&dir);
    }
}
