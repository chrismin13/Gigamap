//! Flatpak installations: what's installed, how big each ref is, which
//! runtimes are actually used, and app data left behind by uninstalled apps.
//!
//! Reads installation directories directly; no libflatpak.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::du;
use crate::host::Host;
use crate::keyfile::KeyFile;
use crate::users::User;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RefKind {
    App,
    Runtime,
}

impl RefKind {
    pub(crate) fn dir(self) -> &'static str {
        match self {
            RefKind::App => "app",
            RefKind::Runtime => "runtime",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlatpakRef {
    pub kind: RefKind,
    pub id: String,
    pub arch: String,
    pub branch: String,
    /// For apps: the runtime ref they run on.
    pub runtime: Option<String>,
    /// For extensions: the ref they extend.
    pub extension_of: Option<String>,
    /// Pinned runtimes are never removed by `flatpak uninstall --unused`.
    /// Flatpak pins runtimes that were installed explicitly.
    pub pinned: bool,
    pub bytes: u64,
    /// Bytes not shared with any other installed ref.
    pub exclusive_bytes: u64,
    /// App ids that need this ref (empty for apps themselves).
    pub used_by: BTreeSet<String>,
    /// SDK named in the app's/runtime's metadata (needed to build, not to run).
    pub sdk: Option<String>,
    /// Apps that only need this as a development SDK. Flatpak still counts
    /// these as "used", so `flatpak uninstall --unused` keeps them.
    pub sdk_for: BTreeSet<String>,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
    #[serde(skip)]
    ext_points: Vec<ExtPoint>,
}

#[derive(Debug, Clone)]
struct ExtPoint {
    name: String,
    versions: Vec<String>,
}

impl FlatpakRef {
    pub fn full_ref(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.kind.dir(),
            self.id,
            self.arch,
            self.branch
        )
    }

    /// Unused by Flatpak's own definition (what `--unused` would remove).
    pub fn is_unused(&self) -> bool {
        self.kind == RefKind::Runtime && self.used_by.is_empty() && self.sdk_for.is_empty()
    }

    /// Kept only because some app lists it as its SDK.
    pub fn is_sdk_only(&self) -> bool {
        self.kind == RefKind::Runtime && self.used_by.is_empty() && !self.sdk_for.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Installation {
    /// "system" or "user (name)".
    pub name: String,
    pub path: PathBuf,
    pub user: Option<String>,
    pub refs: Vec<FlatpakRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeftoverData {
    pub user: String,
    pub app_id: String,
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FlatpakReport {
    pub installations: Vec<Installation>,
    /// `~/.var/app/<id>` folders for apps that aren't installed anymore.
    pub leftover_data: Vec<LeftoverData>,
}

pub fn analyze(host: &Host, users: &[User]) -> FlatpakReport {
    let mut installations = Vec::new();
    if let Some(i) = read_installation(host, "system".into(), Path::new("/var/lib/flatpak"), None) {
        installations.push(i);
    }
    for u in users {
        let path = u.home.join(".local/share/flatpak");
        if let Some(i) = read_installation(
            host,
            format!("user ({})", u.name),
            &path,
            Some(u.name.clone()),
        ) {
            installations.push(i);
        }
    }
    let run = resolve_usage(&installations, false);
    let with_sdks = resolve_usage(&installations, true);
    for (i, inst) in installations.iter_mut().enumerate() {
        for (j, r) in inst.refs.iter_mut().enumerate() {
            if r.kind != RefKind::Runtime {
                continue;
            }
            r.used_by = run.get(&(i, j)).cloned().unwrap_or_default();
            r.sdk_for = with_sdks
                .get(&(i, j))
                .map(|all| all.difference(&r.used_by).cloned().collect())
                .unwrap_or_default();
        }
    }
    let leftover_data = leftovers(host, users, &installations);
    FlatpakReport {
        installations,
        leftover_data,
    }
}

fn read_installation(
    host: &Host,
    name: String,
    path: &Path,
    user: Option<String>,
) -> Option<Installation> {
    let local = host.path(path);
    if !local.join("repo").is_dir() {
        return None;
    }
    let pinned: HashSet<String> = crate::host::read_text(&local.join("repo/config"))
        .ok()
        .and_then(|t| {
            KeyFile::parse(&t).get("core", "xa.pinned").map(|v| {
                v.split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default();

    let mut found = Vec::new();
    for kind in [RefKind::App, RefKind::Runtime] {
        for (id, arch, branch, dir) in list_deploys(&local.join(kind.dir())) {
            found.push((kind, id, arch, branch, dir));
        }
    }
    let mut refs: Vec<FlatpakRef> = found
        .into_par_iter()
        .filter_map(|(kind, id, arch, branch, dir)| {
            let meta = KeyFile::parse(&crate::host::read_text(&dir.join("metadata")).ok()?);
            // Deployed files are hard links to repo objects: 2 links = ours alone.
            let usage = du::usage(&dir, 2);
            let mut r = FlatpakRef {
                kind,
                runtime: (kind == RefKind::App)
                    .then(|| meta.get("Application", "runtime"))
                    .flatten()
                    .map(|r| format!("runtime/{r}")),
                extension_of: meta.get("ExtensionOf", "ref").map(str::to_owned),
                pinned: false,
                bytes: usage.bytes,
                exclusive_bytes: usage.exclusive_bytes,
                used_by: BTreeSet::new(),
                sdk: meta
                    .get("Application", "sdk")
                    .or_else(|| meta.get("Runtime", "sdk"))
                    .map(|r| format!("runtime/{r}")),
                sdk_for: BTreeSet::new(),
                exact: None,
                ext_points: ext_points(&meta, &branch),
                id,
                arch,
                branch,
            };
            r.pinned = pinned.contains(&r.full_ref());
            Some(r)
        })
        .collect();
    refs.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    Some(Installation {
        name,
        path: path.to_path_buf(),
        user,
        refs,
    })
}

/// `<kind dir>/<id>/<arch>/<branch>/active` → resolved deploy directories.
fn list_deploys(kind_dir: &Path) -> Vec<(String, String, String, PathBuf)> {
    let mut out = Vec::new();
    let name = |e: &fs::DirEntry| e.file_name().to_string_lossy().into_owned();
    for id in fs::read_dir(kind_dir).into_iter().flatten().flatten() {
        for arch in fs::read_dir(id.path()).into_iter().flatten().flatten() {
            for branch in fs::read_dir(arch.path()).into_iter().flatten().flatten() {
                if let Ok(active) = fs::canonicalize(branch.path().join("active")) {
                    out.push((name(&id), name(&arch), name(&branch), active));
                }
            }
        }
    }
    out
}

fn ext_points(meta: &KeyFile, branch: &str) -> Vec<ExtPoint> {
    meta.sections()
        .filter_map(|(sec, kv)| {
            let name = sec.strip_prefix("Extension ")?;
            let get = |k: &str| kv.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
            let versions = match (get("versions"), get("version")) {
                (Some(vs), _) => vs
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                (None, Some(v)) => vec![v.to_string()],
                (None, None) => vec![branch.to_string()],
            };
            Some(ExtPoint {
                name: name.to_string(),
                versions,
            })
        })
        .collect()
}

/// Work out which apps need each runtime and extension, across all
/// installations (a user app can use a system runtime).
///
/// Errs on the side of "used": an extension point matches any extension
/// whose id starts with the point's name.
///
/// With `include_sdks`, an app's (or used runtime's) SDK and its extensions
/// count as used too, matching Flatpak's own `--unused` logic.
fn resolve_usage(
    installs: &[Installation],
    include_sdks: bool,
) -> HashMap<(usize, usize), BTreeSet<String>> {
    type Key = (usize, usize);
    let all: Vec<Key> = installs
        .iter()
        .enumerate()
        .flat_map(|(i, inst)| (0..inst.refs.len()).map(move |j| (i, j)))
        .collect();
    let get = |k: Key| &installs[k.0].refs[k.1];

    let mut by_full: HashMap<String, Vec<Key>> = HashMap::new();
    let mut ext_children: HashMap<String, Vec<Key>> = HashMap::new();
    for &k in &all {
        by_full.entry(get(k).full_ref()).or_default().push(k);
        if let Some(parent) = &get(k).extension_of {
            ext_children.entry(parent.clone()).or_default().push(k);
        }
    }

    let mut users: HashMap<Key, BTreeSet<String>> = HashMap::new();
    let mut queue: Vec<Key> = Vec::new();
    for &k in &all {
        if get(k).kind == RefKind::App {
            users.insert(k, BTreeSet::from([get(k).id.clone()]));
            queue.push(k);
        }
    }

    while let Some(k) = queue.pop() {
        let u = users[&k].clone();
        let r = get(k);
        let mut targets: Vec<Key> = Vec::new();
        if let Some(rt) = &r.runtime {
            targets.extend(by_full.get(rt).into_iter().flatten());
        }
        if include_sdks && let Some(sdk) = &r.sdk {
            targets.extend(by_full.get(sdk).into_iter().flatten());
        }
        for p in &r.ext_points {
            for &e in &all {
                let ext = get(e);
                let name_ok = ext.id == p.name
                    || (ext.id.starts_with(&p.name) && ext.id[p.name.len()..].starts_with('.'));
                if ext.kind == RefKind::Runtime && name_ok && p.versions.contains(&ext.branch) {
                    targets.push(e);
                }
            }
        }
        targets.extend(ext_children.get(&r.full_ref()).into_iter().flatten());

        for t in targets {
            if t == k {
                continue;
            }
            let set = users.entry(t).or_default();
            let before = set.len();
            set.extend(u.iter().cloned());
            if set.len() != before {
                queue.push(t);
            }
        }
    }

    users
}

fn leftovers(host: &Host, users: &[User], installs: &[Installation]) -> Vec<LeftoverData> {
    let mut out = Vec::new();
    for u in users {
        let installed: HashSet<&str> = installs
            .iter()
            .filter(|i| i.user.is_none() || i.user.as_deref() == Some(u.name.as_str()))
            .flat_map(|i| &i.refs)
            .filter(|r| r.kind == RefKind::App)
            .map(|r| r.id.as_str())
            .collect();
        let dir = u.home.join(".var/app");
        for e in fs::read_dir(host.path(&dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let id = e.file_name().to_string_lossy().into_owned();
            if installed.contains(id.as_str()) {
                continue;
            }
            out.push(LeftoverData {
                user: u.name.clone(),
                bytes: du::usage(&e.path(), 1).bytes,
                path: dir.join(&id),
                app_id: id,
            });
        }
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(kind: RefKind, id: &str, branch: &str, meta: &str) -> FlatpakRef {
        let meta = KeyFile::parse(meta);
        FlatpakRef {
            kind,
            id: id.into(),
            arch: "x86_64".into(),
            branch: branch.into(),
            runtime: meta
                .get("Application", "runtime")
                .map(|r| format!("runtime/{r}")),
            extension_of: meta.get("ExtensionOf", "ref").map(str::to_owned),
            pinned: false,
            bytes: 0,
            exclusive_bytes: 0,
            used_by: BTreeSet::new(),
            sdk: meta
                .get("Application", "sdk")
                .map(|r| format!("runtime/{r}")),
            sdk_for: BTreeSet::new(),
            exact: None,
            ext_points: ext_points(&meta, branch),
        }
    }

    #[test]
    fn runtime_usage_separates_sdks_and_unused() {
        use RefKind::*;
        let inst = Installation {
            name: "system".into(),
            path: "/x".into(),
            user: None,
            refs: vec![
                r(
                    App,
                    "org.App",
                    "stable",
                    "[Application]\nruntime=org.P/x86_64/1\nsdk=org.S/x86_64/1\n[Extension org.App.Locale]\n",
                ),
                r(
                    Runtime,
                    "org.P",
                    "1",
                    "[Runtime]\n[Extension org.P.GL]\nversions=1;1-extra\n",
                ),
                r(Runtime, "org.P.GL.default", "1-extra", "[Runtime]\n"),
                r(
                    Runtime,
                    "org.App.Locale",
                    "stable",
                    "[ExtensionOf]\nref=app/org.App/x86_64/stable\n",
                ),
                r(
                    Runtime,
                    "org.S",
                    "1",
                    "[Runtime]\n[Extension org.S.Locale]\n",
                ),
                r(
                    Runtime,
                    "org.S.Locale",
                    "1",
                    "[ExtensionOf]\nref=runtime/org.S/x86_64/1\n",
                ),
                r(Runtime, "org.Old", "0", "[Runtime]\n"),
                r(Runtime, "org.P.GLX", "1", "[Runtime]\n"),
            ],
        };
        let installs = vec![inst];
        let run = resolve_usage(&installs, false);
        let all = resolve_usage(&installs, true);
        let used = |i: usize, m: &HashMap<(usize, usize), BTreeSet<String>>| {
            m.get(&(0, i)).is_some_and(|u| u.contains("org.App"))
        };
        assert!(used(1, &run), "runtime used");
        assert!(used(2, &run), "GL extension matched by point + version");
        assert!(used(3, &run), "app locale used");
        assert!(!used(4, &run) && used(4, &all), "SDK only used with sdks");
        assert!(!used(5, &run) && used(5, &all), "SDK locale follows SDK");
        assert!(!used(6, &all), "old runtime unused");
        assert!(!used(7, &all), "prefix must end at a dot");
    }
}
