use std::path::{Path, PathBuf};

/// Where the host's filesystem is visible from this process.
///
/// Natively this is `/`. Inside a Flatpak the host tree is exposed under a
/// prefix (e.g. `/run/host`), so every host path we open goes through
/// [`Host::path`], and every path we classify goes back through
/// [`Host::host_path`].
#[derive(Debug, Clone)]
pub struct Host {
    root: PathBuf,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
        }
    }
}

impl Host {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn is_native(&self) -> bool {
        self.root == Path::new("/")
    }

    /// Turn a host path (e.g. `/var/home`) into a path this process can open.
    pub fn path(&self, host_path: &Path) -> PathBuf {
        if self.is_native() {
            host_path.to_path_buf()
        } else {
            self.root
                .join(host_path.strip_prefix("/").unwrap_or(host_path))
        }
    }

    /// Inverse of [`Host::path`]. The result may lack a leading `/`; callers
    /// compare by normal components only.
    pub fn host_path<'a>(&self, local: &'a Path) -> &'a Path {
        if self.is_native() {
            local
        } else {
            local.strip_prefix(&self.root).unwrap_or(local)
        }
    }
}
