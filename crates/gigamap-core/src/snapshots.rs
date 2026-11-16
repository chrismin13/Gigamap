//! Snapshots: saved copies of how a part of the disk looked at one moment.
//!
//! Found by reading the btrfs root tree (root only), then matched with the
//! records each tool keeps: snapper (`<subvolume>/.snapshots/<n>/info.xml`,
//! configs in `/etc/snapper/configs`, also used by Btrfs Assistant),
//! Timeshift (`timeshift-btrfs/snapshots/<date>/@…` with `info.json`) and
//! Btrfs Assistant's restore backups (`<name>_backup_<digits>`). Plain
//! read-only btrfs snapshots no tool claims are listed too.
//!
//! Without root only snapper's records can be read (if their folders are
//! readable), and sizes are unknown.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::btrfs::{self, BtrfsFs};
use crate::btrfs_ioctl::{self as ioc, Buffers};
use crate::cleanup::{Action, PlanItem, Step};
use crate::host::Host;
use crate::mounts::{self, Mount};
use crate::report::FsReport;
use crate::sample::{SampleResult, SplitMix, open_top_level, to_host};
use crate::scan::plan_roots;
use crate::suggest::{Risk, Suggestion};

/// Which tool made a snapshot and keeps records about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Tool {
    /// Snapper (also behind Btrfs Assistant, YaST and grub-btrfs setups).
    Snapper {
        /// Snapper config that owns it, if one on this system does.
        config: Option<String>,
        number: u64,
        /// `single`, `pre` or `post` (pairs taken around a change).
        snapshot_type: String,
        /// Snapper's automatic cleanup rule (`number`, `timeline`), if any.
        cleanup: Option<String>,
        /// Marked important (snapper keeps those longer).
        important: bool,
    },
    Timeshift {
        /// Timeshift's name for the snapshot (its date folder).
        name: String,
        /// Which part of the system this copy is of (`@` is the system, `@home` homes).
        subvolume: String,
        /// Why it was taken: on demand, boot, hourly, daily, weekly, monthly.
        tags: Vec<String>,
    },
    /// The previous version Btrfs Assistant kept when restoring a snapshot.
    RestoreBackup,
    /// A read-only btrfs snapshot that no known tool keeps records for.
    Plain,
}

impl Tool {
    /// Short plain description of who made it, e.g. `snapper (root) #12`.
    pub fn label(&self) -> String {
        match self {
            Tool::Snapper { config, number, .. } => match config {
                Some(c) => format!("snapper ({c}) #{number}"),
                None => format!("snapper #{number}"),
            },
            Tool::Timeshift { subvolume, .. } => format!("Timeshift {subvolume}"),
            Tool::RestoreBackup => "Btrfs Assistant restore".into(),
            Tool::Plain => "btrfs".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// Btrfs subvolume id; unique within the filesystem.
    pub id: u64,
    /// Subvolume UUID; never reused. Empty when listed without root.
    pub uuid: String,
    /// Path from the filesystem's top level.
    pub path: PathBuf,
    /// Where it can be seen on this system, if anywhere.
    pub visible_at: Option<PathBuf>,
    /// What it's a copy of (host path if visible, else path in the filesystem).
    pub of: Option<PathBuf>,
    pub tool: Tool,
    /// Description from the tool's records (may be empty).
    pub description: String,
    /// When it was taken, seconds since the Unix epoch.
    pub created: Option<i64>,
    pub read_only: bool,
    /// Why it must not be deleted right now (mounted, or what the system boots).
    pub in_use: Option<String>,
    /// Share of the disk, splitting shared data evenly (exact measurement only).
    pub bytes: Option<u64>,
    /// What deleting only this one would free (exact measurement only).
    pub exclusive_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotList {
    pub snapshots: Vec<Snapshot>,
    /// Whether every snapshot on the filesystem could be looked for (root).
    pub complete: bool,
    /// What's missing and why, in plain words.
    pub note: Option<String>,
}

/// Snapshots on one filesystem. `sampled` supplies sizes when it ran.
pub fn list(
    host: &Host,
    fs: &BtrfsFs,
    all_mounts: &[Mount],
    sampled: Option<&SampleResult>,
) -> SnapshotList {
    let mut out = if rustix::process::geteuid().is_root() {
        match find_all(host, fs, all_mounts) {
            Ok(snapshots) => SnapshotList {
                snapshots,
                complete: true,
                note: None,
            },
            Err(e) => SnapshotList {
                note: Some(format!("couldn't look for snapshots: {e:#}")),
                ..Default::default()
            },
        }
    } else {
        find_readable(host, fs, all_mounts)
    };
    for s in &mut out.snapshots {
        if let Some(v) = sampled.and_then(|r| r.subvolumes.iter().find(|v| v.id == s.id)) {
            s.bytes = Some(v.bytes);
            s.exclusive_bytes = Some(v.exclusive_bytes);
        }
    }
    out.snapshots
        .sort_by(|a, b| (a.created, a.id).cmp(&(b.created, b.id)));
    out
}

struct SnapperConfig {
    name: String,
    /// Host path of the folder it snapshots (SUBVOLUME=).
    subvolume: PathBuf,
}

fn snapper_configs(host: &Host) -> Vec<SnapperConfig> {
    let mut out = Vec::new();
    let dir = host.path(Path::new("/etc/snapper/configs"));
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with('~') || name.contains('/') {
            continue;
        }
        let Ok(text) = fs::read_to_string(e.path()) else {
            continue;
        };
        let sub = text.lines().find_map(|l| {
            let v = l.trim().strip_prefix("SUBVOLUME=")?;
            Some(v.trim_matches(|c| c == '"' || c == '\'').to_string())
        });
        if let Some(sub) = sub.filter(|s| s.starts_with('/')) {
            out.push(SnapperConfig {
                name,
                subvolume: PathBuf::from(sub),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Where a host path lives inside filesystem `dev`, via the mount table.
fn fs_path_of(all_mounts: &[Mount], dev: (u32, u32), host_path: &Path) -> Option<PathBuf> {
    // Later mounts on the same point hide earlier ones; max_by_key keeps the last.
    let m = all_mounts
        .iter()
        .filter(|m| host_path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.components().count())?;
    let rel = host_path.strip_prefix(&m.mount_point).ok()?;
    (m.dev == dev).then(|| {
        if rel.as_os_str().is_empty() {
            m.root.clone()
        } else {
            m.root.join(rel)
        }
    })
}

fn uuid_string(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Read a small file by its path from the filesystem's top level.
fn read_small(top: BorrowedFd, fs_path: &Path) -> Option<String> {
    let rel = fs_path.strip_prefix("/").unwrap_or(fs_path);
    let fd = rustix::fs::openat(
        top,
        rel,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    )
    .ok()?;
    let mut s = String::new();
    fs::File::from(fd)
        .take(1 << 20)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

/// Every snapshot on the filesystem, from the btrfs root tree. Needs root.
fn find_all(host: &Host, fs: &BtrfsFs, all_mounts: &[Mount]) -> Result<Vec<Snapshot>> {
    let source = &fs
        .mounts
        .first()
        .context("filesystem has no mounts")?
        .source;
    let top = open_top_level(&host.path(Path::new(source)))
        .with_context(|| format!("mounting top level of {source}"))?;
    let top = top.as_fd();
    let items = ioc::root_items(top).context("reading subvolumes")?;
    let ids: Vec<u64> = items.iter().map(|r| r.id).collect();
    let paths = ioc::subvolume_paths(top, &ids);
    let default = ioc::default_subvolume(top).unwrap_or(ioc::FS_TREE);

    let fs_mounts: Vec<Mount> = all_mounts
        .iter()
        .filter(|m| m.dev == fs.dev)
        .cloned()
        .collect();
    let roots = plan_roots(&fs_mounts);
    let configs: Vec<(String, PathBuf)> = snapper_configs(host)
        .into_iter()
        .filter_map(|c| {
            let p = fs_path_of(all_mounts, fs.dev, &c.subvolume.join(".snapshots"))?;
            Some((c.name, p))
        })
        .collect();
    let by_uuid: HashMap<[u8; 16], u64> = items.iter().map(|r| (r.uuid, r.id)).collect();
    let shown = |p: &Path| to_host(&roots, p).unwrap_or_else(|| p.to_path_buf());

    let mut out = Vec::new();
    for r in &items {
        let Some(path) = paths.get(&r.id) else {
            continue;
        };
        let read_only = r.flags & ioc::ROOT_SUBVOL_RDONLY != 0;
        let is_snapshot = r.parent_uuid != [0; 16] || r.received_uuid != [0; 16];
        let (tool, description, created) = if let Some(x) = snapper_info(top, path, &configs) {
            x
        } else if let Some(x) = timeshift_info(top, path) {
            x
        } else if is_restore_backup(path) {
            (Tool::RestoreBackup, String::new(), None)
        } else if is_snapshot && read_only && !belongs_to_other_software(path) {
            (Tool::Plain, String::new(), None)
        } else {
            continue;
        };
        let in_use = if r.id == default {
            Some("your system starts from it (it's the disk's default subvolume)".to_string())
        } else {
            fs_mounts
                .iter()
                .find(|m| m.root.starts_with(path))
                .map(|m| format!("in use: mounted at {}", m.mount_point.display()))
        };
        out.push(Snapshot {
            id: r.id,
            uuid: uuid_string(&r.uuid),
            path: path.clone(),
            visible_at: to_host(&roots, path),
            of: by_uuid
                .get(&r.parent_uuid)
                .filter(|_| r.parent_uuid != [0; 16])
                .and_then(|id| paths.get(id))
                .map(|p| shown(p)),
            tool,
            description,
            created: created.or(r.otime),
            read_only,
            in_use,
            bytes: None,
            exclusive_bytes: None,
        });
    }
    Ok(out)
}

/// Snapper's records for `<dir>/<n>/snapshot`, read via `<dir>/<n>/info.xml`.
fn snapper_info(
    top: BorrowedFd,
    path: &Path,
    configs: &[(String, PathBuf)],
) -> Option<(Tool, String, Option<i64>)> {
    if path.file_name()? != "snapshot" {
        return None;
    }
    let num_dir = path.parent()?;
    let number: u64 = num_dir.file_name()?.to_str()?.parse().ok()?;
    let xml = read_small(top, &num_dir.join("info.xml"))?;
    let dir = num_dir.parent()?;
    let config = configs
        .iter()
        .find(|(_, p)| p == dir)
        .map(|(n, _)| n.clone());
    parse_snapper_info(&xml, number, config)
}

/// Parse snapper's `info.xml`; `None` unless it describes snapshot `number`.
fn parse_snapper_info(
    xml: &str,
    number: u64,
    config: Option<String>,
) -> Option<(Tool, String, Option<i64>)> {
    if xml_tag(xml, "num")?.trim().parse::<u64>().ok()? != number {
        return None;
    }
    let important = xml
        .split("<key>important</key>")
        .nth(1)
        .and_then(|rest| xml_tag(rest, "value"))
        .is_some_and(|v| v.trim() == "yes");
    Some((
        Tool::Snapper {
            config,
            number,
            snapshot_type: xml_tag(xml, "type").unwrap_or_else(|| "single".into()),
            cleanup: xml_tag(xml, "cleanup").filter(|c| !c.is_empty()),
            important,
        },
        xml_tag(xml, "description").unwrap_or_default(),
        xml_tag(xml, "date").and_then(|d| parse_utc(&d)),
    ))
}

/// Text of the first `<tag>…</tag>`, with XML entities decoded.
fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let start = xml.find(&format!("<{tag}>"))? + tag.len() + 2;
    let len = xml[start..].find(&format!("</{tag}>"))?;
    Some(
        xml[start..start + len]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// `YYYY-MM-DD HH:MM:SS` in UTC (snapper's format) to Unix seconds.
fn parse_utc(s: &str) -> Option<i64> {
    let s = s.trim();
    let n = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19).unwrap_or(0));
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec)
}

/// Timeshift's records for `…/timeshift-btrfs/snapshots/<name>/<subvolume>`.
fn timeshift_info(top: BorrowedFd, path: &Path) -> Option<(Tool, String, Option<i64>)> {
    let c: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let n = c.len();
    if n < 4 || c[n - 4] != "timeshift-btrfs" || c[n - 3] != "snapshots" {
        return None;
    }
    let info: serde_json::Value = path
        .parent()
        .and_then(|d| read_small(top, &d.join("info.json")))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let field = |k: &str| info.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let tags = field("tags")
        .chars()
        .filter_map(|t| {
            Some(match t {
                'O' => "on demand",
                'B' => "boot",
                'H' => "hourly",
                'D' => "daily",
                'W' => "weekly",
                'M' => "monthly",
                _ => return None,
            })
        })
        .map(String::from)
        .collect();
    Some((
        Tool::Timeshift {
            name: c[n - 2].to_string(),
            subvolume: c[n - 1].to_string(),
            tags,
        },
        field("comments").to_string(),
        field("created").parse().ok(),
    ))
}

/// Btrfs Assistant renames what it replaces on restore to `<name>_backup_<digits>`.
fn is_restore_backup(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.rsplit_once("_backup_").is_some_and(|(base, stamp)| {
        !base.is_empty() && stamp.len() >= 8 && stamp.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Container engines and machine managers make snapshots as their own
/// storage; those are theirs, not saved copies for the user.
fn belongs_to_other_software(path: &Path) -> bool {
    let s = path.to_string_lossy();
    [
        "/docker/",
        "/containers/storage/",
        "/lib/machines/",
        "/lib/portables/",
        "/lib/lxc/",
        "/lib/lxd/",
        "/lib/incus/",
    ]
    .iter()
    .any(|p| s.contains(p))
}

/// Without root: snapper's records, where their folders can be read.
fn find_readable(host: &Host, fs: &BtrfsFs, all_mounts: &[Mount]) -> SnapshotList {
    let mut snapshots = Vec::new();
    let mut hidden = Vec::new();
    for c in snapper_configs(host) {
        let dir = c.subvolume.join(".snapshots");
        let Some(fs_dir) = fs_path_of(all_mounts, fs.dev, &dir) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(host.path(&dir)) else {
            hidden.push(c.subvolume.display().to_string());
            continue;
        };
        for e in entries.flatten() {
            let Some(number) = e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            let Some((tool, description, created)) = fs::read_to_string(e.path().join("info.xml"))
                .ok()
                .and_then(|x| parse_snapper_info(&x, number, Some(c.name.clone())))
            else {
                continue;
            };
            let snap = e.path().join("snapshot");
            let Ok(fd) = fs::File::open(&snap) else {
                continue;
            };
            let Ok(id) = ioc::subvolume_id_of(fd.as_fd()) else {
                continue;
            };
            snapshots.push(Snapshot {
                id,
                uuid: String::new(),
                path: fs_dir.join(number.to_string()).join("snapshot"),
                visible_at: Some(dir.join(number.to_string()).join("snapshot")),
                of: Some(c.subvolume.clone()),
                tool,
                description,
                created,
                read_only: ioc::subvolume_read_only(fd.as_fd()).unwrap_or(true),
                in_use: None,
                bytes: None,
                exclusive_bytes: None,
            });
        }
    }
    let note = if hidden.is_empty() {
        "Without --root only snapper's snapshots can be found, and their sizes are unknown.".into()
    } else {
        format!(
            "Snapper keeps snapshots of {}, but only an administrator can see them. Add --root \
             to list every snapshot with its size.",
            hidden.join(", ")
        )
    };
    SnapshotList {
        snapshots,
        complete: false,
        note: Some(note),
    }
}

/// Local date and time, e.g. `2024-05-01 10:00`.
pub fn format_time(secs: i64) -> String {
    // Not naming `time_t`: deprecated on musl (its width changes there).
    let t = secs as _;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return secs.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// One line describing a snapshot, for lists and plans.
pub fn describe(s: &Snapshot) -> String {
    let mut parts = vec![format!("ID {}", s.id), s.tool.label()];
    if let Some(t) = s.created {
        parts.push(format_time(t));
    }
    if !s.description.is_empty() {
        parts.push(format!("\"{}\"", s.description));
    }
    if let Some(of) = &s.of {
        parts.push(format!("copy of {}", of.display()));
    }
    parts.join(" · ")
}

/// Explanation shown wherever snapshots are listed.
pub const EXPLAIN: &str = "Snapshots are saved copies of how part of your disk looked at one \
    moment, so you can go back to it. They only take space for what has changed since, so \
    deleting one frees just the data no other copy holds.";

/// "Could be freed" entry for every snapshot that may be deleted.
pub fn suggestion(filesystems: &[FsReport]) -> Option<Suggestion> {
    let mut actions = Vec::new();
    let mut items = Vec::new();
    let mut bytes = 0;
    for f in filesystems {
        let Some(list) = &f.snapshots else { continue };
        let ok: Vec<&Snapshot> = list
            .snapshots
            .iter()
            .filter(|s| s.in_use.is_none() && !s.uuid.is_empty())
            .collect();
        if ok.is_empty() {
            continue;
        }
        bytes += ok.iter().filter_map(|s| s.exclusive_bytes).sum::<u64>();
        items.extend(ok.iter().map(|s| describe(s)));
        actions.push(Action::DeleteSnapshots {
            fs: f.fs.uuid.clone(),
            snapshots: ok.iter().map(|s| s.uuid.clone()).collect(),
        });
    }
    (!actions.is_empty()).then(|| Suggestion {
        kind: "snapshots".into(),
        title: format!("{} snapshots", items.len()),
        detail: format!(
            "{EXPLAIN} Pick the ones you no longer need by ID: `gigamap clean snapshots <ID>…`. \
             Snapper and Timeshift also delete old snapshots on their own schedule."
        ),
        risk: Risk::Caution,
        bytes,
        items,
        actions,
    })
}

/// Plan deleting the snapshots with these UUIDs on filesystem `fs_uuid`.
/// Every target is looked up again on the system; callers only choose.
/// Returns the items, steps, and what deleting all of them together frees.
pub(crate) fn plan_delete(
    host: &Host,
    fs_uuid: &str,
    wanted: &[String],
) -> Result<(Vec<PlanItem>, Vec<Step>, u64)> {
    if !rustix::process::geteuid().is_root() {
        bail!("finding snapshots needs administrator rights");
    }
    let all_mounts = mounts::read_mounts()?;
    let fs = btrfs::discover(&all_mounts)
        .into_iter()
        .find(|f| f.uuid == fs_uuid)
        .with_context(|| format!("no mounted btrfs filesystem {fs_uuid}"))?;
    let found = find_all(host, &fs, &all_mounts)?;
    let mut chosen: Vec<&Snapshot> = Vec::new();
    for u in wanted {
        let s = found
            .iter()
            .find(|s| &s.uuid == u)
            .with_context(|| format!("{u} is not a snapshot on this disk"))?;
        if let Some(why) = &s.in_use {
            bail!("snapshot {} can't be deleted: {why}", s.id);
        }
        if !chosen.iter().any(|c| c.id == s.id) {
            chosen.push(s);
        }
    }
    let any_mount = plan_roots(
        &all_mounts
            .iter()
            .filter(|m| m.dev == fs.dev)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .next()
    .context("filesystem has no mounts")?
    .mount_point;

    let ids: Vec<u64> = chosen.iter().map(|s| s.id).collect();
    let (alone, together) = measure(host, &fs, &ids, Duration::from_secs(2)).unwrap_or_default();
    let items = chosen
        .iter()
        .map(|s| PlanItem {
            label: describe(s),
            bytes: alone.get(&s.id).copied().unwrap_or(0),
        })
        .collect();
    Ok((items, delete_steps(&chosen, &any_mount), together))
}

/// Snapper's snapshots go through snapper so its records stay right;
/// everything else is deleted by subvolume id.
fn delete_steps(chosen: &[&Snapshot], any_mount: &Path) -> Vec<Step> {
    let mut snapper: Vec<(String, Vec<u64>)> = Vec::new();
    let mut steps = Vec::new();
    for s in chosen {
        match &s.tool {
            Tool::Snapper {
                config: Some(c),
                number,
                ..
            } => match snapper.iter_mut().find(|(n, _)| n == c) {
                Some((_, nums)) => nums.push(*number),
                None => snapper.push((c.clone(), vec![*number])),
            },
            _ => steps.push(Step::Run(vec![
                "btrfs".into(),
                "subvolume".into(),
                "delete".into(),
                "--commit-after".into(),
                "--subvolid".into(),
                s.id.to_string(),
                any_mount.display().to_string(),
            ])),
        }
    }
    let mut out: Vec<Step> = snapper
        .into_iter()
        .map(|(c, nums)| {
            let mut argv = vec![
                "snapper".to_string(),
                "--no-dbus".into(),
                "-c".into(),
                c,
                "delete".into(),
            ];
            argv.extend(nums.iter().map(u64::to_string));
            Step::Run(argv)
        })
        .collect();
    out.append(&mut steps);
    out
}

/// Sample the disk to estimate what deleting `ids` would free: each one
/// alone, and all of them together (more than the sum when they share data).
fn measure(
    host: &Host,
    fs: &BtrfsFs,
    ids: &[u64],
    duration: Duration,
) -> Result<(HashMap<u64, u64>, u64)> {
    let source = &fs
        .mounts
        .first()
        .context("filesystem has no mounts")?
        .source;
    let top = open_top_level(&host.path(Path::new(source)))?;
    let top = top.as_fd();
    let chunks: Vec<ioc::Chunk> = ioc::chunks(top)?
        .into_iter()
        .filter(|c| c.flags & ioc::BLOCK_GROUP_DATA != 0)
        .collect();
    let cum: Vec<u64> = chunks
        .iter()
        .scan(0, |acc, c| {
            *acc += c.length;
            Some(*acc)
        })
        .collect();
    let total = cum.last().copied().unwrap_or(0);
    if total == 0 || ids.is_empty() {
        return Ok(Default::default());
    }
    let deadline = Instant::now() + duration;
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    // Per thread: (samples, together, per-id alone).
    let results: Vec<(u64, u64, HashMap<u64, u64>)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let (chunks, cum) = (&chunks, &cum);
                s.spawn(move || {
                    let mut rng = SplitMix(
                        (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            ^ std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_nanos() as u64),
                    );
                    let mut bufs = Buffers::default();
                    let mut refs = Vec::new();
                    let (mut together, mut alone) = (0, HashMap::new());
                    let mut n = 0u64;
                    while !n.is_multiple_of(64) || Instant::now() < deadline {
                        n += 1;
                        let r = rng.next() % total;
                        let c = cum.partition_point(|&x| x <= r);
                        let logical = chunks[c].logical + (r - (cum[c] - chunks[c].length));
                        if ioc::logical_ino(top, logical, &mut bufs, &mut refs).is_err()
                            || refs.is_empty()
                        {
                            continue;
                        }
                        if refs.iter().all(|x| ids.contains(&x.root)) {
                            together += 1;
                            if refs.iter().all(|x| x.root == refs[0].root) {
                                *alone.entry(refs[0].root).or_insert(0) += 1;
                            }
                        }
                    }
                    (n, together, alone)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let samples: u64 = results.iter().map(|r| r.0).sum();
    if samples == 0 {
        return Ok(Default::default());
    }
    // Scale by the space sampled rather than btrfs' used total, which lags
    // behind right after deletions (freed data is released in the background).
    let per = total as f64 * fs.data.ratio() / samples as f64;
    let mut alone: HashMap<u64, u64> = HashMap::new();
    for (_, _, a) in &results {
        for (k, v) in a {
            *alone.entry(*k).or_insert(0) += v;
        }
    }
    Ok((
        alone
            .into_iter()
            .map(|(k, v)| (k, (v as f64 * per) as u64))
            .collect(),
        (results.iter().map(|r| r.1).sum::<u64>() as f64 * per) as u64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(id: u64, tool: Tool) -> Snapshot {
        Snapshot {
            id,
            uuid: format!("u{id}"),
            path: PathBuf::from(format!("/x/{id}")),
            visible_at: None,
            of: None,
            tool,
            description: String::new(),
            created: None,
            read_only: true,
            in_use: None,
            bytes: None,
            exclusive_bytes: None,
        }
    }

    fn snapper(config: Option<&str>, number: u64) -> Tool {
        Tool::Snapper {
            config: config.map(String::from),
            number,
            snapshot_type: "single".into(),
            cleanup: None,
            important: false,
        }
    }

    /// Snapper's snapshots must be deleted by number through snapper (with
    /// the right config); everything else by subvolume id, never by path.
    #[test]
    fn delete_steps_use_the_owning_tool() {
        let a = snap(260, snapper(Some("root"), 12));
        let b = snap(261, snapper(Some("home"), 3));
        let c = snap(262, snapper(Some("root"), 14));
        let d = snap(263, snapper(None, 5));
        let e = snap(270, Tool::Plain);
        let argv: Vec<String> = delete_steps(&[&a, &b, &c, &d, &e], Path::new("/var"))
            .into_iter()
            .map(|s| match s {
                Step::Run(v) => v.join(" "),
                other => panic!("unexpected step {other:?}"),
            })
            .collect();
        assert_eq!(
            argv,
            [
                "snapper --no-dbus -c root delete 12 14",
                "snapper --no-dbus -c home delete 3",
                "btrfs subvolume delete --commit-after --subvolid 263 /var",
                "btrfs subvolume delete --commit-after --subvolid 270 /var",
            ]
        );
    }

    #[test]
    fn snapper_info_must_match_its_folder() {
        let xml = "<?xml version=\"1.0\"?>\n<snapshot>\n  <type>pre</type>\n  <num>7</num>\n  \
                   <date>2024-05-01 10:00:00</date>\n  <description>zypp &amp; more</description>\n  \
                   <cleanup>number</cleanup>\n  <userdata>\n    <key>important</key>\n    \
                   <value>yes</value>\n  </userdata>\n</snapshot>\n";
        assert!(parse_snapper_info(xml, 8, None).is_none());
        let (tool, desc, created) = parse_snapper_info(xml, 7, None).unwrap();
        assert_eq!(desc, "zypp & more");
        assert_eq!(created, Some(1_714_557_600));
        assert!(matches!(
            tool,
            Tool::Snapper {
                number: 7,
                important: true,
                ..
            }
        ));
    }

    #[test]
    fn other_software_and_restore_backups() {
        assert!(belongs_to_other_software(Path::new(
            "/@/var/lib/docker/btrfs/subvolumes/abc"
        )));
        assert!(!belongs_to_other_software(Path::new(
            "/@snapshots/1/snapshot"
        )));
        assert!(is_restore_backup(Path::new("/@_backup_20240105103000123")));
        assert!(!is_restore_backup(Path::new("/@home")));
        assert!(!is_restore_backup(Path::new("/_backup_20240105103000123")));
    }
}
