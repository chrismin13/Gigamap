//! The top-level "where does my disk go" report.

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::appcaches::{self, AppCachesReport};
use crate::btrfs::{self, BtrfsFs};
use crate::categories::{CATEGORIES, Rules};
use crate::containers::{self, ContainersReport};
use crate::coredumps::{self, CoreDumpReport};
use crate::devcaches::{self, DevCachesReport};
use crate::docker;
use crate::flatpak::{self, FlatpakReport};
use crate::host::Host;
use crate::mounts;
use crate::ostree::{self, Deployment, OsStorage};
use crate::sample::{self, SampleOptions, SampleResult};
use crate::scan::{self, ScanResult};
use crate::snapshots::{self, SnapshotList};
use crate::steam::{self, SteamReport};
use crate::suggest::{self, Suggestion};
use crate::users::{self, User};
use crate::vms::{self, VmReport};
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
    /// The store system versions share, and what's in it besides them.
    pub os_storage: Option<OsStorage>,
    /// Findings about the system as a whole (not one filesystem).
    pub findings: Vec<Finding>,
    pub users: Vec<User>,
    pub flatpak: Option<FlatpakReport>,
    pub containers: Option<ContainersReport>,
    /// Steam libraries and games (detail inside the categories' totals).
    #[serde(default)]
    pub steam: Option<SteamReport>,
    /// Developer tools' caches (detail inside the categories' totals).
    #[serde(default)]
    pub dev_caches: Option<DevCachesReport>,
    /// Docker storage: the system-wide one and each user's rootless one.
    pub docker: Option<Vec<docker::Store>>,
    pub vms: Option<VmReport>,
    pub crash_dumps: Option<CoreDumpReport>,
    /// Caches worth naming: web browsers' and thumbnails.
    pub app_caches: Option<AppCachesReport>,
    /// What could be freed, safest first.
    pub suggestions: Vec<Suggestion>,
    /// Whether we ran as root (affects how much the scan could see).
    pub privileged: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FsReport {
    /// `btrfs`, or e.g. `ext4`/`xfs` on regular distros. Only btrfs gets
    /// exact sizes, snapshots and the allocation numbers in `fs`; for others,
    /// `fs.data` is the whole filesystem and the other areas are 0.
    #[serde(default = "btrfs_name")]
    pub fs_type: String,
    /// Where it's mounted: `/` if it holds the system, else the mount
    /// showing most of it.
    #[serde(default)]
    pub mount_point: PathBuf,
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
    /// Snapshots on this filesystem (complete only with root).
    pub snapshots: Option<SnapshotList>,
    pub findings: Vec<Finding>,
}

fn btrfs_name() -> String {
    "btrfs".into()
}

impl FsReport {
    pub fn is_btrfs(&self) -> bool {
        self.fs_type == "btrfs"
    }

    /// What to call it: its label, else where it's mounted (other
    /// filesystems), else its UUID.
    pub fn name(&self) -> String {
        match &self.fs.label {
            Some(l) => l.clone(),
            None if !self.is_btrfs() => self.mount_point.display().to_string(),
            None => self.fs.uuid.clone(),
        }
    }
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

    let mut deployments = ostree::deployments();

    // Providers measure their own folders; run them alongside the main scan.
    let (providers, filesystems) = rayon::join(
        || {
            opts.scan.then(|| {
                let (((f, c), os), ((st, dc), (d, (v, cd)))) = rayon::join(
                    || {
                        rayon::join(
                            || {
                                rayon::join(
                                    || flatpak::analyze(host, &users),
                                    || containers::analyze(host, &users),
                                )
                            },
                            || {
                                let mut deps = deployments.clone()?;
                                let storage = ostree::analyze(host, &mut deps);
                                Some((deps, storage))
                            },
                        )
                    },
                    || {
                        rayon::join(
                            || {
                                rayon::join(
                                    || steam::analyze(host, &users),
                                    || devcaches::analyze(host, &users),
                                )
                            },
                            || {
                                rayon::join(
                                    || docker::analyze(host, &users),
                                    || {
                                        rayon::join(
                                            || vms::analyze(host, &users),
                                            || coredumps::analyze(host, &users),
                                        )
                                    },
                                )
                            },
                        )
                    },
                );
                // Needs the Flatpak list to find Flatpak browsers' caches.
                let ac = appcaches::analyze(host, &users, &f);
                (f, c, os, st, dc, d, v, cd, ac)
            })
        },
        || {
            build_filesystems(
                host,
                opts,
                progress,
                &all_mounts,
                &rules,
                privileged,
                &users,
            )
        },
    );
    let (flatpak, containers, os, steam, dev_caches, docker, vms, crash_dumps, app_caches) =
        match providers {
            Some((f, c, os, st, dc, d, v, cd, ac)) => (
                Some(f),
                Some(c),
                os,
                Some(st),
                Some(dc),
                Some(d),
                Some(v),
                Some(cd),
                Some(ac),
            ),
            None => (None, None, None, None, None, None, None, None, None),
        };
    let os_storage = os.map(|(deps, storage)| {
        deployments = Some(deps);
        storage
    });

    let mut suggestions = match (&flatpak, &containers) {
        (Some(f), Some(c)) => {
            let folders: Vec<_> = filesystems
                .iter()
                .filter_map(|fs: &FsReport| fs.breakdown.as_ref())
                .flat_map(|b| b.scan.folders.iter().cloned())
                .collect();
            suggest::suggestions(&users, f, c, &folders)
        }
        _ => Vec::new(),
    };
    if let (Some(d), Some(s)) = (&deployments, &os_storage) {
        suggestions.extend(ostree::suggestions(d, s));
    }
    suggestions.extend(steam.iter().flat_map(steam::suggestions));
    suggestions.extend(dev_caches.iter().flat_map(devcaches::suggestions));
    if let (Some(d), Some(v), Some(cd), Some(ac)) = (&docker, &vms, &crash_dumps, &app_caches) {
        suggestions.extend(docker::suggestions(d));
        suggestions.extend(vms::suggestions(v));
        suggestions.extend(coredumps::suggestions(cd));
        suggestions.extend(appcaches::suggestions(ac));
        appcaches::adjust_user_caches(&mut suggestions, ac);
    }
    suggest::tidy(&mut suggestions);
    // Not through `tidy`: without --root snapshot sizes are unknown (0).
    if opts.scan {
        suggestions.extend(snapshots::suggestion(&filesystems));
        suggestions.sort_by(|a, b| a.risk.cmp(&b.risk).then(b.bytes.cmp(&a.bytes)));
    }

    let walked: Vec<(u32, u32)> = filesystems.iter().map(|f| f.fs.dev).collect();
    let other_volumes = volumes::other_volumes(host, &all_mounts, &walked);
    let mut findings: Vec<Finding> = other_volumes
        .iter()
        .filter_map(|v| ostree::boot_finding(v, deployments.as_deref(), os_storage.as_ref()))
        .collect();
    findings.extend(os_storage.iter().flat_map(ostree::findings));

    Ok(Report {
        filesystems,
        other_volumes,
        deployments,
        os_storage,
        findings,
        users,
        flatpak,
        containers,
        steam,
        dev_caches,
        docker,
        vms,
        crash_dumps,
        app_caches,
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
    users: &[User],
) -> Vec<FsReport> {
    let mut out: Vec<FsReport> = btrfs::discover(all_mounts)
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
            let snapshots = Some(snapshots::list(host, &fs, all_mounts, sampled.as_ref()));
            let findings = findings(&fs, breakdown.as_ref(), sampled.as_ref(), privileged);
            FsReport {
                fs_type: btrfs_name(),
                mount_point: mounts::main_mount_point(&fs.mounts),
                size: fs.device_size,
                used: fs.used_on_disk(),
                free_estimate: fs.free_estimate(),
                unallocated: fs.unallocated(),
                metadata_on_disk: fs.metadata.disk_used + fs.system.disk_used,
                breakdown,
                sampled,
                sample_error,
                snapshots,
                findings,
                fs,
            }
        })
        .collect();
    // Other filesystems (ext4, xfs…) get the folder walk only.
    let plain = volumes::plain_filesystems(host, all_mounts, users);
    out.extend(plain.into_iter().map(|p| {
        let breakdown = opts.scan.then(|| {
            let r = scan::scan(host, rules, all_mounts, p.fs.dev, progress);
            breakdown(&p.fs, r, None)
        });
        let findings = plain_findings(&p.fs, breakdown.as_ref(), privileged);
        FsReport {
            fs_type: p.fs_type,
            mount_point: p.mount_point,
            size: p.fs.device_size,
            used: p.fs.used_on_disk(),
            free_estimate: p.available,
            unallocated: 0,
            metadata_on_disk: 0,
            breakdown,
            sampled: None,
            sample_error: None,
            snapshots: None,
            findings,
            fs: p.fs,
        }
    }));
    out
}

/// What the folder walk tells about a non-btrfs filesystem.
fn plain_findings(fs: &BtrfsFs, breakdown: Option<&Breakdown>, privileged: bool) -> Vec<Finding> {
    let mut out = Vec::new();
    let Some(b) = breakdown else { return out };
    let used = fs.data.disk_used.max(1) as f64;
    if !privileged
        && b.unreadable_dirs > 0
        && b.unaccounted > 0
        && b.unaccounted as f64 / used > 0.05
    {
        out.push(Finding {
            severity: Severity::Info,
            title: format!("{} couldn't be looked into", human(b.unaccounted as u64)),
            detail: "The disk holds more than Gigamap could see, probably in folders only \
                     an administrator can open (plus filesystem overhead). Add --root to see everything."
                .into(),
        });
    }
    if b.unreadable_dirs > 0 && !privileged {
        out.push(Finding {
            severity: Severity::Info,
            title: format!("{} folders need administrator access", b.unreadable_dirs),
            detail: "Their size isn't counted above. Add --root to include them.".into(),
        });
    }
    out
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

/// The btrfs space-allocation finding: a warning when the disk could report
/// "full" with free space left, a note when all space is set aside for file
/// contents. Background alerts use the warning too.
pub fn allocation_finding(fs: &BtrfsFs) -> Option<Finding> {
    let unalloc = fs.unallocated();
    let meta_fill = fs.metadata.fill();
    let slack = fs.data.total.saturating_sub(fs.data.used);

    if unalloc < GIB {
        if meta_fill > 0.75 {
            Some(Finding {
                severity: Severity::Warning,
                title: "Your disk could report \"full\" while it still has free space".into(),
                detail: format!(
                    "Btrfs keeps two kinds of space: one for your files' contents, and a smaller \
                     one for the records that keep track of them (metadata). The records area \
                     is {:.0}% full and can't grow, because all remaining space is already set \
                     aside for file contents. If it fills up, saving files fails with \"No \
                     space left on device\" even though {} looks free. The fix is a quick \
                     \"balance\", which hands set-aside but empty space back. It doesn't touch \
                     your files: sudo btrfs balance start -dusage=10 /var",
                    meta_fill * 100.0,
                    human(slack)
                ),
            })
        } else {
            Some(Finding {
                severity: Severity::Info,
                title: "All free space is set aside for file contents".into(),
                detail: format!(
                    "Btrfs has set aside all of your disk for file contents. The {} free is \
                     fine for saving files, but there's no room left for the records that \
                     track them (metadata) to grow. Nothing to worry about yet; Gigamap will \
                     warn you if those records start filling up.",
                    human(slack)
                ),
            })
        }
    } else {
        None
    }
}

fn findings(
    fs: &BtrfsFs,
    breakdown: Option<&Breakdown>,
    sampled: Option<&SampleResult>,
    privileged: bool,
) -> Vec<Finding> {
    let mut out: Vec<Finding> = allocation_finding(fs).into_iter().collect();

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
                    "{} is hidden in {} snapshots or storage areas",
                    human(hidden.iter().map(|v| v.exclusive_bytes).sum()),
                    hidden.len()
                ),
                detail: "Snapshots are saved copies of how your disk looked at some point, \
                         and btrfs can have other storage areas (subvolumes) that don't show \
                         up as folders. Your file manager can't see this data, but it takes \
                         space. Deleting snapshots you no longer need frees it."
                    .into(),
            });
        }
    }

    if let Some(b) = breakdown.filter(|_| sampled.is_none()) {
        let used = fs.data.disk_used.max(1) as f64;
        if b.unaccounted > 0 && b.unaccounted as f64 / used > 0.05 {
            let why = if privileged {
                "most likely snapshots or hidden storage areas"
            } else {
                "probably folders only an administrator can open, or snapshots"
            };
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} couldn't be looked into", human(b.unaccounted as u64)),
                detail: format!(
                    "The disk holds more than Gigamap could see ({why}). Add --root to \
                     see everything."
                ),
            });
        } else if b.unaccounted < 0 && (-b.unaccounted) as f64 / used > 0.05 {
            out.push(Finding {
                severity: Severity::Info,
                title: format!(
                    "Sizes above add up to {} too much",
                    human((-b.unaccounted) as u64)
                ),
                detail: "Btrfs can store a file once even when it appears in several places, \
                         and it compresses some files, so adding up folder sizes overcounts. \
                         Add --root for exact sizes."
                    .into(),
            });
        }
        if b.unreadable_dirs > 0 && !privileged {
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} folders need administrator access", b.unreadable_dirs),
                detail: "Their size isn't counted above. Add --root to include them.".into(),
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
