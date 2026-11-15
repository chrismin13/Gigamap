use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use gigamap_core::host::Host;
use gigamap_core::report::{self, FsReport, Report, ReportOptions, Severity, human};

#[derive(Parser)]
#[command(
    name = "gigamap",
    version,
    about = "Find out where your disk space went"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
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
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Report { json, no_scan } => {
            let progress = AtomicU64::new(0);
            let done = AtomicBool::new(false);
            let opts = ReportOptions { scan: !no_scan };
            let report = std::thread::scope(|s| {
                if opts.scan && std::io::stderr().is_terminal() {
                    s.spawn(|| show_progress(&progress, &done));
                }
                let r = report::build(&Host::default(), opts, &progress);
                done.store(true, Relaxed);
                r
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report);
            }
        }
    }
    Ok(())
}

fn show_progress(progress: &AtomicU64, done: &AtomicBool) {
    let mut err = std::io::stderr();
    while !done.load(Relaxed) {
        let _ = write!(err, "\r\x1b[2KScanning… {} files", progress.load(Relaxed));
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
        println!("Tip: run as root (sudo gigamap report) to scan every folder.");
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
        println!("  Where it goes");
        for c in b.categories.iter().filter(|c| c.bytes >= 1 << 20) {
            let note = if c.unreadable_dirs > 0 {
                format!("  (+{} unreadable folders)", c.unreadable_dirs)
            } else {
                String::new()
            };
            println!(
                "    {:<28} {:>10}  {}{note}",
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
            "    {:<28} {:>10}  {}",
            meta_label,
            human(f.metadata_on_disk),
            bar(f.metadata_on_disk, f.used)
        );
        if b.unaccounted > 0 {
            println!(
                "    {:<28} {:>10}  {}",
                "Not found by scan",
                human(b.unaccounted as u64),
                bar(b.unaccounted as u64, f.used)
            );
        } else if b.unaccounted < 0 {
            println!(
                "    {:<28} {:>10}  (shared or compressed, counted twice above)",
                "Overlap",
                format!("−{}", human((-b.unaccounted) as u64)),
            );
        }
        println!(
            "    scanned {} files in {:.1}s",
            b.scan.files,
            b.scan.elapsed.as_secs_f64()
        );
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
