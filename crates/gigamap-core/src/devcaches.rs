//! Developer tools' download and build caches (cargo, npm, pip, go…).
//!
//! These live in the home folder (some inside ~/.cache), so their space
//! already counts toward "Your files" or "Caches"; this names them. Entries
//! in ~/.cache that belong to a tool here are left out of the general "App
//! caches" cleanup so nothing is offered twice.
//!
//! Cleaning uses the tool's own command when it's installed (it knows about
//! locks and its own layout), otherwise deletes the folders, always as the
//! user who owns them.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, PlanItem, Step};
use crate::du;
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;

/// Where Homebrew on Linux ("Linuxbrew") lives.
const BREW_PREFIX: &str = "/home/linuxbrew/.linuxbrew";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevTool {
    Cargo,
    Npm,
    Pnpm,
    Bun,
    Pip,
    Uv,
    GoModules,
    GoBuild,
    Homebrew,
}

impl DevTool {
    pub const ALL: [DevTool; 9] = [
        DevTool::Cargo,
        DevTool::Npm,
        DevTool::Pnpm,
        DevTool::Bun,
        DevTool::Pip,
        DevTool::Uv,
        DevTool::GoModules,
        DevTool::GoBuild,
        DevTool::Homebrew,
    ];

    /// Stable id, used in `gigamap clean dev-<id>`.
    pub fn id(self) -> &'static str {
        match self {
            DevTool::Cargo => "cargo",
            DevTool::Npm => "npm",
            DevTool::Pnpm => "pnpm",
            DevTool::Bun => "bun",
            DevTool::Pip => "pip",
            DevTool::Uv => "uv",
            DevTool::GoModules => "go-modules",
            DevTool::GoBuild => "go-build",
            DevTool::Homebrew => "homebrew",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            DevTool::Cargo => "Rust (cargo) downloaded packages",
            DevTool::Npm => "npm package downloads",
            DevTool::Pnpm => "pnpm package store",
            DevTool::Bun => "Bun package downloads",
            DevTool::Pip => "Python (pip) downloads",
            DevTool::Uv => "Python (uv) cache",
            DevTool::GoModules => "Go downloaded modules",
            DevTool::GoBuild => "Go build cache",
            DevTool::Homebrew => "Homebrew downloads and old versions",
        }
    }

    /// Folders it uses, relative to the home folder. Never the tools
    /// themselves (e.g. ~/.cargo/bin).
    pub fn paths(self) -> &'static [&'static str] {
        match self {
            DevTool::Cargo => &[
                ".cargo/registry/cache",
                ".cargo/registry/src",
                ".cargo/git/db",
                ".cargo/git/checkouts",
            ],
            DevTool::Npm => &[".npm/_cacache"],
            DevTool::Pnpm => &[".local/share/pnpm/store", ".cache/pnpm"],
            DevTool::Bun => &[".bun/install/cache", ".cache/.bun/install/cache"],
            DevTool::Pip => &[".cache/pip"],
            DevTool::Uv => &[".cache/uv"],
            DevTool::GoModules => &["go/pkg/mod"],
            DevTool::GoBuild => &[".cache/go-build"],
            DevTool::Homebrew => &[".cache/Homebrew"],
        }
    }

    /// The tool's own clean command: program, places to look for it besides
    /// PATH (relative to home, or absolute), arguments.
    fn command(
        self,
    ) -> Option<(
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    )> {
        Some(match self {
            // No stable built-in command.
            DevTool::Cargo => return None,
            // `bun pm cache rm` only runs inside a project; it just deletes
            // the folder anyway.
            DevTool::Bun => return None,
            DevTool::Npm => (&["npm"], &[], &["cache", "clean", "--force"]),
            DevTool::Pnpm => (&["pnpm"], &[".local/share/pnpm"], &["store", "prune"]),
            DevTool::Pip => (&["pip", "pip3"], &[], &["cache", "purge"]),
            DevTool::Uv => (&["uv"], &[".local/bin", ".cargo/bin"], &["cache", "clean"]),
            DevTool::GoModules => (&["go"], &["/usr/local/go/bin"], &["clean", "-modcache"]),
            DevTool::GoBuild => (&["go"], &["/usr/local/go/bin"], &["clean", "-cache"]),
            DevTool::Homebrew => (&["brew"], &[], &["cleanup", "--prune=all"]),
        })
    }

    /// What cleaning means for this tool, in plain words.
    pub fn detail(self) -> &'static str {
        match self {
            DevTool::Cargo => {
                "Source code of Rust libraries that cargo downloaded to build your projects. Cargo downloads them again when a project needs them. Your installed programs (~/.cargo/bin) are kept."
            }
            DevTool::Npm => {
                "JavaScript packages npm keeps so installs are faster. npm downloads them again when needed."
            }
            DevTool::Pnpm => {
                "Packages pnpm shares between your projects. With pnpm installed, only packages no project uses anymore are removed (`pnpm store prune`); otherwise the whole store goes and pnpm downloads packages again when needed. Projects already set up keep working."
            }
            DevTool::Bun => {
                "JavaScript packages Bun keeps so installs are faster. Bun downloads them again when needed."
            }
            DevTool::Pip => {
                "Python packages pip downloaded or built. pip downloads them again when needed."
            }
            DevTool::Uv => {
                "Python packages and Python versions uv downloaded. uv downloads them again when needed."
            }
            DevTool::GoModules => {
                "Go libraries downloaded to build your projects. Go downloads them again when needed."
            }
            DevTool::GoBuild => {
                "Compiled pieces Go keeps to make builds faster. The next build takes longer."
            }
            DevTool::Homebrew => {
                "Downloaded installers and older versions of tools you installed with brew (`brew cleanup`). The current versions stay installed."
            }
        }
    }
}

/// ~/.cache entries that belong to a developer tool. The general cache
/// cleanup leaves these to their own named actions.
pub fn dot_cache_entries() -> impl Iterator<Item = &'static str> {
    DevTool::ALL
        .into_iter()
        .flat_map(|t| t.paths())
        .filter_map(|p| p.strip_prefix(".cache/")?.split('/').next())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevCache {
    pub user: String,
    pub tool: DevTool,
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
    /// What deleting it would free: files hard-linked elsewhere (pnpm links
    /// its store into projects) aren't counted.
    pub exclusive_bytes: u64,
    pub files: u64,
    /// The tool's clean command, when it's installed.
    pub command: Option<Vec<String>>,
    /// How many of the first `paths` the command cleans; the rest are
    /// deleted.
    pub command_paths: usize,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevCachesReport {
    pub caches: Vec<DevCache>,
}

pub fn analyze(host: &Host, users: &[User]) -> DevCachesReport {
    let pairs: Vec<(&User, DevTool)> = users
        .iter()
        .flat_map(|u| DevTool::ALL.into_iter().map(move |t| (u, t)))
        .collect();
    let mut caches: Vec<DevCache> = pairs
        .into_par_iter()
        .filter_map(|(u, t)| measure(host, u, t))
        .collect();
    caches.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    DevCachesReport { caches }
}

fn measure(host: &Host, u: &User, tool: DevTool) -> Option<DevCache> {
    let mut paths = existing(host, u, tool);
    let command = command(host, u, tool);
    // The tool's command cleans its usual folder (the first); any other is
    // deleted. `brew cleanup` also removes old versions, which only it may
    // touch.
    let mut command_paths =
        usize::from(command.is_some() && paths.first() == Some(&u.home.join(tool.paths()[0])));
    if tool == DevTool::Homebrew && command.is_some() {
        paths.extend(brew_old_versions(host));
        command_paths = paths.len();
    }
    if paths.is_empty() {
        return None;
    }
    let mut c = DevCache {
        user: u.name.clone(),
        tool,
        bytes: 0,
        exclusive_bytes: 0,
        files: 0,
        command: command.filter(|_| command_paths > 0),
        command_paths,
        paths: Vec::new(),
        exact: None,
    };
    for p in paths {
        let usage = du::usage(&host.path(&p), 1);
        c.bytes += usage.bytes;
        c.exclusive_bytes += usage.exclusive_bytes;
        c.files += usage.files;
        c.paths.push(p);
    }
    Some(c)
}

/// Installed Homebrew versions that aren't the current one (what
/// `opt/<name>` points to) and aren't pinned: `brew cleanup` removes them.
fn brew_old_versions(host: &Host) -> Vec<PathBuf> {
    let prefix = Path::new(BREW_PREFIX);
    let cellar = prefix.join("Cellar");
    let mut out = Vec::new();
    for name in list_dir(host, &cellar) {
        if host
            .path(&prefix.join("var/homebrew/pinned").join(&name))
            .exists()
        {
            continue;
        }
        // No current version known: leave it alone.
        let Ok(current) = fs::read_link(host.path(&prefix.join("opt").join(&name))) else {
            continue;
        };
        let Some(current) = current.file_name() else {
            continue;
        };
        for v in list_dir(host, &cellar.join(&name)) {
            if v.as_str() != current {
                out.push(cellar.join(&name).join(v));
            }
        }
    }
    out
}

fn list_dir(host: &Host, dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(host.path(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

/// The tool's folders that exist as real folders (not links) in the home.
fn existing(host: &Host, u: &User, tool: DevTool) -> Vec<PathBuf> {
    tool.paths()
        .iter()
        .map(|rel| u.home.join(rel))
        .filter(|p| fs::symlink_metadata(host.path(p)).is_ok_and(|m| m.is_dir()))
        .collect()
}

/// The tool's clean command for this user, if the tool is installed.
fn command(host: &Host, u: &User, tool: DevTool) -> Option<Vec<String>> {
    let (programs, extra_dirs, args) = tool.command()?;
    // A tool cleans the caches of the home it runs in; that's only the
    // measured one when we see the host directly.
    if host.path(Path::new("/")) != Path::new("/") {
        return None;
    }
    let bin = if tool == DevTool::Homebrew {
        // Only the owner of the Homebrew folder can run brew cleanup.
        let prefix = host.path(Path::new(BREW_PREFIX));
        let owner = fs::metadata(&prefix).ok()?.uid();
        let brew = Path::new(BREW_PREFIX).join("bin/brew");
        (owner == u.uid && executable(&host.path(&brew))).then_some(brew)?
    } else {
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .unwrap_or_default();
        let dirs = extra_dirs
            .iter()
            .map(|d| u.home.join(d)) // absolute entries replace the home
            .chain(path_dirs)
            .chain([PathBuf::from("/usr/bin")]);
        let dirs: Vec<PathBuf> = dirs.collect();
        programs.iter().find_map(|prog| {
            dirs.iter()
                .map(|d| d.join(prog))
                .find(|p| p.is_absolute() && executable(&host.path(p)))
        })?
    };
    let mut argv = vec![bin.display().to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    Some(argv)
}

fn executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn suggestions(r: &DevCachesReport) -> Vec<Suggestion> {
    DevTool::ALL
        .into_iter()
        .filter_map(|tool| {
            let caches: Vec<&DevCache> = r.caches.iter().filter(|c| c.tool == tool).collect();
            if caches.is_empty() {
                return None;
            }
            Some(Suggestion {
                kind: format!("dev-{}", tool.id()),
                title: tool.name().into(),
                detail: tool.detail().into(),
                risk: Risk::Safe,
                bytes: caches.iter().map(|c| c.exclusive_bytes).sum(),
                items: caches
                    .iter()
                    .flat_map(|c| &c.paths)
                    .map(|p| p.display().to_string())
                    .collect(),
                actions: caches
                    .iter()
                    .map(|c| Action::ClearDevCache {
                        user: c.user.clone(),
                        tool,
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Plan for [`Action::ClearDevCache`].
pub fn plan_clear(
    host: &Host,
    user: &User,
    tool: DevTool,
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<String> {
    let title = format!("Clear {}'s {}", user.name, tool.name());
    let Some(c) = measure(host, user, tool) else {
        return Ok(title);
    };
    for p in &c.paths {
        items.push(PlanItem {
            label: p.display().to_string(),
            bytes: du::usage(&host.path(p), 1).exclusive_bytes,
        });
    }
    if let Some(argv) = c.command {
        steps.push(Step::Run(argv));
    }
    for p in c.paths.into_iter().skip(c.command_paths) {
        steps.push(if tool == DevTool::GoModules {
            // Go makes its downloaded modules read-only.
            Step::RemoveReadOnlyTree(p)
        } else {
            Step::RemoveTree(p)
        });
    }
    Ok(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_touches_installed_tools() {
        for t in DevTool::ALL {
            for p in t.paths() {
                assert!(!p.contains("/bin") && !p.ends_with(".cargo") && !p.is_empty());
            }
        }
        assert_eq!(
            dot_cache_entries().collect::<Vec<_>>(),
            ["pnpm", ".bun", "pip", "uv", "go-build", "Homebrew"]
        );
    }

    /// Only versions `brew cleanup` would remove count: not the current
    /// one, not pinned formulas, not formulas without a current version.
    #[test]
    fn brew_old_versions_skip_current_and_pinned() {
        let root = std::env::temp_dir().join(format!("gigamap-brew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let prefix = root.join(BREW_PREFIX.trim_start_matches('/'));
        for d in [
            "Cellar/a/1",
            "Cellar/a/2",
            "Cellar/b/1",
            "Cellar/b/2",
            "Cellar/c/1",
        ] {
            fs::create_dir_all(prefix.join(d)).unwrap();
        }
        fs::create_dir_all(prefix.join("opt")).unwrap();
        fs::create_dir_all(prefix.join("var/homebrew/pinned")).unwrap();
        std::os::unix::fs::symlink("../Cellar/a/2", prefix.join("opt/a")).unwrap();
        std::os::unix::fs::symlink("../Cellar/b/2", prefix.join("opt/b")).unwrap();
        std::os::unix::fs::symlink("../../../Cellar/b/1", prefix.join("var/homebrew/pinned/b"))
            .unwrap();
        let old = brew_old_versions(&Host::new(&root));
        assert_eq!(old, [Path::new(BREW_PREFIX).join("Cellar/a/1")]);
        fs::remove_dir_all(root).unwrap();
    }

    /// Clearing as the user (fake home, so no tool commands): Go's read-only
    /// module cache goes, installed cargo tools stay.
    #[test]
    fn clears_read_only_go_modules_and_keeps_cargo_bin() {
        use crate::cleanup::{self, Action};
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("gigamap-devcaches-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("var/home/tester");
        let uid = rustix::process::geteuid().as_raw();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(
            root.join("etc/passwd"),
            format!("tester:x:{uid}:{uid}::/var/home/tester:/bin/bash\n"),
        )
        .unwrap();
        let module = home.join("go/pkg/mod/example.com/m@v1.0.0");
        for d in [
            module.join("sub"),
            home.join(".cargo/bin"),
            home.join(".cargo/registry/cache/idx"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(module.join("sub/a.go"), b"package a").unwrap();
        fs::write(home.join(".cargo/bin/tool"), b"keep").unwrap();
        fs::write(home.join(".cargo/registry/cache/idx/x.crate"), b"x").unwrap();
        let ro = |p: &Path| fs::set_permissions(p, fs::Permissions::from_mode(0o555)).unwrap();
        ro(&module.join("sub"));
        ro(&module);

        let host = Host::new(&root);
        for tool in [DevTool::GoModules, DevTool::Cargo] {
            let a = Action::ClearDevCache {
                user: "tester".into(),
                tool,
            };
            let out = cleanup::apply(&host, &a).unwrap();
            assert!(out.ok(), "{:?}", out.results);
            assert!(out.plan.steps.iter().all(|s| !matches!(s, Step::Run(_))));
        }
        assert!(!home.join("go/pkg/mod").exists());
        assert!(home.join("go/pkg").exists());
        assert!(!home.join(".cargo/registry/cache").exists());
        assert_eq!(fs::read(home.join(".cargo/bin/tool")).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
    }
}
