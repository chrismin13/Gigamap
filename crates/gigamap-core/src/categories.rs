//! Path-based categories for the "where does my disk go" breakdown.
//!
//! Patterns are host paths where `*` matches exactly one path component.
//! A directory takes the category of the first pattern that matches it,
//! otherwise it inherits its parent's, so deeper patterns override shallower
//! ones (e.g. `.var/app/com.valvesoftware.Steam` inside Flatpak app data).

use std::ffi::OsStr;
use std::path::{Component, Path};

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
        description: "OS images managed by rpm-ostree/bootc, including layered packages and rollback deployments",
        patterns: &["/sysroot/ostree"],
    },
    Category {
        id: "flatpak",
        name: "Flatpak apps & runtimes",
        description: "Installed Flatpak applications and the runtimes they depend on",
        patterns: &["/var/lib/flatpak", "/var/home/*/.local/share/flatpak"],
    },
    Category {
        id: "flatpak-data",
        name: "Flatpak app data",
        description: "Settings, caches and files Flatpak apps keep in ~/.var/app",
        patterns: &["/var/home/*/.var/app"],
    },
    Category {
        id: "containers",
        name: "Containers & distroboxes",
        description: "Podman/Docker images and containers, including distrobox and toolbox",
        patterns: &[
            "/var/lib/containers",
            "/var/lib/docker",
            "/var/home/*/.local/share/containers",
        ],
    },
    Category {
        id: "games",
        name: "Games (Steam)",
        description: "Steam installs, game libraries and shader caches",
        patterns: &[
            "/var/home/*/.local/share/Steam",
            "/var/home/*/.steam",
            "/var/home/*/.var/app/com.valvesoftware.Steam",
        ],
    },
    Category {
        id: "android",
        name: "Android (Waydroid)",
        description: "Waydroid images and Android app data",
        patterns: &["/var/lib/waydroid", "/var/home/*/.local/share/waydroid"],
    },
    Category {
        id: "vms",
        name: "Virtual machines",
        description: "Disk images for libvirt, virt-manager and GNOME Boxes",
        patterns: &[
            "/var/lib/libvirt/images",
            "/var/home/*/.local/share/libvirt/images",
            "/var/home/*/.local/share/gnome-boxes",
            "/var/home/*/.var/app/org.gnome.Boxes",
        ],
    },
    Category {
        id: "homebrew",
        name: "Homebrew",
        description: "Packages installed with brew",
        patterns: &["/var/home/linuxbrew"],
    },
    Category {
        id: "logs",
        name: "Logs",
        description: "System journal and log files",
        patterns: &["/var/log"],
    },
    Category {
        id: "caches",
        name: "Caches & temporary files",
        description: "Data apps can regenerate: ~/.cache, /var/cache, /var/tmp",
        patterns: &["/var/cache", "/var/tmp", "/var/home/*/.cache"],
    },
    Category {
        id: "trash",
        name: "Trash",
        description: "Files moved to the trash but not yet deleted",
        patterns: &["/var/home/*/.local/share/Trash"],
    },
    Category {
        id: "home",
        name: "Personal files",
        description: "Everything else in home folders",
        patterns: &["/var/home", "/var/roothome"],
    },
    Category {
        id: "snapshots",
        name: "Snapshots & hidden subvolumes",
        description: "Data that only exists in btrfs snapshots or subvolumes that aren't mounted",
        patterns: &[],
    },
    Category {
        id: "system",
        name: "Other system data",
        description: "Everything else on the filesystem",
        patterns: &[],
    },
];

/// Category for anything no pattern claims.
pub fn fallback() -> CategoryId {
    CATEGORIES.len() - 1
}

pub struct Rules {
    rules: Vec<(Vec<String>, CategoryId)>,
    max_depth: usize,
}

impl Rules {
    pub fn builtin() -> Self {
        let mut rules = Vec::new();
        for (id, cat) in CATEGORIES.iter().enumerate() {
            for p in cat.patterns {
                let comps: Vec<String> = p
                    .split('/')
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned)
                    .collect();
                rules.push((comps, id));
            }
        }
        let max_depth = rules.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
        Self { rules, max_depth }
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

    fn cat(p: &str) -> Option<&'static str> {
        Rules::builtin()
            .match_dir(Path::new(p))
            .map(|i| CATEGORIES[i].id)
    }

    #[test]
    fn matches_wildcards_and_exact_depth() {
        assert_eq!(cat("/var/home/alice/.cache"), Some("caches"));
        assert_eq!(cat("/var/home/alice/.cache/foo"), None);
        assert_eq!(cat("/var/home"), Some("home"));
        assert_eq!(cat("/var/home/linuxbrew"), Some("homebrew"));
        assert_eq!(cat("var/lib/flatpak"), Some("flatpak"));
        assert_eq!(
            cat("/var/home/a/.var/app/com.valvesoftware.Steam"),
            Some("games")
        );
        assert_eq!(cat("/usr"), None);
    }

    #[test]
    fn categorizes_files_by_deepest_ancestor() {
        let r = Rules::builtin();
        let id = |p: &str| CATEGORIES[r.categorize(Path::new(p))].id;
        assert_eq!(id("/var/home/a/.cache/pip/x/y/z.whl"), "caches");
        assert_eq!(id("/var/home/a/Documents/x.pdf"), "home");
        assert_eq!(
            id("/var/home/a/.var/app/com.valvesoftware.Steam/data/x"),
            "games"
        );
        assert_eq!(id("/sysroot/ostree/repo/objects/ab/cd.file"), "os");
        assert_eq!(id("/var/lib/foo"), "system");
    }
}
