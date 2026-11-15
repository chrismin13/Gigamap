use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gigamap_core::categories::CATEGORIES;
use gigamap_core::containers::ContainerKind;
use gigamap_core::host::Host;
use gigamap_core::report::{self, FsReport, Report, ReportOptions, Severity, human};
use gigamap_core::sample::SampleOptions;
use gigamap_core::suggest::{Risk, Suggestion};
use gigamap_core::worker::{self, Launcher, Worker};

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
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let how = How {
        sample_secs: (!cli.no_sample && cli.sample_secs > 0.0).then_some(cli.sample_secs),
        elevate: cli.root && !report::running_as_root(),
    };
    match cli.command {
        Command::Worker => {
            worker::serve(std::io::stdin().lock(), std::io::stdout())?;
        }
        Command::Report { json, no_scan } => {
            let report = build_report(!no_scan, how)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report);
            }
        }
        Command::Inspect { category, all } => {
            let Some(id) = category else {
                println!("Categories:");
                for c in CATEGORIES {
                    println!("  {:<14} {}", c.id, c.name);
                }
                return Ok(());
            };
            let Some(cat) = CATEGORIES.iter().find(|c| c.id == id) else {
                anyhow::bail!("unknown category '{id}'; run `gigamap inspect` to list them");
            };
            let report = build_report(true, how)?;
            print_inspect(&report, cat.id, all);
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
    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let show = scan && std::io::stderr().is_terminal();
        let r = if how.elevate {
            let exe = std::env::current_exe().context("finding own executable")?;
            let mut w = Worker::spawn(&exe, Launcher::Pkexec)?;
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

fn print_report(r: &Report) {
    for f in &r.filesystems {
        print_fs(f);
    }

    if !r.suggestions.is_empty() {
        let total: u64 = r.suggestions.iter().map(|s| s.bytes).sum();
        println!(
            "Could be freed  (up to {}, nothing is deleted)",
            human(total)
        );
        print_suggestions(&r.suggestions, false);
        println!("  Details: gigamap inspect <category>");
        println!();
    }

    if let Some(deps) = &r.deployments {
        println!("OS deployments");
        for d in deps {
            let mut tags = Vec::new();
            if d.booted {
                tags.push("booted");
            }
            if d.staged {
                tags.push("staged, applies on reboot");
            }
            if d.pinned {
                tags.push("pinned");
            }
            if !d.booted && !d.staged {
                tags.push("rollback");
            }
            println!(
                "  {} {}  [{}]",
                if d.booted { "●" } else { "○" },
                d.version.as_deref().unwrap_or(&d.id),
                tags.join(", ")
            );
            if let Some(img) = &d.image {
                println!("      {img}");
            }
            if !d.layered_packages.is_empty() {
                println!("      {} layered packages", d.layered_packages.len());
            }
        }
        println!();
    }

    if !r.other_volumes.is_empty() {
        println!("Other volumes");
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

    if !r.privileged {
        println!("Tip: add --root to see every folder and measure exact sizes.");
    }
}

fn print_fs(f: &FsReport) {
    let name = f.fs.label.as_deref().unwrap_or(&f.fs.uuid);
    println!("Disk {name}  (btrfs on {})", f.fs.devices.join(", "));
    println!(
        "  {} used of {}  ·  ≈ {} free  ·  {} unallocated",
        human(f.used),
        human(f.size),
        human(f.free_estimate),
        human(f.unallocated)
    );
    println!("  {}", bar(f.used, f.size));
    println!();

    if let Some(b) = &f.breakdown {
        let exact = f.sampled.is_some();
        if exact {
            println!("  Where it goes{:>51}", "deleting it frees");
        } else {
            println!("  Where it goes");
        }
        for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20) {
            let note = match c.exclusive_bytes {
                Some(e) => format!("  {:>10}", human(e)),
                None if c.unreadable_dirs > 0 => {
                    format!("  (+{} unreadable folders)", c.unreadable_dirs)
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
        let copies = f.fs.metadata.ratio().round() as u64;
        let meta_label = if copies > 1 {
            format!("Filesystem metadata (×{copies})")
        } else {
            "Filesystem metadata".to_string()
        };
        println!(
            "    {:<30} {:>10}  {}",
            meta_label,
            human(f.metadata_on_disk),
            bar(f.metadata_on_disk, f.used)
        );
        if exact {
            if b.unaccounted.unsigned_abs() >= 1 << 20 {
                println!(
                    "    {:<30} {:>10}",
                    "Unresolved",
                    human(b.unaccounted.unsigned_abs())
                );
            }
        } else if b.unaccounted > 0 {
            println!(
                "    {:<30} {:>10}  {}",
                "Not found by scan",
                human(b.unaccounted as u64),
                bar(b.unaccounted as u64, f.used)
            );
        } else if b.unaccounted < 0 {
            println!(
                "    {:<30} {:>10}  (shared or compressed, counted twice above)",
                "Overlap",
                format!("−{}", human((-b.unaccounted) as u64)),
            );
        }
        println!(
            "    scanned {} files in {:.1}s",
            b.scan.files,
            b.scan.elapsed.as_secs_f64()
        );
        if let Some(s) = &f.sampled {
            let worst = s.categories.iter().map(|c| c.margin).max().unwrap_or(0);
            println!(
                "    measured {} samples in {:.1}s (sizes ±{} at most)",
                s.samples,
                s.elapsed.as_secs_f64(),
                human(worst)
            );
        } else if let Some(e) = &f.sample_error {
            println!("    exact measurement unavailable: {e}");
        }
        println!();
    }

    if let Some(s) = &f.sampled {
        println!("  Subvolumes{:>45}  {:>10}", "share", "frees");
        for v in s.subvolumes.iter().filter(|v| v.bytes >= 1 << 20) {
            let at = match &v.mounted_at {
                Some(m) => m.display().to_string(),
                None => "not mounted".to_string(),
            };
            println!(
                "    {:<24} {:<20} {:>10}  {:>10}",
                short(&v.path.display().to_string(), 24),
                short(&at, 20),
                human(v.bytes),
                human(v.exclusive_bytes)
            );
        }
        println!();
    }

    if !f.findings.is_empty() {
        println!("  Health");
        for x in &f.findings {
            let icon = match x.severity {
                Severity::Warning => "⚠",
                Severity::Info => "ℹ",
            };
            println!("    {icon} {}", x.title);
            for line in wrap(&x.detail, 72) {
                println!("      {line}");
            }
        }
        println!();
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

fn risk_label(r: Risk) -> &'static str {
    match r {
        Risk::Safe => "safe   ",
        Risk::Caution => "caution",
    }
}

fn print_suggestions(list: &[Suggestion], with_items: bool) {
    for x in list {
        println!(
            "  [{}] {:<44} {:>10}",
            risk_label(x.risk),
            x.title,
            human(x.bytes)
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

fn print_inspect(r: &Report, id: &str, all: bool) {
    let cat = CATEGORIES
        .iter()
        .find(|c| c.id == id)
        .expect("known category");
    let total: u64 = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.categories)
        .filter(|c| c.id == id)
        .map(|c| c.bytes)
        .sum();
    println!("{}  {}", cat.name, human(total));
    println!("  {}", cat.description);
    println!();

    match id {
        "flatpak" => print_flatpak(r),
        "containers" => print_containers(r),
        "os" => print_os(r),
        _ => {}
    }

    let folders: Vec<_> = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.scan.folders)
        .filter(|f| f.category == id)
        .collect();
    if !folders.is_empty() {
        let limit = if all { usize::MAX } else { 15 };
        println!("  Largest folders");
        for f in folders.iter().take(limit) {
            let label = if f.loose_files {
                format!("{} (files directly here)", f.path.display())
            } else {
                f.path.display().to_string()
            };
            println!("    {:>10}  {}", human(f.bytes), label);
        }
        if folders.len() > limit {
            println!("    … {} more (--all)", folders.len() - limit);
        }
        println!();
    }

    let prefix = match id {
        "flatpak" | "flatpak-data" => "flatpak-",
        "containers" => "container-",
        "caches" => "user-caches",
        "trash" => "empty-trash",
        "logs" => "journal-",
        _ => "\0",
    };
    let related: Vec<Suggestion> = r
        .suggestions
        .iter()
        .filter(|s| s.kind.starts_with(prefix))
        .cloned()
        .collect();
    if !related.is_empty() {
        println!("  Could be freed");
        print_suggestions(&related, true);
        println!();
    }

    if !r.privileged {
        println!("Tip: add --root for complete numbers.");
    }
}

fn print_flatpak(r: &Report) {
    let Some(fp) = &r.flatpak else { return };
    for inst in &fp.installations {
        let apps: Vec<_> = inst
            .refs
            .iter()
            .filter(|x| x.kind == gigamap_core::flatpak::RefKind::App)
            .collect();
        let runtimes: Vec<_> = inst
            .refs
            .iter()
            .filter(|x| x.kind == gigamap_core::flatpak::RefKind::Runtime)
            .collect();
        println!(
            "  Installation: {}  ({} apps, {} runtimes)",
            inst.name,
            apps.len(),
            runtimes.len()
        );
        println!(
            "    {:<52} {:>10} {:>10}  used by",
            "Runtime", "size", "own"
        );
        for x in runtimes.iter().filter(|x| x.bytes >= 1 << 20) {
            let users = if x.used_by.is_empty() {
                "nothing".to_string()
            } else if x.used_by.len() <= 2 {
                x.used_by.iter().cloned().collect::<Vec<_>>().join(", ")
            } else {
                format!("{} apps", x.used_by.len())
            };
            let pin = if x.pinned { " (pinned)" } else { "" };
            println!(
                "    {:<52} {:>10} {:>10}  {users}{pin}",
                short(&format!("{}//{}", x.id, x.branch), 52),
                human(x.bytes),
                human(x.exclusive_bytes)
            );
        }
        println!();
        println!("    {:<52} {:>10} {:>10}", "Largest apps", "size", "own");
        for x in apps.iter().take(10) {
            println!(
                "    {:<52} {:>10} {:>10}",
                short(&x.id, 52),
                human(x.bytes),
                human(x.exclusive_bytes)
            );
        }
        println!();
    }
    println!(
        "  \"own\" is what removing it would free: files not shared with other apps or runtimes."
    );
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
            "  (incomplete: run as root)"
        };
        println!("  Store: {}  {}{partial}", s.owner, human(s.bytes));
        if !s.containers.is_empty() {
            println!(
                "    {:<28} {:<10} {:>10}  image",
                "Container", "kind", "size"
            );
            for x in &s.containers {
                let kind = match x.kind {
                    ContainerKind::Distrobox => "distrobox",
                    ContainerKind::Toolbox => "toolbox",
                    ContainerKind::Plain => "container",
                };
                println!(
                    "    {:<28} {:<10} {:>10}  {}",
                    short(&x.name, 28),
                    kind,
                    match (x.complete, x.bytes) {
                        (true, b) => human(b),
                        (false, 0) => "needs root".into(),
                        (false, b) => format!("≥ {}", human(b)),
                    },
                    x.image.as_deref().unwrap_or("?")
                );
            }
            println!();
        }
        if !s.images.is_empty() {
            println!("    {:<44} {:>10} {:>10}  used by", "Image", "size", "own");
            for i in &s.images {
                let used = if i.used_by.is_empty() {
                    "nothing".to_string()
                } else {
                    i.used_by.join(", ")
                };
                println!(
                    "    {:<44} {:>10} {:>10}  {used}",
                    short(&i.display_name(), 44),
                    human(i.bytes),
                    human(i.unique_bytes)
                );
            }
            println!();
        }
    }
    println!(
        "  Distroboxes and toolboxes are your environments, so they're never suggested for cleanup."
    );
    println!();
}

fn print_os(r: &Report) {
    let Some(deps) = &r.deployments else { return };
    for d in deps {
        println!(
            "  {} {}{}{}",
            if d.booted { "●" } else { "○" },
            d.version.as_deref().unwrap_or(&d.id),
            if d.pinned { "  (pinned)" } else { "" },
            if d.staged { "  (staged)" } else { "" },
        );
        if let Some(img) = &d.image {
            println!("      {img}");
        }
        if !d.layered_packages.is_empty() {
            for line in wrap(&d.layered_packages.join(" "), 66) {
                println!("      {line}");
            }
        }
    }
    println!();
}
