//! "Could be freed" suggestions. Nothing here deletes anything; each
//! suggestion names what it would remove and how risky that is. Cleanup
//! actions will hang off `kind` later.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::containers::ContainersReport;
use crate::flatpak::FlatpakReport;
use crate::scan::FolderUsage;

const MIB: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Nothing of value is lost; it's regenerated or re-downloaded on demand.
    Safe,
    /// Reversible only by reinstalling/re-downloading, or deletes user-visible data.
    Caution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestion {
    /// Stable identifier for the kind of cleanup (future action id).
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub risk: Risk,
    /// Estimated bytes freed.
    pub bytes: u64,
    /// What would be removed (refs, paths, image names…).
    pub items: Vec<String>,
}

pub fn suggestions(
    flatpak: &FlatpakReport,
    containers: &ContainersReport,
    folders: &[FolderUsage],
) -> Vec<Suggestion> {
    let mut out = Vec::new();
    flatpak_suggestions(flatpak, &mut out);
    container_suggestions(containers, &mut out);
    folder_suggestions(folders, &mut out);
    out.retain(|s| s.bytes >= MIB);
    out.sort_by(|a, b| a.risk.cmp(&b.risk).then(b.bytes.cmp(&a.bytes)));
    out
}

fn flatpak_suggestions(f: &FlatpakReport, out: &mut Vec<Suggestion>) {
    let unused: Vec<_> = f
        .installations
        .iter()
        .flat_map(|i| i.refs.iter().map(move |r| (i, r)))
        .filter(|(_, r)| r.is_unused())
        .collect();

    let (pinned, unpinned): (Vec<_>, Vec<_>) = unused.into_iter().partition(|(_, r)| r.pinned);
    if !unpinned.is_empty() {
        out.push(Suggestion {
            kind: "flatpak-unused".into(),
            title: format!("{} Flatpak runtimes no app uses", unpinned.len()),
            detail: "Left behind after apps were removed or updated to a newer runtime. \
                     Same as `flatpak uninstall --unused`."
                .into(),
            risk: Risk::Safe,
            bytes: unpinned.iter().map(|(_, r)| r.exclusive_bytes).sum(),
            items: unpinned
                .iter()
                .map(|(i, r)| format!("{} ({})", r.full_ref(), i.name))
                .collect(),
        });
    }
    if !pinned.is_empty() {
        out.push(Suggestion {
            kind: "flatpak-pinned-unused".into(),
            title: format!("{} pinned Flatpak runtimes no app uses", pinned.len()),
            detail: "Flatpak pins runtimes that were installed directly (by you or your \
                     distro's setup), so `flatpak uninstall --unused` never removes them, \
                     even though no installed app needs them."
                .into(),
            risk: Risk::Caution,
            bytes: pinned.iter().map(|(_, r)| r.exclusive_bytes).sum(),
            items: pinned
                .iter()
                .map(|(i, r)| format!("{} ({})", r.full_ref(), i.name))
                .collect(),
        });
    }
    let sdks: Vec<_> = f
        .installations
        .iter()
        .flat_map(|i| i.refs.iter().map(move |r| (i, r)))
        .filter(|(_, r)| r.is_sdk_only())
        .collect();
    if !sdks.is_empty() {
        out.push(Suggestion {
            kind: "flatpak-sdks".into(),
            title: format!("{} Flatpak SDKs apps don't need to run", sdks.len()),
            detail: "Development kits for building apps. Installed apps list them, so \
                     Flatpak keeps them, but apps run without them. Remove them unless you \
                     build Flatpaks."
                .into(),
            risk: Risk::Caution,
            bytes: sdks.iter().map(|(_, r)| r.exclusive_bytes).sum(),
            items: sdks
                .iter()
                .map(|(i, r)| format!("{} ({})", r.full_ref(), i.name))
                .collect(),
        });
    }
    if !f.leftover_data.is_empty() {
        out.push(Suggestion {
            kind: "flatpak-leftover-data".into(),
            title: format!(
                "Data from {} uninstalled Flatpak apps",
                f.leftover_data.len()
            ),
            detail: "Settings and files in ~/.var/app for apps that are no longer installed. \
                     Reinstalling an app would have picked these up again."
                .into(),
            risk: Risk::Caution,
            bytes: f.leftover_data.iter().map(|l| l.bytes).sum(),
            items: f
                .leftover_data
                .iter()
                .map(|l| l.path.display().to_string())
                .collect(),
        });
    }
}

fn container_suggestions(c: &ContainersReport, out: &mut Vec<Suggestion>) {
    let unused: Vec<_> = c
        .stores
        .iter()
        .flat_map(|s| s.images.iter().map(move |i| (s, i)))
        .filter(|(_, i)| i.used_by.is_empty())
        .collect();
    let (dangling, named): (Vec<_>, Vec<_>) =
        unused.into_iter().partition(|(_, i)| i.names.is_empty());
    if !dangling.is_empty() {
        out.push(Suggestion {
            kind: "container-dangling-images".into(),
            title: format!("{} untagged container images", dangling.len()),
            detail: "Old image versions replaced by newer pulls and not used by any \
                     container. Same as `podman image prune`."
                .into(),
            risk: Risk::Safe,
            bytes: dangling.iter().map(|(_, i)| i.unique_bytes).sum(),
            items: dangling
                .iter()
                .map(|(s, i)| format!("{} ({})", i.display_name(), s.owner))
                .collect(),
        });
    }
    if !named.is_empty() {
        out.push(Suggestion {
            kind: "container-unused-images".into(),
            title: format!("{} container images no container uses", named.len()),
            detail: "They'd be downloaded again the next time something needs them.".into(),
            risk: Risk::Caution,
            bytes: named.iter().map(|(_, i)| i.unique_bytes).sum(),
            items: named
                .iter()
                .map(|(s, i)| format!("{} ({})", i.display_name(), s.owner))
                .collect(),
        });
    }
}

/// Sum of folders whose category top folder matches `pred`.
fn sum_where(
    folders: &[FolderUsage],
    cat: &str,
    pred: impl Fn(&Path) -> bool,
) -> (u64, Vec<String>) {
    let mut roots: Vec<String> = Vec::new();
    let mut total = 0;
    for f in folders.iter().filter(|f| f.category == cat) {
        let top = if f.loose_files {
            f.path.as_path()
        } else {
            f.path.parent().unwrap_or(&f.path)
        };
        if pred(top) {
            total += f.bytes;
            let s = top.display().to_string();
            if !roots.contains(&s) {
                roots.push(s);
            }
        }
    }
    (total, roots)
}

fn folder_suggestions(folders: &[FolderUsage], out: &mut Vec<Suggestion>) {
    let (bytes, items) = sum_where(folders, "caches", |p| p.ends_with(".cache"));
    out.push(Suggestion {
        kind: "user-caches".into(),
        title: "App caches in home folders".into(),
        detail: "Apps rebuild these as needed; some may start slower the first time \
                 afterwards."
            .into(),
        risk: Risk::Safe,
        bytes,
        items,
    });

    let (bytes, items) = sum_where(folders, "trash", |_| true);
    out.push(Suggestion {
        kind: "empty-trash".into(),
        title: "Trash".into(),
        detail: "Files you already deleted. Emptying the trash removes them for good.".into(),
        risk: Risk::Caution,
        bytes,
        items,
    });

    // Keep the newest ~256 MiB of journal; older logs are rarely needed.
    const KEEP: u64 = 256 * MIB;
    if let Some(j) = folders
        .iter()
        .find(|f| f.path == Path::new("/var/log/journal"))
        .filter(|j| j.bytes > 2 * KEEP)
    {
        out.push(Suggestion {
            kind: "journal-vacuum".into(),
            title: "Old system logs".into(),
            detail: format!(
                "The systemd journal is {}. Trimming it to the newest 256 MiB keeps recent \
                 logs for troubleshooting.",
                crate::report::human(j.bytes)
            ),
            risk: Risk::Safe,
            bytes: j.bytes - KEEP,
            items: vec![j.path.display().to_string()],
        });
    }
}
