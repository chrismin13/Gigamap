//! Named caches worth showing on their own: web browsers' caches (installed
//! normally or as Flatpak apps) and picture previews (thumbnails).
//!
//! Most of these live in `~/.cache`, which the "App caches" cleanup already
//! covers. To never count anything twice:
//! - Thumbnails stay part of "App caches"; they're only named in `inspect`.
//! - Browser caches get their own cleanup (it checks the browser is closed),
//!   and "App caches" leaves them out ([`is_browser_cache_entry`]).
//! - A Flatpak browser that isn't installed anymore is skipped: its whole
//!   folder is already offered as leftover app data.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, PlanItem, Step};
use crate::du;
use crate::flatpak::FlatpakReport;
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;

struct Browser {
    /// Stable id used in cleanup actions for the normally installed browser.
    id: &'static str,
    name: &'static str,
    /// Its folder in `~/.cache`.
    cache_entry: &'static str,
    flatpak_ids: &'static [&'static str],
    /// Process names (as in /proc/<pid>/comm) of the browser.
    processes: &'static [&'static str],
}

const BROWSERS: &[Browser] = &[
    Browser {
        id: "firefox",
        name: "Firefox",
        cache_entry: "mozilla",
        flatpak_ids: &["org.mozilla.firefox"],
        processes: &["firefox", "firefox-bin"],
    },
    Browser {
        id: "librewolf",
        name: "LibreWolf",
        cache_entry: "librewolf",
        flatpak_ids: &["io.gitlab.librewolf-community"],
        processes: &["librewolf", "librewolf-bin"],
    },
    Browser {
        id: "waterfox",
        name: "Waterfox",
        cache_entry: "waterfox",
        flatpak_ids: &["net.waterfox.waterfox"],
        processes: &["waterfox", "waterfox-bin"],
    },
    Browser {
        id: "zen",
        name: "Zen Browser",
        cache_entry: "zen",
        flatpak_ids: &["app.zen_browser.zen"],
        processes: &["zen", "zen-bin"],
    },
    Browser {
        id: "chrome",
        name: "Google Chrome",
        cache_entry: "google-chrome",
        flatpak_ids: &["com.google.Chrome"],
        processes: &["chrome"],
    },
    Browser {
        id: "chrome-beta",
        name: "Google Chrome Beta",
        cache_entry: "google-chrome-beta",
        flatpak_ids: &[],
        processes: &["chrome"],
    },
    Browser {
        id: "chrome-dev",
        name: "Google Chrome Dev",
        cache_entry: "google-chrome-unstable",
        flatpak_ids: &["com.google.ChromeDev"],
        processes: &["chrome"],
    },
    Browser {
        id: "chromium",
        name: "Chromium",
        cache_entry: "chromium",
        flatpak_ids: &[
            "org.chromium.Chromium",
            "io.github.ungoogled_software.ungoogled_chromium",
        ],
        processes: &["chromium", "chromium-browse", "chrome"],
    },
    Browser {
        id: "brave",
        name: "Brave",
        cache_entry: "BraveSoftware",
        flatpak_ids: &["com.brave.Browser"],
        processes: &["brave"],
    },
    Browser {
        id: "edge",
        name: "Microsoft Edge",
        cache_entry: "microsoft-edge",
        flatpak_ids: &["com.microsoft.Edge"],
        processes: &["msedge"],
    },
    Browser {
        id: "vivaldi",
        name: "Vivaldi",
        cache_entry: "vivaldi",
        flatpak_ids: &["com.vivaldi.Vivaldi"],
        processes: &["vivaldi-bin"],
    },
    Browser {
        id: "opera",
        name: "Opera",
        cache_entry: "opera",
        flatpak_ids: &["com.opera.Opera"],
        processes: &["opera"],
    },
    Browser {
        id: "epiphany",
        name: "GNOME Web",
        cache_entry: "epiphany",
        flatpak_ids: &["org.gnome.Epiphany"],
        processes: &["epiphany"],
    },
];

/// True for `~/.cache` entries that hold a browser's cache. Clearing "all"
/// app caches leaves these to the browser-cache cleanup, which first checks
/// the browser is closed.
pub fn is_browser_cache_entry(name: &str) -> bool {
    BROWSERS.iter().any(|b| b.cache_entry == name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheKind {
    Browser,
    Thumbnails,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedCache {
    pub user: String,
    pub kind: CacheKind,
    /// Browser id ("firefox") or Flatpak app id ("org.mozilla.firefox").
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// Inside `~/.cache`; reported under "Caches & temporary files".
    pub in_user_cache: bool,
    /// The app is running right now (for this user).
    pub running: bool,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppCachesReport {
    /// Largest first.
    pub caches: Vec<NamedCache>,
}

pub fn analyze(host: &Host, users: &[User], flatpak: &FlatpakReport) -> AppCachesReport {
    let procs = processes(host);
    let mut caches = Vec::new();
    for u in users {
        let gone: HashSet<&str> = flatpak
            .leftover_data
            .iter()
            .filter(|l| l.user == u.name)
            .map(|l| l.app_id.as_str())
            .collect();
        caches.extend(user_caches(host, u, &procs, &gone));
    }
    caches.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    AppCachesReport { caches }
}

fn user_caches(
    host: &Host,
    u: &User,
    procs: &[Proc],
    gone_flatpaks: &HashSet<&str>,
) -> Vec<NamedCache> {
    let mut out = Vec::new();
    let mut add = |kind, id: &str, name: String, path: PathBuf, in_user_cache, running| {
        let bytes = du::usage(&host.path(&path), 1).bytes;
        if bytes > 0 {
            out.push(NamedCache {
                user: u.name.clone(),
                kind,
                id: id.into(),
                name,
                path,
                bytes,
                in_user_cache,
                running,
                exact: None,
            });
        }
    };
    let cache = u.home.join(".cache");
    add(
        CacheKind::Thumbnails,
        "thumbnails",
        "Picture and video previews (thumbnails)".into(),
        cache.join("thumbnails"),
        true,
        false,
    );
    let mine: Vec<&Proc> = procs.iter().filter(|p| p.uid == u.uid).collect();
    for b in BROWSERS {
        // Err on the side of "open": a Flatpak browser's processes have the
        // same names, and not every desktop puts Flatpak apps in their own
        // named group, so either sign counts for both installs.
        let running = mine.iter().any(|p| {
            b.processes.contains(&p.comm.as_str())
                || p.flatpak
                    .as_deref()
                    .is_some_and(|f| b.flatpak_ids.contains(&f))
        });
        add(
            CacheKind::Browser,
            b.id,
            b.name.into(),
            cache.join(b.cache_entry),
            true,
            running,
        );
        for id in b
            .flatpak_ids
            .iter()
            .filter(|id| !gone_flatpaks.contains(**id))
        {
            add(
                CacheKind::Browser,
                id,
                format!("{} (Flatpak)", b.name),
                u.home.join(".var/app").join(id).join("cache"),
                false,
                running,
            );
        }
    }
    out
}

struct Proc {
    uid: u32,
    comm: String,
    /// Flatpak app id, for processes running inside a Flatpak app.
    flatpak: Option<String>,
}

fn processes(host: &Host) -> Vec<Proc> {
    let mut out = Vec::new();
    for e in fs::read_dir(host.path(Path::new("/proc")))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !e
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let p = e.path();
        let (Ok(md), Ok(comm)) = (fs::metadata(&p), fs::read_to_string(p.join("comm"))) else {
            continue;
        };
        // systemd puts each Flatpak app in a unit named app-flatpak-<id>-<n>.scope.
        let flatpak = fs::read_to_string(p.join("cgroup")).ok().and_then(|cg| {
            let i = cg.find("app-flatpak-")? + "app-flatpak-".len();
            let rest = &cg[i..];
            let end = rest.find(".scope")?;
            let unit = &rest[..end];
            Some(unit[..unit.rfind('-')?].to_string())
        });
        out.push(Proc {
            uid: md.uid(),
            comm: comm.trim().to_string(),
            flatpak,
        });
    }
    out
}

pub fn suggestions(r: &AppCachesReport) -> Vec<Suggestion> {
    let browsers: Vec<&NamedCache> = r
        .caches
        .iter()
        .filter(|c| c.kind == CacheKind::Browser)
        .collect();
    if browsers.is_empty() {
        return Vec::new();
    }
    let mut actions: Vec<Action> = Vec::new();
    for c in &browsers {
        match actions
            .iter_mut()
            .find(|a| matches!(a, Action::ClearBrowserCaches { user, .. } if *user == c.user))
        {
            Some(Action::ClearBrowserCaches { browsers, .. }) => browsers.push(c.id.clone()),
            _ => actions.push(Action::ClearBrowserCaches {
                user: c.user.clone(),
                browsers: vec![c.id.clone()],
            }),
        }
    }
    let open: Vec<&str> = browsers
        .iter()
        .filter(|c| c.running)
        .map(|c| c.name.as_str())
        .collect();
    let mut detail = "Web browsers keep copies of pages, pictures and videos you've seen so \
                      they load faster next time. Clearing them is safe: you stay logged in \
                      and keep your history, bookmarks and passwords; pages just load a bit \
                      slower at first."
        .to_string();
    if !open.is_empty() {
        detail.push_str(&format!(" Close {} first.", open.join(", ")));
    }
    vec![Suggestion {
        kind: "browser-caches".into(),
        title: "Web browser caches".into(),
        detail,
        risk: Risk::Safe,
        bytes: browsers.iter().map(|c| c.bytes).sum(),
        items: browsers
            .iter()
            .map(|c| {
                format!(
                    "{} ({}, {}){}",
                    c.name,
                    c.user,
                    crate::report::human(c.bytes),
                    if c.running { " — open now" } else { "" }
                )
            })
            .collect(),
        actions,
    }]
}

/// Take browser caches out of the "App caches" suggestion (they have their
/// own) so nothing is counted twice.
pub fn adjust_user_caches(suggestions: &mut [Suggestion], r: &AppCachesReport) {
    for s in suggestions.iter_mut().filter(|s| s.kind == "user-caches") {
        let browsers: u64 = r
            .caches
            .iter()
            .filter(|c| c.kind == CacheKind::Browser && c.in_user_cache)
            .map(|c| c.bytes)
            .sum();
        s.bytes = s.bytes.saturating_sub(browsers);
    }
}

/// Plan clearing the named browsers' caches for `user`. Refuses while a
/// browser is open: deleting a cache under a running browser can confuse it.
pub fn plan_clear_browsers(
    host: &Host,
    user: &User,
    ids: &[String],
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    let procs = processes(host);
    let found = user_caches(host, user, &procs, &HashSet::new());
    for id in ids {
        let Some(c) = found
            .iter()
            .find(|c| c.kind == CacheKind::Browser && &c.id == id)
        else {
            if BROWSERS
                .iter()
                .any(|b| b.id == id || b.flatpak_ids.contains(&id.as_str()))
            {
                continue; // nothing cached (anymore)
            }
            bail!("unknown browser: {id:?}");
        };
        if c.running {
            bail!("{} is open; close it first, then try again", c.name);
        }
        items.push(PlanItem {
            label: format!("{} ({})", c.name, c.path.display()),
            bytes: c.bytes,
        });
        steps.push(if c.in_user_cache {
            Step::RemoveTree(c.path.clone())
        } else {
            // A Flatpak app's whole cache folder: keep the folder itself.
            Step::RemoveContents(c.path.clone())
        });
    }
    Ok(())
}
