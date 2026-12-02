//! "Report a problem": text to paste into a GitHub issue, made from the
//! report and Gigamap's recent error messages. Nothing is sent anywhere: the
//! user reads it, edits it if they like, and pastes or attaches it
//! themselves.
//!
//! Recent errors are kept in a small log (`errors.jsonl` in
//! `$XDG_STATE_HOME/gigamap`, the last [`KEEP`] messages) that the CLI and
//! the app add to with [`record_error`]. Inside the Flatpak the app's log is
//! in its own data folder.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::report::{Report, human};

/// Where to open a new issue.
pub const ISSUES_URL: &str = "https://github.com/chrismin13/Gigamap/issues/new";

/// GitHub refuses issue text longer than this many characters.
pub const MAX_ISSUE_CHARS: usize = 65_536;

/// How many recent error messages the log keeps.
pub const KEEP: usize = 20;

/// Longest error message kept (longer ones are cut).
const MAX_MESSAGE: usize = 2000;

/// Plain description of what the problem report contains, to show before
/// the user copies or saves it.
pub const WHAT_IS_INCLUDED: &str = "The problem report contains: Gigamap's version; your \
    system's name and version and its kernel version; your disks' sizes and how much each \
    kind of thing uses; Gigamap's findings and cleanup suggestions; and Gigamap's recent \
    error messages. The full report (attached or included at the end) also lists user names \
    and home folder locations, and the names, paths and sizes of what uses space: apps, \
    system versions, snapshots, containers, games, caches, virtual machine disks, crash \
    reports and big folders. It never contains what's inside your files. Nothing is sent \
    anywhere: read it, remove anything you'd rather not share, then paste or attach it \
    yourself.";

/// One error message Gigamap showed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggedError {
    /// Seconds since 1970.
    pub time: i64,
    /// Gigamap version that showed it.
    pub version: String,
    /// What was being done, e.g. `gigamap clean os-previous --apply`.
    pub context: String,
    pub message: String,
}

/// The error log's location.
pub fn errors_path() -> PathBuf {
    let state = match std::env::var_os("XDG_STATE_HOME") {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
        _ => std::env::var_os("HOME")
            .map_or_else(|| PathBuf::from("/"), PathBuf::from)
            .join(".local/state"),
    };
    state.join("gigamap/errors.jsonl")
}

/// Remember an error message for the next problem report. Best effort:
/// failing to write the log never matters to the caller.
pub fn record_error(context: &str, message: &str) {
    let _ = record_error_in(&errors_path(), context, message);
}

fn record_error_in(path: &Path, context: &str, full: &str) -> Result<()> {
    let mut message: String = full.chars().take(MAX_MESSAGE).collect();
    if message.len() < full.len() {
        message.push('…');
    }
    let mut all = read_errors(path);
    all.push(LoggedError {
        time: now(),
        version: env!("CARGO_PKG_VERSION").into(),
        context: context.chars().take(MAX_MESSAGE).collect(),
        message,
    });
    let start = all.len().saturating_sub(KEEP);
    let mut text = String::new();
    for e in &all[start..] {
        text.push_str(&serde_json::to_string(e)?);
        text.push('\n');
    }
    let dir = path.parent().context("no parent folder")?;
    fs::create_dir_all(dir)?;
    // Via a temporary file, so a crash never leaves half a log.
    let tmp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The last [`KEEP`] error messages, oldest first.
pub fn recent_errors() -> Vec<LoggedError> {
    read_errors(&errors_path())
}

fn read_errors(path: &Path) -> Vec<LoggedError> {
    let text = crate::host::read_text(path).unwrap_or_default();
    let all: Vec<LoggedError> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let start = all.len().saturating_sub(KEEP);
    all[start..].to_vec()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The system Gigamap runs on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemInfo {
    pub gigamap_version: String,
    /// e.g. `Bazzite 45.20261125 (Kinoite)`.
    pub os: String,
    pub kernel: String,
    /// The app runs inside a Flatpak sandbox.
    pub flatpak: bool,
    /// System versions are managed by rpm-ostree (an "atomic" system).
    pub rpm_ostree: bool,
}

pub fn system_info(host: &Host) -> SystemInfo {
    let os_release = [
        host.path(Path::new("/etc/os-release")),
        host.path(Path::new("/usr/lib/os-release")),
        // What a Flatpak sandbox shows of the host's.
        PathBuf::from("/run/host/os-release"),
    ]
    .iter()
    .find_map(|p| crate::host::read_text(p).ok())
    .unwrap_or_default();
    let field = |k: &str| {
        os_release.lines().find_map(|l| {
            let v = l.strip_prefix(k)?.strip_prefix('=')?;
            Some(v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        })
    };
    let os = match (field("NAME"), field("VERSION")) {
        (Some(n), Some(v)) => format!("{n} {v}"),
        (Some(n), None) => n,
        _ => field("PRETTY_NAME").unwrap_or_else(|| "unknown".into()),
    };
    SystemInfo {
        gigamap_version: env!("CARGO_PKG_VERSION").into(),
        os,
        kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".into()),
        flatpak: crate::sandbox::in_flatpak(),
        rpm_ostree: host.path(Path::new("/run/ostree-booted")).exists(),
    }
}

/// Text for a GitHub issue.
#[derive(Debug, Clone)]
pub struct ProblemReport {
    /// What to paste into the issue: a short summary, the recent errors and,
    /// if it fits, the full report.
    pub text: String,
    /// The full report as JSON, to attach as a file when it didn't fit.
    pub full_report: Option<String>,
    /// Whether `full_report` is part of `text`.
    pub full_report_included: bool,
}

/// Put together the text for an issue from `report` (if one could be made)
/// and the recent `errors`.
pub fn gather(info: &SystemInfo, report: Option<&Report>, errors: &[LoggedError]) -> ProblemReport {
    let mut t = String::new();
    t.push_str("### What happened\n\n<!-- What did you do, what did you expect, and what happened instead? -->\n\n\n");
    t.push_str("### System\n\n");
    t.push_str(&format!(
        "- Gigamap {}{}\n- {}{}\n- Kernel {}\n",
        info.gigamap_version,
        if info.flatpak { " (Flatpak)" } else { "" },
        info.os,
        if info.rpm_ostree {
            " (atomic, rpm-ostree)"
        } else {
            ""
        },
        info.kernel
    ));
    if let Some(r) = report {
        t.push_str(&format!(
            "- Report made {}\n",
            if r.privileged {
                "as administrator (exact sizes)"
            } else {
                "as a normal user"
            }
        ));
        summarize(&mut t, r);
    } else {
        t.push_str("- No report could be made (see the errors below)\n");
    }
    t.push_str("\n### Recent errors\n\n");
    if errors.is_empty() {
        t.push_str("None recorded.\n");
    } else {
        t.push_str("```\n");
        for e in errors {
            t.push_str(&format!(
                "{} (v{}) {}: {}\n",
                crate::snapshots::format_time(e.time),
                e.version,
                e.context,
                e.message.replace("```", "'''")
            ));
        }
        t.push_str("```\n");
    }
    let full_report = report.and_then(|r| serde_json::to_string_pretty(r).ok());
    let mut included = false;
    if let Some(json) = &full_report {
        let block = format!(
            "\n<details><summary>Full report (JSON)</summary>\n\n```json\n{json}\n```\n</details>\n"
        );
        if t.chars().count() + block.chars().count() <= MAX_ISSUE_CHARS {
            t.push_str(&block);
            included = true;
        } else {
            t.push_str(
                "\nThe full report is too long to paste here; attach it to the issue as a file \
                 (`gigamap report --json > gigamap-report.json`).\n",
            );
        }
    }
    ProblemReport {
        text: t,
        full_report,
        full_report_included: included,
    }
}

/// Disks, what uses them and findings, in a few lines.
fn summarize(t: &mut String, r: &Report) {
    t.push_str("\n### Disks\n\n");
    for f in &r.filesystems {
        t.push_str(&format!(
            "- {} {} at {}: {} used of {}, about {} free\n",
            f.fs_type,
            f.name(),
            f.mount_point.display(),
            human(f.used),
            human(f.size),
            human(f.free_estimate)
        ));
        if let Some(b) = &f.breakdown {
            for c in &b.categories {
                t.push_str(&format!("  - {}: {}\n", c.name, human(c.bytes)));
            }
            if b.unaccounted != 0 {
                t.push_str(&format!(
                    "  - not found by the scan: {}{}\n",
                    if b.unaccounted < 0 { "-" } else { "" },
                    human(b.unaccounted.unsigned_abs())
                ));
            }
        }
        if let Some(e) = &f.sample_error {
            t.push_str(&format!("  - exact sizes failed: {e}\n"));
        }
    }
    let findings: Vec<_> = r
        .findings
        .iter()
        .chain(r.filesystems.iter().flat_map(|f| &f.findings))
        .collect();
    if !findings.is_empty() {
        t.push_str("\n### Findings\n\n");
        for f in findings {
            t.push_str(&format!("- {:?}: {}\n", f.severity, f.title));
        }
    }
    if !r.suggestions.is_empty() {
        t.push_str("\n### Could be freed\n\n");
        for s in &r.suggestions {
            t.push_str(&format!("- {}: {}\n", s.kind, human(s.bytes)));
        }
    }
}

/// Copy `text` to the clipboard with the desktop's own tool (`wl-copy` on
/// Wayland, `xclip` or `xsel` on X11). Returns the tool used.
pub fn copy_to_clipboard(text: &str) -> Result<&'static str> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    let tools: &[(&str, &[&str], bool)] = &[
        ("wl-copy", &[], wayland),
        ("xclip", &["-selection", "clipboard"], x11),
        ("xsel", &["--clipboard", "--input"], x11),
    ];
    for &(tool, args, usable) in tools {
        if !usable {
            continue;
        }
        // These keep running in the background to hand out the text, so
        // their output isn't waited for.
        let Ok(mut child) = Command::new(tool)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        if child.wait()?.success() {
            return Ok(tool);
        }
    }
    bail!("no clipboard tool found (install wl-clipboard on Wayland, or xclip on X11)")
}
