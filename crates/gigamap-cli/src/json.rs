//! Machine-readable `--json` output for every CLI command.
//!
//! Every command wraps its JSON object with `"version": VERSION`. Adding new
//! fields keeps the same version; removing or renaming a field, or changing its
//! type, bumps `VERSION`.

use anyhow::Result;
use gigamap_core::appcaches::NamedCache;
use gigamap_core::categories::CATEGORIES;
use gigamap_core::cleanup::{Outcome, Plan};
use gigamap_core::containers::ContainersReport;
use gigamap_core::coredumps::CoreDumpReport;
use gigamap_core::devcaches::DevCachesReport;
use gigamap_core::docker;
use gigamap_core::flatpak::FlatpakReport;
use gigamap_core::history::Growth;
use gigamap_core::ostree::{Deployment, OsStorage};
use gigamap_core::report::Report;
use gigamap_core::scan::FolderUsage;
use gigamap_core::snapshots::SnapshotList;
use gigamap_core::steam::SteamReport;
use gigamap_core::suggest::{Risk, Suggestion};
use gigamap_core::vms::VmReport;
use serde::Serialize;

/// Schema version for all `--json` outputs.
pub const VERSION: u32 = 1;

#[derive(Serialize)]
struct Envelope<T: Serialize> {
    version: u32,
    #[serde(flatten)]
    body: T,
}

pub fn to_string_pretty<T: Serialize>(body: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(&Envelope {
        version: VERSION,
        body,
    })?)
}

pub fn print<T: Serialize>(body: &T) -> Result<()> {
    println!("{}", to_string_pretty(body)?);
    Ok(())
}

/// `gigamap report --json`: the report, plus what grew since last week.
#[derive(Serialize)]
pub struct ReportOutput<'a> {
    #[serde(flatten)]
    pub report: &'a Report,
    /// `null` until there's an earlier report to compare with.
    pub growth: Option<&'a Growth>,
}

#[derive(Serialize)]
pub struct CategoryInfo<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub description: &'a str,
}

#[derive(Serialize)]
pub struct CategoriesList<'a> {
    pub categories: Vec<CategoryInfo<'a>>,
}

pub fn categories() -> CategoriesList<'static> {
    CategoriesList {
        categories: CATEGORIES
            .iter()
            .map(|c| CategoryInfo {
                id: c.id,
                name: c.name,
                description: c.description,
            })
            .collect(),
    }
}

#[derive(Serialize)]
pub struct FsSnapshots<'a> {
    pub fs_uuid: &'a str,
    pub fs_name: String,
    pub snapshots: &'a SnapshotList,
}

#[derive(Serialize)]
pub struct InspectOutput<'a> {
    pub category: CategoryInfo<'a>,
    pub bytes: u64,
    pub privileged: bool,
    pub folders: Vec<&'a FolderUsage>,
    pub suggestions: Vec<&'a Suggestion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flatpak: Option<&'a FlatpakReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub containers: Option<&'a ContainersReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker: Option<&'a Vec<docker::Store>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployments: Option<&'a Vec<Deployment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_storage: Option<&'a OsStorage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshots: Option<Vec<FsSnapshots<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam: Option<&'a SteamReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_caches: Option<&'a DevCachesReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vms: Option<&'a VmReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_dumps: Option<&'a CoreDumpReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_caches: Option<Vec<&'a NamedCache>>,
}

pub fn related_suggestions<'a>(r: &'a Report, id: &str) -> Vec<&'a Suggestion> {
    let prefixes: &[&str] = match id {
        "flatpak" => &["flatpak-"],
        "flatpak-data" => &["flatpak-", "browser-caches"],
        "containers" => &["container-", "docker-"],
        "caches" => &["user-caches", "dev-", "browser-caches"],
        "home" => &["dev-"],
        "homebrew" => &["dev-homebrew"],
        "games" => &["steam-"],
        "trash" => &["empty-trash"],
        "logs" => &["journal-", "crash-dumps"],
        "vms" => &["vm-"],
        "os" => &["os-"],
        "snapshots" => &["snapshots"],
        _ => &[],
    };
    r.suggestions
        .iter()
        .filter(|s| prefixes.iter().any(|p| s.kind.starts_with(p)))
        .collect()
}

pub fn inspect<'a>(r: &'a Report, id: &str) -> InspectOutput<'a> {
    let cat = CATEGORIES
        .iter()
        .find(|c| c.id == id)
        .expect("known category");
    let bytes: u64 = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.categories)
        .filter(|c| c.id == id)
        .map(|c| c.bytes)
        .sum();
    let folders: Vec<&FolderUsage> = r
        .filesystems
        .iter()
        .filter_map(|f| f.breakdown.as_ref())
        .flat_map(|b| &b.scan.folders)
        .filter(|f| f.category == id)
        .collect();
    let snapshots = (id == "snapshots").then(|| {
        r.filesystems
            .iter()
            .filter_map(|f| {
                f.snapshots.as_ref().map(|s| FsSnapshots {
                    fs_uuid: &f.fs.uuid,
                    fs_name: f.name(),
                    snapshots: s,
                })
            })
            .collect()
    });
    let app_caches = matches!(id, "caches" | "flatpak-data").then(|| {
        let in_user_cache = id == "caches";
        r.app_caches
            .iter()
            .flat_map(|c| &c.caches)
            .filter(|x| x.in_user_cache == in_user_cache)
            .collect()
    });
    InspectOutput {
        category: CategoryInfo {
            id: cat.id,
            name: cat.name,
            description: cat.description,
        },
        bytes,
        privileged: r.privileged,
        folders,
        suggestions: related_suggestions(r, id),
        flatpak: (id == "flatpak").then_some(r.flatpak.as_ref()).flatten(),
        containers: (id == "containers")
            .then_some(r.containers.as_ref())
            .flatten(),
        docker: (id == "containers").then_some(r.docker.as_ref()).flatten(),
        deployments: (id == "os").then_some(r.deployments.as_ref()).flatten(),
        os_storage: (id == "os").then_some(r.os_storage.as_ref()).flatten(),
        snapshots,
        steam: (id == "games").then_some(r.steam.as_ref()).flatten(),
        dev_caches: matches!(id, "caches" | "home")
            .then_some(r.dev_caches.as_ref())
            .flatten(),
        vms: (id == "vms").then_some(r.vms.as_ref()).flatten(),
        crash_dumps: (id == "logs").then_some(r.crash_dumps.as_ref()).flatten(),
        app_caches,
    }
}

#[derive(Serialize)]
pub struct CleanList<'a> {
    pub privileged: bool,
    pub suggestions: &'a [Suggestion],
}

#[derive(Serialize)]
pub struct PlannedStep {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    pub runnable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct ApplyEntry {
    pub title: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct CleanRun {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub risk: Risk,
    pub applied: bool,
    pub bytes: u64,
    pub trash_bytes: u64,
    pub plans: Vec<PlannedStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<Vec<ApplyEntry>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_adds_version_at_top_level() {
        let out = to_string_pretty(&categories()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["version"], VERSION);
        assert!(v["categories"].as_array().is_some_and(|a| !a.is_empty()));
    }
}
