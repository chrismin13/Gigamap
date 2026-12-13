//! Disk health: warnings about a disk that's nearly full or could soon
//! report "full" while it isn't, each with what to do about it.

use crate::btrfs::BtrfsFs;
use crate::cleanup::Action;
use crate::report::{Finding, FsReport, Severity, human};
use crate::suggest::{Risk, Suggestion};

const GIB: u64 = 1 << 30;

/// Warn when more than this share of the space for files is used.
pub const FULL_WARN: f64 = 0.90;
/// Warn when the metadata area is fuller than this and can't grow.
pub const METADATA_WARN: f64 = 0.75;
/// Below this much unreserved space, metadata can't count on growing.
pub const LOW_UNALLOCATED: u64 = GIB;
/// A balance is only worth it if it can hand back at least this much.
const WORTH_BALANCING: u64 = GIB;

/// Share of the space available for files that's used (like `df`'s Use%).
pub fn fill(fs: &BtrfsFs) -> f64 {
    let used = fs.data.used as f64;
    let total = used + fs.free_estimate() as f64;
    if total == 0.0 { 0.0 } else { used / total }
}

/// Space reserved for file contents but empty (logical bytes).
fn reserved_empty(fs: &BtrfsFs) -> u64 {
    fs.data.total.saturating_sub(fs.data.used)
}

fn name(f: &FsReport) -> String {
    f.fs.label.clone().unwrap_or_else(|| {
        if f.is_btrfs() {
            "Your disk".into()
        } else {
            f.mount_point.display().to_string()
        }
    })
}

fn balance_wanted_fs(fs: &BtrfsFs) -> bool {
    fs.unallocated() < LOW_UNALLOCATED && reserved_empty(fs) >= WORTH_BALANCING
}

fn balance_wanted(f: &FsReport) -> bool {
    f.is_btrfs() && balance_wanted_fs(&f.fs)
}

/// The btrfs space-allocation finding: a warning when the disk could report
/// "full" with free space left (metadata >75% with low unallocated space),
/// or a note when all free space is reserved for file contents.
pub fn allocation_finding(fs: &BtrfsFs) -> Option<Finding> {
    if fs.unallocated() >= LOW_UNALLOCATED {
        return None;
    }
    let empty = reserved_empty(fs);
    let balance_hint = if balance_wanted_fs(fs) {
        format!(
            " A balance returns {} (`gigamap clean balance`).",
            human(empty)
        )
    } else {
        String::new()
    };
    let meta_fill = fs.metadata.fill();
    if meta_fill > METADATA_WARN {
        let todo = if balance_hint.is_empty() {
            " A balance won't help much; free space by deleting files instead. \
             `gigamap clean` lists what can go."
                .to_string()
        } else {
            balance_hint
        };
        Some(Finding {
            severity: Severity::Warning,
            title: "Disk may report full with space left".into(),
            detail: format!(
                "Metadata is {:.0}% full and can't grow: all space is allocated to data. \
                 When it fills, writes fail with \"No space left on device\" even with {} \
                 free.{todo}",
                meta_fill * 100.0,
                human(fs.free_estimate())
            ),
        })
    } else {
        Some(Finding {
            severity: Severity::Info,
            title: "All space is allocated to data".into(),
            detail: format!(
                "{} is free for files, but metadata ({:.0}% full) can't grow. Gigamap \
                 warns above {:.0}%.{balance_hint}",
                human(fs.free_estimate()),
                meta_fill * 100.0,
                METADATA_WARN * 100.0
            ),
        })
    }
}

/// Findings for one filesystem, most urgent first. `suggestions` (what
/// could be freed) name the biggest wins when the disk is nearly full.
pub fn findings(f: &FsReport, suggestions: &[Suggestion]) -> Vec<Finding> {
    let fs = &f.fs;
    let mut out = Vec::new();

    let fill = fill(fs);
    if fill > FULL_WARN && f.drive != crate::volumes::Drive::System {
        // A full games or backup drive is common and doesn't break the system.
        out.push(Finding {
            severity: Severity::Info,
            title: format!("{} is {:.0}% full", name(f), fill * 100.0),
            detail: format!(
                "{} left on this {}. See what's biggest with `gigamap files {}`.",
                human(fs.free_estimate()),
                f.drive.noun(),
                f.mount_point.display()
            ),
        });
    } else if fill > FULL_WARN {
        let mut biggest: Vec<&Suggestion> = suggestions.iter().filter(|s| s.bytes > 0).collect();
        biggest.sort_by(|a, b| b.bytes.cmp(&a.bytes));
        let todo = if biggest.is_empty() {
            "See what's biggest with `gigamap files`.".to_string()
        } else {
            format!(
                "Biggest wins: {}. `gigamap clean` lists everything.",
                biggest
                    .iter()
                    .take(3)
                    .map(|s| format!("{} ({})", s.title, human(s.bytes)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let btrfs_note = if f.is_btrfs() {
            ", and btrfs slows down"
        } else {
            ""
        };
        out.push(Finding {
            severity: Severity::Warning,
            title: format!("{} is {:.0}% full", name(f), fill * 100.0),
            detail: format!(
                "{} left. Saving files and installing updates can fail{btrfs_note}. {todo}",
                human(fs.free_estimate())
            ),
        });
    }

    if f.is_btrfs() {
        out.extend(allocation_finding(fs));
    }
    out
}

/// "Hand back reserved space" for each filesystem that needs it. Frees no
/// space itself (`bytes` is 0): it makes free space usable for metadata.
pub fn balance_suggestion(filesystems: &[FsReport]) -> Option<Suggestion> {
    let want: Vec<&FsReport> = filesystems.iter().filter(|f| balance_wanted(f)).collect();
    (!want.is_empty()).then(|| Suggestion {
        kind: "balance".into(),
        title: "Balance the disk".into(),
        detail: "Returns empty data chunks to unallocated space so metadata can grow. Deletes \
                 nothing; takes a few minutes and can be stopped."
            .into(),
        risk: Risk::Safe,
        bytes: 0,
        items: want
            .iter()
            .map(|f| {
                format!(
                    "{}: {} allocated but empty, {} unallocated",
                    name(f),
                    human(reserved_empty(&f.fs)),
                    human(f.fs.unallocated())
                )
            })
            .collect(),
        actions: want
            .iter()
            .map(|f| Action::Balance {
                fs: f.fs.uuid.clone(),
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btrfs::Space;

    fn fs_report(
        device_gib: u64,
        data_total_gib: u64,
        data_used_gib: u64,
        meta_total_gib: u64,
        meta_used_mib: u64,
    ) -> FsReport {
        let mib = 1u64 << 20;
        let fs = BtrfsFs {
            uuid: "11111111-1111-1111-1111-111111111111".into(),
            label: Some("fedora".into()),
            devices: vec!["dm-0".into()],
            device_size: device_gib * GIB,
            data: Space {
                total: data_total_gib * GIB,
                used: data_used_gib * GIB,
                disk_total: data_total_gib * GIB,
                disk_used: data_used_gib * GIB,
            },
            metadata: Space {
                total: meta_total_gib * GIB,
                used: meta_used_mib * mib,
                disk_total: meta_total_gib * GIB * 2,
                disk_used: meta_used_mib * mib * 2,
            },
            system: Space::default(),
            global_reserve: 0,
            dev: (0, 1),
            mounts: Vec::new(),
        };
        FsReport {
            fs_type: "btrfs".into(),
            mount_point: "/".into(),
            drive: Default::default(),
            size: fs.device_size,
            used: fs.used_on_disk(),
            free_estimate: fs.free_estimate(),
            unallocated: fs.unallocated(),
            metadata_on_disk: fs.metadata.disk_used + fs.system.disk_used,
            fs,
            breakdown: None,
            sampled: None,
            sample_error: None,
            snapshots: None,
            findings: Vec::new(),
        }
    }

    #[test]
    fn healthy_disk_has_no_warnings_or_balance_suggestion() {
        // 100 GiB disk, 50 GiB data used of 60 GiB data chunks, 4 GiB meta (2x=8 GiB raw), 32 GiB unalloc
        let f = fs_report(100, 60, 50, 4, 2048);
        assert!(findings(&f, &[]).is_empty());
        assert!(balance_suggestion(&[f]).is_none());
    }

    #[test]
    fn warns_above_90_percent_full_with_top_suggestions() {
        // 100 GiB disk, 92 GiB used of 94 GiB data, 2 GiB meta (4 GiB raw), 2 GiB unalloc -> 92/96 = 95.8%
        let f = fs_report(100, 94, 92, 2, 1024);
        let sug = Suggestion {
            kind: "cache".into(),
            title: "App caches".into(),
            detail: String::new(),
            risk: Risk::Safe,
            bytes: 5 * GIB,
            items: Vec::new(),
            actions: Vec::new(),
        };
        let got = findings(&f, &[sug]);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0].severity, Severity::Warning));
        assert!(got[0].title.contains("full"));
        assert!(got[0].detail.contains("App caches"));
        assert!(got[0].detail.contains("gigamap clean"));
    }

    #[test]
    fn warns_when_metadata_over_75_percent_and_unallocated_low() {
        // 100 GiB disk, 96 GiB data chunks (only 50 GiB used -> 46 GiB reserved empty),
        // 2 GiB metadata (4 GiB raw, 1700 MiB used = 83%), 0 unallocated.
        let f = fs_report(100, 96, 50, 2, 1700);
        let got = findings(&f, &[]);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0].severity, Severity::Warning));
        assert!(got[0].title.contains("may report full"));
        assert!(got[0].detail.contains("gigamap clean balance"));

        let bal = balance_suggestion(&[f]).expect("balance should be suggested");
        assert_eq!(bal.kind, "balance");
        assert_eq!(bal.bytes, 0);
        assert_eq!(bal.risk, Risk::Safe);
    }

    #[test]
    fn metadata_warning_without_empty_reserved_space_does_not_suggest_balance() {
        // 100 GiB disk, 96 GiB data chunks (all 96 GiB used -> 0 reserved empty),
        // 2 GiB metadata (4 GiB raw, 1700 MiB used = 83%), 0 unallocated.
        let f = fs_report(100, 96, 96, 2, 1700);
        let got = findings(&f, &[]);
        // Both >90% full and metadata >75% warnings fire.
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|x| matches!(x.severity, Severity::Warning)));
        assert!(got[1].detail.contains("deleting files"));
        assert!(balance_suggestion(&[f]).is_none());
    }

    #[test]
    fn low_unallocated_with_healthy_metadata_is_info_only() {
        // 100 GiB disk, 96 GiB data (50 GiB used), 2 GiB metadata (1024 MiB used = 50%), 0 unallocated.
        let f = fs_report(100, 96, 50, 2, 1024);
        let got = findings(&f, &[]);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0].severity, Severity::Info));
        assert!(balance_suggestion(&[f]).is_some());
    }

    #[test]
    fn non_btrfs_filesystem_skips_balance_and_metadata_findings() {
        let mut f = fs_report(100, 100, 50, 0, 0);
        f.fs_type = "ext4".into();
        f.fs.label = None;
        assert!(findings(&f, &[]).is_empty());
        assert!(balance_suggestion(&[f]).is_none());

        let mut full = fs_report(100, 100, 95, 0, 0);
        full.fs_type = "ext4".into();
        full.fs.label = None;
        let got = findings(&full, &[]);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0].severity, Severity::Warning));
        assert!(got[0].title.contains("/ is 95% full"));
        assert!(!got[0].detail.contains("btrfs"));
    }
}
