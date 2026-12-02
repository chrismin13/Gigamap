//! Cleanup actions: a closed set of typed operations, each of which can be
//! planned (dry run) and applied.
//!
//! Safety rules:
//! - `apply` always re-plans from the action against the current system and
//!   re-validates every target; a plan is never taken from the caller.
//! - Names coming from callers (users, cache entries, app ids, refs, image
//!   ids) are only used to pick among things found on the system, never
//!   joined into paths unchecked.
//! - Actions on a user's own files run *as that user*, so a root process
//!   never deletes inside a home folder. Only system-wide actions need root.
//! - Changes go through each system's own tool where one exists.
//! - Personal data (things a user made or set up) goes to the trash instead
//!   of being deleted, so it can be restored; caches and logs are deleted.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::appcaches;
use crate::containers;
use crate::coredumps;
use crate::devcaches::{self, DevTool};
use crate::docker;
use crate::du;
use crate::flatpak::{self, RefKind};
use crate::host::Host;
use crate::mounts;
use crate::ostree;
use crate::remove;
use crate::steam;
use crate::suggest::Risk;
use crate::trash;
use crate::users::{self, User};
use crate::vms;

const MIB: u64 = 1 << 20;

/// Entries in ~/.cache that hold state for apps and services that are
/// running right now (sockets, session helpers), not regenerable caches.
/// Clearing "all caches" leaves these alone.
const LIVE_CACHE_ENTRIES: &[&str] = &[
    ".dbus-proxy",
    "doc", // Flatpak document portal: the user's real files, shared with apps
    ".flatpak",
    ".flatpak-helper",
    "flatpak",
    "dconf",
    "ibus",
    "gvfsd",
    "keyring",
    "kioexec",
];

/// Which Flatpak installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    System,
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Action {
    /// Delete the contents of a user's ~/.cache (or only the named entries).
    ClearCache {
        user: String,
        entries: Option<Vec<String>>,
    },
    /// Permanently delete everything in a user's trash.
    EmptyTrash { user: String },
    /// Move ~/.var/app/<id> folders of Flatpak apps that aren't installed to
    /// the user's trash.
    RemoveAppData { user: String, app_ids: Vec<String> },
    /// Trim the systemd journal to `keep_bytes`.
    VacuumJournal { keep_bytes: u64 },
    /// Uninstall Flatpak runtimes that no installed app needs to run.
    FlatpakRemoveRuntimes {
        installation: Scope,
        refs: Vec<String>,
    },
    /// Remove container images no container uses.
    RemoveImages {
        owner: String,
        image_ids: Vec<String>,
    },
    /// Remove older system versions (`rpm-ostree cleanup -r`). Pinned ones
    /// named here (by deployment id) are unpinned first, so they go too.
    RemovePreviousVersions { unpin: Vec<String> },
    /// Empty rpm-ostree's package list cache (`rpm-ostree cleanup -m`).
    ClearUpdateCache,
    /// Remove a leftover `rpmostree/live-apply` ref (with `/sysroot` writable
    /// in a private mount namespace) and prune unreferenced store objects
    /// (`rpm-ostree cleanup -b`).
    RemoveLiveApplyRef,
    /// Delete btrfs snapshots on filesystem `fs` (its UUID), each named by
    /// its subvolume UUID. Snapper's go through snapper.
    DeleteSnapshots { fs: String, snapshots: Vec<String> },
    /// Delete Steam's shader caches in every library folder of a user's
    /// Steam (or only those of the given app ids). Refused while Steam runs.
    ClearShaderCache {
        user: String,
        app_ids: Option<Vec<String>>,
    },
    /// Clear one developer tool's download/build cache, with the tool's own
    /// command when it's installed.
    ClearDevCache { user: String, tool: DevTool },
    /// Remove Docker images no container uses (`owner` "root" is the
    /// system-wide Docker, otherwise that user's rootless one).
    DockerRemoveImages {
        owner: String,
        image_ids: Vec<String>,
    },
    /// Delete Docker's unused build cache (`docker builder prune`).
    DockerPruneBuildCache { owner: String },
    /// Move a user's virtual machine disk images no VM uses to their trash.
    TrashVmImages { user: String, paths: Vec<PathBuf> },
    /// Delete crash dumps (file names in /var/lib/systemd/coredump).
    RemoveCrashDumps { files: Vec<String> },
    /// Clear web browsers' caches (browser ids or Flatpak app ids).
    ClearBrowserCaches { user: String, browsers: Vec<String> },
    /// Hand back empty space reserved for file contents on btrfs filesystem
    /// `fs` (its UUID) with a filtered balance (see [`crate::balance`]).
    Balance { fs: String },
    /// Store each group of identical files of a user's once (see
    /// [`crate::duplicates`]): the kernel shares only byte-identical data,
    /// and nothing is deleted.
    DedupeFiles {
        user: String,
        groups: Vec<Vec<PathBuf>>,
    },
}

/// Who has to run an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    Root,
    User(String),
}

impl Action {
    pub fn runner(&self) -> Runner {
        match self {
            Action::ClearCache { user, .. }
            | Action::EmptyTrash { user }
            | Action::RemoveAppData { user, .. }
            | Action::ClearShaderCache { user, .. }
            | Action::ClearDevCache { user, .. }
            | Action::TrashVmImages { user, .. }
            | Action::ClearBrowserCaches { user, .. }
            | Action::DedupeFiles { user, .. } => Runner::User(user.clone()),
            Action::VacuumJournal { .. }
            | Action::RemovePreviousVersions { .. }
            | Action::ClearUpdateCache
            | Action::RemoveLiveApplyRef
            | Action::DeleteSnapshots { .. }
            | Action::RemoveCrashDumps { .. }
            | Action::Balance { .. } => Runner::Root,
            Action::FlatpakRemoveRuntimes { installation, .. } => match installation {
                Scope::System => Runner::Root,
                Scope::User(u) => Runner::User(u.clone()),
            },
            Action::RemoveImages { owner, .. } if owner == "root" => Runner::Root,
            Action::RemoveImages { owner, .. } => Runner::User(owner.clone()),
            Action::DockerRemoveImages { owner, .. } | Action::DockerPruneBuildCache { owner }
                if owner == "root" =>
            {
                Runner::Root
            }
            Action::DockerRemoveImages { owner, .. } | Action::DockerPruneBuildCache { owner } => {
                Runner::User(owner.clone())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Step {
    /// Delete everything inside a directory, keeping the directory.
    RemoveContents(PathBuf),
    /// Delete a directory tree or file.
    RemoveTree(PathBuf),
    /// Delete a directory tree whose folders are write-protected (Go's
    /// module cache), making each writable first.
    RemoveReadOnlyTree(PathBuf),
    /// Run a command (argv).
    Run(Vec<String>),
    /// Run a command in a private mount namespace with `/sysroot` remounted
    /// read-write, leaving `/sysroot` read-only for the rest of the system.
    RunWithWritableSysroot(Vec<String>),
    /// Move a file or folder to the trash of the user running the action.
    Trash(PathBuf),
    /// Make identical `copies` share the storage of `keep` (FIDEDUPERANGE).
    Dedupe { keep: PathBuf, copies: Vec<PathBuf> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub label: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub action: Action,
    pub title: String,
    pub risk: Risk,
    pub runner: Runner,
    /// Estimated bytes freed right away.
    pub bytes: u64,
    /// Estimated bytes moved to the trash: freed only once it's emptied.
    #[serde(default)]
    pub trash_bytes: u64,
    pub items: Vec<PlanItem>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub step: Step,
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub plan: Plan,
    pub results: Vec<StepResult>,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.results.iter().all(|r| r.ok)
    }
}

/// A single path component a caller may name: no separators, no `.`/`..`.
fn valid_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\0')
}

fn find_user(host: &Host, name: &str) -> Result<User> {
    users::users(host)
        .into_iter()
        .find(|u| u.name == name)
        .with_context(|| format!("no such user: {name}"))
}

fn size(host: &Host, p: &Path) -> u64 {
    du::usage(&host.path(p), 1).bytes
}

/// Work out exactly what an action would do right now. Read-only.
pub fn plan(host: &Host, action: &Action) -> Result<Plan> {
    let mut items = Vec::new();
    let mut steps = Vec::new();
    // Set when freeing everything together differs from the sum of items.
    let mut together = None;
    let (title, risk) = match action {
        Action::ClearCache { user, entries } => {
            let u = find_user(host, user)?;
            let dir = u.home.join(".cache");
            let names: Vec<String> = match entries {
                // Developer tools' and browsers' caches have their own
                // actions (the browsers' first checks the browser is closed).
                None => list_names(host, &dir)
                    .into_iter()
                    .filter(|n| {
                        !LIVE_CACHE_ENTRIES.contains(&n.as_str())
                            && !appcaches::is_browser_cache_entry(n)
                    })
                    .filter(|n| !devcaches::dot_cache_entries().any(|d| d == n))
                    .collect(),
                Some(e) => {
                    if let Some(bad) = e.iter().find(|n| !valid_name(n)) {
                        bail!("invalid cache entry name: {bad:?}");
                    }
                    let present = list_names(host, &dir);
                    e.iter().filter(|n| present.contains(n)).cloned().collect()
                }
            };
            // Anything mounted here (another disk, a bind mount, a FUSE
            // filesystem like the document portal) isn't cache: leave it out.
            let here = mounts::place(&host.path(&dir)).ok();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| here.is_some() && mounts::place(&host.path(&dir.join(n))).ok() == here)
                .collect();
            for n in names {
                let p = dir.join(&n);
                items.push(PlanItem {
                    bytes: size(host, &p),
                    label: p.display().to_string(),
                });
                steps.push(Step::RemoveTree(p));
            }
            (format!("Clear {user}'s app caches"), Risk::Safe)
        }
        Action::EmptyTrash { user } => {
            let u = find_user(host, user)?;
            let trash = u.home.join(".local/share/Trash");
            for sub in ["files", "info", "expunged"] {
                let p = trash.join(sub);
                if host.path(&p).is_dir() {
                    let bytes = size(host, &p);
                    if bytes > 0 {
                        items.push(PlanItem {
                            label: p.display().to_string(),
                            bytes,
                        });
                    }
                    steps.push(Step::RemoveContents(p));
                }
            }
            (format!("Empty {user}'s trash"), Risk::Caution)
        }
        Action::RemoveAppData { user, app_ids } => {
            let u = find_user(host, user)?;
            if let Some(bad) = app_ids.iter().find(|n| !valid_name(n)) {
                bail!("invalid app id: {bad:?}");
            }
            let fp = flatpak::analyze(host, std::slice::from_ref(&u));
            let installed: Vec<&str> = fp
                .installations
                .iter()
                .flat_map(|i| &i.refs)
                .filter(|r| r.kind == RefKind::App)
                .map(|r| r.id.as_str())
                .collect();
            for id in app_ids {
                if installed.contains(&id.as_str()) {
                    bail!("{id} is installed; its data is in use");
                }
                let p = u.home.join(".var/app").join(id);
                if !host.path(&p).exists() {
                    continue;
                }
                items.push(PlanItem {
                    bytes: size(host, &p),
                    label: p.display().to_string(),
                });
                steps.push(Step::Trash(p));
            }
            (
                format!("Move {user}'s data from uninstalled apps to the trash"),
                Risk::Caution,
            )
        }
        Action::VacuumJournal { keep_bytes } => {
            if *keep_bytes < 64 * MIB {
                bail!("refusing to keep less than 64 MiB of logs");
            }
            let journal = Path::new("/var/log/journal");
            let current = size(host, journal);
            if current > *keep_bytes {
                items.push(PlanItem {
                    label: format!(
                        "older entries of {} (keeping the newest {})",
                        journal.display(),
                        crate::report::human(*keep_bytes)
                    ),
                    bytes: current - keep_bytes,
                });
                steps.push(Step::Run(vec![
                    "journalctl".into(),
                    format!("--vacuum-size={}M", keep_bytes / MIB),
                ]));
            }
            ("Trim old system logs".into(), Risk::Safe)
        }
        Action::FlatpakRemoveRuntimes { installation, refs } => {
            let users = match installation {
                Scope::System => Vec::new(),
                Scope::User(u) => vec![find_user(host, u)?],
            };
            let fp = flatpak::analyze(host, &users);
            let inst = fp
                .installations
                .iter()
                .find(|i| match installation {
                    Scope::System => i.user.is_none(),
                    Scope::User(u) => i.user.as_deref() == Some(u.as_str()),
                })
                .context("Flatpak installation not found")?;
            let mut chosen = Vec::new();
            for want in refs {
                let r = inst
                    .refs
                    .iter()
                    .find(|r| &r.full_ref() == want)
                    .with_context(|| format!("{want} is not installed"))?;
                if r.kind != RefKind::Runtime {
                    bail!("{want} is an app; only runtimes can be removed here");
                }
                if !r.used_by.is_empty() {
                    bail!(
                        "{want} is needed by {}",
                        r.used_by.iter().cloned().collect::<Vec<_>>().join(", ")
                    );
                }
                items.push(PlanItem {
                    label: want.clone(),
                    bytes: r.exclusive_bytes,
                });
                chosen.push(want.clone());
            }
            if !chosen.is_empty() {
                let mut argv = vec![
                    "flatpak".to_string(),
                    "uninstall".into(),
                    match installation {
                        Scope::System => "--system".into(),
                        Scope::User(_) => "--user".into(),
                    },
                    "--noninteractive".into(),
                    "-y".into(),
                ];
                argv.extend(chosen);
                steps.push(Step::Run(argv));
            }
            (
                match installation {
                    Scope::System => "Remove unneeded app runtimes (installed for everyone)".into(),
                    Scope::User(u) => {
                        format!("Remove unneeded app runtimes (installed just for {u})")
                    }
                },
                Risk::Caution,
            )
        }
        Action::RemoveImages { owner, image_ids } => {
            let users: Vec<User> = if owner == "root" {
                Vec::new()
            } else {
                vec![find_user(host, owner)?]
            };
            let c = containers::analyze(host, &users);
            let store = c
                .stores
                .iter()
                .find(|s| &s.owner == owner)
                .with_context(|| format!("no container storage for {owner}"))?;
            let mut chosen = Vec::new();
            for id in image_ids {
                let img = store
                    .images
                    .iter()
                    .find(|i| &i.id == id)
                    .with_context(|| format!("no image {id}"))?;
                if !img.used_by.is_empty() {
                    bail!(
                        "{} is used by {}",
                        img.display_name(),
                        img.used_by.join(", ")
                    );
                }
                items.push(PlanItem {
                    label: img.display_name(),
                    bytes: img.unique_bytes,
                });
                chosen.push(id.clone());
            }
            if !chosen.is_empty() {
                let mut argv = vec!["podman".to_string(), "rmi".into()];
                argv.extend(chosen);
                steps.push(Step::Run(argv));
            }
            (
                format!("Remove unused container images ({owner}'s)"),
                Risk::Caution,
            )
        }
        Action::RemovePreviousVersions { unpin } => {
            let mut deps =
                ostree::deployments().context("no system versions found (needs rpm-ostree)")?;
            let (targets, argvs) = ostree::removal_steps(&deps, unpin)?;
            let storage = ostree::analyze(host, &mut deps);
            let mut each = 0;
            for &i in &targets {
                let d = &deps[i];
                let bytes = d.size.as_ref().map_or(0, |s| s.exclusive_bytes);
                each += bytes;
                items.push(PlanItem {
                    label: format!(
                        "system version {}{}",
                        d.name(),
                        if d.pinned { " (unpinned first)" } else { "" }
                    ),
                    bytes,
                });
            }
            let (main, boot) = storage.frees(&targets);
            if main > each {
                items.push(PlanItem {
                    label: "files only these versions share".into(),
                    bytes: main - each,
                });
            }
            if boot > 0 {
                items.push(PlanItem {
                    label: "their start-up files on /boot".into(),
                    bytes: boot,
                });
            }
            steps.extend(argvs.into_iter().map(Step::Run));
            (
                "Remove previous system versions (no way back until the next update)".into(),
                Risk::Caution,
            )
        }
        Action::ClearUpdateCache => {
            if ostree::deployments().is_none() {
                bail!("rpm-ostree isn't available");
            }
            let dir = Path::new(ostree::UPDATE_CACHE);
            let bytes = size(host, dir);
            if bytes > 0 {
                items.push(PlanItem {
                    label: dir.display().to_string(),
                    bytes,
                });
                steps.push(Step::Run(vec![
                    "rpm-ostree".into(),
                    "cleanup".into(),
                    "-m".into(),
                ]));
            }
            ("Clear saved package lists".into(), Risk::Safe)
        }
        Action::RemoveLiveApplyRef => {
            let mut deps =
                ostree::deployments().context("no system versions found (needs rpm-ostree)")?;
            if let Some((ref_bytes, unused_bytes)) =
                ostree::check_live_apply_removal(host, &mut deps)?
            {
                items.push(PlanItem {
                    label: format!("{} (in {})", ostree::LIVE_APPLY_REF, ostree::REPO),
                    bytes: ref_bytes,
                });
                if unused_bytes > 0 {
                    items.push(PlanItem {
                        label: format!("unreferenced objects in {}", ostree::REPO),
                        bytes: unused_bytes,
                    });
                }
                steps.push(Step::RunWithWritableSysroot(vec![
                    "ostree".into(),
                    "refs".into(),
                    format!("--repo={}", ostree::REPO),
                    "--delete".into(),
                    ostree::LIVE_APPLY_REF.into(),
                ]));
                steps.push(Step::Run(vec![
                    "rpm-ostree".into(),
                    "cleanup".into(),
                    "-b".into(),
                ]));
            }
            (
                "Remove leftover live-change system files".into(),
                Risk::Caution,
            )
        }
        Action::DeleteSnapshots { fs, snapshots } => {
            let (i, s, t) = crate::snapshots::plan_delete(host, fs, snapshots)?;
            (items, steps, together) = (i, s, Some(t));
            ("Delete selected snapshots".into(), Risk::Caution)
        }
        Action::ClearShaderCache { user, app_ids } => {
            let u = find_user(host, user)?;
            let title = steam::plan_clear_shader_cache(
                host,
                &u,
                app_ids.as_deref(),
                &mut items,
                &mut steps,
            )?;
            (title, Risk::Safe)
        }
        Action::ClearDevCache { user, tool } => {
            let u = find_user(host, user)?;
            let title = devcaches::plan_clear(host, &u, *tool, &mut items, &mut steps)?;
            (title, Risk::Safe)
        }
        Action::DockerRemoveImages { owner, image_ids } => {
            docker::plan_remove_images(host, owner, image_ids, &mut items, &mut steps)?;
            (
                format!("Remove unused Docker images ({owner}'s)"),
                Risk::Caution,
            )
        }
        Action::DockerPruneBuildCache { owner } => {
            docker::plan_prune_build_cache(host, owner, &mut items, &mut steps)?;
            (
                format!("Clear Docker's build cache ({owner}'s)"),
                Risk::Safe,
            )
        }
        Action::TrashVmImages { user, paths } => {
            let u = find_user(host, user)?;
            vms::plan_trash(host, &u, paths, &mut items, &mut steps)?;
            (
                format!("Move {user}'s unused virtual machine disks to the trash"),
                Risk::Caution,
            )
        }
        Action::RemoveCrashDumps { files } => {
            coredumps::plan_remove(host, files, &mut items, &mut steps)?;
            ("Delete crash dumps".into(), Risk::Safe)
        }
        Action::ClearBrowserCaches { user, browsers } => {
            let u = find_user(host, user)?;
            appcaches::plan_clear_browsers(host, &u, browsers, &mut items, &mut steps)?;
            (format!("Clear {user}'s web browser caches"), Risk::Safe)
        }
        Action::Balance { fs } => {
            let title = crate::balance::plan(host, fs, &mut items, &mut steps)?;
            // Nothing is deleted: the items say how much comes back.
            together = Some(0);
            (title, Risk::Safe)
        }
        Action::DedupeFiles { user, groups } => {
            let u = find_user(host, user)?;
            crate::duplicates::plan_dedupe(host, &u, groups, &mut items, &mut steps)?;
            (format!("Store {user}'s identical files once"), Risk::Safe)
        }
    };
    // An action either deletes or moves to the trash, never a mix.
    let total = together.unwrap_or_else(|| items.iter().map(|i| i.bytes).sum());
    let to_trash = steps.iter().any(|s| matches!(s, Step::Trash(_)));
    Ok(Plan {
        runner: action.runner(),
        action: action.clone(),
        title,
        risk,
        bytes: if to_trash { 0 } else { total },
        trash_bytes: if to_trash { total } else { 0 },
        items,
        steps,
    })
}

fn list_names(host: &Host, dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(host.path(dir))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Check this process is allowed to run the action.
pub fn check_runner(host: &Host, runner: &Runner) -> Result<()> {
    let euid = rustix::process::geteuid();
    match runner {
        Runner::Root if !euid.is_root() => bail!("this action needs root"),
        Runner::Root => Ok(()),
        Runner::User(name) => {
            let u = find_user(host, name)?;
            if euid.as_raw() != u.uid {
                bail!("this action must run as {name}, who owns the files");
            }
            Ok(())
        }
    }
}

/// Re-plan the action against the current system and carry it out.
pub fn apply(host: &Host, action: &Action) -> Result<Outcome> {
    if let Action::Balance { .. } = action {
        let never = std::sync::atomic::AtomicBool::new(false);
        return crate::balance::apply(host, action, |_| {}, &never);
    }
    let plan = plan(host, action)?;
    check_runner(host, &plan.runner)?;
    let results = plan
        .steps
        .iter()
        .map(|step| {
            let r = run_step(host, step);
            StepResult {
                step: step.clone(),
                ok: r.is_ok(),
                message: r.err().map(|e| format!("{e:#}")),
            }
        })
        .collect();
    Ok(Outcome { plan, results })
}

fn run_step(host: &Host, step: &Step) -> Result<()> {
    match step {
        // Neither follows symlinks nor leaves the disk/mount it starts on.
        Step::RemoveContents(dir) => Ok(remove::remove_contents(&host.path(dir))?),
        Step::RemoveTree(p) => Ok(remove::remove_tree(&host.path(p))?),
        Step::RemoveReadOnlyTree(p) => Ok(remove::remove_read_only_tree(&host.path(p))?),
        Step::Trash(p) => trash::put(host, p).map(drop),
        Step::Dedupe { keep, copies } => crate::duplicates::dedupe(host, keep, copies),
        Step::Run(argv) => run_command(argv, None),
        Step::RunWithWritableSysroot(argv) => {
            let remount_flags = sysroot_remount_flags()?;
            run_command(argv, remount_flags)
        }
    }
}

/// Where a root process looks for the system's tools. Not inherited: a
/// `PATH` kept from a user (`sudo -E`, other ways of becoming root) may name
/// folders that user can change.
const ROOT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A command for a cleanup tool, run from `/` so a project's settings
/// (.npmrc, go.mod…) in the current folder don't change what it does. As
/// root it is looked up only in the system's own folders.
pub(crate) fn tool_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir("/");
    if rustix::process::geteuid().is_root() {
        cmd.env("PATH", ROOT_PATH);
    }
    cmd
}

fn run_command(argv: &[String], sysroot_remount_flags: Option<libc::c_ulong>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // Output goes to stderr: in the worker, stdout carries its replies.
    let mut cmd = tool_command(&argv[0]);
    cmd.args(&argv[1..]).stdout(std::io::stderr());
    if let Some(flags) = sysroot_remount_flags {
        // SAFETY: only async-signal-safe syscalls (unshare, mount) with no
        // allocations or locks, running in the forked child before exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWNS) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::mount(
                    c"none".as_ptr(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_SLAVE,
                    std::ptr::null(),
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::mount(
                    std::ptr::null(),
                    c"/sysroot".as_ptr(),
                    std::ptr::null(),
                    flags,
                    std::ptr::null(),
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let status = cmd
        .status()
        .with_context(|| format!("running {}", argv[0]))?;
    if !status.success() {
        bail!("{} exited with {status}", argv.join(" "));
    }
    Ok(())
}

/// If `/sysroot` is mounted read-only, compute the `MS_REMOUNT | MS_BIND`
/// flags that make it writable while keeping its other per-mount options.
fn sysroot_remount_flags() -> Result<Option<libc::c_ulong>> {
    let all_mounts = mounts::read_mounts()?;
    let Some(m) = mounts::mount_of(Path::new("/sysroot"), &all_mounts) else {
        return Ok(None);
    };
    if m.mount_point != Path::new("/sysroot") {
        return Ok(None);
    }
    Ok(mount_rw_flags(&m.options))
}

fn mount_rw_flags(options: &str) -> Option<libc::c_ulong> {
    if !options.split(',').any(|o| o == "ro") {
        return None;
    }
    let mut flags: libc::c_ulong = libc::MS_REMOUNT | libc::MS_BIND;
    for opt in options.split(',') {
        match opt {
            "nosuid" => flags |= libc::MS_NOSUID,
            "nodev" => flags |= libc::MS_NODEV,
            "noexec" => flags |= libc::MS_NOEXEC,
            "sync" => flags |= libc::MS_SYNCHRONOUS,
            "noatime" => flags |= libc::MS_NOATIME,
            "nodiratime" => flags |= libc::MS_NODIRATIME,
            "relatime" => flags |= libc::MS_RELATIME,
            "strictatime" => flags |= libc::MS_STRICTATIME,
            _ => {}
        }
    }
    Some(flags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A fake host root with one user (the current uid) and some files.
    fn fake_host() -> (PathBuf, Host) {
        let root = std::env::temp_dir().join(format!(
            "gigamap-cleanup-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("var/home/tester");
        fs::create_dir_all(root.join("etc")).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        fs::write(
            root.join("etc/passwd"),
            format!("tester:x:{uid}:{uid}::/var/home/tester:/bin/bash\n"),
        )
        .unwrap();
        for d in [
            ".cache/app/x",
            ".cache/pip/wheels",
            ".cache/thumbnails",
            ".cache/mozilla/firefox",
            ".local/share/Trash/files/old",
            ".local/share/Trash/info",
            ".var/app/org.Gone/config",
            "Documents",
        ] {
            fs::create_dir_all(home.join(d)).unwrap();
        }
        fs::write(home.join(".cache/app/x/a.whl"), vec![1u8; 100_000]).unwrap();
        fs::write(home.join(".cache/loose"), b"x").unwrap();
        fs::write(home.join(".local/share/Trash/files/old/f"), b"x").unwrap();
        fs::write(home.join(".local/share/Trash/info/old.trashinfo"), b"x").unwrap();
        fs::write(home.join("Documents/keep.txt"), b"precious").unwrap();
        // A symlink inside the cache pointing at real data must not be followed.
        symlink(home.join("Documents"), home.join(".cache/link-to-docs")).unwrap();
        symlink(
            home.join("Documents"),
            home.join(".cache/app/x/nested-link"),
        )
        .unwrap();
        (root.clone(), Host::new(root))
    }

    fn me() -> String {
        "tester".into()
    }

    #[test]
    fn clear_cache_removes_entries_but_not_symlink_targets() {
        let (root, host) = fake_host();
        let home = root.join("var/home/tester");
        let action = Action::ClearCache {
            user: me(),
            entries: None,
        };
        let p = plan(&host, &action).unwrap();
        // app, link-to-docs, loose, thumbnails; pip has its own action, and
        // the browser's cache its own cleanup that checks it's closed.
        assert_eq!(p.steps.len(), 4);
        assert!(p.bytes >= 100_000);
        let out = apply(&host, &action).unwrap();
        assert!(out.ok(), "{:?}", out.results);
        assert_eq!(
            list_names(&host, Path::new("/var/home/tester/.cache")),
            ["mozilla", "pip"]
        );
        assert_eq!(
            fs::read(home.join("Documents/keep.txt")).unwrap(),
            b"precious"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn named_cache_entries_are_validated() {
        let (root, host) = fake_host();
        for bad in ["..", "../Documents", "a/b", ""] {
            let a = Action::ClearCache {
                user: me(),
                entries: Some(vec![bad.into()]),
            };
            assert!(plan(&host, &a).is_err(), "{bad:?} accepted");
        }
        let a = Action::ClearCache {
            user: me(),
            entries: Some(vec!["app".into(), "missing".into()]),
        };
        let p = plan(&host, &a).unwrap();
        assert_eq!(p.steps.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mount_rw_flags_preserves_options_and_skips_rw() {
        assert_eq!(mount_rw_flags("rw,relatime"), None);
        assert_eq!(
            mount_rw_flags("ro,relatime,nosuid,nodev"),
            Some(
                libc::MS_REMOUNT
                    | libc::MS_BIND
                    | libc::MS_RELATIME
                    | libc::MS_NOSUID
                    | libc::MS_NODEV
            )
        );
    }
}
