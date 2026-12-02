//! `gigamap duplicates`: identical files, and storing them once.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};

use anyhow::{Context, Result, bail};
use gigamap_core::cleanup::{self, Action, Outcome, Plan};
use gigamap_core::duplicates::{self, DuplicatesOptions, DuplicatesResult};
use gigamap_core::host::Host;
use gigamap_core::mounts;
use gigamap_core::report::human;
use serde::Serialize;

#[derive(clap::Args)]
pub struct DuplicatesArgs {
    /// Folders to look in [default: your home folder]
    paths: Vec<PathBuf>,
    /// Leave out files smaller than this, e.g. 500K, 10M, 2G
    #[arg(long, default_value = "1M", value_parser = super::files::parse_size)]
    min_size: u64,
    /// Also look inside other disks and filesystems mounted below the folders
    #[arg(long)]
    cross_mounts: bool,
    /// How many groups to show (0 for all)
    #[arg(short = 'n', long, default_value_t = 20)]
    count: usize,
    /// Preview storing identical files once (btrfs/XFS; deletes nothing)
    #[arg(long)]
    dedupe: bool,
    /// With --dedupe: actually do it (asks first)
    #[arg(long, requires = "dedupe")]
    apply: bool,
    /// Don't ask for confirmation
    #[arg(long, short)]
    yes: bool,
    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct DedupeRun {
    plan: Plan,
    applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<Outcome>,
    /// After applying: what could still be freed (about 0 when it all
    /// worked), measured again from where the data is stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    left_bytes: Option<u64>,
}

pub fn run(a: DuplicatesArgs, elevate: bool) -> Result<()> {
    if elevate || gigamap_core::report::running_as_root() {
        bail!(
            "duplicates only looks at your own files: run it as yourself, without --root \
             or sudo"
        );
    }
    let paths = a
        .paths
        .iter()
        .map(|p| std::path::absolute(p).with_context(|| format!("bad path {}", p.display())))
        .collect::<Result<Vec<_>>>()?;
    let opts = DuplicatesOptions {
        paths,
        min_bytes: a.min_size.max(1),
        cross_mounts: a.cross_mounts,
    };
    let host = Host::default();
    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        if std::io::stderr().is_terminal() {
            s.spawn(|| super::show_progress(&progress, &done));
        }
        let r = mounts::read_mounts().and_then(|m| duplicates::find(&host, &opts, &m, &progress));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        r
    })?;

    if a.dedupe {
        return dedupe(&host, &result, a.apply, a.yes, a.json);
    }
    if a.json {
        return super::json::print(&result);
    }
    print(&result, &opts, a.count);
    Ok(())
}

fn print(r: &DuplicatesResult, o: &DuplicatesOptions, count: usize) {
    let places: Vec<String> = r.areas.iter().map(|p| p.display().to_string()).collect();
    println!("Looked in {}", places.join(", "));
    println!();
    let show = if count == 0 { usize::MAX } else { count };
    if r.groups.is_empty() {
        println!(
            "No identical files of {} or bigger that take space twice.",
            human(o.min_bytes)
        );
    } else {
        println!(
            "Identical files, most space to gain first ({} or bigger)",
            human(o.min_bytes)
        );
        for g in r.groups.iter().take(show) {
            let shared = if g.shared_bytes > 0 {
                format!(", {} of them already shared", human(g.shared_bytes))
            } else {
                String::new()
            };
            let mark = if g.can_dedupe { "" } else { "  †" };
            println!(
                "  {:>10}  could be freed · {} copies of {}{shared}{mark}",
                human(g.could_free),
                g.files.len(),
                human(g.size),
            );
            for f in &g.files {
                let names = if f.links > 1 {
                    format!("  · {} names", f.links)
                } else {
                    String::new()
                };
                println!(
                    "              {}  {}{names}",
                    super::files::date(f.modified),
                    f.path.display()
                );
            }
        }
        if r.groups.len() > show {
            let rest: u64 = r.groups[show..].iter().map(|g| g.could_free).sum();
            println!(
                "  {:>10}  … and {} more groups (-n 0 shows all)",
                human(rest),
                r.groups.len() - show
            );
        }
        println!();
        println!(
            "Could free {} by deleting all but one copy of each (by hand: Gigamap never \
             deletes duplicates for you).",
            human(r.could_free)
        );
        if r.groups.iter().any(|g| g.can_dedupe) {
            super::note(
                "Or keep every copy and store each file's contents once: `gigamap duplicates \
                 --dedupe` previews it. Nothing is deleted, and each copy can still be changed \
                 on its own.",
            );
        }
        if r.groups.iter().any(|g| !g.can_dedupe) {
            super::note(
                "†: on a filesystem that can't store identical files once (only btrfs and \
                 XFS can), or spread over several.",
            );
        }
        if r.groups.iter().any(|g| g.files.iter().any(|f| f.links > 1)) {
            super::note(
                "\"N names\": that file appears in several places (hard links): it's one \
                 file, stored once.",
            );
        }
        super::note("Data a snapshot also holds is only freed once the snapshot is gone too.");
    }
    println!();
    if r.stored_once_groups > 0 {
        println!(
            "Already stored once: {} more {} of identical files, sharing {} \
             (copies made with reflinks, or deduped before).",
            r.stored_once_groups,
            if r.stored_once_groups == 1 {
                "group"
            } else {
                "groups"
            },
            human(r.stored_once_bytes)
        );
    }
    println!(
        "Looked at {} of your files ({} with a same-size partner; read {}) in {:.1}s",
        r.files,
        r.candidates,
        human(r.bytes_read),
        r.elapsed.as_secs_f64()
    );
    if r.other_owners > 0 {
        super::note(&format!(
            "{} files belonging to someone else were left out.",
            r.other_owners
        ));
    }
    if r.unreadable_dirs + r.unreadable_files > 0 {
        super::note(&format!(
            "{} folders and {} files couldn't be opened.",
            r.unreadable_dirs, r.unreadable_files
        ));
    }
    if !r.skipped_mounts.is_empty() {
        let list: Vec<String> = r
            .skipped_mounts
            .iter()
            .map(|m| format!("{} ({})", m.path.display(), m.fs_type))
            .collect();
        super::note(&format!(
            "Not included, because they are other disks or filesystems (--cross-mounts \
             includes them): {}",
            list.join(", ")
        ));
    }
    if !r.skipped_snapshots.is_empty() {
        let list: Vec<String> = r
            .skipped_snapshots
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        super::note(&format!(
            "Not included, because they are read-only snapshots: {}",
            list.join(", ")
        ));
    }
}

fn dedupe(host: &Host, r: &DuplicatesResult, apply: bool, yes: bool, as_json: bool) -> Result<()> {
    let user = super::current_user().context("can't tell who you are")?;
    let action = Action::DedupeFiles {
        user,
        groups: r.dedupe_groups(),
    };
    let plan = cleanup::plan(host, &action)?;
    if !as_json {
        println!(
            "Store identical files once (\"dedupe\"): every copy stays where it is, but \
             their contents are kept on disk only once."
        );
        super::note(
            "The kernel compares each pair byte for byte first and only shares what is \
             identical, so no data can change. Changing one copy later stores the change \
             separately, so it takes space again. Works on btrfs and XFS.",
        );
        println!();
        super::print_plan(&plan);
        println!();
    }
    if !apply || plan.steps.is_empty() {
        if as_json {
            return super::json::print(&DedupeRun {
                plan,
                applied: false,
                outcome: None,
                left_bytes: None,
            });
        }
        if plan.steps.is_empty() {
            println!("Nothing to do.");
        } else {
            println!(
                "Nothing has been changed. Adding --apply stores them once and frees about {}.",
                human(plan.bytes)
            );
        }
        return Ok(());
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("not changing anything without confirmation; add --yes to confirm");
        }
        eprint!(
            "Store these files once to free about {}? [y/N] ",
            human(plan.bytes)
        );
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Cancelled.");
            return Ok(());
        }
    }
    let outcome = cleanup::apply(host, &action)?;
    // Measure again from where the data is now stored.
    let left = cleanup::plan(host, &action).map_or(0, |p| p.bytes);
    if as_json {
        return super::json::print(&DedupeRun {
            plan,
            applied: true,
            outcome: Some(outcome),
            left_bytes: Some(left),
        });
    }
    for res in &outcome.results {
        if let Some(m) = &res.message {
            println!("  ✗ {m}");
        }
    }
    let mark = if outcome.ok() { "✓" } else { "⚠" };
    println!(
        "{mark} {}: freed about {}",
        outcome.plan.title,
        human(outcome.plan.bytes.saturating_sub(left))
    );
    if left > 0 {
        println!("  Still stored more than once: {}", human(left));
    }
    super::note(
        "btrfs hands the space back within about 30 seconds (its next commit); data a \
         snapshot also holds is freed once the snapshot is gone.",
    );
    Ok(())
}
