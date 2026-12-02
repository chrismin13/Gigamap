//! Steam: library folders, installed games and their caches.
//!
//! Reads Steam's own files directly: `libraryfolders.vdf` lists the library
//! folders, `steamapps/appmanifest_<appid>.acf` describes each installed
//! game. Steam's folders already count toward the "Games (Steam)" category
//! (or wherever a library folder lives), so this is detail inside those
//! totals, never added on top.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, PlanItem, Step};
use crate::du;
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;
use crate::vdf;

/// Where Steam keeps its own folder, relative to a home folder. `~/.steam/*`
/// entries are usually links to the first; the last is the Flatpak.
const ROOTS: &[(&str, bool)] = &[
    (".local/share/Steam", false),
    (".steam/steam", false),
    (".steam/root", false),
    (".steam/debian-installation", false),
    (".var/app/com.valvesoftware.Steam/.local/share/Steam", true),
    (".var/app/com.valvesoftware.Steam/data/Steam", true),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SteamReport {
    pub installs: Vec<SteamInstall>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamInstall {
    pub user: String,
    /// Steam's own folder (host path, links resolved).
    pub root: PathBuf,
    /// Installed from Flathub (lives in ~/.var/app).
    pub flatpak: bool,
    /// Steam (or one of its helpers) is running as this user right now.
    pub running: bool,
    pub libraries: Vec<Library>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    pub path: PathBuf,
    /// False when the folder is listed but missing (e.g. a drive that isn't
    /// plugged in).
    pub available: bool,
    pub games: Vec<Game>,
    /// `steamapps/shadercache/<appid>` folders.
    pub shader_caches: Vec<AppFolder>,
    /// `steamapps/compatdata/<appid>`: Proton prefixes.
    pub prefixes: Vec<AppFolder>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Game {
    pub appid: String,
    pub name: String,
    pub install_dir: PathBuf,
    /// What Steam says the game takes (`SizeOnDisk` in its manifest).
    pub steam_bytes: u64,
    /// Measured size of the game's folder.
    pub bytes: u64,
    /// Mods and other downloads from the Steam Workshop.
    pub workshop_bytes: u64,
    /// Unix time, if Steam recorded it.
    pub last_played: Option<u64>,
    /// Exact numbers for the game's folder (`install_dir`), when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
}

/// A per-game folder Steam keeps next to the games.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppFolder {
    pub appid: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// Name of the installed game it belongs to, if any. Large app ids
    /// without a name are usually non-Steam games added to Steam.
    pub game: Option<String>,
}

impl SteamInstall {
    pub fn games(&self) -> impl Iterator<Item = &Game> {
        self.libraries.iter().flat_map(|l| &l.games)
    }

    pub fn shader_cache_bytes(&self) -> u64 {
        self.libraries
            .iter()
            .flat_map(|l| &l.shader_caches)
            .map(|c| c.bytes)
            .sum()
    }
}

pub fn analyze(host: &Host, users: &[User]) -> SteamReport {
    let mut installs: Vec<SteamInstall> = Vec::new();
    let mut seen_libs: Vec<PathBuf> = Vec::new();
    for u in users {
        let running = steam_running(u.uid);
        for (root, flatpak) in roots(host, u) {
            if installs.iter().any(|i| i.root == root) {
                continue;
            }
            let mut libraries = Vec::new();
            for path in library_paths(host, &root) {
                if seen_libs.contains(&path) {
                    continue;
                }
                seen_libs.push(path.clone());
                libraries.push(read_library(host, path));
            }
            name_app_folders(&mut libraries);
            installs.push(SteamInstall {
                user: u.name.clone(),
                root,
                flatpak,
                running,
                libraries,
            });
        }
    }
    SteamReport { installs }
}

/// Every Steam library folder (host paths, links resolved), without measuring
/// anything: a few small files read. The breakdown counts them as games,
/// also on other drives.
pub fn library_folders(host: &Host, users: &[User]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for u in users {
        for (root, _) in roots(host, u) {
            for p in library_paths(host, &root) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Steam's own folders in a user's home, links resolved, no duplicates.
fn roots(host: &Host, u: &User) -> Vec<(PathBuf, bool)> {
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    for (rel, flatpak) in ROOTS {
        let Some(p) = resolve(host, &u.home.join(rel)) else {
            continue;
        };
        if host.path(&p.join("steamapps")).is_dir() && !out.iter().any(|(q, _)| *q == p) {
            out.push((p, *flatpak));
        }
    }
    out
}

/// Host path with links resolved, if it exists.
fn resolve(host: &Host, p: &Path) -> Option<PathBuf> {
    let local = fs::canonicalize(host.path(p)).ok()?;
    Some(PathBuf::from("/").join(host.host_path(&local)))
}

/// Library folders listed in Steam's config. Steam's own folder is always one.
fn library_paths(host: &Host, root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    for f in ["config/libraryfolders.vdf", "steamapps/libraryfolders.vdf"] {
        let Ok(text) = crate::host::read_text(&host.path(&root.join(f))) else {
            continue;
        };
        let doc = vdf::parse(&text);
        let Some(list) = doc.obj("libraryfolders") else {
            continue;
        };
        for (key, v) in list.iter() {
            if !key.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            // Current format: an object with "path"; old format: just the path.
            let path = match v {
                vdf::Value::Obj(o) => o.str("path"),
                vdf::Value::Str(s) => Some(s.as_str()),
            };
            let Some(path) = path.filter(|p| p.starts_with('/')) else {
                continue;
            };
            let p = resolve(host, Path::new(path)).unwrap_or_else(|| PathBuf::from(path));
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// An app id as Steam names folders: digits only.
pub fn valid_appid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

/// A single path component (Steam's `installdir`).
fn plain_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\0')
}

fn read_library(host: &Host, path: PathBuf) -> Library {
    let apps = path.join("steamapps");
    let available = host.path(&apps).is_dir();
    let manifests: Vec<vdf::Obj> = list_dir(host, &apps)
        .into_iter()
        .filter(|n| n.starts_with("appmanifest_") && n.ends_with(".acf"))
        .filter_map(|n| crate::host::read_text(&host.path(&apps.join(n))).ok())
        .filter_map(|t| vdf::parse(&t).obj("AppState").cloned())
        .collect();
    let mut games: Vec<Game> = manifests
        .par_iter()
        .filter_map(|m| {
            let appid = m.str("appid").filter(|a| valid_appid(a))?.to_string();
            let dir = m.str("installdir").filter(|d| plain_name(d))?;
            let install_dir = apps.join("common").join(dir);
            let num = |k: &str| m.str(k).and_then(|v| v.parse::<u64>().ok());
            Some(Game {
                name: m.str("name").unwrap_or(&appid).to_string(),
                steam_bytes: num("SizeOnDisk").unwrap_or(0),
                bytes: size(host, &install_dir),
                workshop_bytes: size(host, &apps.join("workshop/content").join(&appid)),
                last_played: num("LastPlayed").filter(|t| *t > 0),
                install_dir,
                appid,
                exact: None,
            })
        })
        .collect();
    games.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    Library {
        shader_caches: app_folders(host, &apps.join("shadercache")),
        prefixes: app_folders(host, &apps.join("compatdata")),
        available,
        games,
        path,
    }
}

fn app_folders(host: &Host, dir: &Path) -> Vec<AppFolder> {
    let mut v: Vec<AppFolder> = list_dir(host, dir)
        .into_par_iter()
        .filter(|n| valid_appid(n))
        .map(|n| dir.join(n))
        .filter(|p| fs::symlink_metadata(host.path(p)).is_ok_and(|m| m.is_dir()))
        .map(|path| AppFolder {
            appid: path.file_name().unwrap().to_string_lossy().into_owned(),
            bytes: size(host, &path),
            path,
            game: None,
        })
        .collect();
    v.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    v
}

/// Label shader caches and prefixes with the game they belong to.
fn name_app_folders(libs: &mut [Library]) {
    let names: HashMap<String, String> = libs
        .iter()
        .flat_map(|l| &l.games)
        .map(|g| (g.appid.clone(), g.name.clone()))
        .collect();
    for l in libs {
        for f in l.shader_caches.iter_mut().chain(l.prefixes.iter_mut()) {
            f.game = names.get(&f.appid).cloned();
        }
    }
}

fn list_dir(host: &Host, dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(host.path(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

fn size(host: &Host, p: &Path) -> u64 {
    du::usage(&host.path(p), 1).bytes
}

/// Whether the Steam client (or its web helper) runs as `uid`. Reads /proc.
pub fn steam_running(uid: u32) -> bool {
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && e.metadata().is_ok_and(|m| m.uid() == uid)
            && fs::read_to_string(e.path().join("comm"))
                .is_ok_and(|c| matches!(c.trim_end(), "steam" | "steamwebhelper"))
    })
}

const SHADER_DETAIL: &str = "Shaders are small programs a game uses to draw its graphics. \
     Steam keeps them ready-made so games don't stutter. Steam rebuilds or re-downloads \
     them, so games may stutter or take longer to start the first time afterwards. \
     Close Steam first.";

pub fn suggestions(r: &SteamReport) -> Vec<Suggestion> {
    let mut items = Vec::new();
    let mut actions: Vec<Action> = Vec::new();
    let mut bytes = 0;
    let mut running = false;
    for i in &r.installs {
        let b = i.shader_cache_bytes();
        if b == 0 {
            continue;
        }
        bytes += b;
        running |= i.running;
        items.extend(
            i.libraries
                .iter()
                .filter(|l| l.shader_caches.iter().any(|c| c.bytes > 0))
                .map(|l| l.path.join("steamapps/shadercache").display().to_string()),
        );
        let a = Action::ClearShaderCache {
            user: i.user.clone(),
            app_ids: None,
        };
        if !actions.contains(&a) {
            actions.push(a);
        }
    }
    if actions.is_empty() {
        return Vec::new();
    }
    let mut detail = SHADER_DETAIL.to_string();
    if running {
        detail.push_str(" Steam is running right now.");
    }
    vec![Suggestion {
        kind: "steam-shader-cache".into(),
        title: "Steam shader caches".into(),
        detail,
        risk: Risk::Safe,
        bytes,
        items,
        actions,
    }]
}

/// Plan for [`Action::ClearShaderCache`]: delete each game's shader cache
/// folder in every library of the user's Steam.
pub fn plan_clear_shader_cache(
    host: &Host,
    user: &User,
    app_ids: Option<&[String]>,
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<String> {
    if let Some(bad) = app_ids.into_iter().flatten().find(|a| !valid_appid(a)) {
        bail!("invalid Steam app id: {bad:?}");
    }
    if steam_running(user.uid) {
        bail!("Steam is running. Close Steam (and any game) first, then try again.");
    }
    let r = analyze(host, std::slice::from_ref(user));
    for i in &r.installs {
        for l in &i.libraries {
            for c in &l.shader_caches {
                if app_ids.is_some_and(|ids| !ids.contains(&c.appid)) {
                    continue;
                }
                let what = c.game.as_deref().unwrap_or(&c.appid);
                items.push(PlanItem {
                    label: format!("{what}: {}", c.path.display()),
                    bytes: c.bytes,
                });
                steps.push(Step::RemoveTree(c.path.clone()));
            }
        }
    }
    Ok(format!("Clear {}'s Steam shader caches", user.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Steam folder and a second library linked from it; the second
    /// library is listed twice (both config files) and must count once.
    #[test]
    fn finds_libraries_once_and_plans_only_shader_caches() {
        let root = std::env::temp_dir().join(format!("gigamap-steam-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("var/home/tester");
        let steam = home.join(".local/share/Steam");
        let lib2 = root.join("mnt/games/SteamLibrary");
        for d in [
            steam.join("config"),
            steam.join("steamapps/common/Game A"),
            steam.join("steamapps/shadercache/10"),
            steam.join("steamapps/shadercache/notanid"),
            steam.join("steamapps/compatdata/10/pfx"),
            lib2.join("steamapps/common/B"),
            lib2.join("steamapps/shadercache/20"),
            home.join(".steam"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&steam, home.join(".steam/steam")).unwrap();
        fs::write(steam.join("steamapps/shadercache/10/x"), vec![1u8; 8192]).unwrap();
        fs::write(lib2.join("steamapps/shadercache/20/x"), vec![1u8; 8192]).unwrap();
        fs::write(steam.join("steamapps/compatdata/10/pfx/save"), b"precious").unwrap();
        let vdf = |p: &Path| {
            format!(
                "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"/mnt/games/SteamLibrary\" }} }}",
                p.display()
            )
        };
        fs::write(
            steam.join("config/libraryfolders.vdf"),
            vdf(Path::new("/var/home/tester/.local/share/Steam")),
        )
        .unwrap();
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            vdf(Path::new("/var/home/tester/.local/share/Steam")),
        )
        .unwrap();
        fs::write(
            steam.join("steamapps/appmanifest_10.acf"),
            "\"AppState\" { \"appid\" \"10\" \"name\" \"Game A\" \"installdir\" \"Game A\" \"SizeOnDisk\" \"5\" }",
        )
        .unwrap();
        fs::write(
            lib2.join("steamapps/appmanifest_20.acf"),
            "\"AppState\" { \"appid\" \"20\" \"name\" \"B\" \"installdir\" \"../../..\" }",
        )
        .unwrap();

        let host = Host::new(&root);
        let user = User {
            name: "tester".into(),
            uid: u32::MAX - 1, // nobody runs Steam as this uid
            home: "/var/home/tester".into(),
        };
        let r = analyze(&host, std::slice::from_ref(&user));
        assert_eq!(r.installs.len(), 1, "{r:#?}");
        let libs = &r.installs[0].libraries;
        assert_eq!(libs.len(), 2);
        // The manifest with an unsafe installdir is ignored.
        assert_eq!(r.installs[0].games().count(), 1);
        assert_eq!(libs[0].shader_caches[0].game.as_deref(), Some("Game A"));

        let (mut items, mut steps) = (Vec::new(), Vec::new());
        plan_clear_shader_cache(&host, &user, None, &mut items, &mut steps).unwrap();
        let targets: Vec<_> = steps
            .iter()
            .map(|s| match s {
                Step::RemoveTree(p) => p.clone(),
                other => panic!("unexpected step {other:?}"),
            })
            .collect();
        assert_eq!(
            targets,
            [
                PathBuf::from("/var/home/tester/.local/share/Steam/steamapps/shadercache/10"),
                PathBuf::from("/mnt/games/SteamLibrary/steamapps/shadercache/20"),
            ]
        );
        assert!(
            plan_clear_shader_cache(&host, &user, Some(&["../x".into()]), &mut items, &mut steps)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
