//! The top-level "where does my disk go" report.

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::appcaches::{self, AppCachesReport};
use crate::btrfs::{self, BtrfsFs};
use crate::categories::{self, CATEGORIES, Rules};
use crate::containers::{self, ContainersReport};
use crate::coredumps::{self, CoreDumpReport};
use crate::devcaches::{self, DevCachesReport};
use crate::docker;
use crate::flatpak::{self, FlatpakReport};
use crate::health;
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
use crate::volumes::{self, Drive, PlainFs, Volume};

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
    /// `system` (holds the system or a home folder), `second` (another
    /// internal disk) or `external` (USB drive, memory card).
    #[serde(default)]
    pub drive: Drive,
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
    build_selected(host, opts, progress, mounts::read_mounts()?, None)
}

pub(crate) fn build_selected(
    host: &Host,
    opts: ReportOptions,
    progress: &AtomicU64,
    all_mounts: Vec<mounts::Mount>,
    selection: Option<&[volumes::ScanTarget]>,
) -> Result<Report> {
    // Filter discovery only. Walkers need the full table to stop at nested mounts.
    let selected;
    let (discovery, complete) = if let Some(chosen) = selection {
        let current = volumes::scan_targets(&all_mounts);
        anyhow::ensure!(
            !chosen.is_empty() && chosen.iter().all(|t| current.contains(t)),
            "Drive selection changed. Choose drives again."
        );
        selected = all_mounts
            .iter()
            .filter(|m| chosen.iter().any(|t| t.dev == m.dev))
            .cloned()
            .collect::<Vec<_>>();
        (&selected, current.iter().all(|t| chosen.contains(t)))
    } else {
        (&all_mounts, true)
    };
    // App inventories can follow configured paths (e.g. external Steam libraries).
    let privileged = rustix::process::geteuid().is_root();
    let users = users::users(host);
    let drives = Drives::find(host, discovery, &users);
    let rules = drives.rules(host, &all_mounts, if complete { &users } else { &[] });

    let mut deployments = complete.then(ostree::deployments).flatten();

    // Providers measure their own folders; run them alongside the main scan.
    let (providers, mut filesystems) = rayon::join(
        || {
            (opts.scan && complete).then(|| {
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
                discovery,
                &rules,
                privileged,
                &users,
                drives,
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
    // Disk health comes first; the balance frees nothing, so not through `tidy`.
    for f in &mut filesystems {
        let mut health = health::findings(f, &suggestions);
        health.append(&mut f.findings);
        f.findings = health;
    }
    suggestions.extend(health::balance_suggestion(&filesystems));

    let walked: Vec<(u32, u32)> = filesystems.iter().map(|f| f.fs.dev).collect();
    let other_volumes = if complete {
        volumes::other_volumes(host, &all_mounts, &walked)
    } else {
        Vec::new()
    };
    let mut findings: Vec<Finding> = other_volumes
        .iter()
        .filter_map(|v| ostree::boot_finding(v, deployments.as_deref(), os_storage.as_ref()))
        .collect();
    findings.extend(os_storage.iter().flat_map(ostree::findings));

    let mut report = Report {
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
    };
    crate::exact::fill(host, &all_mounts, &rules, &mut report);
    Ok(report)
}

/// Which filesystems are second or external drives.
struct Drives {
    /// Filesystems holding the system or a home folder.
    system: Vec<(u32, u32)>,
    /// Second and external drives that aren't btrfs.
    plain: Vec<PlainFs>,
}

impl Drives {
    fn find(host: &Host, all_mounts: &[mounts::Mount], users: &[User]) -> Self {
        Self {
            system: volumes::system_devs(host, all_mounts, users),
            plain: volumes::extra_drives(host, all_mounts, users),
        }
    }

    fn btrfs_kind(&self, host: &Host, fs: &BtrfsFs) -> Drive {
        if self.system.contains(&fs.dev) || fs.mounts.iter().all(volumes::is_boot_partition) {
            Drive::System
        } else {
            volumes::drive_kind(host, &fs.devices)
        }
    }

    /// The built-in categories, plus what this computer adds: Steam libraries
    /// count as games wherever they are, and files on second and external
    /// drives as the user's own (unless mounted where a category or the
    /// system's own data is).
    fn rules(&self, host: &Host, all_mounts: &[mounts::Mount], users: &[User]) -> Rules {
        let base = Rules::builtin();
        let (Some(games), Some(home)) = (categories::by_id("games"), categories::by_id("home"))
        else {
            return base;
        };
        let mut extra: Vec<(PathBuf, usize)> = Vec::new();
        for lib in steam::library_folders(host, users) {
            // Never claim a home folder, or a folder holding one.
            if lib.components().count() < 3 || users.iter().any(|u| u.home.starts_with(&lib)) {
                continue;
            }
            // The walk may see the library through another mount of its drive.
            if let Some(m) = mounts::mount_of(&lib, all_mounts)
                && let Ok(rel) = lib.strip_prefix(&m.mount_point)
            {
                let inside = m.root.join(rel);
                for other in all_mounts.iter().filter(|o| o.dev == m.dev) {
                    if let Ok(r) = inside.strip_prefix(&other.root) {
                        extra.push((other.mount_point.join(r), games));
                    }
                }
            }
            extra.push((lib, games));
        }
        let system_place = |p: &std::path::Path| {
            ["/usr", "/opt", "/etc", "/sysroot"]
                .iter()
                .any(|s| p.starts_with(s))
                || (p.starts_with("/var") && !p.starts_with("/var/mnt"))
        };
        for m in all_mounts {
            let extra_drive = self.plain.iter().any(|p| p.fs.dev == m.dev)
                || (m.fs_type == "btrfs"
                    && !self.system.contains(&m.dev)
                    && !volumes::is_boot_partition(m));
            if extra_drive
                && !system_place(&m.mount_point)
                && base.categorize(&m.mount_point) == categories::fallback()
            {
                extra.push((m.mount_point.clone(), home));
            }
        }
        base.with_folders(&extra)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_filesystems(
    host: &Host,
    opts: ReportOptions,
    progress: &AtomicU64,
    all_mounts: &[mounts::Mount],
    discovery: &[mounts::Mount],
    rules: &Rules,
    privileged: bool,
    users: &[User],
    drives: Drives,
) -> Vec<FsReport> {
    let mut out: Vec<FsReport> = btrfs::discover(discovery)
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
                drive: drives.btrfs_kind(host, &fs),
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
    // Other filesystems (ext4, xfs, NTFS…) get the folder walk only.
    let plain = volumes::plain_filesystems(host, discovery, users);
    out.extend(plain.into_iter().chain(drives.plain).map(|p| {
        let breakdown = opts.scan.then(|| {
            let r = scan::scan(host, rules, all_mounts, p.fs.dev, progress);
            breakdown(&p.fs, r, None)
        });
        let findings = plain_findings(&p.fs, breakdown.as_ref(), privileged);
        FsReport {
            fs_type: p.fs_type,
            mount_point: p.mount_point,
            drive: p.drive,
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
    // The system's disks first, then second and external drives.
    out.sort_by_key(|f| f.drive != Drive::System);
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
            title: format!("{} not measured", human(b.unaccounted as u64)),
            detail: "Likely protected folders and filesystem overhead. Add --root to measure it."
                .into(),
        });
    }
    if b.unreadable_dirs > 0 && !privileged {
        out.push(Finding {
            severity: Severity::Info,
            title: format!("{} folders not readable", b.unreadable_dirs),
            detail: "Not counted. Add --root to include them.".into(),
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
    health::allocation_finding(fs)
}

fn findings(
    fs: &BtrfsFs,
    breakdown: Option<&Breakdown>,
    sampled: Option<&SampleResult>,
    privileged: bool,
) -> Vec<Finding> {
    let mut out = Vec::new();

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
                detail: "Not visible in a file manager. Delete unneeded snapshots to free it."
                    .into(),
            });
        }
    }

    if let Some(b) = breakdown.filter(|_| sampled.is_none()) {
        let used = fs.data.disk_used.max(1) as f64;
        if b.unaccounted > 0 && b.unaccounted as f64 / used > 0.05 {
            let why = if privileged {
                "Likely snapshots or unmounted subvolumes"
            } else {
                "Likely protected folders or snapshots"
            };
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} not measured", human(b.unaccounted as u64)),
                detail: format!("{why}. Add --root to measure it."),
            });
        } else if b.unaccounted < 0 && (-b.unaccounted) as f64 / used > 0.05 {
            out.push(Finding {
                severity: Severity::Info,
                title: format!("Sizes overcounted by {}", human((-b.unaccounted) as u64)),
                detail: "Shared and compressed data is counted more than once. Add --root \
                         for exact sizes."
                    .into(),
            });
        }
        if b.unreadable_dirs > 0 && !privileged {
            out.push(Finding {
                severity: Severity::Info,
                title: format!("{} folders not readable", b.unreadable_dirs),
                detail: "Not counted. Add --root to include them.".into(),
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use super::*;

    fn mount(dev: (u32, u32), point: &str, fs_type: &str, source: &str) -> mounts::Mount {
        mounts::Mount {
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

    /// Second and external drives are found once each (not loop images,
    /// network shares or boot partitions), and their files counted as the
    /// user's, a Steam library on them as games: nothing lands in "other
    /// system data". A scratch folder stands in for the host.
    #[test]
    fn extra_drives_get_their_own_breakdown() {
        let root = std::env::temp_dir().join(format!("gigamap-drives-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |p: &str| fs::create_dir_all(root.join(p)).unwrap();
        let file = |p: &str, len: usize| {
            fs::create_dir_all(root.join(p).parent().unwrap()).unwrap();
            fs::write(root.join(p), vec![7u8; len]).unwrap();
        };
        for d in [
            "home/alice/.local/share/Steam/steamapps",
            "home/alice/.local/share/Steam/config",
            "boot/efi",
            "mnt/nas",
            "var/lib/waydroid/rootfs",
            "run/media/alice/Backup",
            "sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/block/sdb/sdb1",
            "sys/devices/pci0000:00/0000:00:17.0/ata2/block/sdc/sdc1",
            "sys/class/block",
        ] {
            mk(d);
        }
        for (link, to) in [
            ("sdb1", "pci0000:00/0000:00:14.0/usb2/2-1/block/sdb/sdb1"),
            ("sdc1", "pci0000:00/0000:00:17.0/ata2/block/sdc/sdc1"),
        ] {
            symlink(
                root.join("sys/devices").join(to),
                root.join("sys/class/block").join(link),
            )
            .unwrap();
        }
        for d in ["sda1", "sda2", "sdb1", "sdc1", "loop0"] {
            file(&format!("dev/{d}"), 0);
        }
        file("home/alice/.local/share/Steam/config/libraryfolders.vdf", 0);
        fs::write(
            root.join("home/alice/.local/share/Steam/config/libraryfolders.vdf"),
            "\"libraryfolders\" { \"1\" { \"path\" \"/run/media/alice/Games/SteamLibrary\" } }",
        )
        .unwrap();
        file(
            "run/media/alice/Games/SteamLibrary/steamapps/common/Foo/game.bin",
            256 << 10,
        );
        file("run/media/alice/Games/Movies/film.mkv", 128 << 10);

        // The drive's second mount point shows the same files.
        symlink(root.join("run/media/alice/Games"), root.join("mnt/data")).unwrap();

        let host = Host::new(&root);
        let users = vec![User {
            name: "alice".into(),
            uid: 1000,
            home: "/home/alice".into(),
        }];
        let all = vec![
            mount((8, 2), "/", "ext4", "/dev/sda2"),
            mount((8, 1), "/boot/efi", "vfat", "/dev/sda1"),
            mount((8, 17), "/run/media/alice/Games", "fuseblk", "/dev/sdb1"),
            // The same drive shown a second time: walked once.
            mount((8, 17), "/mnt/data", "fuseblk", "/dev/sdb1"),
            mount((8, 33), "/run/media/alice/Backup", "ext4", "/dev/sdc1"),
            mount((7, 0), "/var/lib/waydroid/rootfs", "ext4", "/dev/loop0"),
            mount((0, 60), "/mnt/nas", "nfs4", "nas:/export"),
            mount((0, 70), "/run/user/1000", "tmpfs", "tmpfs"),
        ];

        let choices = volumes::scan_targets(&all);
        assert_eq!(
            choices.iter().map(|t| t.dev).collect::<Vec<_>>(),
            [(8, 2), (8, 17), (8, 33)]
        );
        let scan_only = |chosen: &[volumes::ScanTarget]| {
            build_selected(
                &host,
                ReportOptions {
                    scan: true,
                    sample: None,
                },
                &AtomicU64::new(0),
                all.clone(),
                Some(chosen),
            )
        };
        let report = scan_only(&choices[1..2]).unwrap();
        assert_eq!(report.filesystems.len(), 1);
        assert_eq!(report.filesystems[0].fs.dev, (8, 17));
        assert_eq!(
            report.filesystems[0].breakdown.as_ref().unwrap().scan.files,
            2
        );
        assert!(report.steam.is_none() && report.other_volumes.is_empty());
        assert!(scan_only(&[]).is_err());
        let mut stale = choices[1].clone();
        stale.source = "/dev/replaced".into();
        assert!(scan_only(&[stale]).is_err());

        let drives = Drives::find(&host, &all, &users);
        let found: Vec<_> = drives
            .plain
            .iter()
            .map(|p| (p.mount_point.to_str().unwrap(), p.drive))
            .collect();
        assert_eq!(
            found,
            [
                ("/mnt/data", Drive::External),
                ("/run/media/alice/Backup", Drive::Second),
            ]
        );

        let rules = drives.rules(&host, &all, &users);
        let progress = AtomicU64::new(0);
        let scanned = scan::scan(&host, &rules, &all, (8, 17), &progress);
        let bytes = |id: &str| scanned.categories[categories::by_id(id).unwrap()].bytes;
        assert!(bytes("games") >= 256 << 10, "{:?}", scanned.categories);
        assert!(bytes("home") >= 128 << 10);
        assert!(
            bytes("home") < 256 << 10,
            "the game counted as the user's files"
        );
        assert_eq!(bytes("system"), 0);
        // Top folders, for the breakdown and history.
        assert!(
            scanned
                .folders
                .iter()
                .any(|f| f.path == Path::new("/mnt/data/Movies"))
        );
        fs::remove_dir_all(root).unwrap();
    }
}
