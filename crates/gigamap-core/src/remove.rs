//! Deleting for cleanup steps. A delete never leaves the disk and mount it
//! starts on (so it can't reach into e.g. the Flatpak document portal or a
//! bind-mounted folder) and never follows symlinks inside what it deletes.
//! It works on open folder handles (`openat`/`unlinkat`), so a folder
//! swapped for a symlink halfway through can't redirect it. On the way to
//! what it deletes it only follows symlinks made by root or by the user
//! running it (see [`open_dir_safely`]).

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, StatxFlags};
use rustix::io::Errno;

use crate::mounts::Place;

/// Delete `path` (a file, symlink or whole folder). It must be on the same
/// disk and mount as the folder it is in. Missing is fine.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    remove_tree_with(path, false)
}

/// Like [`remove_tree`], but makes each folder writable before emptying it,
/// for trees a tool marks read-only (Go's module cache). Only works on
/// folders the caller owns.
pub fn remove_read_only_tree(path: &Path) -> io::Result<()> {
    remove_tree_with(path, true)
}

fn remove_tree_with(path: &Path, unlock: bool) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other(format!("can't delete {}", path.display())));
    };
    let fd = match open_dir_safely(parent, true) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    let here = fd_place(&fd)?;
    remove_at(&fd, &cstr(name)?, here, path, unlock)
}

/// Delete everything inside `dir` that is on the same disk and mount as
/// `dir`, keeping `dir` itself. `dir` must be a real folder, not a link to
/// one (whose target holds something else, e.g. a cache folder linked to
/// Documents).
pub fn remove_contents(dir: &Path) -> io::Result<()> {
    let fd = open_dir_safely(dir, false)?;
    let here = fd_place(&fd)?;
    clear(&fd, here, dir, false)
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

/// Open the folder at absolute `path`, following a symlink on the way only
/// if root or this process's user made it, and one at the very end only if
/// `follow_last`.
///
/// Another user who can write to a folder on the way (a shared games drive,
/// another disk's top folder) could otherwise swap a folder for a link into
/// this user's files between planning and deleting, and have them delete
/// or move their own files without meaning to.
pub(crate) fn open_dir_safely(path: &Path, follow_last: bool) -> io::Result<OwnedFd> {
    let me = rustix::process::geteuid().as_raw();
    open_dir_trusting(path, follow_last, &|uid| uid == 0 || uid == me)
}

fn open_dir_trusting(
    path: &Path,
    follow_last: bool,
    trusted: &dyn Fn(u32) -> bool,
) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(io::Error::other(format!(
            "not an absolute path: {}",
            path.display()
        )));
    }
    // Components still to open, the next one last.
    let mut todo: Vec<Vec<u8>> = Vec::new();
    let push = |todo: &mut Vec<Vec<u8>>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::Normal(n) => todo.push(n.as_bytes().to_vec()),
                Component::ParentDir => todo.push(b"..".to_vec()),
                Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            }
        }
    };
    push(&mut todo, path);
    let mut fd = open_dir(CWD, c"/", false)?;
    let mut links = 0;
    while let Some(part) = todo.pop() {
        let last = todo.is_empty();
        let name = CString::new(part).map_err(io::Error::other)?;
        let err = match open_dir(&fd, name.as_c_str(), true) {
            Ok(next) => {
                fd = next;
                continue;
            }
            Err(e) => e,
        };
        // A symlink fails with ELOOP or ENOTDIR; anything else is an error.
        if !matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(err);
        }
        let shown = || path.display();
        let link = rustix::fs::openat(
            &fd,
            name.as_c_str(),
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let st = rustix::fs::fstat(&link)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::Symlink {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        if last && !follow_last {
            return Err(io::Error::other(format!(
                "{} is a link to another folder; left alone",
                shown()
            )));
        }
        if !trusted(st.st_uid) {
            return Err(io::Error::other(format!(
                "a link on the way to {} was made by another user; not followed",
                shown()
            )));
        }
        links += 1;
        if links > 40 {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        // Read from the link just checked, so it can't be swapped meanwhile.
        let target = rustix::fs::readlinkat(&link, c"", Vec::new())?;
        let target = Path::new(OsStr::from_bytes(target.as_bytes()));
        if target.is_absolute() {
            fd = open_dir(CWD, c"/", false)?;
        }
        push(&mut todo, target);
    }
    Ok(fd)
}

fn fd_place(fd: impl AsFd) -> io::Result<Place> {
    let st = rustix::fs::statx(fd, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    Ok((st.stx_dev_major, st.stx_dev_minor, st.stx_mnt_id))
}

fn clear(fd: &OwnedFd, here: Place, shown: &Path, unlock: bool) -> io::Result<()> {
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
        if let Err(e) = remove_at(fd, &n, here, &p, unlock) {
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn remove_at(
    parent: &OwnedFd,
    name: &CStr,
    here: Place,
    shown: &Path,
    unlock: bool,
) -> io::Result<()> {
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
        if unlock {
            let mode = rustix::fs::fstat(&fd)?.st_mode & 0o7777;
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(mode | 0o700))
                .map_err(|e| named(e.into()))?;
        }
        clear(&fd, here, shown, unlock)?;
        rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| named(e.into()))
    } else {
        rustix::fs::unlinkat(parent, name, AtFlags::empty()).map_err(|e| named(e.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};

    /// A link on the way to what's deleted is followed only if a trusted
    /// user made it: another user's link into this user's files must not
    /// redirect a delete there. A link at the folder being emptied is never
    /// followed.
    #[test]
    fn follows_only_trusted_links_and_never_empties_a_linked_folder() {
        let root = std::env::temp_dir().join(format!("gigamap-remove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let docs = root.join("home/Documents");
        fs::create_dir_all(docs.join("123")).unwrap();
        fs::write(docs.join("123/keep.txt"), b"precious").unwrap();
        fs::create_dir_all(root.join("shared")).unwrap();
        // "Someone" swapped shared/steamapps for a link into the home.
        symlink("../home/Documents", root.join("shared/steamapps")).unwrap();
        let via_link = root.join("shared/steamapps");

        let ino = |fd: &OwnedFd| rustix::fs::fstat(fd).unwrap().st_ino;
        let only_root = |uid: u32| uid == 0;
        assert!(open_dir_trusting(&via_link.join("123"), true, &only_root).is_err());
        let fd = open_dir_trusting(&via_link.join("123"), true, &|_| true).unwrap();
        assert_eq!(ino(&fd), fs::metadata(docs.join("123")).unwrap().ino());
        assert!(open_dir_trusting(&via_link, false, &|_| true).is_err());

        // Our own link is trusted; emptying through a link is refused.
        assert!(remove_contents(&via_link).is_err());
        symlink(&docs, root.join("cache")).unwrap();
        assert!(remove_contents(&root.join("cache")).is_err());
        assert_eq!(fs::read(docs.join("123/keep.txt")).unwrap(), b"precious");
        remove_tree(&via_link.join("123")).unwrap();
        assert!(!docs.join("123").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
