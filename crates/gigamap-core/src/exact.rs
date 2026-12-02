//! Attribute btrfs extent samples to individual items: top folders, Flatpak
//! apps and runtimes, Podman and Docker containers/images/volumes, Steam games,
//! developer caches, VM disk images, named caches, and OS versions.
//!
//! Uses the same accounting rules as category sampling ([`crate::sample`]):
//! - Live files win over snapshots for `bytes`; data shared between live files
//!   is split evenly, so items partitioning space (like a category's top
//!   folders) add up to the real disk usage.
//! - `exclusive_bytes` counts only extents referenced nowhere outside the item
//!   (not in another item, not reflinked elsewhere, and not held by a
//!   snapshot): what deleting *only* that item actually frees on disk.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::categories::{CATEGORIES, CategoryId, Rules};
use crate::containers::{Container, Image};
use crate::docker::Source as DockerSource;
use crate::flatpak::Installation;
use crate::host::Host;
use crate::mounts::Mount;
use crate::ostree::{self, Deployment, OsStorage};
use crate::report::Report;
use crate::sample::Samples;
use crate::scan::{FolderUsage, ScanRoot};

/// Exact on-disk usage for one item, from btrfs extent sampling (root only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exact {
    /// On-disk bytes attributed to this item (reflects compression, shared
    /// copies and snapshots).
    pub bytes: u64,
    /// What deleting only this item would actually free on disk (zero for
    /// data shared with another item or a snapshot).
    pub exclusive_bytes: u64,
    /// 95% confidence half-width of `bytes`.
    pub margin: u64,
}

impl Exact {
    fn add(self, o: Self) -> Self {
        Self {
            bytes: self.bytes + o.bytes,
            exclusive_bytes: self.exclusive_bytes + o.exclusive_bytes,
            margin: (self.margin as f64).hypot(o.margin as f64) as u64,
        }
    }
}

fn to_exact(s: &Samples, dist: f64, excl: u64) -> Exact {
    let exclusive_bytes = (excl as f64 * s.bytes_per_sample) as u64;
    let bytes = ((dist * s.bytes_per_sample) as u64).max(exclusive_bytes);
    let margin = if s.used_samples == 0 || dist <= 0.0 {
        0
    } else {
        let used = s.used_samples as f64;
        let q = (dist / used).clamp(0.0, 1.0);
        (1.96 * (q * (1.0 - q) / used).sqrt() * used * s.bytes_per_sample) as u64
    };
    Exact {
        bytes,
        exclusive_bytes,
        margin,
    }
}

/// Fill `exact` fields across `report` using the samples already collected in
/// `report.filesystems`. Does nothing if no filesystem was sampled.
pub fn fill(host: &Host, all_mounts: &[Mount], rules: &Rules, report: &mut Report) {
    let by_dev: HashMap<(u32, u32), Arc<Samples>> = report
        .filesystems
        .iter()
        .filter_map(|f| f.sampled.as_ref()?.hits.clone())
        .map(|s| (s.dev, s))
        .collect();
    if by_dev.is_empty() {
        return;
    }

    let snapshots_cat = CATEGORIES
        .iter()
        .position(|c| c.id == "snapshots")
        .expect("snapshots category");

    // 1. Top folders: measured directly against their own filesystem's samples.
    for fs in &mut report.filesystems {
        let (Some(hits), Some(bd)) = (
            fs.sampled.as_ref().and_then(|s| s.hits.as_ref()),
            fs.breakdown.as_mut(),
        ) else {
            continue;
        };
        measure_folders(
            hits,
            &bd.scan.roots,
            rules,
            snapshots_cat,
            &mut bd.scan.folders,
        );
    }

    let index = MountIndex::new(all_mounts, &by_dev);

    // 2. Flatpak refs (handle hard links to each installation's repo/objects).
    if let Some(fp) = &mut report.flatpak {
        for inst in &mut fp.installations {
            measure_flatpak(host, &index, rules, snapshots_cat, inst);
        }
    }

    // 3. System versions (ostree deployments + commit-graph object masks).
    if let (Some(deps), Some(storage)) = (&mut report.deployments, &report.os_storage) {
        measure_ostree(host, &index, rules, snapshots_cat, deps, storage);
    }

    // 4. All path-based items across providers, grouped per sampled filesystem
    // so each filesystem's hit table is scanned only once.
    measure_providers(host, &index, rules, snapshots_cat, report);
}

// --- Filesystem / path helpers ---

struct MountIndex<'a> {
    /// Mount points sorted deepest first (last mount wins per mount point).
    mounts: Vec<(&'a Path, (u32, u32))>,
    by_dev: &'a HashMap<(u32, u32), Arc<Samples>>,
}

impl<'a> MountIndex<'a> {
    fn new(all_mounts: &'a [Mount], by_dev: &'a HashMap<(u32, u32), Arc<Samples>>) -> Self {
        let mut by_point: HashMap<&'a Path, (u32, u32)> = HashMap::new();
        for m in all_mounts {
            by_point.insert(m.mount_point.as_path(), m.dev);
        }
        let mut mounts: Vec<_> = by_point.into_iter().collect();
        mounts.sort_by(|a, b| {
            b.0.components()
                .count()
                .cmp(&a.0.components().count())
                .then_with(|| a.0.cmp(b.0))
        });
        Self { mounts, by_dev }
    }

    /// The sampled filesystem covering `host_path`, if any.
    fn dev_of(&self, host_path: &Path) -> Option<(u32, u32)> {
        self.mounts
            .iter()
            .find(|(mp, _)| host_path.starts_with(mp))
            .map(|(_, dev)| *dev)
            .filter(|dev| self.by_dev.contains_key(dev))
    }

    fn samples(&self, dev: (u32, u32)) -> Option<&Samples> {
        self.by_dev.get(&dev).map(Arc::as_ref)
    }
}

/// Resolve symlinks via `host` when the path exists, returning a host path;
/// falls back to `p` as-is (so synthetic paths in tests work too).
fn canonical(host: &Host, p: &Path) -> PathBuf {
    match fs::canonicalize(host.path(p)) {
        Ok(local) => PathBuf::from("/").join(host.host_path(&local)),
        Err(_) => p.to_path_buf(),
    }
}

/// Fast path-to-item lookup by directory prefix or exact file path.
#[derive(Default)]
struct PathMatcher {
    dirs: HashMap<PathBuf, Vec<usize>>,
    files: HashMap<PathBuf, Vec<usize>>,
    min_dir_depth: usize,
    max_dir_depth: usize,
}

impl PathMatcher {
    fn add_dir(&mut self, dir: PathBuf, item: usize) {
        let d = dir.components().count();
        if self.dirs.is_empty() {
            self.min_dir_depth = d;
            self.max_dir_depth = d;
        } else {
            self.min_dir_depth = self.min_dir_depth.min(d);
            self.max_dir_depth = self.max_dir_depth.max(d);
        }
        let v = self.dirs.entry(dir).or_default();
        if !v.contains(&item) {
            v.push(item);
        }
    }

    fn add_file(&mut self, file: PathBuf, item: usize) {
        let v = self.files.entry(file).or_default();
        if !v.contains(&item) {
            v.push(item);
        }
    }

    fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    /// All item indices matching file path `p` (deduplicated).
    fn matches(&self, p: &Path) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(v) = self.files.get(p) {
            out.extend_from_slice(v);
        }
        if !self.dirs.is_empty() {
            let mut cur = p.parent();
            let mut depth = p.components().count().saturating_sub(1);
            while let Some(anc) = cur {
                if depth < self.min_dir_depth {
                    break;
                }
                if depth <= self.max_dir_depth
                    && let Some(v) = self.dirs.get(anc)
                {
                    for &id in v {
                        if !out.contains(&id) {
                            out.push(id);
                        }
                    }
                }
                cur = anc.parent();
                depth = depth.saturating_sub(1);
            }
        }
        out
    }

    /// First item index matching `p` (when items are known to be disjoint).
    fn first_match(&self, p: &Path) -> Option<usize> {
        if let Some(v) = self.files.get(p)
            && let Some(&id) = v.first()
        {
            return Some(id);
        }
        if !self.dirs.is_empty() {
            let mut cur = p.parent();
            let mut depth = p.components().count().saturating_sub(1);
            while let Some(anc) = cur {
                if depth < self.min_dir_depth {
                    break;
                }
                if depth <= self.max_dir_depth
                    && let Some(v) = self.dirs.get(anc)
                    && let Some(&id) = v.first()
                {
                    return Some(id);
                }
                cur = anc.parent();
                depth = depth.saturating_sub(1);
            }
        }
        None
    }
}

// --- 1. Top folders ---

#[derive(Clone, Copy)]
enum FolderTag {
    Live(Option<usize>),
    Snapshot(Option<usize>),
    Unresolved,
}

/// Which `FolderUsage` bucket (`(path, loose_files)`) a file belongs to,
/// mirroring `scan::Walker::walk`.
fn folder_bucket(path: &Path, roots: &[ScanRoot], rules: &Rules) -> Option<(PathBuf, bool)> {
    let root = roots
        .iter()
        .filter(|r| path.starts_with(&r.mount_point))
        .max_by_key(|r| r.mount_point.components().count())?;
    let parent = path.parent()?;
    // Walk from the file's parent up to the scan root; the deepest directory
    // matching a category pattern (or the root itself) is the category's top.
    let mut cat_top = root.mount_point.as_path();
    let mut cur = Some(parent);
    while let Some(dir) = cur {
        if rules.match_dir(dir).is_some() {
            cat_top = dir;
            break;
        }
        if dir == root.mount_point {
            break;
        }
        cur = dir.parent();
    }
    if parent == cat_top {
        Some((cat_top.to_path_buf(), true))
    } else {
        let first = path.strip_prefix(cat_top).ok()?.components().next()?;
        Some((cat_top.join(first), false))
    }
}

fn measure_folders(
    s: &Samples,
    roots: &[ScanRoot],
    rules: &Rules,
    snapshots_cat: CategoryId,
    folders: &mut [FolderUsage],
) {
    if folders.is_empty() {
        return;
    }
    let folder_id: HashMap<(&Path, bool), usize> = folders
        .iter()
        .enumerate()
        .map(|(i, f)| ((f.path.as_path(), f.loose_files), i))
        .collect();

    let file_tags: Vec<Vec<FolderTag>> = s
        .files
        .iter()
        .map(|paths| {
            if paths.is_empty() {
                return vec![FolderTag::Unresolved];
            }
            paths
                .iter()
                .map(|p_opt| match p_opt {
                    None => FolderTag::Snapshot(None),
                    Some(p) => {
                        let idx = folder_bucket(p, roots, rules)
                            .and_then(|(b, loose)| folder_id.get(&(b.as_path(), loose)).copied());
                        if rules.categorize(p) == snapshots_cat {
                            FolderTag::Snapshot(idx)
                        } else {
                            FolderTag::Live(idx)
                        }
                    }
                })
                .collect()
        })
        .collect();

    let mut dist = vec![0.0f64; folders.len()];
    let mut excl = vec![0u64; folders.len()];

    for (file_ids, count) in &s.hits {
        let mut total = 0usize;
        let mut live = 0usize;
        let mut only: Option<usize> = None;
        let mut exclusive = true;

        for &fid in file_ids {
            for &tag in &file_tags[fid as usize] {
                total += 1;
                let idx = match tag {
                    FolderTag::Live(i) => {
                        live += 1;
                        i
                    }
                    FolderTag::Snapshot(i) => i,
                    FolderTag::Unresolved => None,
                };
                if exclusive {
                    match (only, idx) {
                        (_, None) => exclusive = false,
                        (None, Some(i)) => only = Some(i),
                        (Some(a), Some(b)) if a != b => exclusive = false,
                        _ => {}
                    }
                }
            }
        }
        if total == 0 {
            continue;
        }
        let w = *count as f64 / if live > 0 { live } else { total } as f64;
        for &fid in file_ids {
            for &tag in &file_tags[fid as usize] {
                match tag {
                    FolderTag::Live(Some(i)) => dist[i] += w,
                    FolderTag::Snapshot(Some(i)) if live == 0 => dist[i] += w,
                    _ => {}
                }
            }
        }
        if exclusive && let Some(i) = only {
            excl[i] += *count;
        }
    }

    for (i, f) in folders.iter_mut().enumerate() {
        f.exact = Some(to_exact(s, dist[i], excl[i]));
    }
    folders.sort_by(|a, b| {
        let ab = a.exact.map_or(a.bytes, |e| e.bytes);
        let bb = b.exact.map_or(b.bytes, |e| e.bytes);
        bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
    });
}

// --- 2. Flatpak refs ---

fn measure_flatpak(
    host: &Host,
    index: &MountIndex,
    rules: &Rules,
    snapshots_cat: CategoryId,
    inst: &mut Installation,
) {
    if inst.refs.is_empty() {
        return;
    }
    let inst_path = canonical(host, &inst.path);
    let Some(s) = index.dev_of(&inst_path).and_then(|d| index.samples(d)) else {
        return;
    };
    let mut matcher = PathMatcher::default();
    for (i, r) in inst.refs.iter().enumerate() {
        let dir = inst_path
            .join(r.kind.dir())
            .join(&r.id)
            .join(&r.arch)
            .join(&r.branch);
        matcher.add_dir(dir, i);
    }
    let repo_objects = inst_path.join("repo/objects");

    // Pre-resolve each sampled inode for this installation. Deployed Flatpak
    // files are hard-linked into `repo/objects`; when an inode has a deployed
    // link, its backing link in `repo/objects` is dropped when the last
    // deployed ref is uninstalled, so ignore that backing link here.
    struct FileInfo {
        unresolved: bool,
        has_none: bool,
        live_count: usize,
        /// `(is_live, matched_ref)` for each effective `Some` path.
        paths: Vec<(bool, Option<usize>)>,
    }

    let info: Vec<FileInfo> = s
        .files
        .iter()
        .map(|raw| {
            if raw.is_empty() {
                return FileInfo {
                    unresolved: true,
                    has_none: false,
                    live_count: 0,
                    paths: Vec::new(),
                };
            }
            let has_deployed = raw
                .iter()
                .flatten()
                .any(|p| matcher.first_match(p).is_some());
            let mut has_none = false;
            let mut live_count = 0;
            let mut paths = Vec::with_capacity(raw.len());
            for p_opt in raw {
                match p_opt {
                    None => has_none = true,
                    Some(p) => {
                        if has_deployed && p.starts_with(&repo_objects) {
                            continue;
                        }
                        let is_live = rules.categorize(p) != snapshots_cat;
                        if is_live {
                            live_count += 1;
                        }
                        paths.push((is_live, matcher.first_match(p)));
                    }
                }
            }
            FileInfo {
                unresolved: false,
                has_none,
                live_count,
                paths,
            }
        })
        .collect();

    let mut dist = vec![0.0f64; inst.refs.len()];
    let mut excl = vec![0u64; inst.refs.len()];

    for (file_ids, count) in &s.hits {
        let mut live = 0usize;
        let mut only: Option<usize> = None;
        let mut exclusive = true;

        for &fid in file_ids {
            let fi = &info[fid as usize];
            live += fi.live_count;
            if fi.unresolved || fi.has_none {
                exclusive = false;
            }
            if exclusive {
                for &(_, r) in &fi.paths {
                    match (only, r) {
                        (_, None) => {
                            exclusive = false;
                            break;
                        }
                        (None, Some(i)) => only = Some(i),
                        (Some(a), Some(b)) if a != b => {
                            exclusive = false;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        if live > 0 {
            let w = *count as f64 / live as f64;
            for &fid in file_ids {
                for &(is_live, r) in &info[fid as usize].paths {
                    if is_live && let Some(i) = r {
                        dist[i] += w;
                    }
                }
            }
        }
        if exclusive && let Some(i) = only {
            excl[i] += *count;
        }
    }

    for (i, r) in inst.refs.iter_mut().enumerate() {
        r.exact = Some(to_exact(s, dist[i], excl[i]));
    }
}

// --- 3. System versions (ostree deployments) ---

fn measure_ostree(
    host: &Host,
    index: &MountIndex,
    rules: &Rules,
    snapshots_cat: CategoryId,
    deps: &mut [Deployment],
    storage: &OsStorage,
) {
    if deps.is_empty() || !storage.has_details() {
        return;
    }
    let repo_root = canonical(host, Path::new(ostree::REPO));
    let Some(s) = index.dev_of(&repo_root).and_then(|d| index.samples(d)) else {
        return;
    };
    let n = deps.len().min(64);
    let versions_mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };

    let mut dep_matcher = PathMatcher::default();
    for (i, d) in deps.iter().take(n).enumerate() {
        dep_matcher.add_dir(canonical(host, &d.dir()), i);
        dep_matcher.add_dir(canonical(host, &OsStorage::backing_dir(d)), i);
    }
    let repo_objects = repo_root.join("objects");

    struct FileMask {
        used: u64,
        /// Deployment bit if every path of this inode belongs exclusively to
        /// that single deployment; 0 otherwise.
        excl: u64,
        /// Live paths outside ostree deployments and repo objects.
        ext_live: u32,
    }

    let info: Vec<FileMask> = s
        .files
        .iter()
        .map(|raw| {
            if raw.is_empty() {
                return FileMask {
                    used: 0,
                    excl: 0,
                    ext_live: 0,
                };
            }
            let mut used = 0u64;
            let mut excl = versions_mask;
            let mut ext_live = 0u32;
            for p_opt in raw {
                let Some(p) = p_opt else {
                    excl = 0;
                    continue;
                };
                if let Some(i) = dep_matcher.first_match(p) {
                    let bit = 1u64 << i;
                    used |= bit;
                    excl &= bit;
                } else if let Ok(rel) = p.strip_prefix(&repo_objects) {
                    let m = storage.object_mask(rel).unwrap_or(0);
                    used |= m & versions_mask;
                    if m.count_ones() == 1 && (m & versions_mask) != 0 {
                        excl &= m;
                    } else {
                        excl = 0;
                    }
                } else {
                    excl = 0;
                    if rules.categorize(p) != snapshots_cat {
                        ext_live += 1;
                    }
                }
            }
            FileMask {
                used,
                excl,
                ext_live,
            }
        })
        .collect();

    let mut dist = vec![0.0f64; n];
    let mut excl = vec![0u64; n];

    for (file_ids, count) in &s.hits {
        let mut hit_used = 0u64;
        let mut hit_excl = versions_mask;
        let mut ext_live = 0u32;
        for &fid in file_ids {
            let fi = &info[fid as usize];
            hit_used |= fi.used;
            hit_excl &= fi.excl;
            ext_live += fi.ext_live;
        }
        if hit_used != 0 {
            let w = *count as f64 / (1 + ext_live) as f64;
            let mut m = hit_used;
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                dist[i] += w;
                m &= m - 1;
            }
        }
        if hit_excl != 0 {
            let i = hit_excl.trailing_zeros() as usize;
            excl[i] += *count;
        }
    }

    for (i, d) in deps.iter_mut().take(n).enumerate() {
        d.exact = Some(to_exact(s, dist[i], excl[i]));
    }
}

// --- 4. General path-based provider items ---

/// One path-based item registered for measurement on one sampled filesystem.
struct PathItem {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
    /// When `Some`, `exclusive_bytes` matches these directories instead of
    /// `dirs`/`files` (used for container images, where deleting an image only
    /// deletes layers no other image shares).
    excl_dirs: Option<Vec<PathBuf>>,
}

#[derive(Default)]
struct Batch {
    items: Vec<PathItem>,
}

impl Batch {
    fn push(&mut self, item: PathItem) -> usize {
        let id = self.items.len();
        self.items.push(item);
        id
    }

    fn run(&self, s: &Samples, rules: &Rules, snapshots_cat: CategoryId) -> Vec<Exact> {
        if self.items.is_empty() {
            return Vec::new();
        }
        let mut all_matcher = PathMatcher::default();
        let mut excl_matcher = PathMatcher::default();
        for (id, item) in self.items.iter().enumerate() {
            for d in &item.dirs {
                all_matcher.add_dir(d.clone(), id);
            }
            for f in &item.files {
                all_matcher.add_file(f.clone(), id);
            }
            match &item.excl_dirs {
                Some(ed) => {
                    for d in ed {
                        excl_matcher.add_dir(d.clone(), id);
                    }
                }
                None => {
                    for d in &item.dirs {
                        excl_matcher.add_dir(d.clone(), id);
                    }
                    for f in &item.files {
                        excl_matcher.add_file(f.clone(), id);
                    }
                }
            }
        }
        if all_matcher.is_empty() && excl_matcher.is_empty() {
            return vec![Exact::default(); self.items.len()];
        }

        struct FileHits {
            unresolved: bool,
            has_none: bool,
            live_count: usize,
            /// Per `Some` path: `(is_live, all_items, excl_items)`.
            paths: Vec<(bool, Vec<usize>, Vec<usize>)>,
        }

        let file_hits: Vec<FileHits> = s
            .files
            .iter()
            .map(|raw| {
                if raw.is_empty() {
                    return FileHits {
                        unresolved: true,
                        has_none: false,
                        live_count: 0,
                        paths: Vec::new(),
                    };
                }
                let mut has_none = false;
                let mut live_count = 0;
                let mut paths = Vec::with_capacity(raw.len());
                for p_opt in raw {
                    match p_opt {
                        None => has_none = true,
                        Some(p) => {
                            let is_live = rules.categorize(p) != snapshots_cat;
                            if is_live {
                                live_count += 1;
                            }
                            paths.push((is_live, all_matcher.matches(p), excl_matcher.matches(p)));
                        }
                    }
                }
                FileHits {
                    unresolved: false,
                    has_none,
                    live_count,
                    paths,
                }
            })
            .collect();

        let mut dist = vec![0.0f64; self.items.len()];
        let mut excl = vec![0u64; self.items.len()];

        for (file_ids, count) in &s.hits {
            let mut live = 0usize;
            let mut excl_ok = true;
            for &fid in file_ids {
                let fh = &file_hits[fid as usize];
                live += fh.live_count;
                if fh.unresolved || fh.has_none || fh.paths.is_empty() {
                    excl_ok = false;
                }
            }
            if live > 0 {
                let w = *count as f64 / live as f64;
                for &fid in file_ids {
                    for (is_live, all_items, _) in &file_hits[fid as usize].paths {
                        if *is_live {
                            for &item in all_items {
                                dist[item] += w;
                            }
                        }
                    }
                }
            }
            if excl_ok && let Some(&first_fid) = file_ids.first() {
                let candidates = &file_hits[first_fid as usize].paths[0].2;
                for &item in candidates {
                    let all_match = file_ids.iter().all(|&fid| {
                        file_hits[fid as usize]
                            .paths
                            .iter()
                            .all(|(_, _, ei)| ei.contains(&item))
                    });
                    if all_match {
                        excl[item] += *count;
                    }
                }
            }
        }

        dist.into_iter()
            .zip(excl)
            .map(|(d, e)| to_exact(s, d, e))
            .collect()
    }
}

/// Handle referencing one or more per-filesystem batch slots (normally 1; more
/// only if a single item's paths span two sampled btrfs filesystems).
type Handle = Vec<((u32, u32), usize)>;
type Handles = Vec<Option<Handle>>;

struct Collector<'a> {
    host: &'a Host,
    index: &'a MountIndex<'a>,
    batches: HashMap<(u32, u32), Batch>,
}

impl<'a> Collector<'a> {
    fn new(host: &'a Host, index: &'a MountIndex<'a>) -> Self {
        Self {
            host,
            index,
            batches: HashMap::new(),
        }
    }

    /// Register an item owning `dirs` (all must be on sampled filesystems).
    fn add_dirs(&mut self, dirs: &[PathBuf]) -> Option<Handle> {
        if dirs.is_empty() {
            return None;
        }
        let mut by_dev: HashMap<(u32, u32), Vec<PathBuf>> = HashMap::new();
        for d in dirs {
            let p = canonical(self.host, d);
            let dev = self.index.dev_of(&p)?;
            by_dev.entry(dev).or_default().push(p);
        }
        let mut handle = Vec::with_capacity(by_dev.len());
        for (dev, ds) in by_dev {
            let id = self.batches.entry(dev).or_default().push(PathItem {
                dirs: ds,
                files: Vec::new(),
                excl_dirs: None,
            });
            handle.push((dev, id));
        }
        Some(handle)
    }

    /// Register a single file (e.g. a VM disk image).
    fn add_file(&mut self, file: &Path) -> Option<Handle> {
        let p = canonical(self.host, file);
        let dev = self.index.dev_of(&p)?;
        let id = self.batches.entry(dev).or_default().push(PathItem {
            dirs: Vec::new(),
            files: vec![p],
            excl_dirs: None,
        });
        Some(vec![(dev, id)])
    }

    /// Register a container image (all layers for `bytes`, unique layers for
    /// `exclusive_bytes`).
    fn add_image(
        &mut self,
        layer_dirs: &[PathBuf],
        unique_layer_dirs: &[PathBuf],
    ) -> Option<Handle> {
        if layer_dirs.is_empty() {
            return None;
        }
        let mut all_by_dev: HashMap<(u32, u32), Vec<PathBuf>> = HashMap::new();
        for d in layer_dirs {
            let p = canonical(self.host, d);
            let dev = self.index.dev_of(&p)?;
            all_by_dev.entry(dev).or_default().push(p);
        }
        let mut excl_by_dev: HashMap<(u32, u32), Vec<PathBuf>> = HashMap::new();
        for d in unique_layer_dirs {
            let p = canonical(self.host, d);
            if let Some(dev) = self.index.dev_of(&p) {
                excl_by_dev.entry(dev).or_default().push(p);
            }
        }
        let mut handle = Vec::with_capacity(all_by_dev.len());
        for (dev, ds) in all_by_dev {
            let ed = excl_by_dev.remove(&dev).unwrap_or_default();
            let id = self.batches.entry(dev).or_default().push(PathItem {
                dirs: ds,
                files: Vec::new(),
                excl_dirs: Some(ed),
            });
            handle.push((dev, id));
        }
        Some(handle)
    }

    fn run(self, rules: &Rules, snapshots_cat: CategoryId) -> HashMap<(u32, u32), Vec<Exact>> {
        self.batches
            .into_iter()
            .filter_map(|(dev, batch)| {
                let s = self.index.samples(dev)?;
                Some((dev, batch.run(s, rules, snapshots_cat)))
            })
            .collect()
    }
}

fn resolve(results: &HashMap<(u32, u32), Vec<Exact>>, h: Option<Handle>) -> Option<Exact> {
    let h = h?;
    let mut acc: Option<Exact> = None;
    for (dev, id) in h {
        let e = results.get(&dev)?[id];
        acc = Some(match acc {
            Some(prev) => prev.add(e),
            None => e,
        });
    }
    acc
}

fn measure_providers(
    host: &Host,
    index: &MountIndex,
    rules: &Rules,
    snapshots_cat: CategoryId,
    report: &mut Report,
) {
    let mut col = Collector::new(host, index);

    // Register every item, storing handles in parallel structures.
    let podman_handles: Vec<(Handles, Handles)> = report
        .containers
        .iter()
        .flat_map(|c| &c.stores)
        .map(|s| register_containers_and_images(&mut col, &s.containers, &s.images))
        .collect();

    let docker_handles: Vec<(Handles, Handles, Handles)> = report
        .docker
        .iter()
        .flatten()
        .map(|s| {
            let (ch, ih) = register_containers_and_images(&mut col, &s.containers, &s.images);
            let vh = s
                .volumes
                .iter()
                .map(|v| {
                    let d = v.dir.as_ref()?;
                    if s.source != DockerSource::Disk && !host.path(d).is_dir() {
                        return None;
                    }
                    col.add_dirs(std::slice::from_ref(d))
                })
                .collect();
            (ch, ih, vh)
        })
        .collect();

    let steam_handles: Vec<Vec<Vec<Option<Handle>>>> = report
        .steam
        .iter()
        .flat_map(|st| &st.installs)
        .map(|inst| {
            inst.libraries
                .iter()
                .map(|lib| {
                    lib.games
                        .iter()
                        .map(|g| col.add_dirs(std::slice::from_ref(&g.install_dir)))
                        .collect()
                })
                .collect()
        })
        .collect();

    let dev_handles: Vec<Option<Handle>> = report
        .dev_caches
        .iter()
        .flat_map(|dc| &dc.caches)
        .map(|c| col.add_dirs(&c.paths))
        .collect();

    let vm_handles: Vec<Option<Handle>> = report
        .vms
        .iter()
        .flat_map(|v| &v.images)
        .map(|img| col.add_file(&img.path))
        .collect();

    let app_cache_handles: Vec<Option<Handle>> = report
        .app_caches
        .iter()
        .flat_map(|ac| &ac.caches)
        .map(|c| col.add_dirs(std::slice::from_ref(&c.path)))
        .collect();

    // Run once per sampled filesystem.
    let results = col.run(rules, snapshots_cat);

    // Write back exact numbers.
    if let Some(c) = &mut report.containers {
        for (s, (ch, ih)) in c.stores.iter_mut().zip(podman_handles) {
            apply_containers_and_images(&results, &mut s.containers, &mut s.images, ch, ih);
        }
    }
    if let Some(stores) = &mut report.docker {
        for (s, (ch, ih, vh)) in stores.iter_mut().zip(docker_handles) {
            apply_containers_and_images(&results, &mut s.containers, &mut s.images, ch, ih);
            for (v, h) in s.volumes.iter_mut().zip(vh) {
                v.exact = resolve(&results, h);
            }
        }
    }
    if let Some(st) = &mut report.steam {
        for (inst, lh) in st.installs.iter_mut().zip(steam_handles) {
            for (lib, gh) in inst.libraries.iter_mut().zip(lh) {
                for (g, h) in lib.games.iter_mut().zip(gh) {
                    g.exact = resolve(&results, h);
                }
            }
        }
    }
    if let Some(dc) = &mut report.dev_caches {
        for (c, h) in dc.caches.iter_mut().zip(dev_handles) {
            c.exact = resolve(&results, h);
        }
    }
    if let Some(v) = &mut report.vms {
        for (img, h) in v.images.iter_mut().zip(vm_handles) {
            img.exact = resolve(&results, h);
        }
    }
    if let Some(ac) = &mut report.app_caches {
        for (c, h) in ac.caches.iter_mut().zip(app_cache_handles) {
            c.exact = resolve(&results, h);
        }
    }
}

fn register_containers_and_images(
    col: &mut Collector,
    containers: &[Container],
    images: &[Image],
) -> (Handles, Handles) {
    let ch = containers.iter().map(|c| col.add_dirs(&c.dirs)).collect();
    let ih = images
        .iter()
        .map(|i| col.add_image(&i.layer_dirs, &i.unique_layer_dirs))
        .collect();
    (ch, ih)
}

fn apply_containers_and_images(
    results: &HashMap<(u32, u32), Vec<Exact>>,
    containers: &mut [Container],
    images: &mut [Image],
    ch: Handles,
    ih: Handles,
) {
    for (c, h) in containers.iter_mut().zip(ch) {
        c.exact = resolve(results, h);
    }
    for (i, h) in images.iter_mut().zip(ih) {
        i.exact = resolve(results, h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appcaches::{AppCachesReport, CacheKind, NamedCache};
    use crate::containers::{ContainerKind, ContainersReport, Store as PodmanStore};
    use crate::devcaches::{DevCache, DevCachesReport, DevTool};
    use crate::docker::{Store as DockerStore, Volume as DockerVolume};
    use crate::flatpak::{FlatpakRef, FlatpakReport, RefKind};
    use crate::ostree::OsStorage;
    use crate::ostree_repo;
    use crate::steam::{Game, Library, SteamInstall, SteamReport};
    use crate::vms::{DiskImage, ImageFormat, VmReport};

    const MIB: u64 = 1 << 20;

    fn mount(dev: (u32, u32), mp: &str, fs_type: &str) -> Mount {
        Mount {
            id: 0,
            parent_id: 0,
            dev,
            root: "/".into(),
            mount_point: mp.into(),
            fs_type: fs_type.into(),
            source: "/dev/x".into(),
            options: String::new(),
            super_options: String::new(),
        }
    }

    /// Build a `Samples` where 1 sample = 1 MiB.
    fn samples(
        dev: (u32, u32),
        files: Vec<Vec<Option<&str>>>,
        hits: Vec<(Vec<u32>, u64)>,
    ) -> Samples {
        let used: u64 = hits.iter().map(|(_, n)| *n).sum();
        Samples {
            dev,
            samples: used,
            used_samples: used,
            chunk_bytes: used * MIB,
            bytes_per_sample: MIB as f64,
            files: files
                .into_iter()
                .map(|v| {
                    v.into_iter()
                        .map(|o| o.map(PathBuf::from))
                        .collect::<Vec<_>>()
                        .into_boxed_slice()
                })
                .collect(),
            hits: hits
                .into_iter()
                .map(|(ids, n)| (ids.into_boxed_slice(), n))
                .collect(),
        }
    }

    #[test]
    fn folders_exclude_nested_categories_and_handle_reflinks_and_snapshots() {
        let rules = Rules::builtin();
        let snap_cat = CATEGORIES.iter().position(|c| c.id == "snapshots").unwrap();
        let roots = vec![ScanRoot {
            mount_point: "/var/home".into(),
            fs_root: "/home".into(),
        }];
        let s = samples(
            (0, 1),
            vec![
                // 0: unique file in /var/home/alice/docs
                vec![Some("/var/home/alice/docs/a.bin")],
                // 1: file in /var/home/alice/shared (reflinked to bob)
                vec![Some("/var/home/alice/shared/x.bin")],
                // 2: reflink in /var/home/bob/shared
                vec![Some("/var/home/bob/shared/x.bin")],
                // 3: snapshotted file in /var/home/alice
                vec![Some("/var/home/alice/snap.bin")],
                // 4: unmounted snapshot copy
                vec![None],
                // 5: nested category (~/.cache/pip) — must NOT count under /var/home/alice!
                vec![Some("/var/home/alice/.cache/pip/wheel.whl")],
                // 6: loose file directly in /var/home
                vec![Some("/var/home/loose.txt")],
                // 7, 8: two reflinks inside the SAME folder (alice)
                vec![Some("/var/home/alice/dup1.bin")],
                vec![Some("/var/home/alice/dup2.bin")],
            ],
            vec![
                (vec![0], 100),   // 100 MiB unique to alice
                (vec![1, 2], 80), // 80 MiB split 40/40 between alice & bob, 0 excl
                (vec![3, 4], 60), // 60 MiB live to alice, 0 excl (snapshot holds it)
                (vec![5], 50),    // 50 MiB in caches/pip, NOT in home/alice
                (vec![6], 10),    // 10 MiB loose in /var/home
                (vec![7, 8], 40), // 40 MiB reflinked within alice -> 40 bytes, 40 excl
            ],
        );

        let mut folders = vec![
            FolderUsage {
                path: "/var/home/alice".into(),
                category: "home".into(),
                bytes: 0,
                files: 0,
                loose_files: false,
                exact: None,
            },
            FolderUsage {
                path: "/var/home/bob".into(),
                category: "home".into(),
                bytes: 0,
                files: 0,
                loose_files: false,
                exact: None,
            },
            FolderUsage {
                path: "/var/home".into(),
                category: "home".into(),
                bytes: 0,
                files: 0,
                loose_files: true,
                exact: None,
            },
            FolderUsage {
                path: "/var/home/alice/.cache/pip".into(),
                category: "caches".into(),
                bytes: 0,
                files: 0,
                loose_files: false,
                exact: None,
            },
        ];

        measure_folders(&s, &roots, &rules, snap_cat, &mut folders);
        let get = |p: &str, loose: bool| {
            folders
                .iter()
                .find(|f| f.path == Path::new(p) && f.loose_files == loose)
                .unwrap()
                .exact
                .unwrap()
        };

        let alice = get("/var/home/alice", false);
        assert_eq!(alice.bytes, (100 + 40 + 60 + 40) * MIB);
        assert_eq!(alice.exclusive_bytes, (100 + 40) * MIB);

        let bob = get("/var/home/bob", false);
        assert_eq!(bob.bytes, 40 * MIB);
        assert_eq!(bob.exclusive_bytes, 0);

        let loose = get("/var/home", true);
        assert_eq!(loose.bytes, 10 * MIB);
        assert_eq!(loose.exclusive_bytes, 10 * MIB);

        let pip = get("/var/home/alice/.cache/pip", false);
        assert_eq!(pip.bytes, 50 * MIB);
        assert_eq!(pip.exclusive_bytes, 50 * MIB);

        // Home folders add up to the exact home total (290 MiB); caches is 50 MiB;
        // together 340 MiB = total samples!
        assert_eq!(alice.bytes + bob.bytes + loose.bytes + pip.bytes, 340 * MIB);
    }

    #[test]
    fn flatpak_ignores_repo_backing_hardlinks_and_detects_shared_and_snapshots() {
        let rules = Rules::builtin();
        let snap_cat = CATEGORIES.iter().position(|c| c.id == "snapshots").unwrap();
        let s = samples(
            (0, 1),
            vec![
                // 0: unique to AppA, hard-linked to repo/objects
                vec![
                    Some("/var/lib/flatpak/app/org.AppA/x86_64/stable/c1/files/a"),
                    Some("/var/lib/flatpak/repo/objects/aa/11.file"),
                ],
                // 1: shared between AppA and RuntimeR + repo/objects
                vec![
                    Some("/var/lib/flatpak/app/org.AppA/x86_64/stable/c1/files/shared"),
                    Some("/var/lib/flatpak/runtime/org.R/x86_64/1/c2/files/shared"),
                    Some("/var/lib/flatpak/repo/objects/bb/22.file"),
                ],
                // 2: unique to RuntimeR, ALSO in a snapshot (file 3)
                vec![
                    Some("/var/lib/flatpak/runtime/org.R/x86_64/1/c2/files/snapped"),
                    Some("/var/lib/flatpak/repo/objects/cc/33.file"),
                ],
                vec![None],
                // 4: unique to AppA, reflinked outside flatpak (file 5)
                vec![
                    Some("/var/lib/flatpak/app/org.AppA/x86_64/stable/c1/files/ext"),
                    Some("/var/lib/flatpak/repo/objects/dd/44.file"),
                ],
                vec![Some("/var/home/alice/copy")],
            ],
            vec![
                (vec![0], 100),   // 100 MiB exclusive to AppA
                (vec![1], 80),    // 40/40 between AppA and RuntimeR, 0 excl
                (vec![2, 3], 60), // 60 MiB to RuntimeR, 0 excl (snapshot)
                (vec![4, 5], 20), // 10 MiB to AppA, 0 excl (reflinked outside)
            ],
        );

        let dev = (0, 1);
        let mounts = vec![mount(dev, "/var", "btrfs")];
        let by_dev = HashMap::from([(dev, Arc::new(s))]);
        let index = MountIndex::new(&mounts, &by_dev);

        let mk = |kind: RefKind, id: &str, branch: &str| -> FlatpakRef {
            serde_json::from_value(serde_json::json!({
                "kind": kind,
                "id": id,
                "arch": "x86_64",
                "branch": branch,
                "runtime": null,
                "extension_of": null,
                "pinned": false,
                "bytes": 0,
                "exclusive_bytes": 0,
                "used_by": [],
                "sdk": null,
                "sdk_for": []
            }))
            .unwrap()
        };
        let mut inst = Installation {
            name: "system".into(),
            path: "/var/lib/flatpak".into(),
            user: None,
            refs: vec![
                mk(RefKind::App, "org.AppA", "stable"),
                mk(RefKind::Runtime, "org.R", "1"),
            ],
        };

        measure_flatpak(&Host::default(), &index, &rules, snap_cat, &mut inst);
        let a = inst.refs[0].exact.unwrap();
        let r = inst.refs[1].exact.unwrap();

        assert_eq!(a.bytes, (100 + 40 + 10) * MIB);
        assert_eq!(a.exclusive_bytes, 100 * MIB);
        assert_eq!(r.bytes, (40 + 60) * MIB);
        assert_eq!(r.exclusive_bytes, 0);
    }

    #[test]
    fn providers_measure_containers_images_steam_devcaches_vms_and_skip_ext4() {
        let rules = Rules::builtin();
        let snap_cat = CATEGORIES.iter().position(|c| c.id == "snapshots").unwrap();
        let dev = (0, 1);
        let s = samples(
            dev,
            vec![
                // 0: shared base layer for Podman Image A & Image B
                vec![Some("/var/lib/containers/storage/overlay/base/diff/lib")],
                // 1: unique layer for Podman Image A
                vec![Some("/var/lib/containers/storage/overlay/a/diff/app")],
                // 2: container writable layer
                vec![Some("/var/lib/containers/storage/overlay/ctr1/diff/data")],
                // 3: Steam game on btrfs
                vec![Some(
                    "/var/home/alice/.local/share/Steam/steamapps/common/Hades/pak",
                )],
                // 4: pnpm store hard-linked into a project (not exclusive!)
                vec![
                    Some("/var/home/alice/.local/share/pnpm/store/pkg"),
                    Some("/var/home/alice/proj/node_modules/pkg"),
                ],
                // 5: VM disk 1 reflinked to VM disk 2 (file 6)
                vec![Some("/var/lib/libvirt/images/base.qcow2")],
                vec![Some("/var/lib/libvirt/images/clone.qcow2")],
                // 7: Docker volume
                vec![Some("/var/lib/docker/volumes/pgdata/_data/base")],
                // 8: Browser cache
                vec![Some("/var/home/alice/.cache/mozilla/cache2/entries/a")],
            ],
            vec![
                (vec![0], 200),
                (vec![1], 50),
                (vec![2], 30),
                (vec![3], 400),
                (vec![4], 20),
                (vec![5, 6], 100),
                (vec![7], 70),
                (vec![8], 15),
            ],
        );
        let mounts = vec![
            mount(dev, "/var", "btrfs"),
            mount((8, 1), "/mnt/games", "ext4"),
        ];
        let by_dev = HashMap::from([(dev, Arc::new(s))]);
        let index = MountIndex::new(&mounts, &by_dev);

        let mut report = Report {
            filesystems: Vec::new(),
            other_volumes: Vec::new(),
            deployments: None,
            os_storage: None,
            findings: Vec::new(),
            users: Vec::new(),
            flatpak: Some(FlatpakReport::default()),
            containers: Some(ContainersReport {
                stores: vec![PodmanStore {
                    owner: "root".into(),
                    path: "/var/lib/containers/storage".into(),
                    bytes: 0,
                    complete: true,
                    containers: vec![Container {
                        id: "c1".into(),
                        name: "box".into(),
                        image: None,
                        kind: ContainerKind::Plain,
                        bytes: 0,
                        complete: true,
                        exact: None,
                        dirs: vec!["/var/lib/containers/storage/overlay/ctr1".into()],
                    }],
                    images: vec![
                        Image {
                            id: "ia".into(),
                            names: vec!["img-a".into()],
                            bytes: 0,
                            unique_bytes: 0,
                            used_by: Vec::new(),
                            exact: None,
                            layer_dirs: vec![
                                "/var/lib/containers/storage/overlay/base".into(),
                                "/var/lib/containers/storage/overlay/a".into(),
                            ],
                            unique_layer_dirs: vec!["/var/lib/containers/storage/overlay/a".into()],
                        },
                        Image {
                            id: "ib".into(),
                            names: vec!["img-b".into()],
                            bytes: 0,
                            unique_bytes: 0,
                            used_by: Vec::new(),
                            exact: None,
                            layer_dirs: vec!["/var/lib/containers/storage/overlay/base".into()],
                            unique_layer_dirs: Vec::new(),
                        },
                    ],
                }],
            }),
            steam: Some(SteamReport {
                installs: vec![SteamInstall {
                    user: "alice".into(),
                    root: "/var/home/alice/.local/share/Steam".into(),
                    flatpak: false,
                    running: false,
                    libraries: vec![
                        Library {
                            path: "/var/home/alice/.local/share/Steam".into(),
                            available: true,
                            games: vec![Game {
                                appid: "1".into(),
                                name: "Hades".into(),
                                install_dir:
                                    "/var/home/alice/.local/share/Steam/steamapps/common/Hades"
                                        .into(),
                                steam_bytes: 0,
                                bytes: 0,
                                workshop_bytes: 0,
                                last_played: None,
                                exact: None,
                            }],
                            shader_caches: Vec::new(),
                            prefixes: Vec::new(),
                        },
                        Library {
                            path: "/mnt/games".into(),
                            available: true,
                            games: vec![Game {
                                appid: "2".into(),
                                name: "External".into(),
                                install_dir: "/mnt/games/steamapps/common/External".into(),
                                steam_bytes: 0,
                                bytes: 0,
                                workshop_bytes: 0,
                                last_played: None,
                                exact: None,
                            }],
                            shader_caches: Vec::new(),
                            prefixes: Vec::new(),
                        },
                    ],
                }],
            }),
            dev_caches: Some(DevCachesReport {
                caches: vec![DevCache {
                    user: "alice".into(),
                    tool: DevTool::Pnpm,
                    paths: vec!["/var/home/alice/.local/share/pnpm/store".into()],
                    bytes: 0,
                    exclusive_bytes: 0,
                    files: 0,
                    command: None,
                    command_paths: 0,
                    exact: None,
                }],
            }),
            docker: Some(vec![DockerStore {
                owner: "root".into(),
                path: "/var/lib/docker".into(),
                containerd: None,
                socket: "/run/docker.sock".into(),
                bytes: 0,
                complete: true,
                source: DockerSource::Disk,
                images: Vec::new(),
                containers: Vec::new(),
                volumes: vec![DockerVolume {
                    name: "pgdata".into(),
                    bytes: 0,
                    used_by: Vec::new(),
                    exact: None,
                    dir: Some("/var/lib/docker/volumes/pgdata".into()),
                }],
                build_cache_bytes: 0,
            }]),
            vms: Some(VmReport {
                vms: Vec::new(),
                images: vec![
                    DiskImage {
                        path: "/var/lib/libvirt/images/base.qcow2".into(),
                        owner: "root".into(),
                        format: ImageFormat::Qcow2,
                        bytes: 0,
                        apparent_bytes: 0,
                        virtual_bytes: None,
                        backing_file: None,
                        used_by: Vec::new(),
                        in_vm_folder: true,
                        usage_unknown: false,
                        exact: None,
                    },
                    DiskImage {
                        path: "/var/lib/libvirt/images/clone.qcow2".into(),
                        owner: "root".into(),
                        format: ImageFormat::Qcow2,
                        bytes: 0,
                        apparent_bytes: 0,
                        virtual_bytes: None,
                        backing_file: None,
                        used_by: Vec::new(),
                        in_vm_folder: true,
                        usage_unknown: false,
                        exact: None,
                    },
                ],
                complete: true,
            }),
            crash_dumps: None,
            app_caches: Some(AppCachesReport {
                caches: vec![NamedCache {
                    user: "alice".into(),
                    kind: CacheKind::Browser,
                    id: "firefox".into(),
                    name: "Firefox".into(),
                    path: "/var/home/alice/.cache/mozilla".into(),
                    bytes: 0,
                    in_user_cache: true,
                    running: false,
                    exact: None,
                }],
            }),
            suggestions: Vec::new(),
            privileged: true,
        };

        measure_providers(&Host::default(), &index, &rules, snap_cat, &mut report);

        let pod = &report.containers.unwrap().stores[0];
        assert_eq!(pod.containers[0].exact.unwrap().bytes, 30 * MIB);
        assert_eq!(pod.containers[0].exact.unwrap().exclusive_bytes, 30 * MIB);
        assert_eq!(pod.images[0].exact.unwrap().bytes, 250 * MIB);
        assert_eq!(pod.images[0].exact.unwrap().exclusive_bytes, 50 * MIB);
        assert_eq!(pod.images[1].exact.unwrap().bytes, 200 * MIB);
        assert_eq!(pod.images[1].exact.unwrap().exclusive_bytes, 0);

        let libs = &report.steam.unwrap().installs[0].libraries;
        assert_eq!(libs[0].games[0].exact.unwrap().bytes, 400 * MIB);
        assert_eq!(libs[0].games[0].exact.unwrap().exclusive_bytes, 400 * MIB);
        assert!(libs[1].games[0].exact.is_none(), "ext4 drive not sampled");

        let pnpm = report.dev_caches.unwrap().caches[0].exact.unwrap();
        assert_eq!(pnpm.bytes, 10 * MIB);
        assert_eq!(pnpm.exclusive_bytes, 0);

        let vms = &report.vms.unwrap().images;
        assert_eq!(vms[0].exact.unwrap().bytes, 50 * MIB);
        assert_eq!(vms[0].exact.unwrap().exclusive_bytes, 0);
        assert_eq!(vms[1].exact.unwrap().bytes, 50 * MIB);
        assert_eq!(vms[1].exact.unwrap().exclusive_bytes, 0);

        let vol = report.docker.unwrap()[0].volumes[0].exact.unwrap();
        assert_eq!(vol.bytes, 70 * MIB);
        assert_eq!(vol.exclusive_bytes, 70 * MIB);

        let ff = report.app_caches.unwrap().caches[0].exact.unwrap();
        assert_eq!(ff.bytes, 15 * MIB);
        assert_eq!(ff.exclusive_bytes, 15 * MIB);
    }

    #[test]
    fn ostree_versions_use_commit_masks_and_respect_holders_and_snapshots() {
        use ostree_repo::test_repo;
        if !test_repo::available() {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("gigamap-exact-ostree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = Host::new(root.clone());
        let repo = host.path(Path::new(ostree::REPO));
        test_repo::init(&repo);

        // Build two commits sharing `shared`, plus a third holder ref sharing `held`.
        let c0 = test_repo::commit(
            &repo,
            "ostree/0/1/0",
            &[
                ("usr/shared", 1, 8192),
                ("usr/only0", 2, 8192),
                ("usr/held", 3, 8192),
            ],
        );
        let c1 = test_repo::commit(
            &repo,
            "ostree/0/1/1",
            &[("usr/shared", 1, 8192), ("usr/only1", 4, 8192)],
        );
        // Holder ref keeping `usr/held` alive even if deployment 0 were removed.
        test_repo::commit(&repo, "rpmostree/live-apply", &[("usr/held", 3, 8192)]);

        let hex = |c: &ostree_repo::Csum| c.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let mk_dep = |index: usize, c: &ostree_repo::Csum| Deployment {
            id: format!("fedora-{index}"),
            version: None,
            image: None,
            booted: index == 0,
            pinned: false,
            staged: false,
            layered_packages: Vec::new(),
            timestamp: None,
            index,
            osname: "fedora".into(),
            checksum: hex(c),
            base_checksum: None,
            serial: 0,
            size: None,
            exact: None,
        };
        let mut deps = vec![mk_dep(0, &c0), mk_dep(1, &c1)];
        let storage: OsStorage = ostree::analyze(&host, &mut deps);
        assert!(storage.has_details());

        // Find the object paths in `repo/objects` by matching their mask.
        let mut only0_obj = None;
        let mut only1_obj = None;
        let mut shared_obj = None;
        let mut held_obj = None;
        for d in fs::read_dir(repo.join("objects")).unwrap().flatten() {
            for e in fs::read_dir(d.path()).unwrap().flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some("file") {
                    continue;
                }
                let rel = p.strip_prefix(repo.join("objects")).unwrap();
                let host_p = Path::new(ostree::REPO).join("objects").join(rel);
                match storage.object_mask(rel) {
                    Some(0b001) => only0_obj = Some(host_p),
                    Some(0b010) => only1_obj = Some(host_p),
                    Some(0b011) => shared_obj = Some(host_p),
                    Some(0b101) => held_obj = Some(host_p),
                    _ => {}
                }
            }
        }
        let only0 = only0_obj.unwrap();
        let only1 = only1_obj.unwrap();
        let shared = shared_obj.unwrap();
        let held = held_obj.unwrap();
        let d0_etc = deps[0].dir().join("etc/fstab");
        let d0_only = deps[0].dir().join("usr/only0");
        let d0_shared = deps[0].dir().join("usr/shared");
        let d1_shared = deps[1].dir().join("usr/shared");
        let d0_held = deps[0].dir().join("usr/held");

        let rules = Rules::builtin();
        let snap_cat = CATEGORIES.iter().position(|c| c.id == "snapshots").unwrap();
        let dev = (0, 1);
        let s = samples(
            dev,
            vec![
                // 0: exclusive to d0 (hard-linked into d0.dir() + repo)
                vec![
                    Some(d0_only.to_str().unwrap()),
                    Some(only0.to_str().unwrap()),
                ],
                // 1: shared by d0 & d1 (hard-linked into both + repo)
                vec![
                    Some(d0_shared.to_str().unwrap()),
                    Some(d1_shared.to_str().unwrap()),
                    Some(shared.to_str().unwrap()),
                ],
                // 2: used by d0 + live-apply holder (NOT exclusive to d0!)
                vec![
                    Some(d0_held.to_str().unwrap()),
                    Some(held.to_str().unwrap()),
                ],
                // 3: composefs-only exclusive to d1 (only in repo/objects)
                vec![Some(only1.to_str().unwrap())],
                // 4: d0's /etc, ALSO in a btrfs snapshot (5) -> NOT exclusive!
                vec![Some(d0_etc.to_str().unwrap())],
                vec![None],
            ],
            vec![
                (vec![0], 100),   // d0: +100 bytes, +100 excl
                (vec![1], 200),   // d0 & d1: +200 bytes each, 0 excl
                (vec![2], 50),    // d0: +50 bytes, 0 excl (holder)
                (vec![3], 40),    // d1: +40 bytes, +40 excl
                (vec![4, 5], 10), // d0: +10 bytes, 0 excl (snapshot)
            ],
        );
        let mounts = vec![mount(dev, "/sysroot", "btrfs")];
        let by_dev = HashMap::from([(dev, Arc::new(s))]);
        let index = MountIndex::new(&mounts, &by_dev);

        measure_ostree(&host, &index, &rules, snap_cat, &mut deps, &storage);

        let e0 = deps[0].exact.unwrap();
        let e1 = deps[1].exact.unwrap();
        assert_eq!(e0.bytes, (100 + 200 + 50 + 10) * MIB);
        assert_eq!(e0.exclusive_bytes, 100 * MIB);
        assert_eq!(e1.bytes, (200 + 40) * MIB);
        assert_eq!(e1.exclusive_bytes, 40 * MIB);
        let _ = fs::remove_dir_all(&root);
    }
}
