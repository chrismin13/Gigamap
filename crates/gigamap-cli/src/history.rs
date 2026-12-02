//! `gigamap history` and the "Grew since last week" part of `report`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Args;
use gigamap_core::alerts;
use gigamap_core::history::{Growth, History, Snapshot};
use gigamap_core::host::Host;
use gigamap_core::mounts;
use gigamap_core::report::{self, Report, human};
use serde::Serialize;

#[derive(Args)]
pub struct HistoryArgs {
    /// Compare with this many days ago
    #[arg(long, default_value_t = 7)]
    pub days: u64,
    /// Print machine-readable JSON (with every kept summary)
    #[arg(long)]
    pub json: bool,
}

/// Show more than this much change.
const NOTABLE: u64 = 100 << 20;

pub fn run(args: HistoryArgs) -> Result<()> {
    let path = History::path();
    let history = History::load_from(&path)?;
    let growth = history.growth(None, args.days);
    if args.json {
        #[derive(Serialize)]
        struct Out<'a> {
            file: PathBuf,
            growth: Option<Growth>,
            snapshots: &'a [Snapshot],
        }
        return crate::json::print(&Out {
            file: path,
            growth,
            snapshots: &history.snapshots,
        });
    }
    match &growth {
        Some(g) => print(g),
        None => {
            println!("Nothing to compare with yet.");
            println!();
        }
    }
    crate::note(&format!(
        "Gigamap keeps a small summary (sizes per category and of the biggest folders) each \
         time `gigamap report` runs, and the disk totals every half hour while alerts are on. \
         It has {} in {}. Run `gigamap report` for fresh numbers.",
        match history.snapshots.len() {
            1 => "1 summary".to_string(),
            n => format!("{n} summaries"),
        },
        path.display()
    ));
    Ok(())
}

/// Remember a summary of a full report; returns what grew in the week
/// before it. Skipped as root (e.g. under sudo), so the user's history never
/// gets a file only root can change.
pub fn record(r: &Report) -> Option<Growth> {
    if report::running_as_root() {
        return None;
    }
    let now = alerts::now_secs().ok()?;
    let all_mounts = mounts::read_mounts().unwrap_or_default();
    let snapshot = Snapshot::from_report(r, &Host::default(), &all_mounts, now);
    let path = History::path();
    let mut history = History::load_or_set_aside(&path);
    let growth = history.growth(Some(&snapshot), 7);
    history.add(snapshot);
    if let Err(e) = history.save_to(&path) {
        eprintln!("Couldn't save the report's summary for later comparison: {e:#}");
    }
    growth
}

/// A path in your home folder as `~/…`.
fn tilde(p: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home.and_then(|h| std::fs::canonicalize(&h).ok().or(Some(h)));
    match home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
        Some(rel) if rel.as_os_str().is_empty() => "~".into(),
        Some(rel) => format!("~/{}", rel.display()),
        None => p.display().to_string(),
    }
}

fn signed(change: i64) -> String {
    let s = human(change.unsigned_abs());
    if change < 0 {
        format!("−{s}")
    } else {
        format!("+{s}")
    }
}

/// The "Grew since last week" section.
pub fn print(g: &Growth) {
    let since = g
        .disks
        .iter()
        .map(|d| d.since)
        .chain(g.reports.map(|r| r.0));
    let until = g
        .disks
        .iter()
        .map(|d| d.until)
        .chain(g.reports.map(|r| r.1));
    let (Some(since), Some(until)) = (since.min(), until.max()) else {
        return;
    };
    let ago = until.saturating_sub(since) as f64 / 86_400.0;
    if g.days == 7 && (5.0..=10.0).contains(&ago) {
        println!("Grew since last week ({})", crate::date(since as i64));
    } else {
        println!(
            "Changes since {} ({ago:.0} days)",
            crate::date(since as i64)
        );
    }
    for d in &g.disks {
        println!(
            "  {:<32} {:>11}   now {} used, {} free",
            crate::short(&format!("Disk \"{}\"", d.name), 32),
            signed(d.change),
            human(d.now),
            human(d.free)
        );
    }
    if let Some((then, now)) = g.reports {
        let grew: Vec<_> = g
            .categories
            .iter()
            .filter(|c| c.change >= NOTABLE as i64)
            .collect();
        let shrank: Vec<_> = g
            .categories
            .iter()
            .rev()
            .filter(|c| c.change <= -(NOTABLE as i64))
            .collect();
        println!(
            "  What changed (reports from {} and {})",
            crate::date(then as i64),
            crate::date(now as i64)
        );
        if grew.is_empty() {
            println!("    Nothing grew by more than {}.", human(NOTABLE));
        }
        for c in grew {
            println!(
                "    {:<30} {:>11}   now {}",
                crate::short(&c.name, 30),
                signed(c.change),
                human(c.now)
            );
        }
        if !shrank.is_empty() {
            let list: Vec<String> = shrank
                .iter()
                .map(|c| format!("{} ({})", c.name, signed(c.change)))
                .collect();
            println!("    Shrank: {}", list.join(", "));
        }
        let folders: Vec<_> = g
            .folders
            .iter()
            .filter(|f| f.change >= NOTABLE as i64)
            .take(8)
            .collect();
        if !folders.is_empty() {
            println!("  Folders that grew the most");
            for f in folders {
                let change = if f.before.is_some() {
                    signed(f.change)
                } else {
                    format!("≥ {}", signed(f.change))
                };
                println!(
                    "    {:<44} {:>13}   now {}",
                    crate::short_left(&tilde(&f.path), 44),
                    change,
                    human(f.now)
                );
            }
            if g.folders.iter().any(|f| f.before.is_none()) {
                crate::note(
                    "\"≥\": the folder was too small to be remembered then, so it grew by \
                     at least this much.",
                );
            }
        }
    }
    if let Some(n) = &g.note {
        crate::note(n);
    }
    println!();
}
