//! Statistical on-disk usage for btrfs by sampling random data addresses,
//! the approach btdu pioneered. Requires root.
//!
//! Each sample picks a random byte in the filesystem's data chunks and asks
//! btrfs which files reference the extent stored there. Because samples are
//! taken over physical space, compression, reflinks and snapshots are all
//! accounted for: a category's share of samples is its share of the disk.

use std::collections::HashMap;
use std::ffi::CString;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};

use crate::btrfs::BtrfsFs;
use crate::btrfs_ioctl::{self as ioc, Buffers, Ref};
use crate::categories::{CATEGORIES, CategoryId, Rules};
use crate::host::Host;
use crate::mounts::Mount;
use crate::scan::{ScanRoot, plan_roots};

#[derive(Debug, Clone, Copy)]
pub struct SampleOptions {
    pub duration: Duration,
    pub max_samples: u64,
}

impl Default for SampleOptions {
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(5),
            max_samples: 2_000_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategorySample {
    pub id: String,
    /// On-disk bytes. Data shared between a live file and a snapshot is
    /// attributed to the live file; data shared between live files is split.
    pub bytes: u64,
    /// Bytes referenced only from this category: what deleting everything
    /// in it would free.
    pub exclusive_bytes: u64,
    /// 95% confidence half-width of `bytes`.
    pub margin: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubvolumeSample {
    pub id: u64,
    /// Path from the filesystem's top level.
    pub path: PathBuf,
    /// Where it's visible on the host, if mounted.
    pub mounted_at: Option<PathBuf>,
    /// Share of the disk, splitting shared data evenly between subvolumes.
    pub bytes: u64,
    /// Data only this subvolume references: what deleting it would free.
    pub exclusive_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleResult {
    pub samples: u64,
    /// Samples that landed on data (the rest hit free space inside chunks).
    pub used_samples: u64,
    /// Bytes represented by one used sample.
    pub bytes_per_sample: f64,
    pub categories: Vec<CategorySample>,
    pub subvolumes: Vec<SubvolumeSample>,
    /// Data whose files couldn't be named (deleted but still open, or in a
    /// subvolume being deleted).
    pub unresolved_bytes: u64,
    pub elapsed: Duration,
    /// What each sample hit, for measuring single items afterwards
    /// ([`crate::exact`]). Only in the process that sampled.
    #[serde(skip)]
    pub hits: Option<Arc<Samples>>,
}

/// The files each sample landed in, grouped: samples that hit the same
/// files (e.g. different parts of one big file) are stored once, with a count.
#[derive(Default)]
pub struct Samples {
    /// The filesystem (device number).
    pub dev: (u32, u32),
    /// All samples, including those that landed on free space.
    pub samples: u64,
    /// Samples that landed on data (used to scale `bytes_per_sample`).
    pub used_samples: u64,
    /// Size of the data area the samples were drawn from.
    pub chunk_bytes: u64,
    /// On-disk bytes one sample stands for.
    pub bytes_per_sample: f64,
    /// Each file a sample hit: its host paths, one per hard link. `None`
    /// for a path that isn't visible (a snapshot that isn't mounted). Empty
    /// if the file couldn't be named.
    pub files: Vec<Box<[Option<PathBuf>]>>,
    /// Each set of files (indexes into `files`) that shared the data a
    /// sample hit, and how many samples hit it.
    pub hits: Vec<(Box<[u32]>, u64)>,
}

impl fmt::Debug for Samples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Samples")
            .field("dev", &self.dev)
            .field("files", &self.files.len())
            .field("hits", &self.hits.len())
            .finish()
    }
}

/// Pseudo-category for references that couldn't be resolved to a path.
const UNRESOLVED: usize = usize::MAX;

pub fn sample(
    host: &Host,
    rules: &Rules,
    fs: &BtrfsFs,
    all_mounts: &[Mount],
    opts: SampleOptions,
) -> Result<SampleResult> {
    let start = Instant::now();
    let source = fs
        .mounts
        .first()
        .map(|m| m.source.clone())
        .context("filesystem has no mounts")?;
    let top = open_top_level(&host.path(Path::new(&source)))
        .with_context(|| format!("mounting top level of {source}"))?;
    let top = top.as_fd();

    let chunks: Vec<ioc::Chunk> = ioc::chunks(top)
        .context("reading chunk tree")?
        .into_iter()
        .filter(|c| c.flags & ioc::BLOCK_GROUP_DATA != 0)
        .collect();
    if chunks.is_empty() {
        bail!("no data chunks");
    }
    let mut cum = Vec::with_capacity(chunks.len());
    let mut total = 0u64;
    for c in &chunks {
        total += c.length;
        cum.push(total);
    }

    let fs_mounts: Vec<Mount> = all_mounts
        .iter()
        .filter(|m| m.dev == fs.dev)
        .cloned()
        .collect();
    let roots = plan_roots(&fs_mounts);
    let subvols = open_subvolumes(top)?;
    let ctx = Ctx {
        top,
        rules,
        roots: &roots,
        subvols: &subvols,
        snapshots: CATEGORIES
            .iter()
            .position(|c| c.id == "snapshots")
            .expect("snapshots category"),
        cache: DashMap::new(),
    };

    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let per_thread = opts.max_samples.div_ceil(threads as u64);
    let deadline = start + opts.duration;
    let mut acc = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let ctx = &ctx;
                let cum = &cum;
                let chunks = &chunks;
                s.spawn(move || ctx.run(i as u64, chunks, cum, total, deadline, per_thread))
            })
            .collect();
        let mut acc = Acc::default();
        for h in handles {
            match h.join() {
                Ok(Ok(a)) => acc.merge(a),
                Ok(Err(e)) => return Err(e),
                Err(_) => bail!("sampling thread panicked"),
            }
        }
        Ok(acc)
    })?;
    acc.cats.resize(CATEGORIES.len(), (0.0, 0));

    let n = acc.samples.max(1) as f64;
    let used = acc.samples - acc.free;
    // Use btrfs' exact used-bytes total and the samples only for proportions.
    let bytes_per_sample = if used == 0 {
        0.0
    } else {
        fs.data.disk_used as f64 / used as f64
    };
    let margin = |count: f64| {
        let p = count / n;
        (1.96 * (p * (1.0 - p) / n).sqrt() * total as f64) as u64
    };

    let categories = CATEGORIES
        .iter()
        .zip(&acc.cats)
        .map(|(c, &(dist, excl))| CategorySample {
            id: c.id.to_string(),
            bytes: (dist * bytes_per_sample) as u64,
            exclusive_bytes: (excl as f64 * bytes_per_sample) as u64,
            margin: margin(dist),
        })
        .collect();

    let mut subvolumes: Vec<SubvolumeSample> = subvols
        .iter()
        .map(|(&id, sv)| {
            let (dist, excl) = acc.subvols.get(&id).copied().unwrap_or_default();
            SubvolumeSample {
                id,
                mounted_at: to_host(&roots, &sv.path),
                path: sv.path.clone(),
                bytes: (dist * bytes_per_sample) as u64,
                exclusive_bytes: (excl as f64 * bytes_per_sample) as u64,
            }
        })
        .collect();
    subvolumes.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    // Number each file that was hit, for the item measurement.
    let mut index: HashMap<Ref, u32> = HashMap::new();
    let mut files = Vec::new();
    for (rf, r) in ctx.cache {
        index.insert(rf, files.len() as u32);
        files.push(r.paths.clone());
    }
    let hits = acc
        .sets
        .into_iter()
        .map(|(refs, n)| (refs.iter().map(|r| index[r]).collect(), n))
        .collect();
    let hits = Samples {
        dev: fs.dev,
        samples: acc.samples,
        used_samples: used,
        chunk_bytes: total,
        bytes_per_sample,
        files,
        hits,
    };

    Ok(SampleResult {
        samples: acc.samples,
        used_samples: used,
        bytes_per_sample,
        categories,
        subvolumes,
        unresolved_bytes: (acc.unresolved * bytes_per_sample) as u64,
        elapsed: start.elapsed(),
        hits: Some(Arc::new(hits)),
    })
}

/// Mount the filesystem's top level (subvolid=5) read-only in a private
/// mount namespace on a throwaway thread, keep a directory fd to it, and
/// detach the mount. Nothing is visible to the rest of the system and the
/// mount disappears when the fd is closed.
pub(crate) fn open_top_level(device: &Path) -> io::Result<OwnedFd> {
    let device = CString::new(device.as_os_str().as_encoded_bytes())?;
    std::thread::spawn(move || -> io::Result<OwnedFd> {
        let check = |r: libc::c_int| {
            if r < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(r)
            }
        };
        let target = c"/tmp";
        unsafe {
            // unshare(CLONE_NEWNS) only affects this thread.
            check(libc::unshare(libc::CLONE_NEWNS))?;
            check(libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            ))?;
            check(libc::mount(
                device.as_ptr(),
                target.as_ptr(),
                c"btrfs".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                c"subvolid=5".as_ptr().cast(),
            ))?;
            let fd = libc::open(
                target.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            );
            let err = io::Error::last_os_error();
            libc::umount2(target.as_ptr(), libc::MNT_DETACH);
            if fd < 0 {
                return Err(err);
            }
            Ok(OwnedFd::from_raw_fd(fd))
        }
    })
    .join()
    .map_err(|_| io::Error::other("mount thread panicked"))?
}

struct Subvol {
    path: PathBuf,
    fd: OwnedFd,
}

fn open_subvolumes(top: BorrowedFd) -> Result<HashMap<u64, Subvol>> {
    let ids = ioc::subvolume_ids(top).context("listing subvolumes")?;
    let mut out = HashMap::new();
    for (id, path) in ioc::subvolume_paths(top, &ids) {
        let fd = if id == ioc::FS_TREE {
            top.try_clone_to_owned()?
        } else {
            let rel = path.strip_prefix("/").unwrap_or(&path);
            let Ok(fd) = rustix::fs::openat(
                top,
                rel,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            ) else {
                continue;
            };
            fd
        };
        out.insert(id, Subvol { path, fd });
    }
    Ok(out)
}

/// Host path for a path inside the filesystem, via the mounts the scanner uses.
pub(crate) fn to_host(roots: &[ScanRoot], fs_path: &Path) -> Option<PathBuf> {
    roots
        .iter()
        .filter(|r| fs_path.starts_with(&r.fs_root))
        .max_by_key(|r| r.fs_root.components().count())
        .map(|r| {
            let rel = fs_path.strip_prefix(&r.fs_root).unwrap_or(fs_path);
            if rel.as_os_str().is_empty() {
                r.mount_point.clone()
            } else {
                r.mount_point.join(rel)
            }
        })
}

struct Ctx<'a> {
    top: BorrowedFd<'a>,
    rules: &'a Rules,
    roots: &'a [ScanRoot],
    subvols: &'a HashMap<u64, Subvol>,
    snapshots: CategoryId,
    /// Each inode's paths and their categories.
    cache: DashMap<Ref, Arc<Resolved>>,
}

/// An inode's paths (one per hard link) and the category of each. Empty if
/// it couldn't be named.
struct Resolved {
    cats: Box<[CategoryId]>,
    paths: Box<[Option<PathBuf>]>,
}

#[derive(Default)]
struct Acc {
    samples: u64,
    free: u64,
    unresolved: f64,
    /// Per category: (live-first attributed samples, exclusive samples).
    cats: Vec<(f64, u64)>,
    /// Per subvolume: (evenly split samples, exclusive samples).
    subvols: HashMap<u64, (f64, u64)>,
    /// Samples per set of references (sorted), for item measurement.
    sets: HashMap<Box<[Ref]>, u64>,
}

impl Acc {
    fn merge(&mut self, o: Acc) {
        self.samples += o.samples;
        self.free += o.free;
        self.unresolved += o.unresolved;
        if self.cats.len() < o.cats.len() {
            self.cats.resize(o.cats.len(), (0.0, 0));
        }
        for (a, b) in self.cats.iter_mut().zip(o.cats) {
            a.0 += b.0;
            a.1 += b.1;
        }
        for (k, v) in o.subvols {
            let e = self.subvols.entry(k).or_default();
            e.0 += v.0;
            e.1 += v.1;
        }
        for (k, n) in o.sets {
            *self.sets.entry(k).or_default() += n;
        }
    }
}

impl Ctx<'_> {
    fn run(
        &self,
        seed: u64,
        chunks: &[ioc::Chunk],
        cum: &[u64],
        total: u64,
        deadline: Instant,
        max: u64,
    ) -> Result<Acc> {
        let mut rng = SplitMix(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64),
        );
        let mut acc = Acc {
            cats: vec![(0.0, 0); CATEGORIES.len()],
            ..Default::default()
        };
        let mut bufs = Buffers::default();
        let mut refs = Vec::new();
        let mut entries: Vec<(CategoryId, u64)> = Vec::new();
        let mut key: Vec<Ref> = Vec::new();
        let mut errors = 0u64;

        while acc.samples < max && (!acc.samples.is_multiple_of(64) || Instant::now() < deadline) {
            let r = rng.next() % total;
            let i = cum.partition_point(|&c| c <= r);
            let logical = chunks[i].logical + (r - (cum[i] - chunks[i].length));
            acc.samples += 1;

            match ioc::logical_ino(self.top, logical, &mut bufs, &mut refs) {
                Ok(_) => {}
                Err(e) => {
                    errors += 1;
                    if errors > 1000 && errors * 2 > acc.samples {
                        return Err(e).context("LOGICAL_INO failing");
                    }
                    continue;
                }
            }
            if refs.is_empty() {
                acc.free += 1;
                continue;
            }

            key.clear();
            key.extend_from_slice(&refs);
            key.sort_unstable_by_key(|r| (r.root, r.inum));
            key.dedup();
            match acc.sets.get_mut(&key[..]) {
                Some(n) => *n += 1,
                None => {
                    acc.sets.insert(key.clone().into_boxed_slice(), 1);
                }
            }

            entries.clear();
            for &rf in &refs {
                let r = self.resolve(rf, &mut bufs);
                if r.cats.is_empty() {
                    entries.push((UNRESOLVED, rf.root));
                }
                entries.extend(r.cats.iter().map(|&c| (c, rf.root)));
            }

            // Live files win over snapshots; split the rest evenly.
            let live = entries
                .iter()
                .filter(|(c, _)| *c != self.snapshots && *c != UNRESOLVED)
                .count();
            let w = 1.0 / if live > 0 { live } else { entries.len() } as f64;
            for &(c, _) in &entries {
                if live > 0 && (c == self.snapshots || c == UNRESOLVED) {
                    continue;
                }
                if c == UNRESOLVED {
                    acc.unresolved += w;
                } else {
                    acc.cats[c].0 += w;
                }
            }
            let first = entries[0];
            if first.0 != UNRESOLVED && entries.iter().all(|e| e.0 == first.0) {
                acc.cats[first.0].1 += 1;
            }

            let ws = 1.0 / entries.len() as f64;
            for &(_, root) in &entries {
                acc.subvols.entry(root).or_default().0 += ws;
            }
            if entries.iter().all(|e| e.1 == first.1) {
                acc.subvols.entry(first.1).or_default().1 += 1;
            }
        }
        Ok(acc)
    }

    fn resolve(&self, rf: Ref, bufs: &mut Buffers) -> Arc<Resolved> {
        if let Some(c) = self.cache.get(&rf) {
            return c.clone();
        }
        let paths: Box<[Option<PathBuf>]> = match self.subvols.get(&rf.root) {
            None => Box::new([]),
            Some(sv) => ioc::ino_paths(sv.fd.as_fd(), rf.inum, bufs)
                .unwrap_or_default()
                .iter()
                .map(|p| to_host(self.roots, &sv.path.join(p)))
                .collect(),
        };
        let cats = paths
            .iter()
            .map(|h| {
                h.as_ref()
                    .map_or(self.snapshots, |h| self.rules.categorize(h))
            })
            .collect();
        let r = Arc::new(Resolved { cats, paths });
        self.cache.insert(rf, r.clone());
        r
    }
}

pub(crate) struct SplitMix(pub(crate) u64);

impl SplitMix {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}
