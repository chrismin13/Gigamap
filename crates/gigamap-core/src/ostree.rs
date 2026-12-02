//! System versions ("deployments"): the list from `rpm-ostree status --json`,
//! and how much disk each one takes, measured from the ostree repository.
//!
//! Atomic systems keep each installed version of the OS as a complete,
//! read-only file tree. Versions share every unchanged file, so a version's
//! "size" is mostly shared; what matters is what removing it would free.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cleanup::Action;
use crate::du;
use crate::host::Host;
use crate::ostree_repo::{self, Csum, RepoUsage};
use crate::report::{Finding, Severity, human};
use crate::suggest::{Risk, Suggestion};
use crate::volumes::Volume;

pub const REPO: &str = "/sysroot/ostree/repo";
/// rpm-ostree's cache of package lists, emptied by `rpm-ostree cleanup -m`.
pub const UPDATE_CACHE: &str = "/var/cache/rpm-ostree";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deployment {
    pub id: String,
    pub version: Option<String>,
    /// Container image the deployment was built from, if any.
    pub image: Option<String>,
    pub booted: bool,
    pub pinned: bool,
    pub staged: bool,
    /// Packages the user asked to layer on top of the image.
    pub layered_packages: Vec<String>,
    /// Unix timestamp of the deployment's commit.
    pub timestamp: Option<i64>,
    /// Position in the list (what `ostree admin pin` calls the index).
    pub index: usize,
    pub osname: String,
    /// The commit this version runs.
    pub checksum: String,
    /// The image's commit before layered packages were added, if different.
    pub base_checksum: Option<String>,
    pub serial: u32,
    /// Disk usage, when it was measured.
    pub size: Option<VersionSize>,
    /// Exact on-disk usage and what removing it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
}

impl Deployment {
    pub fn name(&self) -> &str {
        self.version.as_deref().unwrap_or(&self.id)
    }

    /// Folder the version is unpacked into, as a host path.
    pub fn dir(&self) -> PathBuf {
        PathBuf::from(format!(
            "/sysroot/ostree/deploy/{}/deploy/{}.{}",
            self.osname, self.checksum, self.serial
        ))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VersionSize {
    /// Everything this version uses, including files shared with others.
    pub bytes: u64,
    /// What removing just this version would free on the main disk: system
    /// files no other version (or anything else) uses, plus its own copy of
    /// the settings folder (/etc) and file index (composefs image).
    pub exclusive_bytes: u64,
    /// Of `exclusive_bytes`, what lives outside the shared store
    /// (/etc copy, composefs image).
    pub local_bytes: u64,
    /// Kernel and start-up files on /boot. `None` if it has none yet (an
    /// update that applies on restart) or /boot couldn't be read.
    pub boot_bytes: Option<u64>,
    /// Whether another version uses the same /boot files.
    pub boot_shared: bool,
}

/// Something besides the installed versions that keeps stored data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holder {
    /// The ostree ref (`remote:branch` for downloads from a remote).
    pub reference: String,
    /// What it is, in plain words.
    pub what: String,
    /// Stored data only it keeps.
    pub exclusive_bytes: u64,
    /// Left behind by mistake: nothing will remove it by itself.
    pub leftover: bool,
}

/// The store that holds every system version.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OsStorage {
    /// Everything in the store (`/sysroot/ostree/repo/objects`).
    pub repo_bytes: u64,
    /// Stored data no installed version uses: downloads for updates not yet
    /// installed, live-applied changes, leftovers.
    pub other_bytes: u64,
    /// Of `other_bytes`, what nothing uses at all (removed by the next
    /// cleanup or update).
    pub unused_bytes: u64,
    /// References other than the installed versions that keep stored data.
    pub holders: Vec<Holder>,
    /// rpm-ostree's package list cache (`/var/cache/rpm-ostree`).
    pub update_cache_bytes: u64,
    /// Why version sizes couldn't be measured.
    pub error: Option<String>,
    /// Group `i` is deployment `i`; the last group is every other reference.
    #[serde(skip)]
    usage: RepoUsage,
    /// Per deployment: own files outside the store, and /boot folder + size.
    #[serde(skip)]
    local: Vec<u64>,
    #[serde(skip)]
    boot: Vec<Option<(String, u64)>>,
}

impl OsStorage {
    /// Group bitmask of the ostree repo object at `rel` (relative to
    /// `repo/objects/`, e.g. `ab/cdef….file`). Bit `i` = deployment `i`, higher
    /// bits = non-version holders.
    pub(crate) fn object_mask(&self, rel: &Path) -> Option<u64> {
        if self.error.is_some() || self.local.is_empty() {
            return None;
        }
        self.usage.object_mask(rel)
    }

    /// True if per-object usage details were measured in this process.
    pub(crate) fn has_details(&self) -> bool {
        self.error.is_none() && !self.local.is_empty()
    }

    /// Folder with the version's file index (composefs image), as a host path.
    pub(crate) fn backing_dir(d: &Deployment) -> PathBuf {
        PathBuf::from(format!(
            "/sysroot/ostree/deploy/{}/backing/{}.{}",
            d.osname, d.checksum, d.serial
        ))
    }

    /// What removing the deployments at `indexes` together would free:
    /// (main disk, /boot). Only known in the process that measured it (the
    /// details aren't sent over the worker protocol); zero elsewhere.
    pub fn frees(&self, indexes: &[usize]) -> (u64, u64) {
        if self.error.is_some() || indexes.iter().any(|i| *i >= self.local.len().min(64)) {
            return (0, 0);
        }
        let set = indexes.iter().fold(0u64, |m, i| m | 1 << i);
        let main = self.usage.frees(set) + indexes.iter().map(|i| self.local[*i]).sum::<u64>();
        let mut boot = 0;
        let mut seen = Vec::new();
        for i in indexes {
            let Some((dir, bytes)) = &self.boot[*i] else {
                continue;
            };
            let others_use =
                self.boot.iter().enumerate().any(|(j, b)| {
                    !indexes.contains(&j) && b.as_ref().is_some_and(|(d, _)| d == dir)
                });
            if !others_use && !seen.contains(dir) {
                seen.push(dir.clone());
                boot += bytes;
            }
        }
        (main, boot)
    }
}

/// `None` if rpm-ostree isn't available (not an rpm-ostree system).
pub fn deployments() -> Option<Vec<Deployment>> {
    let out = Command::new("rpm-ostree")
        .args(["status", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_status(&serde_json::from_slice(&out.stdout).ok()?)
}

fn parse_status(v: &Value) -> Option<Vec<Deployment>> {
    let str_of = |d: &Value, k: &str| d.get(k).and_then(Value::as_str).map(str::to_owned);
    let bool_of = |d: &Value, k: &str| d.get(k).and_then(Value::as_bool).unwrap_or(false);
    Some(
        v.get("deployments")?
            .as_array()?
            .iter()
            .enumerate()
            .map(|(index, d)| {
                let checksum = str_of(d, "checksum").unwrap_or_default();
                Deployment {
                    id: str_of(d, "id").unwrap_or_default(),
                    version: str_of(d, "version"),
                    image: str_of(d, "container-image-reference"),
                    booted: bool_of(d, "booted"),
                    pinned: bool_of(d, "pinned"),
                    staged: bool_of(d, "staged"),
                    layered_packages: d
                        .get("requested-packages")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| p.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    timestamp: d.get("timestamp").and_then(Value::as_i64),
                    index,
                    osname: str_of(d, "osname").unwrap_or_default(),
                    base_checksum: str_of(d, "base-checksum").filter(|b| *b != checksum),
                    checksum,
                    serial: d.get("serial").and_then(Value::as_u64).unwrap_or(0) as u32,
                    size: None,
                    exact: None,
                }
            })
            .collect(),
    )
}

/// Versions that `rpm-ostree cleanup -r` removes, as indexes: every one
/// after the running version, of the same OS, that isn't pinned. Pinned ones
/// named in `unpin` (by id) count as unpinned. Empty if nothing is running
/// from this list (e.g. inspecting from a container).
pub fn rollback_targets(deps: &[Deployment], unpin: &[String]) -> Vec<usize> {
    let Some(booted) = deps.iter().position(|d| d.booted) else {
        return Vec::new();
    };
    let os = &deps[booted].osname;
    deps.iter()
        .enumerate()
        .skip(booted + 1)
        .filter(|(_, d)| &d.osname == os && (!d.pinned || unpin.contains(&d.id)))
        .map(|(i, _)| i)
        .collect()
}

/// Older versions kept on purpose (pinned), which `cleanup -r` leaves alone.
pub fn pinned_old(deps: &[Deployment]) -> Vec<usize> {
    let Some(booted) = deps.iter().position(|d| d.booted) else {
        return Vec::new();
    };
    let os = &deps[booted].osname;
    deps.iter()
        .enumerate()
        .skip(booted + 1)
        .filter(|(_, d)| &d.osname == os && d.pinned)
        .map(|(i, _)| i)
        .collect()
}

/// Check a request to remove previous versions (unpinning `unpin` first)
/// against the current list, and work out the commands and which versions
/// go. Refuses anything but pinned, older versions of the running system.
pub fn removal_steps(
    deps: &[Deployment],
    unpin: &[String],
) -> Result<(Vec<usize>, Vec<Vec<String>>)> {
    let booted = deps
        .iter()
        .position(|d| d.booted)
        .context("not running from any of the installed system versions")?;
    let mut steps = Vec::new();
    for id in unpin {
        let d = deps
            .iter()
            .find(|d| &d.id == id)
            .with_context(|| format!("no system version {id}"))?;
        if !d.pinned {
            bail!("{} is not pinned", d.name());
        }
        if d.index <= booted || d.osname != deps[booted].osname {
            bail!("{} is not an older version of the running system", d.name());
        }
        steps.push(vec![
            "ostree".into(),
            "admin".into(),
            "pin".into(),
            "--unpin".into(),
            d.index.to_string(),
        ]);
    }
    let targets = rollback_targets(deps, unpin);
    if targets.is_empty() {
        steps.clear();
    } else {
        steps.push(vec!["rpm-ostree".into(), "cleanup".into(), "-r".into()]);
    }
    Ok((targets, steps))
}

fn csum(s: &str) -> Option<Csum> {
    ostree_repo::parse_csum(s)
}

/// Measure every version and the store they share, filling in each
/// deployment's `size`.
pub fn analyze(host: &Host, deps: &mut [Deployment]) -> OsStorage {
    let update_cache_bytes = du::usage(&host.path(Path::new(UPDATE_CACHE)), 1).bytes;
    let repo = host.path(Path::new(REPO));
    if deps.len() >= 64 {
        return OsStorage {
            update_cache_bytes,
            error: Some("too many system versions to measure".into()),
            ..Default::default()
        };
    }
    let mut groups: Vec<Vec<Csum>> = deps
        .iter()
        .map(|d| {
            std::iter::once(&d.checksum)
                .chain(&d.base_checksum)
                .filter_map(|c| csum(c))
                .collect()
        })
        .collect();
    let deployed: Vec<Csum> = groups.iter().flatten().copied().collect();
    // Refs that go away along with the versions that need them are left out;
    // anything else keeps its objects whatever happens to the versions. Each
    // holder (the package cache counts as one) gets its own group while they
    // fit; the rest share the last one.
    let all_refs = ostree_repo::refs(&repo);
    let mut other: Vec<(String, Vec<Csum>)> = Vec::new();
    for (name, c) in &all_refs {
        if goes_with_versions(name, c, &deployed) {
            continue;
        }
        let holder = if name.starts_with(PKG_PREFIX) {
            PKG_CACHE
        } else {
            name
        };
        match other.iter_mut().find(|(n, _)| n == holder) {
            Some((_, cs)) => cs.push(*c),
            None => other.push((holder.to_owned(), vec![*c])),
        }
    }
    other.sort();
    let room = 64usize.saturating_sub(deps.len());
    let count = other.len();
    let mut holder_names: Vec<String> = Vec::new();
    for (i, (name, commits)) in other.into_iter().enumerate() {
        if i + 1 < room || count <= room {
            holder_names.push(name);
            groups.push(commits);
        } else if i + 1 == room {
            holder_names.push(format!("{} other references", count - i));
            groups.push(commits);
        } else {
            groups.last_mut().expect("pushed above").extend(commits);
        }
    }

    // Container-based systems also keep each image's layers under their own
    // refs, for as long as an installed version or downloaded image lists
    // them. They belong with whatever lists them; unlisted ones are dropped
    // at the next update or cleanup.
    let blobs: HashMap<&str, Csum> = all_refs
        .iter()
        .filter(|(name, _)| name.starts_with(BLOB_PREFIX))
        .map(|(name, c)| (name.as_str(), *c))
        .collect();
    if !blobs.is_empty() {
        for g in &mut groups {
            let layers: Vec<Csum> = g
                .iter()
                .flat_map(|c| image_layers(&repo, c))
                .filter_map(|r| blobs.get(r.as_str()).copied())
                .collect();
            g.extend(layers);
            g.sort();
            g.dedup();
        }
    }

    let usage = match ostree_repo::usage(&repo, &groups) {
        Ok(u) => u,
        Err(e) => {
            return OsStorage {
                update_cache_bytes,
                error: Some(format!("{e:#}")),
                ..Default::default()
            };
        }
    };
    let local: Vec<u64> = deps.iter().map(|d| local_bytes(host, d)).collect();
    let boot = boot_dirs(host, deps);
    let versions_mask = (0..deps.len()).fold(0u64, |m, i| m | 1 << i);
    let live_stale = live_apply_is_stale(host, deps);
    let holders = holder_names
        .into_iter()
        .enumerate()
        .map(|(i, reference)| Holder {
            what: describe_ref(&reference, live_stale),
            exclusive_bytes: usage.frees(1 << (deps.len() + i)),
            leftover: live_stale && LIVE_REFS.contains(&reference.as_str()),
            reference,
        })
        .collect();
    let storage = OsStorage {
        repo_bytes: usage.total_bytes,
        other_bytes: usage
            .by_mask
            .iter()
            .filter(|(m, _)| m & versions_mask == 0)
            .map(|(_, b)| b)
            .sum(),
        unused_bytes: usage.unused(),
        holders,
        update_cache_bytes,
        error: None,
        usage,
        local,
        boot,
    };
    for (i, d) in deps.iter_mut().enumerate() {
        let (exclusive, boot) = storage.frees(&[i]);
        let boot_entry = &storage.boot[i];
        d.size = Some(VersionSize {
            bytes: storage.usage.used_by(i) + storage.local[i],
            exclusive_bytes: exclusive,
            local_bytes: storage.local[i],
            boot_bytes: boot_entry.as_ref().map(|(_, b)| *b),
            boot_shared: boot_entry.is_some() && boot == 0,
        });
    }
    storage
}

/// Refs rpm-ostree drops along with the versions that use them: deployment
/// refs, base-image refs, container layers (counted with the versions that
/// list them), and container images that are deployed.
fn goes_with_versions(name: &str, c: &Csum, deployed: &[Csum]) -> bool {
    let is_deploy_ref = name.strip_prefix("ostree/").is_some_and(|r| {
        r.split('/').count() == 3 && r.split('/').all(|p| p.parse::<u32>().is_ok())
    });
    is_deploy_ref
        || name.starts_with("rpmostree/base/")
        || name.starts_with(BLOB_PREFIX)
        || (name.starts_with("ostree/container/image/") && deployed.contains(c))
}

const BLOB_PREFIX: &str = "ostree/container/blob/";
/// rpm-ostree's package cache: one ref per unpacked package.
const PKG_PREFIX: &str = "rpmostree/pkg/";
const PKG_CACHE: &str = "rpmostree/pkg/*";

/// Refs of the layers a container image commit is made of, from the image
/// manifest stored in its metadata (ostree-ext names each layer's ref after
/// its digest, with `:` escaped).
fn image_layers(repo: &Path, c: &Csum) -> Vec<String> {
    let manifest = ostree_repo::commit_string(repo, c, "ostree.manifest")
        .and_then(|m| serde_json::from_str::<Value>(&m).ok());
    let Some(layers) = manifest.as_ref().and_then(|m| m["layers"].as_array()) else {
        return Vec::new();
    };
    layers
        .iter()
        .filter_map(|l| l["digest"].as_str())
        .map(|d| format!("{BLOB_PREFIX}{}", d.replace(':', "_3A_")))
        .collect()
}

pub const LIVE_APPLY_REF: &str = "rpmostree/live-apply";
const LIVE_REFS: [&str; 2] = [LIVE_APPLY_REF, "rpmostree/live-apply-inprogress"];

/// rpm-ostree keeps changes applied without restarting (`apply-live`) under
/// a ref, and marks the running version as live-changed in /run. If the mark
/// is gone, the ref is a leftover that rpm-ostree doesn't remove by itself.
pub fn live_apply_is_stale(host: &Host, deps: &[Deployment]) -> bool {
    deps.iter().find(|d| d.booted).is_some_and(|d| {
        !host
            .path(Path::new(&format!(
                "/run/ostree/deployment-state/{}.{}/rpmostree-is-live.stamp",
                d.checksum, d.serial
            )))
            .exists()
    })
}

/// Check whether removing the leftover `rpmostree/live-apply` ref is safe and
/// needed right now, and return the bytes it keeps (plus any already-unused
/// store bytes that `rpm-ostree cleanup -b` also prunes).
pub fn check_live_apply_removal(
    host: &Host,
    deps: &mut [Deployment],
) -> Result<Option<(u64, u64)>> {
    let booted = deps
        .iter()
        .find(|d| d.booted)
        .context("not running from any of the installed system versions")?;
    let stamp = host.path(Path::new(&format!(
        "/run/ostree/deployment-state/{}.{}/rpmostree-is-live.stamp",
        booted.checksum, booted.serial
    )));
    if stamp.exists() {
        bail!("the running system has live-applied changes; refusing to remove {LIVE_APPLY_REF}");
    }
    let repo = host.path(Path::new(REPO));
    let has_ref = ostree_repo::refs(&repo)
        .iter()
        .any(|(name, _)| name == LIVE_APPLY_REF);
    if !has_ref {
        return Ok(None);
    }
    let storage = analyze(host, deps);
    if let Some(e) = storage.error {
        bail!("can't measure {REPO}: {e}");
    }
    let ref_bytes = storage
        .holders
        .iter()
        .find(|h| h.reference == LIVE_APPLY_REF && h.leftover)
        .map_or(0, |h| h.exclusive_bytes);
    Ok(Some((ref_bytes, storage.unused_bytes)))
}

fn describe_ref(name: &str, live_stale: bool) -> String {
    if LIVE_REFS.contains(&name) {
        if live_stale {
            "left over from changes applied without restarting (apply-live) to an earlier \
             version; rpm-ostree doesn't remove it by itself"
                .into()
        } else {
            "changes applied to the running system without restarting (apply-live)".into()
        }
    } else if name == PKG_CACHE {
        "packages you added on top (and what they need), unpacked once so each update \
         can reuse them; rpm-ostree drops the ones no version uses"
            .into()
    } else if name.starts_with("ostree/container/image/") {
        "a downloaded system image that isn't installed".into()
    } else if let Some((remote, _)) = name.split_once(':') {
        format!("the latest download from {remote}, kept for the next update")
    } else {
        "kept by this name in the store".into()
    }
}

/// Things worth knowing about the store itself.
pub fn findings(storage: &OsStorage) -> Vec<Finding> {
    let mut out = Vec::new();
    let stale: u64 = storage
        .holders
        .iter()
        .filter(|h| h.leftover)
        .map(|h| h.exclusive_bytes)
        .sum();
    if stale >= 512 << 20 {
        out.push(Finding {
            severity: Severity::Info,
            title: format!("{} of old system files kept by a leftover", human(stale)),
            detail: "At some point, changes were applied to your system without restarting \
                     (`rpm-ostree apply-live`). rpm-ostree saved those files under a name it \
                     normally removes later, but this one was left behind, so an old version's \
                     files stay on disk. Your running system doesn't use them, and removing \
                     them is safe (`gigamap clean os-live-apply`). (For experts: it's the \
                     `rpmostree/live-apply` ref in /sysroot/ostree/repo.)"
                .into(),
        });
    }
    out
}

/// A version's own files outside the shared store.
fn local_bytes(host: &Host, d: &Deployment) -> u64 {
    let dir = host.path(&d.dir());
    let backing = host.path(&OsStorage::backing_dir(d));
    [dir.join("etc"), dir.join(".ostree.cfs"), backing]
        .iter()
        .map(|p| du::usage(p, 1).exclusive_bytes)
        .sum()
}

/// Each deployment's folder on /boot (`/boot/ostree/<os>-<bootcsum>`) and
/// its size, from the `/sysroot/ostree/boot.N/<os>/<bootcsum>/<serial>`
/// links ostree keeps for the current boot entries.
fn boot_dirs(host: &Host, deps: &[Deployment]) -> Vec<Option<(String, u64)>> {
    let version = fs::read_link(host.path(Path::new("/boot/loader")))
        .ok()
        .and_then(|t| {
            t.to_string_lossy()
                .strip_prefix("loader.")
                .map(str::to_owned)
        });
    let candidates: Vec<String> = match version {
        Some(v) => vec![v],
        None => vec!["0".into(), "1".into()],
    };
    let mut found: Vec<(String, String)> = Vec::new(); // (deploy dir name, boot dir)
    for v in candidates {
        let base = host.path(Path::new(&format!("/sysroot/ostree/boot.{v}")));
        for os in fs::read_dir(&base).into_iter().flatten().flatten() {
            let osname = os.file_name().to_string_lossy().into_owned();
            for bc in fs::read_dir(os.path()).into_iter().flatten().flatten() {
                let bootcsum = bc.file_name().to_string_lossy().into_owned();
                for link in fs::read_dir(bc.path()).into_iter().flatten().flatten() {
                    if let Some(target) = fs::read_link(link.path())
                        .ok()
                        .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
                    {
                        found.push((target, format!("/boot/ostree/{osname}-{bootcsum}")));
                    }
                }
            }
        }
    }
    deps.iter()
        .map(|d| {
            let name = format!("{}.{}", d.checksum, d.serial);
            let (_, dir) = found.iter().find(|(n, _)| *n == name)?;
            let usage = du::usage(&host.path(Path::new(dir)), 1);
            (usage.files > 0).then(|| (dir.clone(), usage.bytes))
        })
        .collect()
}

/// Cleanup suggestions for system versions and rpm-ostree's caches.
pub fn suggestions(deps: &[Deployment], storage: &OsStorage) -> Vec<Suggestion> {
    let mut out = Vec::new();
    let label = |i: usize| {
        let d = &deps[i];
        let mut s = d.name().to_string();
        if d.pinned {
            s.push_str(" (pinned)");
        }
        let (main, boot) = storage.frees(&[i]);
        s.push_str(&format!(", frees {}", human(main)));
        if boot > 0 {
            s.push_str(&format!(" + {} on /boot", human(boot)));
        }
        s
    };

    let previous = rollback_targets(deps, &[]);
    let (prev_main, _) = storage.frees(&previous);
    if !previous.is_empty() && storage.error.is_none() {
        out.push(Suggestion {
            kind: "os-previous".into(),
            title: if previous.len() == 1 {
                "Previous system version".into()
            } else {
                format!("{} previous system versions", previous.len())
            },
            detail: "After each update your system keeps the version you had before, so you \
                     can go back to it (pick it when your computer starts) if the update \
                     breaks something. Removing it frees space, but until the next update \
                     there's no way back. Only do this if the current version works well. \
                     (Same as `rpm-ostree cleanup -r`.)"
                .into(),
            risk: Risk::Caution,
            bytes: prev_main,
            items: previous.iter().map(|&i| label(i)).collect(),
            actions: vec![Action::RemovePreviousVersions { unpin: Vec::new() }],
        });
    }

    let pinned = pinned_old(deps);
    if !pinned.is_empty() && storage.error.is_none() {
        let all: Vec<usize> = previous.iter().chain(&pinned).copied().collect();
        out.push(Suggestion {
            kind: "os-pinned".into(),
            title: format!("{} older system versions kept on purpose", pinned.len()),
            detail: "These versions are \"pinned\": you (or your system's setup) asked to keep \
                     them, so updates never remove them. They're a way back to a version you \
                     trusted. Removing them unpins them first (`ostree admin pin --unpin`), \
                     then removes all previous versions, including the unpinned one, if any."
                .into(),
            risk: Risk::Caution,
            bytes: storage.frees(&all).0.saturating_sub(prev_main),
            items: pinned.iter().map(|&i| label(i)).collect(),
            actions: vec![Action::RemovePreviousVersions {
                unpin: pinned.iter().map(|&i| deps[i].id.clone()).collect(),
            }],
        });
    }

    if let Some(live) = storage
        .holders
        .iter()
        .find(|h| h.leftover && h.reference == LIVE_APPLY_REF)
        .filter(|h| storage.error.is_none() && h.exclusive_bytes > 0)
    {
        out.push(Suggestion {
            kind: "os-live-apply".into(),
            title: "Leftover live-change system files".into(),
            detail: "At some point, changes were applied to an earlier version of your system \
                     without restarting (`rpm-ostree apply-live`). rpm-ostree saved those files \
                     under a name (`rpmostree/live-apply`) it normally drops later, but left it \
                     behind. Your running system doesn't use them. Removing the leftover \
                     reference and running `rpm-ostree cleanup -b` frees the space without \
                     touching any installed system version."
                .into(),
            risk: Risk::Caution,
            bytes: live.exclusive_bytes,
            items: vec![format!("{LIVE_APPLY_REF} (in {REPO})")],
            actions: vec![Action::RemoveLiveApplyRef],
        });
    }

    if storage.update_cache_bytes > 0 {
        out.push(Suggestion {
            kind: "os-update-cache".into(),
            title: "Saved package lists".into(),
            detail: "Lists of available packages that rpm-ostree keeps so adding packages and \
                     checking for updates is faster. They're downloaded again when needed. \
                     (Same as `rpm-ostree cleanup -m`.)"
                .into(),
            risk: Risk::Safe,
            bytes: storage.update_cache_bytes,
            items: vec![UPDATE_CACHE.into()],
            actions: vec![Action::ClearUpdateCache],
        });
    }
    out
}

/// Warn when /boot is more than 80% full: updates fail when it runs out.
pub fn boot_finding(
    vol: &Volume,
    deps: Option<&[Deployment]>,
    storage: Option<&OsStorage>,
) -> Option<Finding> {
    boot_finding_above(vol, deps, storage, 80.0)
}

/// Like [`boot_finding`], with a custom fill percentage threshold (0–100).
pub fn boot_finding_above(
    vol: &Volume,
    deps: Option<&[Deployment]>,
    storage: Option<&OsStorage>,
    percent: f64,
) -> Option<Finding> {
    if vol.mount_point != Path::new("/boot") {
        return None;
    }
    let usable = vol.used + vol.available;
    let fill = vol.used as f64 / usable.max(1) as f64;
    if fill * 100.0 <= percent {
        return None;
    }
    let mut detail = format!(
        "/boot is a small separate part of your disk ({} in total) that holds the files your \
         computer needs to start up, like the kernel. Each system version you keep has its own \
         set there. If it runs out of space, updates fail to install. ",
        human(vol.size)
    );
    let freed = deps
        .zip(storage)
        .map(|(d, s)| s.frees(&rollback_targets(d, &[])).1)
        .unwrap_or(0);
    if freed > 0 {
        detail.push_str(&format!(
            "Removing the previous system version would free {} there \
             (`gigamap clean os-previous`).",
            human(freed)
        ));
    } else if deps.is_some() {
        detail.push_str(
            "Gigamap found no older system version to remove. Pinned versions (kept on \
             purpose) also keep their files there; check `gigamap inspect os`.",
        );
    } else {
        detail.push_str("Removing old kernels you no longer use makes room.");
    }
    Some(Finding {
        severity: Severity::Warning,
        title: format!(
            "/boot is {:.0}% full ({} free)",
            fill * 100.0,
            human(vol.available)
        ),
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(id: &str, os: &str, booted: bool, pinned: bool) -> Deployment {
        Deployment {
            id: id.into(),
            version: None,
            image: None,
            booted,
            pinned,
            staged: false,
            layered_packages: Vec::new(),
            timestamp: None,
            index: 0,
            osname: os.into(),
            checksum: String::new(),
            base_checksum: None,
            serial: 0,
            size: None,
            exact: None,
        }
    }

    /// Mirrors rpm-ostree's own rule: only versions after the running one,
    /// of the same OS, and not pinned (unless being unpinned).
    #[test]
    fn rollback_targets_match_rpm_ostree() {
        let deps = vec![
            dep("staged", "fedora", false, false),
            dep("booted", "fedora", true, false),
            dep("old", "fedora", false, false),
            dep("kept", "fedora", false, true),
            dep("other-os", "centos", false, false),
        ];
        assert_eq!(rollback_targets(&deps, &[]), vec![2]);
        assert_eq!(rollback_targets(&deps, &["kept".into()]), vec![2, 3]);
        assert_eq!(pinned_old(&deps), vec![3]);
        let not_booted: Vec<_> = deps
            .iter()
            .cloned()
            .map(|mut d| {
                d.booted = false;
                d
            })
            .collect();
        assert!(rollback_targets(&not_booted, &[]).is_empty());
    }

    #[test]
    fn removal_only_unpins_older_pinned_versions() {
        let mut deps = vec![
            dep("staged", "fedora", false, true),
            dep("booted", "fedora", true, true),
            dep("old", "fedora", false, false),
            dep("kept", "fedora", false, true),
            dep("other-os", "centos", false, true),
        ];
        for (i, d) in deps.iter_mut().enumerate() {
            d.index = i;
        }
        for bad in ["staged", "booted", "old", "other-os", "missing"] {
            assert!(
                removal_steps(&deps, &[bad.into()]).is_err(),
                "{bad} accepted"
            );
        }
        let (targets, steps) = removal_steps(&deps, &["kept".into()]).unwrap();
        assert_eq!(targets, vec![2, 3]);
        assert_eq!(steps[0], ["ostree", "admin", "pin", "--unpin", "3"]);
        assert_eq!(steps[1], ["rpm-ostree", "cleanup", "-r"]);
        // Nothing older and unpinned: nothing to run.
        deps.truncate(2);
        assert!(removal_steps(&deps, &[]).unwrap().1.is_empty());
    }

    /// A fake system with a running and a previous version, plus a leftover
    /// live-apply ref sharing a file with the previous one, the previous
    /// version's container layer, an orphaned layer and a package cache
    /// entry. What removing the previous version (and its layer) frees must
    /// match what ostree's prune really frees with the remaining refs in place.
    #[test]
    fn analyze_matches_real_prune() {
        use crate::ostree_repo::test_repo::*;
        use std::os::unix::fs::symlink;
        if !available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("gigamap-sysroot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("sysroot/ostree/repo");
        init(&repo);
        let common = ("usr/lib/common.bin", 3, 300_000);
        let live = ("usr/lib/kept-by-live", 21, 100_000);
        let booted = commit(
            &repo,
            "ostree/0/1/0",
            &[common, ("usr/bin/new", 11, 150_000)],
        );
        let layer = "ostree/container/blob/sha256_3A_aa";
        let manifest = r#"ostree.manifest={"layers":[{"digest":"sha256:aa"}]}"#;
        let old = commit_with(
            &repo,
            "ostree/0/1/1",
            &[common, live, ("usr/bin/old", 7, 200_000)],
            &["--add-metadata-string", manifest],
        );
        // Layers have their own listings: give each a file of its own.
        commit(&repo, layer, &[common, ("usr/share/layer-a", 23, 40_000)]);
        let orphan = "ostree/container/blob/sha256_3A_bb";
        commit(&repo, orphan, &[("usr/share/layer-b", 29, 30_000)]);
        commit(
            &repo,
            "rpmostree/pkg/tool/1.0-1.x86__64",
            &[("usr/bin/tool", 31, 20_000)],
        );
        ostree(
            &repo,
            &[
                "refs",
                "--create=rpmostree/base/0",
                &ostree_repo::hex(&booted),
            ],
        );
        commit(&repo, "rpmostree/live-apply", &[live]);

        let mut deps = vec![
            dep("fedora-new.0", "fedora", true, false),
            dep("fedora-old.1", "fedora", false, false),
        ];
        for (i, (d, c)) in deps.iter_mut().zip([booted, old]).enumerate() {
            d.index = i;
            d.serial = i as u32;
            d.checksum = ostree_repo::hex(&c);
            let etc = root.join(d.dir().strip_prefix("/").unwrap()).join("etc");
            fs::create_dir_all(&etc).unwrap();
            fs::write(etc.join("conf"), vec![1u8; 10_000]).unwrap();
            let bootcsum = format!("bc{i}");
            let boot = root.join(format!("boot/ostree/fedora-{bootcsum}"));
            fs::create_dir_all(&boot).unwrap();
            fs::write(boot.join("vmlinuz"), vec![2u8; 50_000]).unwrap();
            let link = root.join(format!("sysroot/ostree/boot.1/fedora/{bootcsum}"));
            fs::create_dir_all(&link).unwrap();
            symlink(
                format!("../../../deploy/fedora/deploy/{}.{i}", d.checksum),
                link.join(i.to_string()),
            )
            .unwrap();
        }
        symlink("loader.1", root.join("boot/loader")).unwrap();

        let host = Host::new(&root);
        let s = analyze(&host, &mut deps);
        assert_eq!(s.error, None);
        let size = deps[1].size.clone().unwrap();
        assert!(size.local_bytes >= 10_000);
        assert_eq!(
            size.exclusive_bytes - size.local_bytes,
            really_frees(&repo, &["ostree/0/1/1", layer]),
            "previous version frees what prune frees"
        );
        assert_eq!(s.unused_bytes, really_frees(&repo, &[orphan]));
        assert_eq!(s.frees(&[1]).1, size.boot_bytes.unwrap());
        assert!(!size.boot_shared);
        let [h, pkg] = &s.holders[..] else {
            panic!("{:?}", s.holders)
        };
        assert!(h.reference == "rpmostree/live-apply" && h.leftover);
        assert!(pkg.reference == PKG_CACHE && !pkg.leftover);
        assert_eq!(
            pkg.exclusive_bytes,
            really_frees(&repo, &["rpmostree/pkg/tool/1.0-1.x86__64"])
        );
        // The live-apply ref keeps the shared file: removing both frees more.
        let both = really_frees(&repo, &["ostree/0/1/1", layer, "rpmostree/live-apply"]);
        assert!(both >= size.exclusive_bytes - size.local_bytes + 100_000);

        // Stale live-apply ref can be removed; active live-apply (stamp present) is refused.
        let (ref_bytes, unused_bytes) = check_live_apply_removal(&host, &mut deps)
            .unwrap()
            .expect("leftover live-apply ref present");
        assert_eq!(ref_bytes, h.exclusive_bytes);
        assert_eq!(unused_bytes, s.unused_bytes);
        let stamp = root.join(format!(
            "run/ostree/deployment-state/{}.{}/rpmostree-is-live.stamp",
            deps[0].checksum, deps[0].serial
        ));
        fs::create_dir_all(stamp.parent().unwrap()).unwrap();
        fs::write(&stamp, b"").unwrap();
        assert!(check_live_apply_removal(&host, &mut deps).is_err());

        fs::remove_dir_all(&root).unwrap();
    }
}
