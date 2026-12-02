//! Moving personal files to the trash instead of deleting them, in the
//! freedesktop.org Trash format, so they show up in Files and can be
//! restored from there. <https://specifications.freedesktop.org/trash-spec/latest/>
//!
//! - Home trash: `~/.local/share/Trash/{files,info}`. `$XDG_DATA_HOME` is not
//!   used: inside a Flatpak it points into the sandbox, and the rest of
//!   Gigamap (trash size, "empty trash") looks at this folder too.
//! - Items are moved with a rename, never copied, so trashing is instant and
//!   never needs extra space. A name already in the trash gets a `.2`, `.3`…
//!   suffix; nothing in the trash is ever replaced.
//! - An item on another filesystem (or btrfs subvolume) than the home trash
//!   goes to that filesystem's own trash, `$topdir/.Trash/$uid` or
//!   `$topdir/.Trash-$uid`, as the spec says. If neither works the item is
//!   left where it is; it is not copied into the home trash.
//! - `directorysizes` (an optional cache of folder sizes in the trash) is not
//!   written; file managers fill in missing entries themselves.
//! - Must run as the owner of the files, like every action on a user's files.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, StatxFlags};

use crate::host::Host;
use crate::mounts::place;
use crate::remove::open_dir_safely;
use crate::users;

/// A user's home trash (host path).
pub fn home_trash(home: &Path) -> PathBuf {
    home.join(".local/share/Trash")
}

/// Move `item` (a host path) to the trash of the user running this process.
/// Returns where it went (a path this process can open), or `None` if the
/// item is already gone.
pub fn put(host: &Host, item: &Path) -> Result<Option<PathBuf>> {
    let uid = users::current_uid();
    let user = users::users(host)
        .into_iter()
        .find(|u| u.uid == uid)
        .context("can't find your home folder")?;
    put_for(host, &user.home, uid, item)
}

fn put_for(host: &Host, home: &Path, uid: u32, item: &Path) -> Result<Option<PathBuf>> {
    let name = match item.file_name() {
        Some(n) if item.is_absolute() => n,
        _ => bail!("can't move {} to the trash", item.display()),
    };
    let local = host.path(item);
    let parent = local.parent().context("no parent folder")?;
    // Moved by name from its open folder, so the folder can't be swapped for
    // a link to somewhere else in between (see `remove::open_dir_safely`).
    let from = match open_dir_safely(parent, true) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r.with_context(|| format!("opening {}", parent.display()))?,
    };
    let cname = cstr(name)?;
    match rustix::fs::statx(&from, &cname, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        r => drop(r.with_context(|| format!("checking {}", item.display()))?),
    }
    let trash = host.path(&home_trash(home));
    if trash.starts_with(&local) || local.starts_with(&trash) {
        bail!("{} holds the trash itself", item.display());
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&trash)
        .with_context(|| format!("creating {}", trash.display()))?;
    let trash_fd = open_dir_safely(&trash, true)?;
    match move_into(&trash, &trash_fd, &from, &cname, item.as_os_str()) {
        Ok(p) => return Ok(Some(p)),
        Err(e) if e.raw_os_error() != Some(libc::EXDEV) => {
            return Err(e).with_context(|| format!("moving {} to the trash", item.display()));
        }
        Err(_) => {} // another filesystem: use its own trash
    }

    let parent = fs::canonicalize(parent)?;
    let top = topdir(host, &parent)?;
    let relative = parent.join(name);
    let relative = relative.strip_prefix(&top).expect("top is an ancestor");
    let (dir, dir_fd) = topdir_trash(&top, uid).with_context(|| {
        format!(
            "{} is on another disk than your home folder, and that disk has no trash \
             folder Gigamap can use; nothing was moved",
            item.display()
        )
    })?;
    move_into(&dir, &dir_fd, &from, &cname, relative.as_os_str())
        .map(Some)
        .with_context(|| format!("moving {} to {}", item.display(), dir.display()))
}

fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(io::Error::other)
}

/// The topmost folder above `dir` (inclusive) that is still on the same
/// mount and filesystem: the spec's `$topdir`.
fn topdir(host: &Host, dir: &Path) -> io::Result<PathBuf> {
    let here = place(dir)?;
    let root = host.path(Path::new("/"));
    let mut top = dir.to_path_buf();
    for a in dir.ancestors().skip(1) {
        if !a.starts_with(&root) || place(a)? != here {
            break;
        }
        top = a.to_path_buf();
    }
    Ok(top)
}

/// `$topdir/.Trash/$uid` if an administrator set up `$topdir/.Trash`
/// (a real folder with the sticky bit), else `$topdir/.Trash-$uid`.
fn topdir_trash(top: &Path, uid: u32) -> Result<(PathBuf, OwnedFd)> {
    let shared = top.join(".Trash");
    if let Ok(md) = fs::symlink_metadata(&shared)
        && md.is_dir()
        && md.mode() & libc::S_ISVTX != 0
    {
        let dir = shared.join(uid.to_string());
        if let Ok(fd) = own_dir(&dir, uid) {
            return Ok((dir, fd));
        }
    }
    let dir = top.join(format!(".Trash-{uid}"));
    let fd = own_dir(&dir, uid)?;
    Ok((dir, fd))
}

/// Create `dir` (mode 0700) if missing and open it; it must be a real folder
/// owned by `uid`. Other users may be able to write next to it, so it's
/// checked on the open handle, which is then used for everything inside.
fn own_dir(dir: &Path, uid: u32) -> Result<OwnedFd> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let fd = open_dir_safely(dir, false)?;
    if rustix::fs::fstat(&fd)?.st_uid != uid {
        bail!("{} isn't a folder you own", dir.display());
    }
    Ok(fd)
}

/// Write the `.trashinfo` (which reserves a free name), then rename `name`
/// from folder `from` into `trash/files`. `path` is what goes in the info
/// file's `Path=`; `trash` is the trash folder's path, for messages.
fn move_into(
    trash: &Path,
    trash_fd: &OwnedFd,
    from: &OwnedFd,
    name: &CStr,
    path: &OsStr,
) -> io::Result<PathBuf> {
    let sub = |n: &CStr| -> io::Result<OwnedFd> {
        match rustix::fs::mkdirat(trash_fd, n, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(rustix::fs::openat(
            trash_fd,
            n,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    let files = sub(c"files")?;
    let info = sub(c"info")?;
    let content = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encode(path.as_bytes()),
        local_time_now()
    );
    let base = OsStr::from_bytes(name.to_bytes());
    for n in 1..10_000 {
        let mut candidate = base.to_os_string();
        if n > 1 {
            candidate.push(format!(".{n}"));
        }
        let dest = cstr(&candidate)?;
        if rustix::fs::statx(&files, &dest, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::TYPE).is_ok() {
            continue;
        }
        let mut info_name = candidate.clone().into_vec();
        info_name.extend_from_slice(b".trashinfo");
        let info_name = CString::new(info_name).map_err(io::Error::other)?;
        let f = match rustix::fs::openat(
            &info,
            &info_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Err(rustix::io::Errno::EXIST) => continue,
            r => r?,
        };
        let moved = fs::File::from(f)
            .write_all(content.as_bytes())
            .and_then(|_| {
                match rustix::fs::renameat_with(from, name, &files, &dest, RenameFlags::NOREPLACE) {
                    // Filesystems without "don't replace" support; `dest` was
                    // free a moment ago and its name is reserved by the info file.
                    Err(rustix::io::Errno::INVAL) => {
                        rustix::fs::renameat(from, name, &files, &dest)
                    }
                    r => r,
                }
                .map_err(io::Error::from)
            });
        match moved {
            Ok(()) => return Ok(trash.join("files").join(candidate)),
            // Taken in the meantime: try the next name.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let _ = rustix::fs::unlinkat(&info, &info_name, AtFlags::empty());
            }
            Err(e) => {
                let _ = rustix::fs::unlinkat(&info, &info_name, AtFlags::empty());
                return Err(e);
            }
        }
    }
    Err(io::Error::other("no free name in the trash"))
}

/// Percent-encode a path for `Path=` (RFC 2396 style, keeping `/`).
fn encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// `YYYY-MM-DDThh:mm:ss` in local time, as the spec asks.
fn local_time_now() -> String {
    // SAFETY: time and localtime_r only write to the locals passed in.
    let tm = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use crate::cleanup::{Action, apply, plan};
    use crate::host::Host;
    use std::fs;

    /// Leftover app data goes to the trash with a valid `.trashinfo`, never
    /// replaces something already in the trash, and isn't counted as freed.
    #[test]
    fn leftover_app_data_goes_to_trash() {
        let root = std::env::temp_dir().join(format!("gigamap-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("var/home/tester");
        let trash = home.join(".local/share/Trash");
        fs::create_dir_all(root.join("etc")).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        fs::write(
            root.join("etc/passwd"),
            format!("tester:x:{uid}:{uid}::/var/home/tester:/bin/bash\n"),
        )
        .unwrap();
        fs::create_dir_all(home.join(".var/app/org.Gone App/config")).unwrap();
        fs::write(
            home.join(".var/app/org.Gone App/config/x"),
            vec![1u8; 50_000],
        )
        .unwrap();
        // Something with the same name is already in the trash.
        fs::create_dir_all(trash.join("files/org.Gone App")).unwrap();
        fs::write(trash.join("files/org.Gone App/old"), b"keep").unwrap();

        let host = Host::new(&root);
        let action = Action::RemoveAppData {
            user: "tester".into(),
            app_ids: vec!["org.Gone App".into()],
        };
        let p = plan(&host, &action).unwrap();
        assert_eq!(p.bytes, 0, "nothing is freed until the trash is emptied");
        assert!(p.trash_bytes >= 50_000);
        let out = apply(&host, &action).unwrap();
        assert!(out.ok(), "{:?}", out.results);

        assert!(!home.join(".var/app/org.Gone App").exists());
        assert_eq!(
            fs::read(trash.join("files/org.Gone App/old")).unwrap(),
            b"keep"
        );
        assert!(trash.join("files/org.Gone App.2/config/x").is_file());
        let info = fs::read_to_string(trash.join("info/org.Gone App.2.trashinfo")).unwrap();
        let rest = info
            .strip_prefix(
                "[Trash Info]\nPath=/var/home/tester/.var/app/org.Gone%20App\nDeletionDate=",
            )
            .unwrap_or_else(|| panic!("bad trashinfo: {info}"));
        let date = rest.trim_end();
        assert_eq!((date.len(), &date[10..11]), (19, "T"), "{date}");
        fs::remove_dir_all(root).unwrap();
    }
}
