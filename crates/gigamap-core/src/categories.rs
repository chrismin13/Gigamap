//! Path-based categories for the "where does my disk go" breakdown.
//!
//! Patterns are host paths where `*` matches exactly one path component.
//! `~/` stands for any home folder: `/var/home/*/` on atomic systems, and
//! `/home/*/` elsewhere. `/home/linuxbrew` likewise matches both.
//! A directory takes the category of the first pattern that matches it,
//! otherwise it inherits its parent's, so deeper patterns override shallower
//! ones (e.g. `.var/app/com.valvesoftware.Steam` inside Flatpak app data).

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Category {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    #[serde(skip)]
    pub patterns: &'static [&'static str],
}

pub type CategoryId = usize;

pub const CATEGORIES: &[Category] = &[
    Category {
        id: "os",
        name: "Operating system",
        description: "Your system itself: the OS image, extra packages you added on top, and the previous version kept so you can roll back",
        patterns: &["/sysroot/ostree"],
    },
    Category {
        id: "flatpak",
        name: "Apps",
        description: "Apps from your software center (Flatpak), plus the shared parts they need to run (runtimes)",
        patterns: &["/var/lib/flatpak", "~/.local/share/flatpak"],
    },
    Category {
        id: "flatpak-data",
        name: "App data & settings",
        description: "Settings, logins and files your apps keep for themselves (in ~/.var/app)",
        patterns: &["~/.var/app"],
    },
    Category {
        id: "containers",
        name: "Containers & Distroboxes",
        description: "Separate Linux environments that run inside your system (Podman, Docker, Distrobox, Toolbox), and the images they're made from",
        patterns: &[
            "/var/lib/containers",
            "/var/lib/docker",
            "/var/lib/containerd",
            "~/.local/share/containers",
            "~/.local/share/docker",
        ],
    },
    Category {
        id: "games",
        name: "Games (Steam)",
        description: "Steam, your installed games and their caches",
        patterns: &[
            "~/.local/share/Steam",
            "~/.steam",
            "~/.var/app/com.valvesoftware.Steam",
        ],
    },
    Category {
        id: "android",
        name: "Android apps (Waydroid)",
        description: "The Android system and apps used by Waydroid",
        patterns: &["/var/lib/waydroid", "~/.local/share/waydroid"],
    },
    Category {
        id: "vms",
        name: "Virtual machines",
        description: "Virtual computers' disks (GNOME Boxes, virt-manager, VirtualBox)",
        patterns: &[
            "/var/lib/libvirt/images",
            "~/VirtualBox VMs",
            "~/.local/share/libvirt/images",
            "~/.local/share/gnome-boxes",
            "~/.var/app/org.gnome.Boxes",
        ],
    },
    Category {
        id: "homebrew",
        name: "Homebrew",
        description: "Command-line tools installed with brew",
        patterns: &["/home/linuxbrew"],
    },
    Category {
        id: "logs",
        name: "System logs & crash reports",
        description: "Records your system keeps of what happened, and copies of crashed programs' memory (crash dumps), for troubleshooting",
        patterns: &["/var/log", "/var/lib/systemd/coredump"],
    },
    Category {
        id: "caches",
        name: "Caches & temporary files",
        description: "Copies apps keep so they load faster; apps recreate them if deleted",
        patterns: &["/var/cache", "/var/tmp", "~/.cache"],
    },
    Category {
        id: "trash",
        name: "Trash",
        description: "Files you deleted that are still in the trash",
        patterns: &["~/.local/share/Trash"],
    },
    Category {
        id: "home",
        name: "Your files",
        description: "Documents, downloads, pictures and everything else in your home folder",
        patterns: &["/var/home", "/home", "/var/roothome", "/root"],
    },
    Category {
        id: "snapshots",
        name: "Snapshots & hidden storage",
        description: "Saved earlier states of your disk (snapshots) and storage areas that don't appear as normal folders",
        // Where snapper's snapshots are visible (also under /var/home); the rest
        // aren't mounted.
        patterns: &["/.snapshots", "/home/.snapshots"],
    },
    Category {
        id: "system",
        name: "Other system data",
        description: "Everything else your system stores",
        patterns: &[],
    },
];

/// Category for anything no pattern claims.
pub fn fallback() -> CategoryId {
    CATEGORIES.len() - 1
}

/// Index of the category with this id.
pub fn by_id(id: &str) -> Option<CategoryId> {
    CATEGORIES.iter().position(|c| c.id == id)
}

#[derive(Debug, Clone)]
pub struct Rules {
    rules: Vec<(Vec<String>, CategoryId)>,
    max_depth: usize,
}

impl Rules {
    pub fn builtin() -> Self {
        let mut rules = Vec::new();
        for (id, cat) in CATEGORIES.iter().enumerate() {
            for p in cat.patterns {
                let (prefixes, rest): (&[&str], &str) = if let Some(r) = p.strip_prefix("~/") {
                    (&["/var/home/*/", "/home/*/"], r)
                } else if let Some(r) = p.strip_prefix("/home/") {
                    (&["/var/home/", "/home/"], r)
                } else {
                    (&[""], p)
                };
                for pre in prefixes {
                    let comps: Vec<String> = format!("{pre}{rest}")
                        .split('/')
                        .filter(|c| !c.is_empty())
                        .map(str::to_owned)
                        .collect();
                    rules.push((comps, id));
                }
            }
        }
        let max_depth = rules.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
        Self { rules, max_depth }
    }

    /// Add folders that start a category, found on this computer (e.g. a
    /// Steam library on another drive). They win over the built-in patterns
    /// for the same folder.
    pub fn with_folders(mut self, folders: &[(PathBuf, CategoryId)]) -> Self {
        let mut extra: Vec<(Vec<String>, CategoryId)> = folders
            .iter()
            .filter_map(|(p, id)| {
                let comps: Option<Vec<String>> = normal_components(p, usize::MAX)
                    .into_iter()
                    .map(|c| c.to_str().filter(|c| *c != "*").map(str::to_owned))
                    .collect();
                comps.filter(|c| !c.is_empty()).map(|c| (c, *id))
            })
            .collect();
        extra.append(&mut self.rules);
        self.rules = extra;
        self.max_depth = self.rules.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
        self
    }

    /// The category a directory starts, if any.
    pub fn match_dir(&self, host_path: &Path) -> Option<CategoryId> {
        let comps = normal_components(host_path, self.max_depth + 1);
        if comps.len() > self.max_depth {
            return None;
        }
        self.match_comps(&comps)
    }

    /// Category of any path: that of its deepest ancestor (or itself) that
    /// starts one. Same result the scanner gives files under that path.
    pub fn categorize(&self, host_path: &Path) -> CategoryId {
        let comps = normal_components(host_path, self.max_depth);
        (1..=comps.len())
            .rev()
            .find_map(|n| self.match_comps(&comps[..n]))
            .unwrap_or(fallback())
    }

    fn match_comps(&self, comps: &[&OsStr]) -> Option<CategoryId> {
        self.rules.iter().find_map(|(pat, id)| {
            (pat.len() == comps.len()
                && pat
                    .iter()
                    .zip(comps)
                    .all(|(p, c)| p == "*" || OsStr::new(p) == *c))
            .then_some(*id)
        })
    }
}

fn normal_components(p: &Path, limit: usize) -> Vec<&OsStr> {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorizes_paths() {
        let r = Rules::builtin();
        let id = |p: &str| CATEGORIES[r.categorize(Path::new(p))].id;
        assert_eq!(id("/var/home/a/.cache/pip/x/y.whl"), "caches");
        assert_eq!(id("/var/home/a/Documents/x.pdf"), "home");
        assert_eq!(
            id("/var/home/a/.var/app/com.valvesoftware.Steam/x"),
            "games"
        );
        assert_eq!(id("/var/home/linuxbrew/bin/x"), "homebrew");
        assert_eq!(id("/sysroot/ostree/repo/objects/ab/cd.file"), "os");
        assert_eq!(id("/var/lib/foo"), "system");
        assert_eq!(id("/var/lib/systemd/coredump/core.x.zst"), "logs");
        assert_eq!(id("/var/home/a/.local/share/docker/volumes"), "containers");
        // Regular distros: homes in /home, root's in /root.
        assert_eq!(id("/home/a/.cache/x"), "caches");
        assert_eq!(id("/home/a/Documents/x.pdf"), "home");
        assert_eq!(id("/home/a/.var/app/org.gnome.Boxes/x"), "vms");
        assert_eq!(id("/home/linuxbrew/.linuxbrew/bin/x"), "homebrew");
        assert_eq!(id("/root/x"), "home");
        assert_eq!(id("/home/.snapshots/1/snapshot/x"), "snapshots");
        // The scanner relies on match_dir only matching a pattern's exact depth.
        assert!(r.match_dir(Path::new("/var/home/a/.cache/pip")).is_none());
    }
}
