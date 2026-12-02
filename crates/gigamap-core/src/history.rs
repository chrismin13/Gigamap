//! History: small summaries of past reports, to show what grew since last
//! week.
//!
//! Each summary keeps, per disk, the totals, the size of each category and
//! the biggest folders; never whole reports or file lists. A full report adds
//! one; the background check (`gigamap check --notify`) adds disk totals only,
//! so "the disk grew by…" works even between reports. They're kept in
//! `~/.local/state/gigamap/history.json` and thinned out as they age: one an
//! hour for 2 days, one a day for 2 weeks, one a week for half a year.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::alerts::{self, Watched};
use crate::categories::CATEGORIES;
use crate::host::Host;
use crate::mounts::Mount;
use crate::report::Report;

pub const DAY: u64 = 24 * 3600;
/// Compare only with numbers at least this old.
const MIN_GAP: u64 = 20 * 3600;
/// Folders smaller than this aren't kept…
const MIN_FOLDER: u64 = 64 << 20;
/// …nor more than this many per disk.
const MAX_FOLDERS: usize = 40;
/// Categories whose folders share files through hard links.
const HARD_LINKED: &[&str] = &["os", "flatpak"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    /// Oldest first.
    pub snapshots: Vec<Snapshot>,
}

/// What made a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A full report: totals, categories and folders.
    Report,
    /// The quick background check: disk totals only.
    Check,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// Unix time.
    pub at: u64,
    pub source: Source,
    /// Made with administrator rights (sees every folder; exact sizes).
    #[serde(default)]
    pub privileged: bool,
    pub disks: Vec<DiskSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskSummary {
    /// What it's mounted from (e.g. `/dev/mapper/luks-…`).
    pub device: String,
    /// Filesystem UUID, when known (reports only).
    #[serde(default)]
    pub uuid: Option<String>,
    pub name: String,
    pub mount_point: PathBuf,
    pub size: u64,
    /// Used bytes, counted like `df` does.
    pub used: u64,
    /// Free bytes normal users can write.
    pub free: u64,
    /// Bytes per category id (reports only).
    #[serde(default)]
    pub categories: BTreeMap<String, u64>,
    /// The biggest folders, largest first (reports only).
    #[serde(default)]
    pub folders: Vec<FolderSize>,
    /// Folders not listed were at most this big.
    #[serde(default)]
    pub folders_below: u64,
    /// Category sizes were measured exactly (btrfs with administrator rights).
    #[serde(default)]
    pub exact: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderSize {
    pub path: PathBuf,
    pub category: String,
    pub bytes: u64,
}

impl DiskSummary {
    fn same_disk(&self, other: &DiskSummary) -> bool {
        match (&self.uuid, &other.uuid) {
            (Some(a), Some(b)) => a == b,
            _ => self.device == other.device,
        }
    }
}

impl Snapshot {
    /// Summarize a report. `all_mounts` names each disk's device when the
    /// report came from elsewhere (the administrator worker).
    pub fn from_report(report: &Report, host: &Host, all_mounts: &[Mount], now: u64) -> Self {
        let disks = report
            .filesystems
            .iter()
            .map(|f| {
                let device =
                    f.fs.mounts
                        .first()
                        .or_else(|| all_mounts.iter().find(|m| m.dev == f.fs.dev))
                        .map_or_else(|| f.fs.uuid.clone(), |m| m.source.clone());
                // Count like the background check does, so the two compare.
                let (used, free) = df(host, &f.mount_point).unwrap_or((f.used, f.free_estimate));
                let mut summary = DiskSummary {
                    device,
                    uuid: Some(f.fs.uuid.clone()),
                    name: f.name(),
                    mount_point: f.mount_point.clone(),
                    size: f.size,
                    used,
                    free,
                    categories: BTreeMap::new(),
                    folders: Vec::new(),
                    folders_below: MIN_FOLDER,
                    exact: f.sampled.is_some(),
                };
                if let Some(b) = &f.breakdown {
                    summary.categories = b
                        .categories
                        .iter()
                        .map(|c| (c.id.clone(), c.bytes))
                        .collect();
                    let mut folders: Vec<_> = b
                        .scan
                        .folders
                        .iter()
                        .filter(|x| x.bytes >= MIN_FOLDER)
                        .collect();
                    folders.sort_by(|a, b| b.bytes.cmp(&a.bytes));
                    if folders.len() > MAX_FOLDERS {
                        folders.truncate(MAX_FOLDERS);
                        summary.folders_below = folders.last().map_or(MIN_FOLDER, |x| x.bytes);
                    }
                    summary.folders = folders
                        .into_iter()
                        .map(|x| FolderSize {
                            path: x.path.clone(),
                            category: x.category.clone(),
                            bytes: x.bytes,
                        })
                        .collect();
                }
                summary
            })
            .collect();
        Self {
            at: now,
            source: Source::Report,
            privileged: report.privileged,
            disks,
        }
    }

    /// Disk totals from the background check.
    pub fn from_check(watched: &[Watched], now: u64) -> Self {
        Self {
            at: now,
            source: Source::Check,
            privileged: false,
            disks: watched
                .iter()
                .map(|w| DiskSummary {
                    device: w.key.clone(),
                    uuid: None,
                    name: w.name(),
                    mount_point: w.holds.first().map(PathBuf::from).unwrap_or_default(),
                    size: w.size,
                    used: w.used,
                    free: w.free,
                    categories: BTreeMap::new(),
                    folders: Vec::new(),
                    folders_below: 0,
                    exact: false,
                })
                .collect(),
        }
    }
}

/// Used and free bytes like `df` and the background check count them.
fn df(host: &Host, mount_point: &Path) -> Option<(u64, u64)> {
    let st = rustix::fs::statvfs(host.path(mount_point)).ok()?;
    let bs = st.f_frsize;
    Some((
        st.f_blocks.saturating_sub(st.f_bfree) * bs,
        st.f_bavail * bs,
    ))
}

/// Changes between two points in time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Growth {
    /// How many days back was asked for (e.g. 7 for "since last week").
    pub days: u64,
    /// Each disk's used space then and now.
    pub disks: Vec<DiskChange>,
    /// The full reports compared for categories and folders (Unix times),
    /// when there are two far enough apart.
    pub reports: Option<(u64, u64)>,
    /// Every category on the disks both reports saw, most growth first.
    pub categories: Vec<CategoryChange>,
    /// Folders that grew the most.
    pub folders: Vec<FolderChange>,
    /// Why the category numbers may not compare well, if they may not.
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskChange {
    pub device: String,
    pub name: String,
    pub mount_point: PathBuf,
    /// When `before` was measured, and `now` (Unix times).
    pub since: u64,
    pub until: u64,
    pub before: u64,
    pub now: u64,
    pub change: i64,
    pub free: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryChange {
    pub id: String,
    pub name: String,
    pub before: u64,
    pub now: u64,
    pub change: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderChange {
    pub path: PathBuf,
    pub category: String,
    /// `None` if it was too small to be kept then: at most `before_below`.
    pub before: Option<u64>,
    pub before_below: Option<u64>,
    pub now: u64,
    /// With `before` unknown, the least it grew.
    pub change: i64,
}

impl History {
    pub fn path() -> PathBuf {
        alerts::xdg("XDG_STATE_HOME", ".local/state").join("gigamap/history.json")
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        Ok(alerts::read_json(path)?.unwrap_or_default())
    }

    /// The history, or an empty one if the file can't be read; an unreadable
    /// file is renamed to `history.json.unreadable` rather than overwritten.
    pub fn load_or_set_aside(path: &Path) -> Self {
        Self::load_from(path).unwrap_or_else(|_| {
            let _ = std::fs::rename(path, path.with_extension("json.unreadable"));
            Self::default()
        })
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        alerts::write_json(path, self)
    }

    /// Add a snapshot and thin out old ones.
    pub fn add(&mut self, snapshot: Snapshot) {
        let now = snapshot.at;
        self.snapshots.push(snapshot);
        self.prune(now);
    }

    /// Keep the newest snapshot of each kind per hour for 2 days, per day
    /// for 2 weeks and per week for 26 weeks; drop the rest.
    pub fn prune(&mut self, now: u64) {
        self.snapshots.sort_by_key(|s| s.at);
        let bucket = |at: u64| -> Option<(u8, u64)> {
            let age = now.checked_sub(at)?;
            if age < 2 * DAY {
                Some((0, at / 3600))
            } else if age < 14 * DAY {
                Some((1, at / DAY))
            } else if age < 26 * 7 * DAY {
                Some((2, at / (7 * DAY)))
            } else {
                None
            }
        };
        let mut seen = std::collections::HashSet::new();
        let mut keep: Vec<Snapshot> = Vec::new();
        // Newest first, so the newest in each bucket wins.
        for s in self.snapshots.drain(..).rev() {
            // A snapshot from the future (clock changed) is kept as recent.
            let b = bucket(s.at).or_else(|| (s.at > now).then_some((0, s.at / 3600)));
            if let Some(b) = b
                && seen.insert((s.source, b))
            {
                keep.push(s);
            }
        }
        keep.reverse();
        self.snapshots = keep;
    }

    /// Add a snapshot to the history file, ignoring an unreadable one.
    pub fn record(snapshot: Snapshot) -> Result<()> {
        Self::record_at(&Self::path(), snapshot)
    }

    pub fn record_at(path: &Path, snapshot: Snapshot) -> Result<()> {
        let mut h = Self::load_or_set_aside(path);
        h.add(snapshot);
        h.save_to(path)
    }

    /// What changed in the `days` before `current` (a fresh report), or
    /// before the newest recorded numbers. `None` without anything older to
    /// compare with.
    pub fn growth(&self, current: Option<&Snapshot>, days: u64) -> Option<Growth> {
        let newest = |source: Option<Source>| {
            current
                .filter(|c| source.is_none_or(|s| c.source == s))
                .or_else(|| {
                    self.snapshots
                        .iter()
                        .rev()
                        .find(|s| source.is_none_or(|x| s.source == x))
                })
        };
        let latest = newest(None)?;

        let mut disks = Vec::new();
        for d in &latest.disks {
            let target = latest.at.saturating_sub(days * DAY);
            let found = self
                .snapshots
                .iter()
                .filter(|s| s.at + MIN_GAP <= latest.at)
                .filter_map(|s| Some((s, s.disks.iter().find(|x| x.same_disk(d))?)))
                .min_by_key(|(s, _)| s.at.abs_diff(target));
            let Some((s, old)) = found else { continue };
            disks.push(DiskChange {
                device: d.device.clone(),
                name: self.name_of(d),
                mount_point: d.mount_point.clone(),
                since: s.at,
                until: latest.at,
                before: old.used,
                now: d.used,
                change: d.used as i64 - old.used as i64,
                free: d.free,
            });
        }

        let mut growth = Growth {
            days,
            disks,
            reports: None,
            categories: Vec::new(),
            folders: Vec::new(),
            note: None,
        };
        if let Some(now_r) = newest(Some(Source::Report)) {
            let target = now_r.at.saturating_sub(days * DAY);
            // Prefer a report made the same way (both with or both without
            // administrator rights), unless that's much further off.
            let then_r = self
                .snapshots
                .iter()
                .filter(|s| s.source == Source::Report && s.at + MIN_GAP <= now_r.at)
                .min_by_key(|s| {
                    s.at.abs_diff(target) + u64::from(s.privileged != now_r.privileged) * 3 * DAY
                });
            if let Some(then_r) = then_r {
                growth.reports = Some((then_r.at, now_r.at));
                compare_reports(then_r, now_r, &mut growth);
            }
        }
        (!growth.disks.is_empty() || growth.reports.is_some()).then_some(growth)
    }

    /// A disk's name from its latest full report (the check only knows
    /// "your disk").
    fn name_of(&self, d: &DiskSummary) -> String {
        if d.uuid.is_some() {
            return d.name.clone();
        }
        self.snapshots
            .iter()
            .rev()
            .filter(|s| s.source == Source::Report)
            .find_map(|s| s.disks.iter().find(|x| x.device == d.device))
            .map_or_else(|| d.name.clone(), |x| x.name.clone())
    }
}

fn compare_reports(then: &Snapshot, now: &Snapshot, out: &mut Growth) {
    let mut cats: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for d in &now.disks {
        // Only disks seen both times: an unplugged drive didn't shrink.
        let Some(old) = then.disks.iter().find(|x| x.same_disk(d)) else {
            continue;
        };
        for (id, &b) in &d.categories {
            cats.entry(id).or_default().1 += b;
        }
        for (id, &b) in &old.categories {
            cats.entry(id).or_default().0 += b;
        }
        // Files hard-linked between folders (system versions, Flatpak's
        // store) count toward whichever folder the walk reaches first, so
        // those folders' sizes shift between runs: only their category
        // totals compare.
        for f in d
            .folders
            .iter()
            .filter(|f| !HARD_LINKED.contains(&&*f.category))
        {
            let before = old
                .folders
                .iter()
                .find(|x| x.path == f.path)
                .map(|x| x.bytes);
            let below = old.folders_below;
            let change = f.bytes as i64 - before.unwrap_or(below) as i64;
            if change > 0 {
                out.folders.push(FolderChange {
                    path: f.path.clone(),
                    category: f.category.clone(),
                    before,
                    before_below: before.is_none().then_some(below),
                    now: f.bytes,
                    change,
                });
            }
        }
    }
    out.categories = cats
        .into_iter()
        .map(|(id, (before, now))| CategoryChange {
            id: id.to_string(),
            name: CATEGORIES
                .iter()
                .find(|c| c.id == id)
                .map_or_else(|| id.to_string(), |c| c.name.to_string()),
            before,
            now,
            change: now as i64 - before as i64,
        })
        .collect();
    out.categories.sort_by(|a, b| b.change.cmp(&a.change));
    out.folders.sort_by(|a, b| b.change.cmp(&a.change));
    out.folders.truncate(20);
    if then.privileged != now.privileged {
        out.note = Some(
            "One of the two reports was made with administrator rights (--root) and the other \
             without, so they saw different folders: some changes may only be that."
                .into(),
        );
    } else if then.disks.iter().any(|d| d.exact) != now.disks.iter().any(|d| d.exact) {
        out.note = Some(
            "Only one of the two reports measured exact sizes, so small changes may only be \
             the difference in measuring."
                .into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn snap(at: u64, source: Source, used_gib: u64, games_gib: u64) -> Snapshot {
        let mut categories = BTreeMap::new();
        if source == Source::Report {
            categories.insert("games".to_string(), games_gib * GIB);
        }
        Snapshot {
            at,
            source,
            privileged: false,
            disks: vec![DiskSummary {
                device: "/dev/x".into(),
                uuid: (source == Source::Report).then(|| "u".into()),
                name: "fedora".into(),
                mount_point: "/".into(),
                size: 500 * GIB,
                used: used_gib * GIB,
                free: (500 - used_gib) * GIB,
                categories,
                folders: Vec::new(),
                folders_below: MIN_FOLDER,
                exact: false,
            }],
        }
    }

    /// Compares with the numbers closest to a week ago (at least most of a
    /// day old), matches the check's disks to the report's, and doesn't
    /// count an unplugged drive as shrinking.
    #[test]
    fn growth_since_last_week() {
        let t = 100 * DAY;
        let mut h = History::default();
        h.add(snap(t - 8 * DAY, Source::Report, 100, 10));
        h.add(snap(t - 7 * DAY, Source::Check, 101, 0));
        h.add(snap(t - 2 * 3600, Source::Report, 140, 49));
        let mut now = snap(t, Source::Report, 150, 50);
        now.disks.push(DiskSummary {
            device: "/dev/sdb1".into(),
            uuid: Some("usb".into()),
            ..now.disks[0].clone()
        });

        let g = h.growth(Some(&now), 7).unwrap();
        assert_eq!(
            g.disks.len(),
            1,
            "the USB drive has nothing to compare with"
        );
        assert_eq!(g.disks[0].since, t - 7 * DAY);
        assert_eq!(g.disks[0].change, 49 * GIB as i64);
        assert_eq!(g.reports, Some((t - 8 * DAY, t)));
        let games = g.categories.iter().find(|c| c.id == "games").unwrap();
        assert_eq!(games.change, 40 * GIB as i64);

        // Nothing old enough yet: no comparison.
        let mut fresh = History::default();
        fresh.add(snap(t - 3600, Source::Report, 100, 10));
        assert!(fresh.growth(Some(&now), 7).is_none());
    }

    #[test]
    fn prune_thins_out_old_snapshots() {
        let t = 400 * DAY;
        let mut h = History::default();
        // Every 30 minutes for 300 days, checks and a daily report.
        for i in 0..(300 * 48) {
            let at = t - i * 1800;
            h.snapshots.push(snap(at, Source::Check, 100, 0));
            if i % 48 == 0 {
                h.snapshots.push(snap(at, Source::Report, 100, 1));
            }
        }
        h.prune(t);
        let checks = h.snapshots.iter().filter(|s| s.source == Source::Check);
        let n = checks.count();
        assert!((60..=110).contains(&n), "{n} checks kept");
        assert!(h.snapshots.iter().all(|s| t - s.at < 26 * 7 * DAY));
        assert!(h.snapshots.windows(2).all(|w| w[0].at <= w[1].at));
    }
}
