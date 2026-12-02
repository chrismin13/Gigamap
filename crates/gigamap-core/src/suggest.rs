//! "Could be freed" suggestions. Nothing here deletes anything: each
//! suggestion says what it would remove, how risky that is, and which
//! cleanup actions (one per user or installation) would carry it out.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, Scope};
use crate::containers::ContainersReport;
use crate::flatpak::{FlatpakRef, FlatpakReport, Installation};
use crate::scan::FolderUsage;
use crate::users::User;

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
    /// Stable identifier for the kind of cleanup (`gigamap clean <kind>`).
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub risk: Risk,
    /// Estimated bytes freed (for things moved to the trash: once it's emptied).
    pub bytes: u64,
    /// What would be removed (refs, paths, image names…).
    pub items: Vec<String>,
    /// Actions that carry it out, one per user/installation/store.
    pub actions: Vec<Action>,
}

pub fn suggestions(
    users: &[User],
    flatpak: &FlatpakReport,
    containers: &ContainersReport,
    folders: &[FolderUsage],
) -> Vec<Suggestion> {
    let mut out = Vec::new();
    flatpak_suggestions(flatpak, &mut out);
    container_suggestions(containers, &mut out);
    folder_suggestions(users, folders, &mut out);
    tidy(&mut out);
    out
}

/// Drop suggestions too small to matter and order them safest, then largest, first.
pub fn tidy(out: &mut Vec<Suggestion>) {
    out.retain(|s| s.bytes >= MIB && !s.actions.is_empty());
    out.sort_by(|a, b| a.risk.cmp(&b.risk).then(b.bytes.cmp(&a.bytes)));
}

fn scope_of(i: &Installation) -> Scope {
    match &i.user {
        None => Scope::System,
        Some(u) => Scope::User(u.clone()),
    }
}

/// Group runtimes by installation into one removal action each.
fn runtime_actions(refs: &[(&Installation, &FlatpakRef)]) -> Vec<Action> {
    let mut actions: Vec<Action> = Vec::new();
    for (inst, r) in refs {
        let scope = scope_of(inst);
        match actions.iter_mut().find(|a| {
            matches!(a, Action::FlatpakRemoveRuntimes { installation, .. } if *installation == scope)
        }) {
            Some(Action::FlatpakRemoveRuntimes { refs, .. }) => refs.push(r.full_ref()),
            _ => actions.push(Action::FlatpakRemoveRuntimes {
                installation: scope,
                refs: vec![r.full_ref()],
            }),
        }
    }
    actions
}

fn runtime_suggestion(
    kind: &str,
    title: String,
    detail: &str,
    risk: Risk,
    refs: &[(&Installation, &FlatpakRef)],
) -> Suggestion {
    Suggestion {
        kind: kind.into(),
        title,
        detail: detail.into(),
        risk,
        bytes: refs.iter().map(|(_, r)| r.exclusive_bytes).sum(),
        items: refs
            .iter()
            .map(|(i, r)| format!("{} ({})", r.full_ref(), i.name))
            .collect(),
        actions: runtime_actions(refs),
    }
}

fn flatpak_suggestions(f: &FlatpakReport, out: &mut Vec<Suggestion>) {
    let all: Vec<(&Installation, &FlatpakRef)> = f
        .installations
        .iter()
        .flat_map(|i| i.refs.iter().map(move |r| (i, r)))
        .collect();
    let pick = |pred: &dyn Fn(&FlatpakRef) -> bool| -> Vec<(&Installation, &FlatpakRef)> {
        all.iter().filter(|(_, r)| pred(r)).copied().collect()
    };

    let unpinned = pick(&|r| r.is_unused() && !r.pinned);
    if !unpinned.is_empty() {
        out.push(runtime_suggestion(
            "flatpak-unused",
            format!("{} leftover app runtimes", unpinned.len()),
            "Runtimes are shared parts that apps need to run. These were left behind when \
             apps were removed or updated, and nothing uses them anymore. (Same as \
             `flatpak uninstall --unused`.)",
            Risk::Safe,
            &unpinned,
        ));
    }
    let pinned = pick(&|r| r.is_unused() && r.pinned);
    if !pinned.is_empty() {
        out.push(runtime_suggestion(
            "flatpak-pinned-unused",
            format!("{} app runtimes kept on purpose but unused", pinned.len()),
            "Runtimes are shared parts that apps need to run. These were installed on \
             purpose, by you or your system's setup, so Flatpak never removes them by \
             itself (they're \"pinned\"). None of your apps use them right now.",
            Risk::Caution,
            &pinned,
        ));
    }
    let sdks = pick(&|r| r.is_sdk_only());
    if !sdks.is_empty() {
        out.push(runtime_suggestion(
            "flatpak-sdks",
            format!("{} developer kits your apps don't need", sdks.len()),
            "Developer kits (SDKs) are for building apps, not running them. Some apps list \
             one, so Flatpak keeps it, but your apps work fine without it. Keep them only \
             if you build Flatpak apps yourself.",
            Risk::Caution,
            &sdks,
        ));
    }

    if !f.leftover_data.is_empty() {
        let mut actions: Vec<Action> = Vec::new();
        for l in &f.leftover_data {
            match actions
                .iter_mut()
                .find(|a| matches!(a, Action::RemoveAppData { user, .. } if *user == l.user))
            {
                Some(Action::RemoveAppData { app_ids, .. }) => app_ids.push(l.app_id.clone()),
                _ => actions.push(Action::RemoveAppData {
                    user: l.user.clone(),
                    app_ids: vec![l.app_id.clone()],
                }),
            }
        }
        out.push(Suggestion {
            kind: "flatpak-leftover-data".into(),
            title: format!(
                "Data from {} apps you've uninstalled",
                f.leftover_data.len()
            ),
            detail: "Settings and files kept by apps that are no longer installed. If you \
                     reinstalled one, it would pick up where it left off; removing this \
                     means it would start fresh. It goes to the Trash, so you can restore \
                     it; the space is freed once you empty the trash."
                .into(),
            risk: Risk::Caution,
            bytes: f.leftover_data.iter().map(|l| l.bytes).sum(),
            items: f
                .leftover_data
                .iter()
                .map(|l| l.path.display().to_string())
                .collect(),
            actions,
        });
    }
}

fn container_suggestions(c: &ContainersReport, out: &mut Vec<Suggestion>) {
    for (kind, dangling) in [
        ("container-dangling-images", true),
        ("container-unused-images", false),
    ] {
        let mut bytes = 0;
        let mut items = Vec::new();
        let mut actions = Vec::new();
        for s in &c.stores {
            let imgs: Vec<_> = s
                .images
                .iter()
                .filter(|i| i.used_by.is_empty() && i.names.is_empty() == dangling)
                .collect();
            if imgs.is_empty() {
                continue;
            }
            bytes += imgs.iter().map(|i| i.unique_bytes).sum::<u64>();
            items.extend(
                imgs.iter()
                    .map(|i| format!("{} ({})", i.display_name(), s.owner)),
            );
            actions.push(Action::RemoveImages {
                owner: s.owner.clone(),
                image_ids: imgs.iter().map(|i| i.id.clone()).collect(),
            });
        }
        if actions.is_empty() {
            continue;
        }
        let n = items.len();
        out.push(if dangling {
            Suggestion {
                kind: kind.into(),
                title: format!("{n} outdated container images"),
                detail: "Older versions of container images, replaced by newer downloads and not \
                         used by any container. (Same as `podman image prune`.)"
                    .into(),
                risk: Risk::Safe,
                bytes,
                items,
                actions,
            }
        } else {
            Suggestion {
                kind: kind.into(),
                title: format!("{n} unused container images"),
                detail:
                    "Container images are templates that containers are created from. No container \
                     uses these; they'd be downloaded again if you need them later."
                        .into(),
                risk: Risk::Caution,
                bytes,
                items,
                actions,
            }
        });
    }
}

/// Per user: total bytes of folders in `cat` under `rel` in their home.
fn per_user(
    users: &[User],
    folders: &[FolderUsage],
    cat: &str,
    rel: &str,
) -> Vec<(String, u64, String)> {
    let mut out = Vec::new();
    for u in users {
        let top = u.home.join(rel);
        let bytes: u64 = folders
            .iter()
            .filter(|f| f.category == cat && f.path.starts_with(&top))
            .map(|f| f.bytes)
            .sum();
        if bytes > 0 {
            out.push((u.name.clone(), bytes, top.display().to_string()));
        }
    }
    out
}

fn folder_suggestions(users: &[User], folders: &[FolderUsage], out: &mut Vec<Suggestion>) {
    // Developer tools' caches in ~/.cache are their own suggestions.
    let dev: Vec<&str> = crate::devcaches::dot_cache_entries().collect();
    let not_dev = |f: &FolderUsage| {
        f.loose_files
            || !f
                .path
                .file_name()
                .is_some_and(|n| dev.iter().any(|d| n == *d))
    };
    let caches: Vec<FolderUsage> = folders.iter().filter(|f| not_dev(f)).cloned().collect();
    let caches = per_user(users, &caches, "caches", ".cache");
    out.push(Suggestion {
        kind: "user-caches".into(),
        title: "App caches".into(),
        detail: "Copies apps keep so they load faster. Apps recreate them as needed, so some \
                 may start a little slower the first time afterwards. Close apps first."
            .into(),
        risk: Risk::Safe,
        bytes: caches.iter().map(|c| c.1).sum(),
        items: caches.iter().map(|c| c.2.clone()).collect(),
        actions: caches
            .iter()
            .map(|c| Action::ClearCache {
                user: c.0.clone(),
                entries: None,
            })
            .collect(),
    });

    let trash = per_user(users, folders, "trash", ".local/share/Trash");
    out.push(Suggestion {
        kind: "empty-trash".into(),
        title: "Trash".into(),
        detail: "Files you already deleted. Emptying the trash removes them for good, so check \
                 it doesn't hold anything you still want."
            .into(),
        risk: Risk::Caution,
        bytes: trash.iter().map(|c| c.1).sum(),
        items: trash.iter().map(|c| c.2.clone()).collect(),
        actions: trash
            .iter()
            .map(|c| Action::EmptyTrash { user: c.0.clone() })
            .collect(),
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
                "Your system keeps a running log of what happens (the \"journal\"), and it has \
                 grown to {}. Keeping only the newest 256 MiB is plenty for troubleshooting.",
                crate::report::human(j.bytes)
            ),
            risk: Risk::Safe,
            bytes: j.bytes - KEEP,
            items: vec![j.path.display().to_string()],
            actions: vec![Action::VacuumJournal { keep_bytes: KEEP }],
        });
    }
}
