//! `gigamap files`: the biggest and oldest single files.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use anyhow::{Context, Result};
use gigamap_core::files::{self, AccessTimes, FileEntry, FilesOptions, FilesResult};
use gigamap_core::host::Host;
use gigamap_core::mounts;
use gigamap_core::report::human;
use gigamap_core::worker::{Launcher, Worker};

#[derive(clap::Args)]
pub struct FilesArgs {
    /// Folders to look in [default: your home folder; as root: the whole system]
    paths: Vec<PathBuf>,
    /// Show the biggest files
    #[arg(long)]
    largest: bool,
    /// Show the files changed longest ago
    #[arg(long)]
    oldest: bool,
    /// Show the files not opened or changed for the longest time
    #[arg(long)]
    unused: bool,
    /// How many files to show in each list
    #[arg(short = 'n', long, default_value_t = 20)]
    count: usize,
    /// Leave out files smaller than this, e.g. 500K, 10M, 2G (0 for all)
    #[arg(long, default_value = "1M", value_parser = parse_size)]
    min_size: u64,
    /// Also list files dated before 1990 in --oldest (usually placeholder
    /// dates set by packaging tools)
    #[arg(long)]
    any_date: bool,
    /// Rank by apparent size (the length programs see) instead of space on disk
    #[arg(long)]
    apparent: bool,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

pub fn run(a: FilesArgs, elevate: bool) -> Result<()> {
    let any = a.largest || a.oldest || a.unused;
    let paths = a
        .paths
        .iter()
        .map(|p| std::path::absolute(p).with_context(|| format!("bad path {}", p.display())))
        .collect::<Result<Vec<_>>>()?;
    let opts = FilesOptions {
        paths,
        count: a.count,
        min_bytes: a.min_size,
        by_apparent: a.apparent,
        largest: a.largest || !any,
        oldest: a.oldest || !any,
        unused: a.unused,
        real_dates_from: if a.any_date {
            1
        } else {
            files::PLACEHOLDER_DATES_BEFORE
        },
    };

    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        if std::io::stderr().is_terminal() {
            s.spawn(|| super::show_progress(&progress, &done));
        }
        let r = if elevate {
            let exe = std::env::current_exe().context("finding own executable");
            exe.and_then(|exe| Worker::spawn(&exe, Launcher::Pkexec))
                .and_then(|mut w| w.files(&opts, |n| progress.store(n, Relaxed)))
        } else {
            mounts::read_mounts().and_then(|m| files::find(&Host::default(), &opts, &m, &progress))
        };
        done.store(true, Relaxed);
        r
    })?;

    if a.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        print(&result, &opts);
    }
    Ok(())
}

fn print(r: &FilesResult, o: &FilesOptions) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let floor = if o.min_bytes > 0 {
        format!(", {} or bigger", human(o.min_bytes))
    } else {
        String::new()
    };
    let places: Vec<String> = r
        .areas
        .iter()
        .map(|a| a.path.display().to_string())
        .collect();
    println!("Looked in {}", places.join(", "));
    println!();

    let mut shown: Vec<&FileEntry> = Vec::new();
    if let Some(list) = &r.largest {
        let by = if o.by_apparent {
            "apparent size"
        } else {
            "space on disk"
        };
        println!("Biggest files (by {by}{floor})");
        for e in list {
            let size = if o.by_apparent {
                e.apparent_bytes
            } else {
                e.bytes
            };
            println!("  {:>10}  {}{}", human(size), e.path.display(), extras(e));
        }
        empty(list);
        shown.extend(list);
    }
    if let Some(list) = &r.oldest {
        println!("Changed longest ago{floor}");
        for e in list {
            println!(
                "  {}  {:>14}  {:>10}  {}{}",
                date(e.modified),
                ago(now - e.modified),
                human(e.bytes),
                e.path.display(),
                extras(e)
            );
        }
        empty(list);
        shown.extend(list);
    }
    if let Some(list) = &r.unused {
        println!("Not opened, changed or moved for the longest time{floor}");
        let modes: Vec<AccessTimes> = r.areas.iter().map(|a| a.access_times).collect();
        if modes.iter().all(|m| *m == AccessTimes::NotKept) {
            super::note(
                "This disk is set up not to record when files are opened (the \"noatime\" \
                 option), so this list can't be made.",
            );
            println!();
        } else {
            for e in list {
                println!(
                    "  {}  {:>14}  {:>10}  {}{}",
                    date(e.last_used()),
                    ago(now - e.last_used()),
                    human(e.bytes),
                    e.path.display(),
                    extras(e)
                );
            }
            empty(list);
            if modes.contains(&AccessTimes::Daily) {
                super::note(
                    "Opening a file is recorded at most once a day (the usual \"relatime\" \
                     setting), so these dates can be up to a day early.",
                );
            }
            if modes.contains(&AccessTimes::NotKept) {
                super::note(
                    "Parts of this walk don't record when files are opened (\"noatime\"); \
                     files there are left out.",
                );
            }
            super::note(
                "Programs that read every file, such as backups or search indexing, count \
                 as opening them.",
            );
            println!();
        }
        shown.extend(list);
    }

    if shown.iter().any(|e| e.links > 1) {
        super::note(
            "\"N names\": the same file appears in several places (hard links). Deleting \
             one of them frees nothing until all are gone.",
        );
    }
    if shown.iter().any(|e| sparse(e)) {
        super::note(
            "\"Sparse\": the file is longer than the space it uses, because empty parts \
             aren't stored (common for virtual machine disks).",
        );
    }
    if r.areas.iter().any(|a| a.fs_type == "btrfs") {
        super::note(
            "On btrfs, compression and data shared with snapshots or copies can make \
             the real space used smaller than shown.",
        );
    }
    if !shown.is_empty() {
        println!();
    }

    println!(
        "Looked at {} files ({} on disk, {} apparent) in {:.1}s",
        r.files,
        human(r.bytes),
        human(r.apparent_bytes),
        r.elapsed.as_secs_f64()
    );
    if r.undated_files > 0 && o.oldest {
        let when = if o.real_dates_from > 1 {
            "a placeholder date (before 1990: packaging tools such as Flatpak, npm or \
             zip set fixed old dates on purpose)"
        } else {
            "no date (1970)"
        };
        let hint = if o.real_dates_from > 1 {
            "; --any-date lists them anyway"
        } else {
            ""
        };
        super::note(&format!(
            "{} files have {when} and aren't in the \"changed longest ago\" list{hint}.",
            r.undated_files
        ));
    }
    if r.unreadable_dirs > 0 {
        let hint = if gigamap_core::report::running_as_root() {
            ""
        } else {
            "; add --root (asks for your password) to look inside them"
        };
        super::note(&format!(
            "{} folders couldn't be opened{hint}.",
            r.unreadable_dirs
        ));
    }
    if !r.skipped_mounts.is_empty() {
        let list: Vec<String> = r
            .skipped_mounts
            .iter()
            .map(|m| format!("{} ({})", m.path.display(), m.fs_type))
            .collect();
        super::note(&format!(
            "Not included, because they are other disks or filesystems: {}",
            list.join(", ")
        ));
    }
}

fn empty(list: &[FileEntry]) {
    if list.is_empty() {
        println!("  (none)");
    }
    println!();
}

fn sparse(e: &FileEntry) -> bool {
    // Ignore the few KiB of rounding every file has.
    e.apparent_bytes > e.bytes + (64 << 10) && e.apparent_bytes > e.bytes + e.bytes / 10
}

fn extras(e: &FileEntry) -> String {
    let mut s = String::new();
    if sparse(e) {
        s += &format!("  · sparse, {} apparent", human(e.apparent_bytes));
    }
    if e.links > 1 {
        s += &format!("  · {} names", e.links);
    }
    s
}

/// `YYYY-MM-DD` (UTC) of a Unix time.
pub fn date(secs: i64) -> String {
    // Howard Hinnant's days-to-civil algorithm.
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn ago(secs: i64) -> String {
    let days = secs / 86_400;
    let (n, unit) = match days {
        ..0 => return "in the future".into(),
        0 => return "today".into(),
        1..60 => (days, "day"),
        60..730 => (days / 30, "month"),
        _ => (days / 365, "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let num_end = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(num_end);
    let n: f64 = num.parse().map_err(|_| format!("not a size: {s}"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(format!("unknown unit in {s}; use K, M, G or T")),
    };
    Ok((n * mult as f64) as u64)
}
