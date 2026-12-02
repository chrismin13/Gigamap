use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gigamap_core::categories::{CATEGORIES, Rules};
use gigamap_core::cleanup::{self, Action, Plan, Runner, Step};
use gigamap_core::containers::ContainerKind;
use gigamap_core::docker::Source as DockerSource;
use gigamap_core::history::Growth;
use gigamap_core::host::Host;
use gigamap_core::problem;
use gigamap_core::report::{self, Finding, FsReport, Report, ReportOptions, Severity, human};
use gigamap_core::sample::SampleOptions;
use gigamap_core::sandbox;
use gigamap_core::snapshots::{self, Snapshot};
use gigamap_core::suggest::{Risk, Suggestion};
use gigamap_core::volumes::Drive;
use gigamap_core::worker::{self, Launcher, Worker};

mod alerts;
mod duplicates;
mod files;
mod history;
mod json;

#[derive(Parser)]
#[command(
    name = "gigamap",
    version,
    about = "Find out where your disk space went"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Seconds to spend measuring exact btrfs usage (root only)
    #[arg(long, global = true, default_value_t = 5.0)]
    sample_secs: f64,
    /// Skip exact measurement; use the folder walk's numbers only
    #[arg(long, global = true)]
    no_sample: bool,
    /// Ask for admin rights (via pkexec) to see and measure everything
    #[arg(long, global = true)]
    root: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Show what is using the disk, by category
    Report {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Skip the filesystem walk; only show filesystem-level numbers
        #[arg(long)]
        no_scan: bool,
    },
    /// Free up space: list what can be cleaned, preview it, or do it
    Clean {
        /// What to clean (run without one to list)
        kind: Option<String>,
        /// Only these items: for snapshots, their IDs (or `all`)
        items: Vec<String>,
        /// Actually remove things (asks first)
        #[arg(long)]
        apply: bool,
        /// Don't ask for confirmation
        #[arg(long, short)]
        yes: bool,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Serve privileged requests on stdin/stdout (started by the app via pkexec)
    #[command(hide = true)]
    Worker,
    /// Show what's inside one category (e.g. flatpak, containers, caches, home)
    Inspect {
        /// Category id; run without one to list them
        category: Option<String>,
        /// Show every folder instead of the largest ones
        #[arg(long)]
        all: bool,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List the biggest and oldest single files (default: your home folder)
    Files(files::FilesArgs),
    /// Find identical files among your own; optionally store them once (--dedupe)
    Duplicates(duplicates::DuplicatesArgs),
    /// Quick disk-space check (for background alerts, no folder scan)
    Check(alerts::CheckArgs),
    /// Configure background alerts and their 30-minute timer
    Alerts(alerts::AlertsArgs),
    /// What grew since last week, from summaries of earlier reports
    History(history::HistoryArgs),
    /// Put together a problem report to paste into a GitHub issue (nothing is sent)
    ReportProblem {
        /// Skip the folder walk (faster, less detail)
        #[arg(long)]
        no_scan: bool,
        /// Copy it to the clipboard instead of printing it
        #[arg(long)]
        copy: bool,
        /// Save it to this file instead of printing it (and the full report
        /// next to it as .json when that's too long to paste)
        #[arg(long, short)]
        output: Option<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    if sandbox::in_flatpak() {
        // The sandbox can't see the disks: run this same command on the host.
        let exe = sandbox::host_path(&std::env::current_exe()?)?;
        let status = sandbox::host_command(exe)
            .args(std::env::args_os().skip(1))
            .status()
            .context("running gigamap on the host")?;
        std::process::exit(status.code().unwrap_or(1));
    }
    let cli = Cli::parse();
    // The root worker reports its errors to the app, which keeps them.
    let keep_errors = !matches!(cli.command, Command::Worker);
    let result = run(cli);
    if let Err(e) = &result
        && keep_errors
    {
        problem::record_error(&command_line(), &format!("{e:#}"));
    }
    result
}

/// How this command was run, for the error log.
fn command_line() -> String {
    std::iter::once("gigamap".to_string())
        .chain(
            std::env::args_os()
                .skip(1)
                .map(|a| a.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(cli: Cli) -> Result<()> {
    let how = How {
        sample_secs: (!cli.no_sample && cli.sample_secs > 0.0).then_some(cli.sample_secs),
        elevate: cli.root && !report::running_as_root(),
    };
    match cli.command {
        Command::Clean {
            kind,
            items,
            apply,
            yes,
            json,
        } => clean(kind, items, apply, yes, json, how)?,
        Command::Files(args) => files::run(args, how.elevate)?,
        Command::Duplicates(args) => duplicates::run(args, how.elevate)?,
        Command::Check(args) => alerts::run_check(args)?,
        Command::Alerts(args) => alerts::run_alerts(args)?,
        Command::ReportProblem {
            no_scan,
            copy,
            output,
        } => report_problem(!no_scan, copy, output, how)?,
        Command::Worker => {
            worker::serve(std::io::BufReader::new(std::io::stdin()), std::io::stdout())?;
        }
        Command::History(args) => history::run(args)?,
        Command::Report { json, no_scan } => {
            let report = build_report(!no_scan, how)?;
            let growth = (!no_scan).then(|| history::record(&report)).flatten();
            if json {
                json::print(&json::ReportOutput {
                    report: &report,
                    growth: growth.as_ref(),
                })?;
            } else {
                print_report(&report, growth.as_ref());
            }
        }
        Command::Inspect {
            category,
            all,
            json,
        } => {
            let Some(id) = category else {
                if json {
                    json::print(&json::categories())?;
                } else {
                    println!("Categories:");
                    for c in CATEGORIES {
                        println!("  {:<14} {}", c.id, c.name);
                    }
                }
                return Ok(());
            };
            let Some(cat) = CATEGORIES.iter().find(|c| c.id == id) else {
                anyhow::bail!("unknown category '{id}'; run `gigamap inspect` to list them");
            };
            let report = build_report(true, how)?;
            history::record(&report);
            if json {
                json::print(&json::inspect(&report, cat.id))?;
            } else {
                print_inspect(&report, cat.id, all);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct How {
    sample_secs: Option<f64>,
    /// Run in a root worker started through pkexec.
    elevate: bool,
}

fn build_report(scan: bool, how: How) -> Result<Report> {
    build_report_with(scan, how, &mut None)
}

fn spawn_worker() -> Result<Worker> {
    let exe = std::env::current_exe().context("finding own executable")?;
    Worker::spawn(&exe, Launcher::Pkexec)
}

/// Like `build_report`; when elevating, (re)uses `worker` so one password
/// covers the whole command.
fn build_report_with(scan: bool, how: How, worker: &mut Option<Worker>) -> Result<Report> {
    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    if how.elevate && worker.is_none() {
        *worker = Some(spawn_worker()?);
    }
    std::thread::scope(|s| {
        let show = scan && std::io::stderr().is_terminal();
        let r = if let Some(w) = worker.as_mut().filter(|_| how.elevate) {
            if show {
                s.spawn(|| show_progress(&progress, &done));
            }
            w.report(scan, how.sample_secs, |n| progress.store(n, Relaxed))
        } else {
            if show {
                s.spawn(|| show_progress(&progress, &done));
            }
            // Exact measurement needs root; without it we just walk.
            let sample = how
                .sample_secs
                .filter(|_| report::running_as_root())
                .map(|secs| SampleOptions {
                    duration: Duration::from_secs_f64(secs),
                    ..Default::default()
                });
            report::build(&Host::default(), ReportOptions { scan, sample }, &progress)
        };
        done.store(true, Relaxed);
        r
    })
}

fn show_progress(progress: &AtomicU64, done: &AtomicBool) {
    let mut err = std::io::stderr();
    let start = std::time::Instant::now();
    while !done.load(Relaxed) {
        let _ = write!(
            err,
            "\r\x1b[2KScanning… {} files ({}s)",
            progress.load(Relaxed),
            start.elapsed().as_secs()
        );
        let _ = err.flush();
        std::thread::sleep(Duration::from_millis(150));
    }
    let _ = write!(err, "\r\x1b[2K");
}

const BAR: usize = 24;

fn bar(part: u64, whole: u64) -> String {
    let filled = if whole == 0 {
        0
    } else {
        ((part as f64 / whole as f64) * BAR as f64).round() as usize
    }
    .min(BAR);
    format!("{}{}", "█".repeat(filled), "░".repeat(BAR - filled))
}

fn print_report(r: &Report, growth: Option<&Growth>) {
    for f in &r.filesystems {
        print_fs(f);
    }
    if let Some(g) = growth {
        history::print(g);
    }

    if !r.suggestions.is_empty() {
        let total: u64 = r.suggestions.iter().map(|s| s.bytes).sum();
        if total > 0 {
            println!("Could be freed: up to {}", human(total));
        } else {
            println!("Suggested actions");
        }
        print_suggestions(&r.suggestions, false);
        println!("  {RISK_LEGEND}");
        println!("  Nothing has been deleted. See details with `gigamap clean <kind>`.");
        println!();
    }

    if let Some(deps) = &r.deployments {
        let sized = deps.iter().any(|d| d.size.is_some());
        if sized {
            println!("System versions{:>53}", "if removed, frees");
        } else {
            println!("System versions");
        }
        for d in deps {
            let mut tags = Vec::new();
            if d.booted {
                tags.push("running now");
            }
            if d.staged {
                tags.push("update ready, applies when you restart");
            }
            if d.pinned {
                tags.push("kept permanently (pinned)");
            }
            if !d.booted && !d.staged {
                tags.push("previous version, kept so you can go back");
            }
            let frees = match (d.exact, &d.size) {
                (Some(e), _) if !d.booted => human(e.exclusive_bytes),
                (None, Some(s)) if !d.booted => human(s.exclusive_bytes),
                (Some(_), _) | (None, Some(_)) => "(running)".into(),
                (None, None) => String::new(),
            };
            println!(
                "  {} {:<20} {:<10}  {:>34}",
                if d.booted { "●" } else { "○" },
                d.name(),
                d.timestamp.map(date).unwrap_or_default(),
                frees
            );
            println!("      {}", tags.join(", "));
            if let Some(img) = &d.image {
                println!("      {img}");
            }
            if !d.layered_packages.is_empty() {
                println!(
                    "      plus {} packages you added (layered)",
                    d.layered_packages.len()
                );
            }
        }
        if deps.len() == 1 {
            note("Only one version is installed: there's no previous version to go back to yet.");
        }
        if sized {
            note(
                "Versions share every file that didn't change between them, so removing one \
                 frees only what it doesn't share. Details: `gigamap inspect os`.",
            );
        }
        println!();
    }

    if !r.other_volumes.is_empty() {
        println!("Other partitions");
        for v in &r.other_volumes {
            println!(
                "  {:<12} {:<5} {:>10} of {:>10}  {}",
                v.mount_point.display(),
                v.fs_type,
                human(v.used),
                human(v.size),
                bar(v.used, v.size)
            );
        }
        println!();
    }

    if !r.findings.is_empty() {
        println!("Worth knowing about your system");
        print_findings(&r.findings, "  ");
        println!();
    }

    if !r.privileged {
        if r.filesystems.iter().any(FsReport::is_btrfs) {
            println!(
                "Tip: add --root (asks for your password) to see everything and get exact sizes."
            );
        } else {
            println!("Tip: add --root (asks for your password) to see everything.");
        }
    }
}

fn print_fs(f: &FsReport) {
    let name = f.name();
    if f.drive != Drive::System {
        let mut noun = f.drive.noun().to_string();
        noun[..1].make_ascii_uppercase();
        println!(
            "{noun} \"{name}\" ({}, at {})",
            f.fs_type,
            f.mount_point.display()
        );
    } else if f.is_btrfs() {
        println!("Disk \"{name}\"");
    } else {
        println!("Disk \"{name}\" ({})", f.fs_type);
    }
    println!(
        "  {} used of {}  ·  about {} free",
        human(f.used),
        human(f.size),
        human(f.free_estimate),
    );
    println!("  {}", bar(f.used, f.size));
    println!();

    if let Some(b) = &f.breakdown {
        let exact = f.sampled.is_some();
        if exact {
            println!("  What's using it{:>49}", "if deleted, frees");
        } else {
            println!("  What's using it");
        }
        for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20) {
            let note = match c.exclusive_bytes {
                Some(e) => format!("  {:>10}", human(e)),
                None if c.unreadable_dirs > 0 => {
                    format!("  (+{} folders need --root)", c.unreadable_dirs)
                }
                None => String::new(),
            };
            println!(
                "    {:<30} {:>10}  {}{note}",
                c.name,
                human(c.bytes),
                bar(c.bytes, f.used)
            );
        }
        if f.is_btrfs() {
            println!(
                "    {:<30} {:>10}  {}",
                "Records of your files",
                human(f.metadata_on_disk),
                bar(f.metadata_on_disk, f.used)
            );
        }
        if exact {
            if b.unaccounted.unsigned_abs() >= 1 << 20 {
                println!(
                    "    {:<30} {:>10}",
                    "Deleted, but still in use",
                    human(b.unaccounted.unsigned_abs())
                );
            }
        } else if b.unaccounted > 0 {
            let label = if !f.is_btrfs() && b.unreadable_dirs == 0 {
                "Filesystem overhead & other"
            } else {
                "Couldn't look into"
            };
            println!(
                "    {:<30} {:>10}  {}",
                label,
                human(b.unaccounted as u64),
                bar(b.unaccounted as u64, f.used)
            );
        } else if b.unaccounted < 0 {
            println!(
                "    {:<30} {:>10}  (stored once but counted twice above)",
                "Overcounted",
                format!("−{}", human((-b.unaccounted) as u64)),
            );
        }
        println!();
        if f.is_btrfs() {
            note(
                "\"Records of your files\" is how btrfs keeps track of where everything is \
                 (stored twice for safety).",
            );
        }
        if exact {
            note(
                "\"If deleted, frees\" is smaller than the size when some of the data is \
                 shared with something else, such as a snapshot.",
            );
        }
        print!("    Checked {} files", b.scan.files);
        if let Some(s) = &f.sampled {
            let worst = s.categories.iter().map(|c| c.margin).max().unwrap_or(0);
            println!(
                "; sizes measured exactly (to within {}) in {:.1}s.",
                human(worst),
                b.scan.elapsed.as_secs_f64() + s.elapsed.as_secs_f64()
            );
        } else {
            println!(" in {:.1}s.", b.scan.elapsed.as_secs_f64());
            if let Some(e) = f.sample_error.as_ref().filter(|e| *e != "needs root") {
                println!("    Exact sizes unavailable: {e}");
            }
        }
        println!();
    }

    if let Some(s) = &f.sampled {
        println!("  Storage areas{:>42}  {:>10}", "size", "frees");
        for v in s.subvolumes.iter().filter(|v| v.bytes >= 1 << 20) {
            let label = match &v.mounted_at {
                Some(m) => m.display().to_string(),
                None => format!("hidden: {}", v.path.display()),
            };
            println!(
                "    {:<44} {:>10}  {:>10}",
                short(&label, 44),
                human(v.bytes),
                human(v.exclusive_bytes)
            );
        }
        note(
            "Btrfs splits the disk into areas (subvolumes) that share its space. \
             Snapshots are areas too.",
        );
        println!();
    }

    if let Some(list) = f.snapshots.as_ref().filter(|l| !l.snapshots.is_empty()) {
        let frees: u64 = list
            .snapshots
            .iter()
            .filter_map(|s| s.exclusive_bytes)
            .sum();
        let sized = list.snapshots.iter().any(|s| s.exclusive_bytes.is_some());
        println!(
            "  Snapshots: {}{}  (see `gigamap inspect snapshots`)",
            list.snapshots.len(),
            if sized {
                format!("; deleting all would free at least {}", human(frees))
            } else {
                String::new()
            }
        );
        println!();
    }

    if !f.findings.is_empty() {
        println!("  Worth knowing");
        print_findings(&f.findings, "    ");
        println!();
    }
}

fn print_findings(findings: &[Finding], indent: &str) {
    for x in findings {
        let icon = match x.severity {
            Severity::Warning => "⚠",
            Severity::Info => "ℹ",
        };
        println!("{indent}{icon} {}", x.title);
        for line in wrap(&x.detail, 72) {
            println!("{indent}  {line}");
        }
    }
}

/// `YYYY-MM-DD` (UTC) of a Unix timestamp.
fn date(ts: i64) -> String {
    // Howard Hinnant's days-to-civil algorithm.
    let z = ts.div_euclid(86_400) + 719_468;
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

/// An indented, wrapped explanation line.
fn note(text: &str) {
    for line in wrap(text, 72) {
        println!("    {line}");
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let cur = lines.last_mut().unwrap();
        if !cur.is_empty() && cur.chars().count() + 1 + word.chars().count() > width {
            lines.push(word.to_string());
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
        }
    }
    lines
}

const RISK_LEGEND: &str = "safe = nothing you'd miss · review = check the list first; \
     personal files go to the Trash, the rest can't be undone";

fn risk_label(r: Risk) -> &'static str {
    match r {
        Risk::Safe => "safe  ",
        Risk::Caution => "review",
    }
}

fn print_suggestions(list: &[Suggestion], with_items: bool) {
    for x in list {
        println!(
            "  [{}] {:<44} {:>10}",
            risk_label(x.risk),
            x.title,
            if x.bytes == 0 {
                "—".into()
            } else {
                human(x.bytes)
            }
        );
        if with_items {
            for line in wrap(&x.detail, 70) {
                println!("            {line}");
            }
            for item in &x.items {
                println!("            · {item}");
            }
        }
    }
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

/// Like `short`, but keeps the end (for paths, where the file name matters).
fn short_left(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if len <= n {
        s.to_string()
    } else {
        format!("…{}", s.chars().skip(len - (n - 1)).collect::<String>())
    }
}

fn print_inspect(r: &Report, id: &str, all: bool) {
    let cat = CATEGORIES
        .iter()
        .find(|c| c.id == id)
        .expect("known category");
    let cats: Vec<_> = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.categories)
        .filter(|c| c.id == id)
        .collect();
    let total: u64 = cats.iter().map(|c| c.bytes).sum();
    let exact_frees: Option<u64> = (!cats.is_empty()
        && cats.iter().all(|c| c.exclusive_bytes.is_some()))
    .then(|| cats.iter().filter_map(|c| c.exclusive_bytes).sum());
    match exact_frees {
        Some(e) => println!(
            "{}: {}  (if deleted, frees {})",
            cat.name,
            human(total),
            human(e)
        ),
        None => println!("{}: {}", cat.name, human(total)),
    }
    println!("  {}", cat.description);
    println!();

    match id {
        "flatpak" => print_flatpak(r),
        "containers" => {
            print_containers(r);
            print_docker(r);
        }
        "os" => print_os(r),
        "snapshots" => print_snapshots(r),
        "games" => print_steam(r),
        "vms" => print_vms(r),
        "logs" => print_crash_dumps(r),
        "caches" | "flatpak-data" => print_app_caches(r, id == "caches"),
        _ => {}
    }
    if matches!(id, "caches" | "home") {
        print_dev_caches(r);
    }

    let mut folders: Vec<_> = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.scan.folders)
        .filter(|f| f.category == id)
        .collect();
    folders.sort_by(|a, b| {
        let ab = a.exact.map_or(a.bytes, |e| e.bytes);
        let bb = b.exact.map_or(b.bytes, |e| e.bytes);
        bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
    });
    if !folders.is_empty() {
        let limit = if all { usize::MAX } else { 15 };
        let has_exact = folders.iter().any(|f| f.exact.is_some());
        if has_exact {
            println!("  Biggest folders");
            println!("    {:>10} {:>10}  folder", "size", "frees");
        } else {
            println!("  Biggest folders");
        }
        for f in folders.iter().take(limit) {
            let label = if f.loose_files {
                format!("{} (files directly in it)", f.path.display())
            } else {
                f.path.display().to_string()
            };
            if has_exact {
                let size = f.exact.map_or(f.bytes, |e| e.bytes);
                let frees = f
                    .exact
                    .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                println!("    {:>10} {:>10}  {}", human(size), frees, label);
            } else {
                println!("    {:>10}  {}", human(f.bytes), label);
            }
        }
        if folders.len() > limit {
            println!(
                "    … and {} more (show all with --all)",
                folders.len() - limit
            );
        }
        if has_exact {
            note(
                "\"Frees\" is what deleting it would free on disk (smaller when data is \
                 shared with another folder or a snapshot).",
            );
        }
        println!("    Biggest and oldest single files in one: gigamap files <folder>");
        println!();
    }

    let related: Vec<Suggestion> = json::related_suggestions(r, id)
        .into_iter()
        .cloned()
        .collect();
    if !related.is_empty() {
        println!("  Could be freed");
        print_suggestions(&related, true);
        println!();
    }

    if !r.privileged {
        println!("Tip: add --root (asks for your password) for complete numbers.");
    }
}

fn print_flatpak(r: &Report) {
    let Some(fp) = &r.flatpak else { return };
    let mut has_exact = false;
    for inst in &fp.installations {
        let mut apps: Vec<_> = inst
            .refs
            .iter()
            .filter(|x| x.kind == gigamap_core::flatpak::RefKind::App)
            .collect();
        let mut runtimes: Vec<_> = inst
            .refs
            .iter()
            .filter(|x| x.kind == gigamap_core::flatpak::RefKind::Runtime)
            .collect();
        has_exact |= inst.refs.iter().any(|x| x.exact.is_some());
        let by_size = |a: &&gigamap_core::flatpak::FlatpakRef,
                       b: &&gigamap_core::flatpak::FlatpakRef| {
            let ab = a.exact.map_or(a.bytes, |e| e.bytes);
            let bb = b.exact.map_or(b.bytes, |e| e.bytes);
            bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
        };
        apps.sort_by(by_size);
        runtimes.sort_by(by_size);
        let whose = match &inst.user {
            None => "Installed for everyone".to_string(),
            Some(u) => format!("Installed just for {u}"),
        };
        println!(
            "  {whose}: {} apps, {} runtimes",
            apps.len(),
            runtimes.len()
        );
        println!(
            "    {:<52} {:>10} {:>10}  needed by",
            "Runtimes (shared parts apps need)", "size", "frees"
        );
        for x in runtimes
            .iter()
            .filter(|x| x.bytes >= 1 << 20 || x.exact.is_some_and(|e| e.bytes >= 1 << 20))
        {
            let users = if x.used_by.is_empty() {
                "no app".to_string()
            } else if x.used_by.len() <= 2 {
                x.used_by.iter().cloned().collect::<Vec<_>>().join(", ")
            } else {
                format!("{} apps", x.used_by.len())
            };
            let pin = if x.pinned { " (kept on purpose)" } else { "" };
            let (size, frees) = x.exact.map_or((x.bytes, x.exclusive_bytes), |e| {
                (e.bytes, e.exclusive_bytes)
            });
            println!(
                "    {:<52} {:>10} {:>10}  {users}{pin}",
                short(&format!("{}//{}", x.id, x.branch), 52),
                human(size),
                human(frees)
            );
        }
        println!();
        println!("    {:<52} {:>10} {:>10}", "Biggest apps", "size", "frees");
        for x in apps.iter().take(10) {
            let (size, frees) = x.exact.map_or((x.bytes, x.exclusive_bytes), |e| {
                (e.bytes, e.exclusive_bytes)
            });
            println!(
                "    {:<52} {:>10} {:>10}",
                short(&x.id, 52),
                human(size),
                human(frees)
            );
        }
        println!();
    }
    if has_exact {
        println!(
            "  \"Frees\" is what removing it would free up on disk (exact, accounting for \
             compression, shared files and snapshots)."
        );
    } else {
        println!(
            "  \"Frees\" is what removing it would free up. It's smaller than the size because \
             apps and runtimes share identical files."
        );
    }
    println!();
}

fn print_containers(r: &Report) {
    let Some(c) = &r.containers else { return };
    for s in c
        .stores
        .iter()
        .filter(|s| !s.containers.is_empty() || !s.images.is_empty())
    {
        let partial = if s.complete {
            ""
        } else {
            "  (some sizes need --root)"
        };
        println!("  {}'s containers: {}{partial}", s.owner, human(s.bytes));
        if !s.containers.is_empty() {
            let has_exact = s.containers.iter().any(|x| x.exact.is_some());
            if has_exact {
                println!(
                    "    {:<28} {:<10} {:>10} {:>10}  image",
                    "Container", "type", "size", "frees"
                );
            } else {
                println!(
                    "    {:<28} {:<10} {:>10}  image",
                    "Container", "type", "size"
                );
            }
            for x in &s.containers {
                let kind = match x.kind {
                    ContainerKind::Distrobox => "distrobox",
                    ContainerKind::Toolbox => "toolbox",
                    ContainerKind::Plain => "container",
                };
                let size = match (x.exact, x.complete, x.bytes) {
                    (Some(e), _, _) => human(e.bytes),
                    (None, true, b) => human(b),
                    (None, false, 0) => "needs --root".into(),
                    (None, false, b) => format!("≥ {}", human(b)),
                };
                if has_exact {
                    let frees = x
                        .exact
                        .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                    println!(
                        "    {:<28} {:<10} {:>10} {:>10}  {}",
                        short(&x.name, 28),
                        kind,
                        size,
                        frees,
                        x.image.as_deref().unwrap_or("?")
                    );
                } else {
                    println!(
                        "    {:<28} {:<10} {:>10}  {}",
                        short(&x.name, 28),
                        kind,
                        size,
                        x.image.as_deref().unwrap_or("?")
                    );
                }
            }
            println!();
        }
        if !s.images.is_empty() {
            println!(
                "    {:<44} {:>10} {:>10}  used by",
                "Images (templates containers start from)", "size", "frees"
            );
            let mut imgs: Vec<_> = s.images.iter().collect();
            imgs.sort_by(|a, b| {
                let ab = a.exact.map_or(a.bytes, |e| e.bytes);
                let bb = b.exact.map_or(b.bytes, |e| e.bytes);
                bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
            });
            for i in imgs {
                let used = if i.used_by.is_empty() {
                    "nothing".to_string()
                } else {
                    i.used_by.join(", ")
                };
                let (size, frees) = i
                    .exact
                    .map_or((i.bytes, i.unique_bytes), |e| (e.bytes, e.exclusive_bytes));
                println!(
                    "    {:<44} {:>10} {:>10}  {used}",
                    short(&i.display_name(), 44),
                    human(size),
                    human(frees)
                );
            }
            println!();
        }
    }
    println!(
        "  Containers hold whatever you installed in them, so Gigamap never suggests deleting them."
    );
    println!();
}

fn print_steam(r: &Report) {
    let Some(st) = &r.steam else { return };
    for i in &st.installs {
        let from = if i.flatpak { "Flathub" } else { "your system" };
        let running = if i.running { "  (running now)" } else { "" };
        println!("  {}'s Steam (from {from}){running}", i.user);
        println!("    Steam's folder: {}", i.root.display());
        println!("    Library folders (where games are installed):");
        for l in &i.libraries {
            let note = if l.available {
                let bytes: u64 = l
                    .games
                    .iter()
                    .map(|g| g.bytes + g.workshop_bytes)
                    .chain(l.shader_caches.iter().chain(&l.prefixes).map(|c| c.bytes))
                    .sum();
                format!(
                    "{} games, {} with their caches",
                    l.games.len(),
                    human(bytes)
                )
            } else {
                "not found; is the drive connected?".into()
            };
            println!("      {}  ({note})", l.path.display());
        }
        println!();
        let mut games: Vec<_> = i.libraries.iter().flat_map(|l| &l.games).collect();
        games.sort_by(|a, b| {
            let ab = a.exact.map_or(a.bytes, |e| e.bytes);
            let bb = b.exact.map_or(b.bytes, |e| e.bytes);
            bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
        });
        let shaders = |appid: &str| -> u64 {
            i.libraries
                .iter()
                .flat_map(|l| &l.shader_caches)
                .filter(|c| c.appid == appid)
                .map(|c| c.bytes)
                .sum()
        };
        let prefix = |appid: &str| -> u64 {
            i.libraries
                .iter()
                .flat_map(|l| &l.prefixes)
                .filter(|c| c.appid == appid)
                .map(|c| c.bytes)
                .sum()
        };
        if !games.is_empty() {
            let has_exact = games.iter().any(|g| g.exact.is_some());
            if has_exact {
                println!(
                    "    {:<28} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}  last played",
                    "Game", "size", "frees", "Steam says", "mods", "shaders", "Windows"
                );
            } else {
                println!(
                    "    {:<30} {:>10} {:>10} {:>10} {:>10} {:>10}  last played",
                    "Game", "size", "Steam says", "mods", "shaders", "Windows"
                );
            }
            for g in games {
                let played = g
                    .last_played
                    .map(|t| date(t as i64))
                    .unwrap_or_else(|| "never".into());
                if has_exact {
                    let size = g.exact.map_or(g.bytes, |e| e.bytes);
                    let frees = g
                        .exact
                        .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                    println!(
                        "    {:<28} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}  {played}",
                        short(&g.name, 28),
                        human(size),
                        frees,
                        human(g.steam_bytes),
                        human(g.workshop_bytes),
                        human(shaders(&g.appid)),
                        human(prefix(&g.appid)),
                    );
                } else {
                    println!(
                        "    {:<30} {:>10} {:>10} {:>10} {:>10} {:>10}  {played}",
                        short(&g.name, 30),
                        human(g.bytes),
                        human(g.steam_bytes),
                        human(g.workshop_bytes),
                        human(shaders(&g.appid)),
                        human(prefix(&g.appid)),
                    );
                }
            }
            println!();
        }
        let orphans: Vec<_> = i
            .libraries
            .iter()
            .flat_map(|l| l.shader_caches.iter().chain(&l.prefixes))
            .filter(|c| c.game.is_none() && c.bytes > 0)
            .collect();
        if !orphans.is_empty() {
            println!("    Folders for games that aren't installed (or non-Steam games):");
            for c in orphans {
                println!("      {:>10}  {}", human(c.bytes), c.path.display());
            }
            println!();
        }
    }
    if !st.installs.is_empty() {
        note(
            "\"Steam says\" is the size in Steam's records. \"Mods\" are Steam Workshop \
             downloads. \"Shaders\" are graphics programs Steam keeps ready-made; they can \
             be cleared. \"Windows\" is the Windows setup (Proton prefix) Steam makes to run \
             Windows games; it can hold saved games, so Gigamap never offers to delete it. \
             Uninstall games from Steam itself.",
        );
        println!();
    }
}

fn print_dev_caches(r: &Report) {
    let Some(dc) = &r.dev_caches else { return };
    if dc.caches.is_empty() {
        return;
    }
    let rules = Rules::builtin();
    println!(
        "  {:<38} {:>10} {:>10}  counted under",
        "Developer tools' caches", "size", "frees"
    );
    for c in &dc.caches {
        let under = c
            .paths
            .first()
            .map(|p| CATEGORIES[rules.categorize(p)].name)
            .unwrap_or("");
        let (size, frees) = c.exact.map_or((c.bytes, c.exclusive_bytes), |e| {
            (e.bytes, e.exclusive_bytes)
        });
        println!(
            "    {:<36} {:>10} {:>10}  {under}",
            short(&format!("{} ({})", c.tool.name(), c.user), 36),
            human(size),
            human(frees)
        );
        if let Some(argv) = &c.command {
            println!("      cleaned with `{}`:", argv.join(" "));
            for p in &c.paths[..c.command_paths] {
                println!("        {}", p.display());
            }
        }
        if c.paths.len() > c.command_paths {
            println!("      cleaned by deleting:");
            for p in &c.paths[c.command_paths..] {
                println!("        {}", p.display());
            }
        }
    }
    note(
        "These are downloads and build files programming tools keep to work faster. \
         They're re-downloaded or rebuilt when needed. \"Frees\" leaves out files your \
         projects share with the cache.",
    );
    println!();
}

fn print_docker(r: &Report) {
    let Some(stores) = &r.docker else { return };
    for s in stores {
        let partial = if s.complete {
            ""
        } else {
            "  (some sizes need --root)"
        };
        println!(
            "  {}'s Docker: {}{partial}",
            s.owner,
            if s.bytes == 0 && !s.complete {
                "size needs --root".to_string()
            } else {
                human(s.bytes)
            }
        );
        println!("    Data folder: {}", s.path.display());
        if let Some(cd) = &s.containerd {
            println!("    Images are kept by containerd in {}", cd.display());
        }
        if s.source == DockerSource::FolderOnly {
            println!(
                "    Only the total is known: to see images and containers, {}.",
                if s.owner == "root" && !r.privileged {
                    "add --root"
                } else {
                    "start Docker"
                }
            );
            println!();
            continue;
        }
        if !s.containers.is_empty() {
            let has_exact = s.containers.iter().any(|x| x.exact.is_some());
            if has_exact {
                println!(
                    "    {:<38} {:>10} {:>10}  image",
                    "Container", "size", "frees"
                );
            } else {
                println!("    {:<38} {:>10}  image", "Container", "size");
            }
            for x in &s.containers {
                let size = match (x.exact, x.complete, x.bytes) {
                    (Some(e), _, _) => human(e.bytes),
                    (None, true, b) => human(b),
                    (None, false, b) => format!("≥ {}", human(b)),
                };
                if has_exact {
                    let frees = x
                        .exact
                        .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                    println!(
                        "    {:<38} {:>10} {:>10}  {}",
                        short(&x.name, 38),
                        size,
                        frees,
                        x.image.as_deref().unwrap_or("?")
                    );
                } else {
                    println!(
                        "    {:<38} {:>10}  {}",
                        short(&x.name, 38),
                        size,
                        x.image.as_deref().unwrap_or("?")
                    );
                }
            }
            println!();
        }
        if !s.images.is_empty() {
            println!(
                "    {:<44} {:>10} {:>10}  used by",
                "Images (templates containers start from)", "size", "frees"
            );
            let mut imgs: Vec<_> = s.images.iter().collect();
            imgs.sort_by(|a, b| {
                let ab = a.exact.map_or(a.bytes, |e| e.bytes);
                let bb = b.exact.map_or(b.bytes, |e| e.bytes);
                bb.cmp(&ab).then_with(|| b.bytes.cmp(&a.bytes))
            });
            for i in imgs {
                let used = if i.used_by.is_empty() {
                    "nothing".to_string()
                } else {
                    i.used_by.join(", ")
                };
                let (size, frees) = i
                    .exact
                    .map_or((i.bytes, i.unique_bytes), |e| (e.bytes, e.exclusive_bytes));
                println!(
                    "    {:<44} {:>10} {:>10}  {used}",
                    short(&i.display_name(), 44),
                    human(size),
                    human(frees)
                );
            }
            println!();
        }
        if !s.volumes.is_empty() {
            let has_exact = s.volumes.iter().any(|v| v.exact.is_some());
            if has_exact {
                println!(
                    "    {:<44} {:>10} {:>10}  used by",
                    "Volumes (data containers keep)", "size", "frees"
                );
            } else {
                println!(
                    "    {:<44} {:>10}  used by",
                    "Volumes (data containers keep)", "size"
                );
            }
            for v in &s.volumes {
                let used = if v.used_by.is_empty() {
                    "no container".to_string()
                } else {
                    v.used_by.join(", ")
                };
                if has_exact {
                    let size = v.exact.map_or(v.bytes, |e| e.bytes);
                    let frees = v
                        .exact
                        .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                    println!(
                        "    {:<44} {:>10} {:>10}  {used}",
                        short(&v.name, 44),
                        human(size),
                        frees
                    );
                } else {
                    println!(
                        "    {:<44} {:>10}  {used}",
                        short(&v.name, 44),
                        human(v.bytes)
                    );
                }
            }
            println!();
        }
        if s.build_cache_bytes > 0 {
            println!(
                "    Build cache (leftovers from building images): {}",
                human(s.build_cache_bytes)
            );
            println!();
        }
    }
    if stores.iter().any(|s| !s.volumes.is_empty()) {
        println!(
            "  Volumes hold data your containers saved, so Gigamap never suggests deleting them."
        );
        println!();
    }
}

fn print_vms(r: &Report) {
    let Some(v) = &r.vms else { return };
    if v.vms.is_empty() && v.images.is_empty() {
        println!("  No virtual machines found.");
        println!();
    }
    if !v.vms.is_empty() {
        println!("  Virtual machines");
        for vm in &v.vms {
            let whose = if vm.owner == "root" {
                "for everyone".to_string()
            } else {
                vm.owner.clone()
            };
            println!("    {} ({}, {whose})", vm.name, vm.tool.name());
            println!("      settings: {}", vm.config.display());
            for d in &vm.disks {
                let found = v.images.iter().find(|i| &i.path == d);
                match found {
                    Some(i) => println!(
                        "      {:>10}  {}",
                        human(i.exact.map_or(i.bytes, |e| e.bytes)),
                        d.display()
                    ),
                    None => println!("      {:>10}  {}", "missing", d.display()),
                }
            }
        }
        println!();
    }
    if !v.images.is_empty() {
        let has_exact = v.images.iter().any(|i| i.exact.is_some());
        if has_exact {
            println!(
                "  {:<44} {:>10} {:>10} {:>10} {:>10}  used by",
                "Disk images", "on disk", "frees", "file size", "VM sees"
            );
        } else {
            println!(
                "  {:<50} {:>10} {:>10} {:>10}  used by",
                "Disk images", "on disk", "file size", "VM sees"
            );
        }
        for i in &v.images {
            let used = if !i.used_by.is_empty() {
                i.used_by.join(", ")
            } else if i.usage_unknown {
                "unknown (needs --root)".into()
            } else {
                "no VM".into()
            };
            if has_exact {
                let on_disk = i.exact.map_or(i.bytes, |e| e.bytes);
                let frees = i
                    .exact
                    .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
                println!(
                    "  {:<44} {:>10} {:>10} {:>10} {:>10}  {used}",
                    short_left(&i.path.display().to_string(), 44),
                    human(on_disk),
                    frees,
                    human(i.apparent_bytes),
                    i.virtual_bytes.map_or("?".into(), human),
                );
            } else {
                println!(
                    "  {:<50} {:>10} {:>10} {:>10}  {used}",
                    short_left(&i.path.display().to_string(), 50),
                    human(i.bytes),
                    human(i.apparent_bytes),
                    i.virtual_bytes.map_or("?".into(), human),
                );
            }
            if let Some(b) = &i.backing_file {
                println!("      stores only changes on top of {}", b.display());
            }
        }
        println!();
        note(
            "\"On disk\" is the space an image really takes. Images grow as the VM writes \
             to them, so the file can claim more (\"file size\") than it uses, up to the \
             size of the disk the VM sees.",
        );
        if v.images.iter().any(|i| !i.in_vm_folder) {
            note(
                "Images outside the folders VM apps keep them in count toward the category \
                 of their folder above (e.g. \"Your files\"), not this one.",
            );
        }
        if v.images.iter().any(|i| i.unused() && !i.in_vm_folder) {
            note(
                "Images in your own folders (like Downloads) that no VM uses are only listed, \
                 never offered for cleanup.",
            );
        }
        println!();
    }
    if !v.complete {
        println!("  Some VM settings set up for everyone need --root to read.");
        println!();
    }
}

fn print_crash_dumps(r: &Report) {
    let Some(c) = &r.crash_dumps else { return };
    if c.dumps.is_empty() {
        return;
    }
    println!(
        "  Crash dumps (copies of a crashed program's memory): {}",
        human(c.bytes())
    );
    println!(
        "    {:<16} {:<28} {:<12} {:>10}",
        "when", "program", "user", "size"
    );
    for d in c.dumps.iter().take(15) {
        println!(
            "    {:<12} {:<28} {:<12} {:>10}",
            date(d.time as i64),
            short(&d.program, 28),
            short(&d.user, 12),
            human(d.bytes)
        );
    }
    if c.dumps.len() > 15 {
        println!(
            "    … and {} more (see `coredumpctl list`)",
            c.dumps.len() - 15
        );
    }
    println!();
}

fn print_app_caches(r: &Report, in_user_cache: bool) {
    let Some(c) = &r.app_caches else { return };
    let list: Vec<_> = c
        .caches
        .iter()
        .filter(|x| x.in_user_cache == in_user_cache && x.bytes >= 1 << 20)
        .collect();
    if list.is_empty() {
        return;
    }
    let has_exact = list.iter().any(|x| x.exact.is_some());
    println!("  Caches by name");
    if has_exact {
        println!("    {:>10} {:>10}", "size", "frees");
    }
    for x in &list {
        if has_exact {
            let size = x.exact.map_or(x.bytes, |e| e.bytes);
            let frees = x
                .exact
                .map_or_else(|| "-".into(), |e| human(e.exclusive_bytes));
            println!(
                "    {:>10} {:>10}  {} ({}){}",
                human(size),
                frees,
                x.name,
                x.user,
                if x.running { ", open now" } else { "" }
            );
            println!("                           {}", x.path.display());
        } else {
            println!(
                "    {:>10}  {} ({}){}",
                human(x.bytes),
                x.name,
                x.user,
                if x.running { ", open now" } else { "" }
            );
            println!("                {}", x.path.display());
        }
    }
    println!();
}

fn print_os(r: &Report) {
    use gigamap_core::ostree::{REPO, UPDATE_CACHE};
    let Some(deps) = &r.deployments else {
        println!("  This isn't an rpm-ostree system, so there are no system versions to show.");
        println!();
        return;
    };
    println!(
        "  System versions (each is a complete copy of the system; unchanged files are shared)"
    );
    for d in deps {
        let mut tags = Vec::new();
        if d.booted {
            tags.push("running now".to_string());
        }
        if d.staged {
            tags.push("update ready, applies when you restart".into());
        }
        if d.pinned {
            tags.push("kept permanently (pinned)".into());
        }
        if !d.booted && !d.staged {
            tags.push("previous version, kept so you can go back".into());
        }
        if let Some(t) = d.timestamp {
            tags.push(format!("built {}", date(t)));
        }
        println!(
            "  {} {}  ({})",
            if d.booted { "●" } else { "○" },
            d.name(),
            tags.join(", ")
        );
        if let Some(img) = &d.image {
            println!("      image: {img}");
        }
        println!(
            "      index {}, commit {}{}",
            d.index,
            short(&d.checksum, 16),
            d.base_checksum
                .as_deref()
                .map(|b| format!(", image commit {}", short(b, 16)))
                .unwrap_or_default()
        );
        if let Some(s) = &d.size {
            let (bytes, excl, exact_note) = match d.exact {
                Some(e) => (
                    e.bytes,
                    e.exclusive_bytes,
                    " on disk (exact, with compression and snapshots)",
                ),
                None => (s.bytes, s.exclusive_bytes, ""),
            };
            println!(
                "      uses {}{exact_note}; {} of that only this version uses{}",
                human(bytes),
                human(excl),
                if d.booted {
                    ""
                } else {
                    " (removing it frees this)"
                }
            );
            println!(
                "      including {} for its own settings copy (/etc) and file index",
                human(s.local_bytes)
            );
            match s.boot_bytes {
                Some(b) if s.boot_shared => println!(
                    "      start-up files on /boot: {} (shared with another version)",
                    human(b)
                ),
                Some(b) => println!("      start-up files on /boot: {}", human(b)),
                None => {}
            }
        }
        if !d.layered_packages.is_empty() {
            println!(
                "      {} packages you added on top (layered):",
                d.layered_packages.len()
            );
            for line in wrap(&d.layered_packages.join(" "), 66) {
                println!("        {line}");
            }
        }
    }
    println!();
    if deps.len() == 1 {
        note(
            "Only one version is installed: there's no previous version to go back to yet. \
             After the next update, the current one is kept as the way back.",
        );
        println!();
    }
    let Some(s) = &r.os_storage else { return };
    match &s.error {
        Some(e) => println!("  Sizes unavailable: {e}"),
        None => {
            let only: u64 = deps
                .iter()
                .filter_map(|d| d.size.as_ref())
                .map(|z| z.exclusive_bytes - z.local_bytes)
                .sum();
            println!("  Stored system files: {} ({REPO})", human(s.repo_bytes));
            println!("    {:>10}  used by just one version", human(only));
            println!(
                "    {:>10}  shared (by several versions, or a version and something below)",
                human(s.repo_bytes.saturating_sub(only + s.other_bytes))
            );
            println!(
                "    {:>10}  used by no installed version:",
                human(s.other_bytes)
            );
            let mut listed = 0;
            for h in s.holders.iter().filter(|h| h.exclusive_bytes > 0) {
                listed += h.exclusive_bytes;
                println!("      {:>10}  {}", human(h.exclusive_bytes), h.reference);
                for line in wrap(&h.what, 60) {
                    println!("                  {line}");
                }
            }
            listed += s.unused_bytes;
            println!(
                "      {:>10}  not used by anything; goes at the next update or cleanup",
                human(s.unused_bytes)
            );
            if s.other_bytes > listed {
                println!(
                    "      {:>10}  shared by the above",
                    human(s.other_bytes - listed)
                );
            }
        }
    }
    println!(
        "  Saved package lists: {} ({UPDATE_CACHE})",
        human(s.update_cache_bytes)
    );
    println!();
}

fn print_snapshots(r: &Report) {
    for f in &r.filesystems {
        let Some(list) = &f.snapshots else { continue };
        if list.snapshots.is_empty() && list.complete {
            continue;
        }
        let name = f.name();
        let found = if list.complete {
            ""
        } else {
            " found without --root"
        };
        println!(
            "  Disk \"{name}\": {} snapshots{found}",
            list.snapshots.len()
        );
        if !list.snapshots.is_empty() {
            println!(
                "    {:>6}  {:<16}  {:<26} {:>10}  description",
                "ID", "taken", "made by", "frees"
            );
        }
        for s in &list.snapshots {
            print_snapshot(s);
        }
        if let Some(n) = &list.note {
            note(n);
        }
        if list.complete && list.snapshots.iter().any(|s| s.exclusive_bytes.is_none()) {
            note("Sizes need exact measurement (leave out --no-sample).");
        }
        println!();
    }
    note(snapshots::EXPLAIN);
    note(
        "\"Frees\" is what deleting only that one would free. Snapshots often share data with \
         each other, so deleting several can free more: `gigamap clean snapshots <ID>…` shows \
         the combined amount before anything is deleted.",
    );
    println!();
}

fn print_snapshot(s: &Snapshot) {
    let mut what = Vec::new();
    if !s.description.is_empty() {
        what.push(format!("\"{}\"", s.description));
    }
    if let Some(of) = &s.of {
        what.push(format!("copy of {}", of.display()));
    }
    if let snapshots::Tool::Timeshift { tags, .. } = &s.tool
        && !tags.is_empty()
    {
        what.push(tags.join(", "));
    }
    if let snapshots::Tool::Snapper {
        config,
        cleanup,
        important,
        ..
    } = &s.tool
    {
        if *important {
            what.push("marked important".into());
        }
        if cleanup.is_some() && config.is_some() {
            what.push("snapper deletes it on its own schedule".into());
        }
    }
    if !s.read_only {
        what.push("changeable".into());
    }
    println!(
        "    {:>6}  {:<16}  {:<26} {:>10}  {}",
        s.id,
        s.created.map(snapshots::format_time).unwrap_or_default(),
        short(&s.tool.label(), 26),
        s.exclusive_bytes.map(human).unwrap_or_else(|| "?".into()),
        what.join(" · ")
    );
    println!("            {}", s.path.display());
    if let Some(why) = &s.in_use {
        println!("            can't be deleted: {why}");
    }
}

/// Narrow snapshot actions to the chosen IDs (or `all`).
fn pick_items(report: &Report, actions: &[Action], picks: &[String]) -> Result<Vec<Action>> {
    if picks.iter().any(|p| p == "all") {
        return Ok(actions.to_vec());
    }
    let mut ids = picks
        .iter()
        .map(|p| {
            p.parse::<u64>()
                .with_context(|| format!("'{p}' is not a snapshot ID"))
        })
        .collect::<Result<Vec<u64>>>()?;
    ids.sort_unstable();
    ids.dedup();
    let mut hits = vec![0; ids.len()];
    let mut out = Vec::new();
    for a in actions {
        let Action::DeleteSnapshots { fs, snapshots } = a else {
            anyhow::bail!("choosing items only works for snapshots");
        };
        let listed = snapshots_on(report, fs);
        let mut chosen = Vec::new();
        for s in listed.iter().filter(|s| snapshots.contains(&s.uuid)) {
            if let Some(i) = ids.iter().position(|&x| x == s.id) {
                hits[i] += 1;
                chosen.push(s.uuid.clone());
            }
        }
        if !chosen.is_empty() {
            out.push(Action::DeleteSnapshots {
                fs: fs.clone(),
                snapshots: chosen,
            });
        }
    }
    for (id, n) in ids.iter().zip(hits) {
        match n {
            0 => anyhow::bail!(
                "no snapshot with ID {id} can be deleted; see `gigamap inspect snapshots --root`"
            ),
            1 => {}
            _ => anyhow::bail!(
                "ID {id} exists on more than one disk; use `all` or delete it with snapper or btrfs"
            ),
        }
    }
    Ok(out)
}

fn snapshots_on<'a>(report: &'a Report, fs_uuid: &str) -> &'a [Snapshot] {
    report
        .filesystems
        .iter()
        .find(|f| f.fs.uuid == fs_uuid)
        .and_then(|f| f.snapshots.as_ref())
        .map_or(&[], |l| &l.snapshots)
}

fn current_user() -> Option<String> {
    let uid = gigamap_core::users::current_uid();
    gigamap_core::users::users(&Host::default())
        .into_iter()
        .find(|u| u.uid == uid)
        .map(|u| u.name)
}

fn print_plan(p: &Plan) {
    let who = match &p.runner {
        Runner::Root if !report::running_as_root() => ", needs your password",
        Runner::Root => "",
        Runner::User(_) => "",
    };
    let balance = matches!(p.action, Action::Balance { .. });
    println!(
        "  [{}] {}  ({}{who})",
        risk_label(p.risk).trim_end(),
        p.title,
        if balance {
            "deletes nothing".into()
        } else {
            effect(p.bytes, p.trash_bytes)
        }
    );
    // Review-risk plans list everything that goes, even items freeing nothing.
    let review = p.risk == Risk::Caution;
    let mut items: Vec<_> = p.items.iter().filter(|i| review || i.bytes > 0).collect();
    // A balance's items are its steps, in order.
    if !balance {
        items.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    }
    let show: usize = if review { usize::MAX } else { 10 };
    for i in items.iter().take(show) {
        println!("      {:>10}  {}", human(i.bytes), i.label);
    }
    if items.len() > show {
        let rest: u64 = items[show..].iter().map(|i| i.bytes).sum();
        println!(
            "      {:>10}  … and {} smaller items",
            human(rest),
            items.len() - show
        );
    }
    for st in &p.steps {
        match st {
            Step::Run(argv) => println!("      runs: {}", argv.join(" ")),
            Step::RunWithWritableSysroot(argv) => println!(
                "      runs (with /sysroot writable in a private namespace): {}",
                argv.join(" ")
            ),
            Step::RemoveContents(d) => println!("      empties: {}", d.display()),
            Step::RemoveTree(_)
            | Step::RemoveReadOnlyTree(_)
            | Step::Trash(_)
            | Step::Dedupe { .. } => {}
        }
    }
    if p.trash_bytes > 0 {
        println!(
            "      These go to the Trash: you can restore them from there. \
             The space is freed once you empty the trash."
        );
    }
    if p.steps.is_empty() {
        println!("      nothing to do");
    }
}

/// Prints a running balance's progress: one line rewritten in place on a
/// terminal, otherwise a line per step.
fn balance_printer() -> impl FnMut(&gigamap_core::balance::Progress) {
    let mut last_step = None;
    move |p| {
        let tty = std::io::stderr().is_terminal();
        if !tty && last_step == Some(p.step) {
            return;
        }
        last_step = Some(p.step);
        show_balance(p, tty);
    }
}

fn show_balance(p: &gigamap_core::balance::Progress, tty: bool) {
    let what = match p.dusage {
        0 => "empty chunks".to_string(),
        d => format!("chunks under {d}% full"),
    };
    let moved = if p.expected > 0 {
        format!(", moved {} of {}", p.completed, p.expected)
    } else {
        String::new()
    };
    let line = format!(
        "  step {}/{}: {what}{moved}; {} not reserved",
        p.step + 1,
        p.steps,
        human(p.unallocated)
    );
    if tty {
        eprint!("\r{line:<72}");
    } else {
        eprintln!("{line}");
    }
}

/// "frees about X", "moves Y to the Trash", or both.
fn effect(freed: u64, to_trash: u64) -> String {
    match (freed, to_trash) {
        (_, 0) => format!("frees about {}", human(freed)),
        (0, t) => format!("moves {} to the Trash", human(t)),
        (f, t) => format!(
            "frees about {} and moves {} to the Trash",
            human(f),
            human(t)
        ),
    }
}

fn clean(
    kind: Option<String>,
    picks: Vec<String>,
    apply: bool,
    yes: bool,
    as_json: bool,
    how: How,
) -> Result<()> {
    let is_root = report::running_as_root();
    // Finding snapshots needs root, so that kind always asks for it.
    let elevate = how.elevate || (kind.as_deref() == Some("snapshots") && !is_root);
    // Exact measurement isn't needed to decide what to clean, and every
    // action re-checks (and re-measures) itself.
    let mut worker: Option<Worker> = None;
    let report = build_report_with(
        true,
        How {
            sample_secs: None,
            elevate,
        },
        &mut worker,
    )?;
    let Some(kind) = kind else {
        if as_json {
            return json::print(&json::CleanList {
                privileged: report.privileged,
                suggestions: &report.suggestions,
            });
        }
        if report.suggestions.is_empty() {
            println!("Nothing worth cleaning up right now.");
            return Ok(());
        }
        println!("What can be freed (see details with `gigamap clean <kind>`):");
        for x in &report.suggestions {
            println!(
                "  {:<24} [{}] {:<42} {:>10}",
                x.kind,
                risk_label(x.risk),
                x.title,
                if x.bytes == 0 {
                    "—".into()
                } else {
                    human(x.bytes)
                }
            );
        }
        if !report.privileged && report.filesystems.iter().any(FsReport::is_btrfs) {
            println!("Snapshots aren't listed without --root (`gigamap clean snapshots` asks).");
        }
        return Ok(());
    };
    let Some(sugg) = report.suggestions.iter().find(|x| x.kind == kind) else {
        anyhow::bail!("nothing to clean for '{kind}'; run `gigamap clean` to list");
    };
    let mut sugg = sugg.clone();
    if !picks.is_empty() {
        sugg.actions = pick_items(&report, &sugg.actions, &picks)?;
        if !picks.iter().any(|p| p == "all") {
            let n: usize = sugg
                .actions
                .iter()
                .map(|a| match a {
                    Action::DeleteSnapshots { snapshots, .. } => snapshots.len(),
                    _ => 0,
                })
                .sum();
            sugg.title = format!("{n} of {}", sugg.title);
        }
    } else if apply && kind == "snapshots" {
        anyhow::bail!(
            "choose which snapshots to delete by ID: `gigamap clean snapshots <ID>… --apply` \
             (or `all`); run it without --apply to see the IDs"
        );
    }

    let me = current_user();
    let host = Host::default();
    let mut runnable = Vec::new();
    let mut planned_steps = Vec::new();
    if !as_json {
        println!("{}", sugg.title);
        for line in wrap(&sugg.detail, 74) {
            println!("  {line}");
        }
        println!();
    }
    for a in &sugg.actions {
        let ok_here = match a.runner() {
            Runner::Root => true, // locally if root, else via the worker
            Runner::User(u) => me.as_deref() == Some(u.as_str()),
        };
        let planned = match worker.as_mut() {
            Some(w) if a.runner() == Runner::Root && !is_root => w.plan(a),
            _ => cleanup::plan(&host, a),
        };
        match planned {
            Ok(p) => {
                let skipped = (!ok_here)
                    .then(|| match &p.runner {
                        Runner::User(u) => format!("these are {u}'s files; {u} can clean them"),
                        Runner::Root => String::new(),
                    })
                    .filter(|s| !s.is_empty());
                if !as_json {
                    print_plan(&p);
                    if let Some(reason) = &skipped {
                        println!("      skipped: {reason}");
                    }
                    println!();
                }
                if ok_here {
                    runnable.push(p.clone());
                }
                planned_steps.push(json::PlannedStep {
                    plan: Some(p),
                    runnable: ok_here,
                    skipped,
                    error: None,
                });
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if !as_json {
                    println!("  can't prepare this step: {msg}");
                    println!();
                }
                planned_steps.push(json::PlannedStep {
                    plan: None,
                    runnable: false,
                    skipped: None,
                    error: Some(msg),
                });
            }
        }
    }
    let total: u64 = runnable.iter().map(|p| p.bytes).sum();
    let to_trash: u64 = runnable.iter().map(|p| p.trash_bytes).sum();
    let make_json = |applied: bool, outcomes: Option<Vec<json::ApplyEntry>>| json::CleanRun {
        kind: sugg.kind.clone(),
        title: sugg.title.clone(),
        detail: sugg.detail.clone(),
        risk: sugg.risk,
        applied,
        bytes: total,
        trash_bytes: to_trash,
        plans: planned_steps,
        outcomes,
    };
    if !apply {
        if as_json {
            return json::print(&make_json(false, None));
        }
        if kind == "snapshots" && picks.is_empty() {
            println!(
                "Nothing has been deleted. Pick snapshots by ID to delete them: \
                 `gigamap clean snapshots <ID>… --apply`."
            );
        } else if kind == "balance" {
            println!("Nothing has been changed. Adding --apply runs the balance.");
        } else {
            println!(
                "Nothing has been changed. Adding --apply {}.",
                effect(total, to_trash)
            );
        }
        return Ok(());
    }
    if runnable.iter().all(|p| p.steps.is_empty()) {
        if as_json {
            return json::print(&make_json(true, Some(Vec::new())));
        }
        println!("Nothing to do.");
        return Ok(());
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("not deleting anything without confirmation; add --yes to confirm");
        }
        if kind == "balance" {
            eprint!("Start the balance? Ctrl+C stops it safely. [y/N] ");
        } else if to_trash == 0 {
            eprint!("Delete the above to free about {}? [y/N] ", human(total));
        } else {
            eprint!("Go ahead? This {}. [y/N] ", effect(total, to_trash));
        }
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            if as_json {
                return json::print(&make_json(false, None));
            }
            println!("Cancelled.");
            return Ok(());
        }
    }

    let mut outcomes = Vec::new();
    for p in runnable.iter().filter(|p| !p.steps.is_empty()) {
        let is_balance = matches!(p.action, Action::Balance { .. });
        let sigint = is_balance
            .then(gigamap_core::balance::SigintGuard::install)
            .transpose()
            .ok()
            .flatten();
        let outcome = if p.runner == Runner::Root && !is_root {
            if worker.is_none() {
                worker = Some(spawn_worker()?);
            }
            let mut print = balance_printer();
            let mut stopping = false;
            worker
                .as_mut()
                .expect("just set")
                .apply_with_progress(&p.action, |pr| {
                    print(pr);
                    if sigint.as_ref().is_some_and(|g| g.flag().load(Relaxed)) {
                        if !stopping {
                            stopping = true;
                            eprintln!("\n  stopping after this chunk…");
                        }
                        false
                    } else {
                        true
                    }
                })
        } else if is_balance {
            let never = AtomicBool::new(false);
            let flag = sigint.as_ref().map_or(&never, |g| g.flag());
            let mut print = balance_printer();
            let mut stopping = false;
            gigamap_core::balance::apply(
                &host,
                &p.action,
                |pr| {
                    print(pr);
                    if flag.load(Relaxed) && !stopping {
                        stopping = true;
                        eprintln!("\n  stopping after this chunk…");
                    }
                },
                flag,
            )
        } else {
            cleanup::apply(&host, &p.action)
        };
        drop(sigint);
        if is_balance && std::io::stderr().is_terminal() {
            eprintln!();
        }
        match outcome {
            Ok(o) => {
                for r in o.results.iter().filter(|r| !r.ok) {
                    if let Some(m) = &r.message {
                        problem::record_error(&command_line(), m);
                    }
                }
                if !as_json {
                    for r in &o.results {
                        if let Some(m) = &r.message {
                            println!("  ✗ {m}");
                        }
                    }
                    let mark = if o.ok() { "✓" } else { "⚠" };
                    println!("{mark} {}", o.plan.title);
                    if o.plan.trash_bytes > 0 && o.results.iter().any(|r| r.ok) {
                        println!(
                            "  Restore it from the Trash if you need it; empty the trash to \
                             free the space."
                        );
                    }
                }
                outcomes.push(json::ApplyEntry {
                    title: o.plan.title.clone(),
                    ok: o.ok(),
                    outcome: Some(o),
                    error: None,
                });
            }
            Err(e) => {
                let msg = format!("{e:#}");
                problem::record_error(&command_line(), &msg);
                if !as_json {
                    println!("✗ {}: {msg}", p.title);
                }
                outcomes.push(json::ApplyEntry {
                    title: p.title.clone(),
                    ok: false,
                    outcome: None,
                    error: Some(msg),
                });
            }
        }
    }
    if as_json {
        json::print(&make_json(true, Some(outcomes)))?;
    }
    Ok(())
}

/// `gigamap report-problem`: text for a GitHub issue, for the user to read
/// and paste themselves.
fn report_problem(
    scan: bool,
    copy: bool,
    output: Option<std::path::PathBuf>,
    how: How,
) -> Result<()> {
    for line in wrap(problem::WHAT_IS_INCLUDED, 76) {
        eprintln!("{line}");
    }
    eprintln!();
    let report = match build_report(scan, how) {
        Ok(r) => Some(r),
        Err(e) => {
            let msg = format!("{e:#}");
            eprintln!("Couldn't make a report: {msg}");
            problem::record_error(&command_line(), &msg);
            None
        }
    };
    let p = problem::gather(
        &problem::system_info(&Host::default()),
        report.as_ref(),
        &problem::recent_errors(),
    );
    let too_long = !p.full_report_included && p.full_report.is_some();
    const ATTACH: &str = "The full report is too long to paste; attach it to the issue as a \
                          file: `gigamap report --json > gigamap-report.json`.";
    match (output, copy) {
        (Some(path), _) => {
            std::fs::write(&path, &p.text)
                .with_context(|| format!("writing {}", path.display()))?;
            eprintln!("Saved to {}.", path.display());
            if let Some(json) = p.full_report.as_ref().filter(|_| too_long) {
                let json_path = path.with_extension("json");
                std::fs::write(&json_path, json)
                    .with_context(|| format!("writing {}", json_path.display()))?;
                eprintln!(
                    "The full report is too long to paste; attach {} to the issue.",
                    json_path.display()
                );
            }
        }
        (None, true) => {
            let tool = problem::copy_to_clipboard(&p.text)?;
            eprintln!(
                "Copied to the clipboard with {tool} ({} characters).",
                p.text.chars().count()
            );
            if too_long {
                eprintln!("{ATTACH}");
            }
        }
        (None, false) => {
            print!("{}", p.text);
            if too_long {
                eprintln!("\n{ATTACH}");
            }
        }
    }
    eprintln!(
        "Read it first and remove anything you'd rather not share, then paste it into a \
         new issue: {}",
        problem::ISSUES_URL
    );
    Ok(())
}
