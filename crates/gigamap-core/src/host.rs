use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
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

/// Largest file [`read_file`] reads: settings and lists, never data.
const MAX_READ: u64 = 64 << 20;

/// Open a regular file for reading. As root Gigamap reads files in users'
/// homes (Steam, Docker, VM and container settings), and a user could put a
/// pipe there that never answers or a link to a device like `/dev/zero`:
/// those are refused instead of hanging or filling memory.
pub fn open_file(path: &Path) -> io::Result<File> {
    // Opening a pipe would wait for a writer; non-blocking returns at once.
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} isn't a regular file", path.display()),
        ));
    }
    Ok(f)
}

/// Read a whole (settings) file safely: see [`open_file`]; at most 64 MiB.
pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    open_file(path)?.take(MAX_READ + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_READ {
        return Err(io::Error::other(format!("{} is too big", path.display())));
    }
    Ok(buf)
}

/// [`read_file`] as text.
pub fn read_text(path: &Path) -> io::Result<String> {
    String::from_utf8(read_file(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
