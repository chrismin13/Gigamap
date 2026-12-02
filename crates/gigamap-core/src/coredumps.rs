//! Crash dumps saved by systemd-coredump in `/var/lib/systemd/coredump`.
//!
//! When a program crashes, systemd saves a copy of its memory (a "core
//! dump") so developers can find out why. They're only useful for bug
//! reports. systemd deletes them by itself after a few days (see
//! `systemd-tmpfiles`), but a program that keeps crashing can pile up many.
//! The folder can be listed without root, so sizes are always known;
//! deleting needs root. `coredumpctl` has no delete command, so the files
//! are deleted directly.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, PlanItem, Step};
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;

pub const DIR: &str = "/var/lib/systemd/coredump";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreDump {
    /// File name in [`DIR`].
    pub file: String,
    /// The program that crashed.
    pub program: String,
    /// Who ran it: a user name, or the numeric uid if unknown.
    pub user: String,
    /// When it crashed, seconds since 1970.
    pub time: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoreDumpReport {
    /// Newest first.
    pub dumps: Vec<CoreDump>,
}

impl CoreDumpReport {
    pub fn bytes(&self) -> u64 {
        self.dumps.iter().map(|d| d.bytes).sum()
    }
}

/// `core.<program>.<uid>.<boot id>.<pid>.<microseconds>[.zst|.xz|.lz4]`
fn parse_name(name: &str) -> Option<(String, u32, u64)> {
    let rest = name.strip_prefix("core.")?;
    let mut parts: Vec<&str> = rest.split('.').collect();
    if matches!(parts.last(), Some(&("zst" | "xz" | "lz4"))) {
        parts.pop();
    }
    if parts.len() < 5 {
        return None;
    }
    let usec: u64 = parts.pop()?.parse().ok()?;
    let _pid: u64 = parts.pop()?.parse().ok()?;
    let boot = parts.pop()?;
    if boot.len() != 32 || !boot.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let uid: u32 = parts.pop()?.parse().ok()?;
    Some((parts.join("."), uid, usec / 1_000_000))
}

pub fn analyze(host: &Host, users: &[User]) -> CoreDumpReport {
    let mut dumps: Vec<CoreDump> = fs::read_dir(host.path(Path::new(DIR)))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let md = e.metadata().ok().filter(|m| m.is_file())?;
            let (program, uid, time) = parse_name(&file)?;
            // The real systemd folder is shared with nothing else, but don't
            // trust names of files root didn't make.
            if md.uid() != 0 {
                return None;
            }
            Some(CoreDump {
                program,
                user: users
                    .iter()
                    .find(|u| u.uid == uid)
                    .map_or_else(|| uid.to_string(), |u| u.name.clone()),
                time,
                bytes: md.blocks() * 512,
                file,
            })
        })
        .collect();
    dumps.sort_by(|a, b| b.time.cmp(&a.time));
    CoreDumpReport { dumps }
}

pub fn suggestions(r: &CoreDumpReport) -> Vec<Suggestion> {
    if r.dumps.is_empty() {
        return Vec::new();
    }
    vec![Suggestion {
        kind: "crash-dumps".into(),
        title: format!("{} crash reports", r.dumps.len()),
        detail: "When a program crashes, your system saves a snapshot of its memory (a \
                 \"core dump\") so developers can see what went wrong. They're only needed \
                 if you're reporting that crash as a bug, and your system deletes them by \
                 itself after a few days. (See them with `coredumpctl list`.)"
            .into(),
        risk: Risk::Safe,
        bytes: r.bytes(),
        items: r
            .dumps
            .iter()
            .map(|d| {
                format!(
                    "{} crashed ({}, {})",
                    d.program,
                    d.user,
                    crate::report::human(d.bytes)
                )
            })
            .collect(),
        actions: vec![Action::RemoveCrashDumps {
            files: r.dumps.iter().map(|d| d.file.clone()).collect(),
        }],
    }]
}

/// Plan deleting the named dumps. Each must be a crash dump in [`DIR`] right
/// now; anything else named is refused.
pub fn plan_remove(
    host: &Host,
    files: &[String],
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    let found = analyze(host, &crate::users::users(host));
    for f in files {
        if parse_name(f).is_none() || f.contains('/') {
            bail!("{f:?} isn't a crash dump");
        }
        // Already gone (systemd cleans them up too): nothing to do.
        let Some(d) = found.dumps.iter().find(|d| &d.file == f) else {
            continue;
        };
        items.push(PlanItem {
            label: format!("{} crash dump ({})", d.program, d.user),
            bytes: d.bytes,
        });
        steps.push(Step::RemoveTree(PathBuf::from(DIR).join(f)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dump_names() {
        let n =
            "core.kwin_wayland.1000.ea6ca563a8f945fca97404c52bddecc6.204037.1794742916000000.zst";
        assert_eq!(
            parse_name(n),
            Some(("kwin_wayland".into(), 1000, 1794742916))
        );
        assert_eq!(
            parse_name("core.a.b.0.ea6ca563a8f945fca97404c52bddecc6.1.2")
                .unwrap()
                .0,
            "a.b"
        );
        for bad in [
            "core.x",
            "notcore.a.0.ea6ca563a8f945fca97404c52bddecc6.1.2",
            "core..",
            "..",
        ] {
            assert!(parse_name(bad).is_none(), "{bad}");
        }
    }

    /// Only crash dumps root made, named exactly, are ever deleted.
    #[test]
    fn deletes_only_real_dumps() {
        let root = std::env::temp_dir().join(format!("gigamap-cores-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join(DIR.trim_start_matches('/'));
        fs::create_dir_all(&dir).unwrap();
        let name = "core.x.1000.ea6ca563a8f945fca97404c52bddecc6.1.2.zst";
        fs::write(dir.join(name), b"x").unwrap();
        let host = Host::new(&root);
        let (mut items, mut steps) = (Vec::new(), Vec::new());
        for bad in ["../../../etc/passwd", "x", &format!("{name}/..")] {
            assert!(plan_remove(&host, &[bad.to_string()], &mut items, &mut steps).is_err());
        }
        // Not made by root (as in this test, unless run as root): left alone.
        plan_remove(&host, &[name.to_string()], &mut items, &mut steps).unwrap();
        assert_eq!(steps.is_empty(), !rustix::process::geteuid().is_root());
        fs::remove_dir_all(root).unwrap();
    }
}
