//! The top-level "where does my disk go" report.

use std::sync::atomic::AtomicU64;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::btrfs::{self, BtrfsFs};
use crate::categories::{CATEGORIES, Rules};
use crate::containers::{self, ContainersReport};
use crate::flatpak::{self, FlatpakReport};
use crate::host::Host;
use crate::mounts;
use crate::ostree::{self, Deployment};
use crate::sample::{self, SampleOptions, SampleResult};
use crate::scan::{self, ScanResult};
use crate::suggest::{self, Suggestion};
use crate::users::{self, User};
use crate::volumes::{self, Volume};

const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, Default)]
pub struct ReportOptions {
    /// Walk the filesystem to break usage down by category (slow part).
    pub scan: bool,
    /// Measure exact on-disk usage by sampling btrfs extents (root only).
    pub sample: Option<SampleOptions>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub filesystems: Vec<FsReport>,
    pub other_volumes: Vec<Volume>,
    pub deployments: Option<Vec<Deployment>>,
    pub users: Vec<User>,
    pub flatpak: Option<FlatpakReport>,
    pub containers: Option<ContainersReport>,
    /// What could be freed, safest first.
    pub suggestions: Vec<Suggestion>,
    /// Whether we ran as root (affects how much the scan could see).
    pub privileged: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FsReport {
    pub fs: BtrfsFs,
    pub size: u64,
    pub used: u64,
    pub free_estimate: u64,
    pub unallocated: u64,
    /// Raw bytes btrfs spends on metadata (all copies).
    pub metadata_on_disk: u64,
    pub breakdown: Option<Breakdown>,
    /// Exact on-disk usage from sampling, when it ran.
    pub sampled: Option<SampleResult>,
    /// Why sampling didn't run, if it was requested.
    pub sample_error: Option<String>,
    pub findings: Vec<Finding>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Breakdown {
    /// Categories with any usage, largest first. Sizes are raw on-disk bytes.
    pub categories: Vec<CategoryUsage>,
    /// Data btrfs reports as used minus what the scan found. Positive: data
    /// the scan couldn't see (snapshots, unmounted subvolumes, unreadable
    /// folders). Negative: shared/compressed data counted more than once.
    pub unaccounted: i64,
    pub unreadable_dirs: u64,
    /// Raw folder-walk results (per-category totals, folders, timing).
    pub scan: ScanResult,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CategoryUsage {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Best estimate of raw on-disk bytes: sampled when available, otherwise
    /// the scan's referenced bytes.
    pub bytes: u64,
    /// What the folder walk counted (shared data counted in every place).
    pub referenced_bytes: u64,
    /// What deleting everything in the category would free (sampled only).
    pub exclusive_bytes: Option<u64>,
    /// 95% confidence half-width of `bytes` (sampled only).
    pub margin: Option<u64>,
    pub files: u64,
    pub unreadable_dirs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub detail: String,
}

pub fn build(host: &Host, opts: ReportOptions, progress: &AtomicU64) -> Result<Report> {
    let all_mounts = mounts::read_mounts()?;
    let rules = Rules::builtin();
    let privileged = rustix::process::geteuid().is_root();
    let users = users::users(host);

    // Providers measure their own folders; run them alongside the main scan.
    let (providers, filesystems) = rayon::join(
        || {
            opts.scan.then(|| {
                rayon::join(
                    || flatpak::analyze(host, &users),
                    || containers::analyze(host, &users),
                )
            })
        },
        || build_filesystems(host, opts, progress, &all_mounts, &rules, privileged),
    );
    let (flatpak, containers) = providers.unzip();

    let suggestions = match (&flatpak, &containers) {
        (Some(f), Some(c)) => {
            let folders: Vec<_> = filesystems
                .iter()
                .filter_map(|fs: &FsReport| fs.breakdown.as_ref())
                .flat_map(|b| b.scan.folders.iter().cloned())
                .collect();
            suggest::suggestions(f, c, &folders)
        }
        _ => Vec::new(),
    };

    Ok(Report {
        filesystems,
        other_volumes: volumes::other_volumes(host, &all_mounts),
        deployments: ostree::deployments(),
        users,
        flatpak,
        containers,
        suggestions,
        privileged,
    })
}

fn build_filesystems(
    host: &Host,
    opts: ReportOptions,
    progress: &AtomicU64,
    all_mounts: &[mounts::Mount],
    rules: &Rules,
    privileged: bool,
) -> Vec<FsReport> {
    btrfs::discover(all_mounts)
        .into_iter()
        .map(|fs| {
            let scanned = opts
                .scan
                .then(|| scan::scan(host, rules, all_mounts, fs.dev, progress));
            let (sampled, sample_error) = match opts.sample {
                Some(so) if privileged => match sample::sample(host, rules, &fs, all_mounts, so) {
                    Ok(r) => (Some(r), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                Some(_) => (None, Some("needs root".into())),
                None => (None, None),
            };
            let breakdown = scanned.map(|r| breakdown(&fs, r, sampled.as_ref()));
            let findings = findings(&fs, breakdown.as_ref(), sampled.as_ref(), privileged);
            FsReport {
                size: fs.device_size,
                used: fs.used_on_disk(),
                free_estimate: fs.free_estimate(),
                unallocated: fs.unallocated(),
                metadata_on_disk: fs.metadata.disk_used + fs.system.disk_used,
                breakdown,
                sampled,
                sample_error,
                findings,
                fs,
            }
        })
        .collect()
}

fn breakdown(fs: &BtrfsFs, scan: ScanResult, sampled: Option<&SampleResult>) -> Breakdown {
    // Scan sizes are logical; scale by the data profile (e.g. ×2 for RAID1)
    // so the categories add up against raw disk usage.
    let ratio = fs.data.ratio();
    let mut categories: Vec<CategoryUsage> = CATEGORIES
        .iter()
        .enumerate()
        .zip(&scan.categories)
        .map(|((i, c), t)| {
            let referenced = (t.bytes as f64 * ratio) as u64;
            let s = sampled.map(|s| &s.categories[i]);
            CategoryUsage {
                id: c.id.to_string(),
                name: c.name.to_string(),
                description: c.description.to_string(),
                bytes: s.map_or(referenced, |s| s.bytes),
                referenced_bytes: referenced,
                exclusive_bytes: s.map(|s| s.exclusive_bytes),
                margin: s.map(|s| s.margin),
                files: t.files,
                unreadable_dirs: t.unreadable_dirs,
            }
        })
        .filter(|c| c.bytes > 0 || c.referenced_bytes > 0 || c.unreadable_dirs > 0)
        .collect();
    categories.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    let seen: u64 = categories.iter().map(|c| c.bytes).sum();
    Breakdown {
        unaccounted: fs.data.disk_used as i64 - seen as i64,
        unreadable_dirs: categories.iter().map(|c| c.unreadable_dirs).sum(),
        categories,
        scan,
    }
}

fn findings(
    fs: &BtrfsFs,
    breakdown: Option<&Breakdown>,
    sampled: Option<&SampleResult>,
    privileged: bool,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let unalloc = fs.unallocated();
    let meta_fill = fs.metadata.fill();
    let slack = fs.data.total.saturating_sub(fs.data.used);

    if unalloc < GIB {
        if meta_fill > 0.75 {
            out.push(Finding {
                severity: Severity::Warning,
                title: format!("Metadata is {:.0}% full and can't grow", meta_fill * 100.0),
                detail: format!(
                    "All of the disk is already handed out to chunks, so btrfs has no room to \
                     add metadata space. If metadata fills up, writes fail with \"No space left \
                     on device\" even though {} still looks free. A filtered balance returns \
                     mostly-empty data chunks to the unallocated pool and fixes this.",
                    human(slack)
                ),
            });
        } else {
            out.push(Finding {
                severity: Severity::Info,
                title: "The whole disk is allocated to chunks".into(),
                detail: format!(
                    "{} of free space sits inside existing data chunks. That's fine for file \
                     data, but nothing is left to grow metadata if it fills up.",
                    human(slack)
                ),
            });
        }
    }

    if let Some(s) = sampled {
        let hidden: Vec<_> = s
            .subvolumes
            .iter()
            .filter(|v| v.mounted_at.is_none() && v.exclusive_bytes >= 64 << 20)
            .collect();
        if !hidden.is_empty() {
            out.push(Finding {
                severity: Severity::Info,
                title: format!(
                    "{} in {} snapshots or unmounted subvolumes",
                    human(hidden.iter().map(|v| v.exclusive_bytes).sum()),
                    hidden.len()
                ),
                detail: "This data isn't visible in any mounted folder, so file managers \
                         and `du` can't see it. Deleting those subvolumes frees it."
                    .into(),
            });
        }
    }

    if let Some(b) = breakdown.filter(|_| sampled.is_none()) {
        let used = fs.data.disk_used.max(1) as f64;
        if b.unaccounted > 0 && b.unaccounted as f64 / used > 0.05 {
            let why = if privileged {
                "most likely snapshots or subvolumes that aren't mounted"
            } else {
                "snapshots or unmounted subvolumes, or folders this user can't read"
            };
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} not found by the scan", human(b.unaccounted as u64)),
                detail: format!("btrfs reports more data than the scan could see: {why}."),
            });
        } else if b.unaccounted < 0 && (-b.unaccounted) as f64 / used > 0.05 {
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} is shared or compressed", human((-b.unaccounted) as u64)),
                detail: "Some data is stored once but appears in several places (reflinks, \
                         snapshots) or is compressed, so the per-category sizes add up to more \
                         than the disk actually uses."
                    .into(),
            });
        }
        if b.unreadable_dirs > 0 && !privileged {
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} folders couldn't be read", b.unreadable_dirs),
                detail: "Run as root for a complete scan.".into(),
            });
        }
    }
    out
}

pub fn running_as_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Binary-unit size, e.g. `146.5 GiB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}
