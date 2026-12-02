//! Identical files ("duplicates") among a user's own files, and storing
//! them once (dedupe) on filesystems that can share data between files.
//!
//! Finding is fast because most files are ruled out cheaply: first by size,
//! then by a hash of their first and last 64 KiB, and only then by a hash of
//! everything (BLAKE3). A file with several names (hard links) counts once.
//! Copies whose data is already stored once (reflinks, earlier dedupes) are
//! recognized from where the filesystem keeps their data (FIEMAP), so "could
//! free" only counts space that really comes back.
//!
//! Dedupe never deletes anything: the kernel compares the files byte for
//! byte and only then lets them share storage (FIDEDUPERANGE, btrfs and
//! XFS). Each file still behaves as its own: changing one later writes the
//! change somewhere new. It runs as the user who owns the files.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dashmap::DashSet;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::btrfs_ioctl;
use crate::cleanup::{PlanItem, Step};
use crate::extents::{self, Deduped};
use crate::files::SkippedMount;
use crate::host::Host;
use crate::mounts::{self, Mount, VIRTUAL_FS, holds_files, mount_of};
use crate::users::{self, User};

/// Bytes read from each end of a file for the quick first comparison.
const PARTIAL: u64 = 64 << 10;
/// Copies freeing less than this are treated as already stored once (the
/// last partial block of a file can't always be shared).
const STORED_ONCE_SLACK: u64 = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicatesOptions {
    /// Host paths to look under. Empty means the user's home folder.
    pub paths: Vec<PathBuf>,
    /// Leave out files smaller than this (length as programs see it).
    pub min_bytes: u64,
    /// Also look inside other disks and filesystems mounted below the paths.
    pub cross_mounts: bool,
}

impl Default for DuplicatesOptions {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            min_bytes: 1 << 20,
            cross_mounts: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupFile {
    /// Host path. A file with several names (hard links) is listed once.
    pub path: PathBuf,
    /// Space this copy takes on disk on its own (`st_blocks × 512`), before
    /// counting what it shares with other copies.
    pub bytes: u64,
    /// Number of names (hard links) this file has.
    pub links: u64,
    /// Last change of the contents, Unix seconds.
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupGroup {
    /// BLAKE3 hash of the contents, hex.
    pub hash: String,
    /// Length of each copy (as programs see it).
    pub size: u64,
    /// The copies, the one dedupe would keep first.
    pub files: Vec<DupFile>,
    /// Space that comes back by deleting all copies but the first, or by
    /// storing them once. Data a snapshot also holds only comes back once
    /// the snapshot is gone.
    pub could_free: u64,
    /// Bytes of these copies already stored only once (shared).
    pub shared_bytes: u64,
    /// All copies are on one filesystem that can store them once (btrfs
    /// or XFS).
    pub can_dedupe: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicatesResult {
    /// Folders looked in, and filesystems entered on the way.
    pub areas: Vec<PathBuf>,
    /// Most space to gain first.
    pub groups: Vec<DupGroup>,
    /// Sum of every group's `could_free`.
    pub could_free: u64,
    /// Groups of identical files whose data is already stored only once,
    /// and how much space that saves.
    pub stored_once_groups: u64,
    pub stored_once_bytes: u64,
    /// Your files looked at (each hard-linked file once), and how many of
    /// them were big enough to compare.
    pub files: u64,
    pub candidates: u64,
    /// Bytes read to compare contents.
    pub bytes_read: u64,
    /// Files owned by someone else, left out.
    pub other_owners: u64,
    /// Folders and files that couldn't be opened (usually permissions).
    pub unreadable_dirs: u64,
    pub unreadable_files: u64,
    /// Other filesystems below the paths, not looked in.
    pub skipped_mounts: Vec<SkippedMount>,
    /// Read-only btrfs snapshots below the paths, not looked in.
    pub skipped_snapshots: Vec<PathBuf>,
    pub elapsed: Duration,
}

impl DuplicatesResult {
    /// Groups to pass to [`crate::cleanup::Action::DedupeFiles`].
    pub fn dedupe_groups(&self) -> Vec<Vec<PathBuf>> {
        self.groups
            .iter()
            .filter(|g| g.can_dedupe)
            .map(|g| g.files.iter().map(|f| f.path.clone()).collect())
            .collect()
    }
}

/// Open one of the user's own files for reading without following a
/// symlink, blocking on a FIFO or changing its "last opened" time.
fn open_own(p: &Path) -> io::Result<File> {
    let open = |extra: i32| {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | extra)
            .open(p)
    };
    match open(libc::O_NOATIME) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(0),
        r => r,
    }
}

/// (offset in the file, address, length) of one extent.
type Placed = (u64, u64, u64);

/// Where one copy's data is stored.
#[derive(Debug, Clone, Default)]
struct Storage {
    /// Filesystem (superblock device): addresses only compare within one.
    fs: (u32, u32),
    /// (address, length) of each placed extent.
    ranges: Vec<(u64, u64)>,
    /// Bytes with no known address, counted as not shared.
    unplaced: u64,
    /// (offset in the file, address, length) of every extent, when each
    /// has an exact address of its own: two files with the same layout
    /// hold the same data.
    layout: Option<Vec<Placed>>,
}

impl Storage {
    fn read(f: &File, fs: (u32, u32), disk_bytes: u64) -> Self {
        let Ok(list) = extents::extents(f.as_fd()) else {
            return Self {
                fs,
                unplaced: disk_bytes,
                ..Default::default()
            };
        };
        let mut s = Self {
            fs,
            ..Default::default()
        };
        let mut layout = Some(Vec::new());
        for e in &list {
            match e.physical {
                Some(p) => s.ranges.push((p, e.length)),
                None => s.unplaced += e.length,
            }
            match (e.physical, &mut layout) {
                (Some(p), Some(l)) if !e.encoded => l.push((e.logical, p, e.length)),
                _ => layout = None,
            }
        }
        s.layout = layout.filter(|l| !l.is_empty());
        s
    }

    /// Bytes this copy keeps on disk, shared or not.
    fn own(&self) -> u64 {
        extents::union_len(&mut self.ranges.clone()) + self.unplaced
    }
}

/// For identical copies: which one to keep (the one storing the most), what
/// deleting or deduping the others frees, and how many bytes are already
/// shared.
fn sharing(copies: &[Storage]) -> (usize, u64, u64) {
    let own: Vec<u64> = copies.iter().map(Storage::own).collect();
    let mut by_fs: HashMap<(u32, u32), Vec<(u64, u64)>> = HashMap::new();
    let mut distinct = 0;
    for c in copies {
        by_fs.entry(c.fs).or_default().extend(&c.ranges);
        distinct += c.unplaced;
    }
    distinct += by_fs
        .values_mut()
        .map(|r| extents::union_len(r))
        .sum::<u64>();
    let keep = (0..copies.len())
        .max_by_key(|&i| (own[i], std::cmp::Reverse(i)))
        .unwrap_or(0);
    let total: u64 = own.iter().sum();
    (
        keep,
        distinct.saturating_sub(own[keep]),
        total.saturating_sub(distinct),
    )
}

struct Cand {
    /// Host path, and where this process opens it.
    path: PathBuf,
    local: PathBuf,
    size: u64,
    disk: u64,
    links: u64,
    mtime: i64,
    fs: (u32, u32),
}

struct Frame {
    fs: (u32, u32),
    btrfs: bool,
}

struct Walker<'a> {
    host: &'a Host,
    uid: u32,
    opts: &'a DuplicatesOptions,
    mounts: HashMap<PathBuf, &'a Mount>,
    inodes: DashSet<(u64, u64)>,
    cands: Mutex<Vec<Cand>>,
    files: AtomicU64,
    other_owners: AtomicU64,
    unreadable_dirs: AtomicU64,
    areas: Mutex<Vec<PathBuf>>,
    skipped_mounts: Mutex<Vec<SkippedMount>>,
    skipped_snapshots: Mutex<Vec<PathBuf>>,
    progress: &'a AtomicU64,
}

impl Walker<'_> {
    fn host_path(&self, local: &Path) -> PathBuf {
        Path::new("/").join(self.host.host_path(local))
    }

    fn walk(&self, dir: &Path, frame: &Frame) {
        let Ok(entries) = fs::read_dir(dir) else {
            self.unreadable_dirs.fetch_add(1, Relaxed);
            return;
        };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                subdirs.push((entry.path(), md.ino()));
            } else if md.is_file() {
                self.file(entry.path(), &md, frame);
            }
        }
        subdirs.into_par_iter().for_each(|(sub, ino)| {
            if let Some(m) = self.mounts.get(&sub) {
                if !self.opts.cross_mounts || !holds_files(m) {
                    self.skipped_mounts.lock().unwrap().push(SkippedMount {
                        path: self.host_path(&sub),
                        fs_type: m.fs_type.clone(),
                    });
                    return;
                }
                self.areas.lock().unwrap().push(self.host_path(&sub));
                let inner = Frame {
                    fs: m.dev,
                    btrfs: m.fs_type == "btrfs",
                };
                return self.walk(&sub, &inner);
            }
            // A btrfs subvolume's top folder: skip read-only snapshots,
            // whose files can't be changed and are kept on purpose.
            if frame.btrfs
                && ino == btrfs_ioctl::FIRST_FREE_OBJECTID
                && let Ok(d) = File::open(&sub)
                && btrfs_ioctl::subvolume_read_only(d.as_fd()).unwrap_or(false)
            {
                self.skipped_snapshots
                    .lock()
                    .unwrap()
                    .push(self.host_path(&sub));
                return;
            }
            self.walk(&sub, frame);
        });
    }

    fn file(&self, local: PathBuf, md: &fs::Metadata, frame: &Frame) {
        if md.uid() != self.uid {
            self.other_owners.fetch_add(1, Relaxed);
            return;
        }
        if md.nlink() > 1 && !self.inodes.insert((md.dev(), md.ino())) {
            return;
        }
        self.files.fetch_add(1, Relaxed);
        self.progress.fetch_add(1, Relaxed);
        if md.len() == 0 || md.len() < self.opts.min_bytes {
            return;
        }
        self.cands.lock().unwrap().push(Cand {
            path: self.host_path(&local),
            local,
            size: md.len(),
            disk: md.blocks() * 512,
            links: md.nlink(),
            mtime: md.mtime(),
            fs: frame.fs,
        });
    }
}

/// The current user's home folder (host path).
fn own_home(host: &Host) -> Result<PathBuf> {
    let uid = users::current_uid();
    if let Some(u) = users::users(host).into_iter().find(|u| u.uid == uid) {
        return Ok(u.home);
    }
    let home = std::env::var_os("HOME").context("can't tell where your home folder is")?;
    Ok(PathBuf::from(home))
}

/// Hash the first and last [`PARTIAL`] bytes (the whole file if that's
/// all of it).
fn partial_hash(c: &Cand, read: &AtomicU64) -> io::Result<[u8; 32]> {
    let mut f = open_own(&c.local)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; PARTIAL as usize];
    let n = c.size.min(PARTIAL) as usize;
    f.read_exact(&mut buf[..n])?;
    h.update(&buf[..n]);
    let mut total = n as u64;
    if c.size > PARTIAL {
        let tail = (c.size - PARTIAL).max(PARTIAL);
        f.seek(SeekFrom::Start(tail))?;
        let m = (c.size - tail) as usize;
        f.read_exact(&mut buf[..m])?;
        h.update(&buf[..m]);
        total += m as u64;
    }
    read.fetch_add(total, Relaxed);
    Ok(*h.finalize().as_bytes())
}

fn full_hash(c: &Cand, read: &AtomicU64) -> io::Result<[u8; 32]> {
    let f = open_own(&c.local)?;
    let mut h = blake3::Hasher::new();
    let n = h.update_reader(f.take(c.size))?.count();
    read.fetch_add(n, Relaxed);
    if n != c.size {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(*h.finalize().as_bytes())
}

fn can_dedupe_fs(fs_type: &str) -> bool {
    matches!(fs_type, "btrfs" | "xfs")
}

/// Find identical files among the current user's own files under
/// `opts.paths` (default: their home folder). `progress` is bumped with the
/// number of files looked at.
pub fn find(
    host: &Host,
    opts: &DuplicatesOptions,
    all_mounts: &[Mount],
    progress: &AtomicU64,
) -> Result<DuplicatesResult> {
    let start = Instant::now();
    let paths = if opts.paths.is_empty() {
        vec![own_home(host)?]
    } else {
        opts.paths.clone()
    };
    let mut starts: Vec<(PathBuf, PathBuf, &Mount)> = Vec::new();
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
        starts.push((hp, local, m));
    }
    // Drop starting points another one already includes.
    starts.sort_by_key(|s| s.0.components().count());
    let mut kept: Vec<(PathBuf, PathBuf, &Mount)> = Vec::new();
    for s in starts {
        if !kept.iter().any(|k| s.0.starts_with(&k.0)) {
            kept.push(s);
        }
    }
    let fs_types: HashMap<(u32, u32), String> = all_mounts
        .iter()
        .map(|m| (m.dev, m.fs_type.clone()))
        .collect();

    let w = Walker {
        host,
        uid: users::current_uid(),
        opts,
        mounts: all_mounts
            .iter()
            .map(|m| (host.path(&m.mount_point), m))
            .collect(),
        inodes: DashSet::new(),
        cands: Mutex::new(Vec::new()),
        files: AtomicU64::new(0),
        other_owners: AtomicU64::new(0),
        unreadable_dirs: AtomicU64::new(0),
        areas: Mutex::new(kept.iter().map(|k| k.0.clone()).collect()),
        skipped_mounts: Mutex::new(Vec::new()),
        skipped_snapshots: Mutex::new(Vec::new()),
        progress,
    };
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() * 2)
        .unwrap_or(8)
        .clamp(4, 32);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("starting walk threads")?;
    let read = AtomicU64::new(0);
    let unreadable_files = AtomicU64::new(0);
    let groups = pool.install(|| {
        kept.par_iter().for_each(|(_, local, m)| {
            let frame = Frame {
                fs: m.dev,
                btrfs: m.fs_type == "btrfs",
            };
            match fs::symlink_metadata(local) {
                Ok(md) if md.is_dir() => w.walk(local, &frame),
                Ok(md) if md.is_file() => w.file(local.clone(), &md, &frame),
                _ => {}
            }
        });
        let cands = std::mem::take(&mut *w.cands.lock().unwrap());
        compare(cands, &fs_types, &read, &unreadable_files)
    });
    let candidates = groups.1;
    let mut groups = groups.0;

    let mut stored_once_groups = 0;
    let mut stored_once_bytes = 0;
    groups.retain(|g| {
        if g.could_free < STORED_ONCE_SLACK {
            stored_once_groups += 1;
            stored_once_bytes += g.shared_bytes;
            false
        } else {
            true
        }
    });
    groups.sort_by(|a, b| {
        b.could_free
            .cmp(&a.could_free)
            .then(b.size.cmp(&a.size))
            .then_with(|| a.files[0].path.cmp(&b.files[0].path))
    });
    let mut areas = w.areas.into_inner().unwrap_or_default();
    areas.sort();
    let mut skipped_mounts = w.skipped_mounts.into_inner().unwrap_or_default();
    skipped_mounts.sort_by(|a, b| a.path.cmp(&b.path));
    let mut skipped_snapshots = w.skipped_snapshots.into_inner().unwrap_or_default();
    skipped_snapshots.sort();
    Ok(DuplicatesResult {
        areas,
        could_free: groups.iter().map(|g| g.could_free).sum(),
        groups,
        stored_once_groups,
        stored_once_bytes,
        files: w.files.into_inner(),
        candidates,
        bytes_read: read.into_inner(),
        other_owners: w.other_owners.into_inner(),
        unreadable_dirs: w.unreadable_dirs.into_inner(),
        unreadable_files: unreadable_files.into_inner(),
        skipped_mounts,
        skipped_snapshots,
        elapsed: start.elapsed(),
    })
}

/// Group candidates by size, then partial hash, then full hash. Returns the
/// groups (including ones already stored once) and how many files had a
/// same-size partner.
fn compare(
    cands: Vec<Cand>,
    fs_types: &HashMap<(u32, u32), String>,
    read: &AtomicU64,
    unreadable: &AtomicU64,
) -> (Vec<DupGroup>, u64) {
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, c) in cands.iter().enumerate() {
        by_size.entry(c.size).or_default().push(i);
    }
    let same_size: Vec<usize> = by_size
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    let candidates = same_size.len() as u64;

    // Where each one's data is. Copies stored in exactly the same place
    // have the same contents, so only one of them needs reading.
    let storage: HashMap<usize, Storage> = same_size
        .par_iter()
        .filter_map(|&i| {
            let c = &cands[i];
            let f = open_own(&c.local).ok()?;
            Some((i, Storage::read(&f, c.fs, c.disk)))
        })
        .collect();
    let mut first_at = HashMap::new();
    let mut rep: HashMap<usize, usize> = HashMap::new();
    for &i in &same_size {
        let r = match storage
            .get(&i)
            .and_then(|s| Some((s.fs, s.layout.as_deref()?)))
        {
            Some((fs, layout)) => *first_at.entry((cands[i].size, fs, layout)).or_insert(i),
            None => i,
        };
        rep.insert(i, r);
    }

    // Reads only the representatives; failures drop the file.
    let hash_all = |idx: &[usize], f: &(dyn Fn(&Cand) -> io::Result<[u8; 32]> + Sync)| {
        let reps: HashSet<usize> = idx.iter().map(|i| rep[i]).collect();
        let hashes: HashMap<usize, [u8; 32]> = reps
            .into_par_iter()
            .filter_map(|r| match f(&cands[r]) {
                Ok(h) => Some((r, h)),
                Err(_) => {
                    unreadable.fetch_add(1, Relaxed);
                    None
                }
            })
            .collect();
        idx.iter()
            .filter_map(|i| Some((*i, *hashes.get(&rep[i])?)))
            .collect::<Vec<_>>()
    };
    let group_by = |pairs: Vec<(usize, [u8; 32])>| {
        let mut m: HashMap<(u64, [u8; 32]), Vec<usize>> = HashMap::new();
        for (i, h) in pairs {
            m.entry((cands[i].size, h)).or_default().push(i);
        }
        m.into_iter().filter(|(_, v)| v.len() > 1)
    };

    let partial = hash_all(&same_size, &|c| partial_hash(c, read));
    let mut done: Vec<([u8; 32], Vec<usize>)> = Vec::new();
    let mut need_full = Vec::new();
    for ((size, h), v) in group_by(partial) {
        if size <= 2 * PARTIAL {
            done.push((h, v)); // the partial hash read everything
        } else {
            need_full.extend(v);
        }
    }
    let full = hash_all(&need_full, &|c| full_hash(c, read));
    done.extend(group_by(full).map(|((_, h), v)| (h, v)));

    let groups = done
        .into_iter()
        .map(|(h, mut v)| {
            v.sort_by(|a, b| cands[*a].local.cmp(&cands[*b].local));
            let st: Vec<Storage> = v
                .iter()
                .map(|i| {
                    storage.get(i).cloned().unwrap_or(Storage {
                        fs: cands[*i].fs,
                        unplaced: cands[*i].disk,
                        ..Default::default()
                    })
                })
                .collect();
            let (keep, could_free, shared_bytes) = sharing(&st);
            v.swap(0, keep);
            let fs0 = cands[v[0]].fs;
            let can_dedupe = v.iter().all(|i| cands[*i].fs == fs0)
                && fs_types.get(&fs0).is_some_and(|t| can_dedupe_fs(t));
            DupGroup {
                hash: h.iter().map(|b| format!("{b:02x}")).collect(),
                size: cands[v[0]].size,
                files: v
                    .iter()
                    .map(|i| DupFile {
                        path: cands[*i].path.clone(),
                        bytes: cands[*i].disk,
                        links: cands[*i].links,
                        modified: cands[*i].mtime,
                    })
                    .collect(),
                could_free,
                shared_bytes,
                can_dedupe,
            }
        })
        .collect();
    (groups, candidates)
}

/// A filesystem path a caller may name: absolute, with no `.`/`..`.
fn plain_absolute(p: &Path) -> bool {
    p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// The filesystem (superblock device) and its type for an open file.
fn filesystem_of(f: &File, all_mounts: &[Mount]) -> Result<((u32, u32), String)> {
    use rustix::fs::{AtFlags, StatxFlags};
    let st = rustix::fs::statx(f, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    let m = all_mounts
        .iter()
        .find(|m| u64::from(m.id) == st.stx_mnt_id)
        .context("can't tell which filesystem it's on")?;
    Ok((m.dev, m.fs_type.clone()))
}

/// Plan storing each group of identical files once: checks every file is
/// one of `user`'s regular files, all of a group the same length on one
/// btrfs or XFS filesystem, and estimates what comes back.
pub fn plan_dedupe(
    host: &Host,
    user: &User,
    groups: &[Vec<PathBuf>],
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    if user.uid == 0 {
        bail!("dedupe runs as the user who owns the files, not as root");
    }
    let all_mounts = mounts::read_mounts()?;
    let mut named = HashSet::new();
    for g in groups {
        let mut files: Vec<(PathBuf, File)> = Vec::new();
        let mut inodes = HashSet::new();
        let mut size = None;
        let mut fs = None;
        for p in g {
            if !plain_absolute(p) {
                bail!("not a plain absolute path: {}", p.display());
            }
            if !named.insert(p.clone()) {
                bail!("{} is named twice", p.display());
            }
            let f = match open_own(&host.path(p)) {
                // Deleted since it was found: nothing to share.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                r => r.with_context(|| format!("can't open {}", p.display()))?,
            };
            let md = f.metadata()?;
            if !md.is_file() {
                bail!("{} isn't a regular file", p.display());
            }
            if md.uid() != user.uid {
                bail!("{} doesn't belong to {}", p.display(), user.name);
            }
            if *size.get_or_insert(md.len()) != md.len() || md.len() == 0 {
                bail!("{} isn't the same length as the others", p.display());
            }
            let (dev, fs_type) = filesystem_of(&f, &all_mounts)?;
            if !can_dedupe_fs(&fs_type) {
                bail!(
                    "{} is on {fs_type}, which can't store identical files once \
                     (only btrfs and XFS can)",
                    p.display()
                );
            }
            if *fs.get_or_insert(dev) != dev {
                bail!("{} is on another filesystem than the others", p.display());
            }
            // A second name of the same file: nothing to share.
            if inodes.insert((md.dev(), md.ino())) {
                files.push((p.clone(), f));
            }
        }
        if files.len() < 2 {
            continue;
        }
        let st: Vec<Storage> = files
            .iter()
            .map(|(_, f)| {
                let disk = f.metadata().map_or(0, |m| m.blocks() * 512);
                Storage::read(f, fs.unwrap_or_default(), disk)
            })
            .collect();
        let (keep, bytes, _) = sharing(&st);
        if bytes < STORED_ONCE_SLACK {
            continue; // already stored once
        }
        let keep_path = files[keep].0.clone();
        let copies: Vec<PathBuf> = files
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i != keep)
            .map(|(_, (p, _))| p)
            .collect();
        items.push(PlanItem {
            label: format!(
                "{} identical {} of {}",
                copies.len(),
                if copies.len() == 1 { "copy" } else { "copies" },
                keep_path.display()
            ),
            bytes,
        });
        steps.push(Step::Dedupe {
            keep: keep_path,
            copies,
        });
    }
    Ok(())
}

/// Carry out a [`Step::Dedupe`]: re-check each file and let the kernel
/// share what is byte-identical.
pub fn dedupe(host: &Host, keep: &Path, copies: &[PathBuf]) -> Result<()> {
    let uid = users::current_uid();
    let open = |p: &Path| -> Result<(File, fs::Metadata)> {
        let f = open_own(&host.path(p)).with_context(|| format!("can't open {}", p.display()))?;
        let md = f.metadata()?;
        if !md.is_file() || md.uid() != uid {
            bail!("{} isn't one of your regular files", p.display());
        }
        Ok((f, md))
    };
    let (src, smd) = open(keep)?;
    let mut errors = Vec::new();
    for c in copies {
        let r = (|| {
            let (dest, dmd) = open(c)?;
            if (dmd.dev(), dmd.ino()) == (smd.dev(), smd.ino()) {
                return Ok(());
            }
            if dmd.len() != smd.len() {
                bail!(
                    "{} changed length since the check; left as it was",
                    c.display()
                );
            }
            match extents::dedupe(src.as_fd(), dest.as_fd(), smd.len())
                .with_context(|| format!("sharing {} with {}", c.display(), keep.display()))?
            {
                Deduped::Done => Ok(()),
                Deduped::Differs { at } => bail!(
                    "{} differs from {} from byte {at} on (changed since the check?); \
                     that part was left as it was",
                    c.display(),
                    keep.display()
                ),
            }
        })();
        if let Err(e) = r {
            errors.push(format!("{e:#}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(fs: u32, ranges: &[(u64, u64)], unplaced: u64) -> Storage {
        Storage {
            fs: (0, fs),
            ranges: ranges.to_vec(),
            unplaced,
            layout: None,
        }
    }

    #[test]
    fn sharing_counts_only_storage_that_comes_back() {
        // Three separate copies of 100 bytes: two can go.
        let (_, free, shared) = sharing(&[
            st(1, &[(0, 100)], 0),
            st(1, &[(1000, 100)], 0),
            st(1, &[(2000, 100)], 0),
        ]);
        assert_eq!((free, shared), (200, 0));
        // Already stored once (reflinked): nothing to gain.
        let (_, free, shared) = sharing(&[st(1, &[(0, 100)], 0), st(1, &[(0, 100)], 0)]);
        assert_eq!((free, shared), (0, 100));
        // Half shared: only the other half comes back.
        let (_, free, _) = sharing(&[st(1, &[(0, 100)], 0), st(1, &[(0, 50), (500, 50)], 0)]);
        assert_eq!(free, 50);
        // Same addresses on different filesystems are different storage.
        let (_, free, shared) = sharing(&[st(1, &[(0, 100)], 0), st(2, &[(0, 100)], 0)]);
        assert_eq!((free, shared), (100, 0));
        // Unknown placement counts as not shared.
        let (_, free, _) = sharing(&[st(1, &[], 100), st(1, &[], 100)]);
        assert_eq!(free, 100);
    }

    #[test]
    fn finds_identical_files_once_per_inode() {
        let dir = std::env::temp_dir().join(format!("gigamap-dups-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(dir.join("a"), &data).unwrap();
        fs::write(dir.join("sub/b"), &data).unwrap();
        // Same size and same ends, different middle.
        let mut other = data.clone();
        other[150_000] ^= 1;
        fs::write(dir.join("c"), &other).unwrap();
        // A second name of `a` is not another copy.
        fs::hard_link(dir.join("a"), dir.join("a-link")).unwrap();
        let opts = DuplicatesOptions {
            paths: vec![dir.clone()],
            min_bytes: 1,
            cross_mounts: false,
        };
        let mounts = crate::mounts::read_mounts().unwrap();
        let r = find(&Host::default(), &opts, &mounts, &AtomicU64::new(0)).unwrap();
        assert_eq!(r.groups.len(), 1, "{:?}", r.groups);
        let g = &r.groups[0];
        assert_eq!(g.files.len(), 2);
        assert!(g.files.iter().all(|f| !f.path.ends_with("c")));
        assert_eq!(g.size, data.len() as u64);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Needs btrfs or XFS under `target/` (skipped elsewhere, e.g. CI's ext4).
    #[test]
    fn dedupe_shares_identical_data_and_leaves_different_data_alone() {
        let uid = users::current_uid();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("gigamap-dedupe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let mounts = crate::mounts::read_mounts().unwrap();
        let fs_type = mount_of(&dir, &mounts).map(|m| m.fs_type.clone());
        if uid == 0 || !fs_type.as_deref().is_some_and(can_dedupe_fs) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 253) as u8).collect();
        let mut other = data.clone();
        other[700_000] ^= 1;
        for (name, d) in [("a", &data), ("b", &data), ("c", &data), ("d", &other)] {
            fs::write(dir.join(name), d).unwrap();
        }
        let user = User {
            name: "tester".into(),
            uid,
            home: dir.clone(),
        };
        let (mut items, mut steps) = (Vec::new(), Vec::new());
        let groups = vec![
            vec![dir.join("a"), dir.join("b")],
            vec![dir.join("c"), dir.join("d")],
        ];
        plan_dedupe(&Host::default(), &user, &groups, &mut items, &mut steps).unwrap();
        assert_eq!(steps.len(), 2);
        let mut results = Vec::new();
        for s in &steps {
            let Step::Dedupe { keep, copies } = s else {
                panic!("{s:?}")
            };
            results.push(dedupe(&Host::default(), keep, copies));
        }
        assert!(results[0].is_ok(), "{results:?}");
        let err = format!("{:#}", results[1].as_ref().unwrap_err());
        assert!(err.contains("differs"), "{err}");
        // Nothing changed, and a and b now share their storage.
        for (name, d) in [("a", &data), ("b", &data), ("c", &data), ("d", &other)] {
            assert_eq!(&fs::read(dir.join(name)).unwrap(), d, "{name}");
        }
        let (mut items, mut steps) = (Vec::new(), Vec::new());
        plan_dedupe(
            &Host::default(),
            &user,
            &groups[..1],
            &mut items,
            &mut steps,
        )
        .unwrap();
        assert!(steps.is_empty(), "{items:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
