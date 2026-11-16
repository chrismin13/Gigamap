//! Deleting for cleanup steps. A delete never leaves the disk and mount it
//! starts on (so it can't reach into e.g. the Flatpak document portal or a
//! bind-mounted folder) and never follows symlinks. It works on open folder
//! handles (`openat`/`unlinkat`), so a folder swapped for a symlink halfway
//! through can't redirect it.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, StatxFlags};
use rustix::io::Errno;

use crate::mounts::Place;

/// Delete `path` (a file, symlink or whole folder). It must be on the same
/// disk and mount as the folder it is in. Missing is fine.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other(format!("can't delete {}", path.display())));
    };
    let fd = match open_dir(CWD, parent, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    let here = fd_place(&fd)?;
    remove_at(&fd, &cstr(name)?, here, path)
}

/// Delete everything inside `dir` that is on the same disk and mount as
/// `dir`, keeping `dir` itself.
pub fn remove_contents(dir: &Path) -> io::Result<()> {
    let fd = open_dir(CWD, dir, false)?;
    let here = fd_place(&fd)?;
    clear(&fd, here, dir)
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(io::Error::other)
}

fn open_dir(at: impl AsFd, p: impl rustix::path::Arg, nofollow: bool) -> io::Result<OwnedFd> {
    let mut flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if nofollow {
        flags |= OFlags::NOFOLLOW;
    }
    Ok(rustix::fs::openat(at, p, flags, Mode::empty())?)
}

fn fd_place(fd: impl AsFd) -> io::Result<Place> {
    let st = rustix::fs::statx(fd, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    Ok((st.stx_dev_major, st.stx_dev_minor, st.stx_mnt_id))
}

fn clear(fd: &OwnedFd, here: Place, shown: &Path) -> io::Result<()> {
    // Read all names first; deleting while reading a folder can skip entries.
    let mut names = Vec::new();
    for e in rustix::fs::Dir::read_from(fd)? {
        let e = e?;
        let n = e.file_name();
        if n != c"." && n != c".." {
            names.push(n.to_owned());
        }
    }
    let mut first_err = None;
    for n in names {
        let p = shown.join(OsStr::from_bytes(n.as_bytes()));
        if let Err(e) = remove_at(fd, &n, here, &p) {
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn remove_at(parent: &OwnedFd, name: &CStr, here: Place, shown: &Path) -> io::Result<()> {
    let st = match rustix::fs::statx(
        parent,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    ) {
        Err(Errno::NOENT) => return Ok(()),
        r => r?,
    };
    let elsewhere = || {
        io::Error::other(format!(
            "{} is another disk or mount; left alone",
            shown.display()
        ))
    };
    if (st.stx_dev_major, st.stx_dev_minor, st.stx_mnt_id) != here {
        return Err(elsewhere());
    }
    let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", shown.display()));
    if FileType::from_raw_mode(st.stx_mode.into()) == FileType::Directory {
        let fd = open_dir(parent, name, true).map_err(named)?;
        if fd_place(&fd)? != here {
            return Err(elsewhere());
        }
        clear(&fd, here, shown)?;
        rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| named(e.into()))
    } else {
        rustix::fs::unlinkat(parent, name, AtFlags::empty()).map_err(|e| named(e.into()))
    }
}
