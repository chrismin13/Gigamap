//! Local users whose home folders we look into (Flatpak user installs,
//! rootless containers, ~/.var/app…).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::host::Host;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub name: String,
    pub uid: u32,
    /// Host path with symlinks resolved (`/home/x` → `/var/home/x`).
    pub home: PathBuf,
}

pub fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// root plus regular users (uid 1000–59999) whose home folder exists.
pub fn users(host: &Host) -> Vec<User> {
    let Ok(passwd) = fs::read_to_string(host.path(Path::new("/etc/passwd"))) else {
        return Vec::new();
    };
    let mut out: Vec<User> = Vec::new();
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        let Ok(uid) = f[2].parse::<u32>() else {
            continue;
        };
        if uid != 0 && !(1000..60000).contains(&uid) {
            continue;
        }
        // Resolve on the host side so /home → /var/home on atomic systems.
        let Ok(local) = fs::canonicalize(host.path(Path::new(f[5]))) else {
            continue;
        };
        let home = PathBuf::from("/").join(host.host_path(&local));
        if !local.is_dir() || out.iter().any(|u| u.home == home) {
            continue;
        }
        out.push(User {
            name: f[0].to_string(),
            uid,
            home,
        });
    }
    out
}
