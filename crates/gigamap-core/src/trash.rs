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
//! - [`put_item`] trashes one file or folder the user picked (refusing system
//!   folders, mounts and what they can't change); [`restore`] puts it back.
//!   [`delete_item`] deletes one for good, with the same refusals.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use rustix::fs::{Access, AtFlags, Mode, OFlags, RenameFlags, StatxFlags};
use serde::{Deserialize, Serialize};

use crate::host::Host;
use crate::mounts::place;
use crate::remove::{self, open_dir_safely};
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
            "{} is on another disk with no usable trash folder; nothing was moved",
            item.display()
        )
    })?;
    move_into(&dir, &dir_fd, &from, &cname, relative.as_os_str())
        .map(Some)
        .with_context(|| format!("moving {} to {}", item.display(), dir.display()))
}

/// One item [`put_item`] moved to the trash: enough to put it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trashed {
    /// Where it was (host path).
    pub original: PathBuf,
    /// Where it is now, in a trash's `files` folder (host path).
    pub trashed: PathBuf,
}

/// Operating system folders: nothing in them is trashed from the app, even
/// where a user could write (`/var/tmp`)…
const SYSTEM: &[&str] = &[
    "/bin", "/boot", "/dev", "/efi", "/etc", "/lib", "/lib32", "/lib64", "/opt", "/ostree",
    "/proc", "/root", "/run", "/sbin", "/srv", "/sys", "/sysroot", "/usr", "/var",
];
/// …except these, where users' own files and drives live.
const USER_AREAS: &[&str] = &["/var/home", "/var/mnt", "/run/media"];

/// Move one file or folder the user picked (host path) to their trash.
/// Refuses the system's folders, home folders and the folders above them,
/// mount points (other disks, btrfs subvolumes), trash folders, and anything
/// the user can't change. Never as root: users' files are changed as them.
pub fn put_item(host: &Host, item: &Path) -> Result<Trashed> {
    let uid = users::current_uid();
    if uid == 0 {
        bail!("not as administrator: files are moved to the trash as their owner");
    }
    let user = users::users(host)
        .into_iter()
        .find(|u| u.uid == uid)
        .context("can't find your home folder")?;
    let item = check_item(host, &user.home, item)?;
    match put_for(host, &user.home, uid, &item)? {
        Some(local) => Ok(Trashed {
            original: item,
            trashed: Path::new("/").join(host.host_path(&local)),
        }),
        None => bail!("{} no longer exists", item.display()),
    }
}

/// Delete one file or folder the user picked (host path) for good, as
/// [`remove::remove_tree`] does: never across mounts, never through links.
/// Same refusals as [`put_item`]; never as root.
pub fn delete_item(host: &Host, item: &Path) -> Result<()> {
    let uid = users::current_uid();
    if uid == 0 {
        bail!("not as administrator: files are deleted as their owner");
    }
    let user = users::users(host)
        .into_iter()
        .find(|u| u.uid == uid)
        .context("can't find your home folder")?;
    delete_for(host, &user.home, item)
}

fn delete_for(host: &Host, home: &Path, item: &Path) -> Result<()> {
    let item = check_item(host, home, item)?;
    remove::remove_tree(&host.path(&item)).with_context(|| format!("deleting {}", item.display()))
}

/// Why `item` mustn't be trashed from the app, if it mustn't. Returns it
/// with its folder's symlinks resolved (`/home/x/f` → `/var/home/x/f`).
fn check_item(host: &Host, home: &Path, item: &Path) -> Result<PathBuf> {
    let shown = item.display();
    let name = match item.file_name() {
        Some(n)
            if item.is_absolute()
                && item
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_))) =>
        {
            n
        }
        _ => bail!("can't move {shown} to the trash"),
    };
    let parent = item.parent().context("no parent folder")?;
    let local_parent = fs::canonicalize(host.path(parent))
        .with_context(|| format!("opening {}", parent.display()))?;
    let real = Path::new("/")
        .join(host.host_path(&local_parent))
        .join(name);
    let local = host.path(&real);
    let in_any = |list: &[&str]| list.iter().any(|d| real.starts_with(d));
    if in_any(SYSTEM) && !in_any(USER_AREAS)
        || USER_AREAS.iter().any(|d| real == Path::new(d))
        || real.parent() == Some(Path::new("/"))
    {
        bail!("{shown} is part of the system");
    }
    if home.starts_with(&real) {
        bail!("{shown} holds a home folder");
    }
    let n = name.as_bytes();
    if n == b".Trash" || n.starts_with(b".Trash-") || real.starts_with(home_trash(home)) {
        bail!("{shown} is a trash folder");
    }
    let md = fs::symlink_metadata(&local).with_context(|| format!("checking {shown}"))?;
    if place(&local)? != place(&local_parent)? {
        bail!("{shown} is a separate disk or storage area");
    }
    let parent_md = fs::metadata(&local_parent)?;
    let sticky_not_mine = parent_md.mode() & libc::S_ISVTX != 0 && md.uid() != users::current_uid();
    // Moving a folder elsewhere also changes its own `..` entry.
    if sticky_not_mine
        || rustix::fs::access(&local_parent, Access::WRITE_OK).is_err()
        || md.is_dir() && rustix::fs::access(&local, Access::WRITE_OK).is_err()
    {
        bail!("you can't change {shown}");
    }
    Ok(real)
}

/// Put an item [`put_item`] trashed back where it was. Refuses if something
/// else is there now, or if `item.trashed` isn't in one of the user's trash
/// folders with a matching `.trashinfo`.
pub fn restore(host: &Host, item: &Trashed) -> Result<()> {
    let uid = users::current_uid();
    if uid == 0 {
        bail!("not as administrator: files are restored as their owner");
    }
    let user = users::users(host)
        .into_iter()
        .find(|u| u.uid == uid)
        .context("can't find your home folder")?;
    restore_for(host, &user.home, uid, item)
}

fn restore_for(host: &Host, home: &Path, uid: u32, item: &Trashed) -> Result<()> {
    let bad = || anyhow::anyhow!("{} isn't in your trash", item.trashed.display());
    let name = item.trashed.file_name().ok_or_else(bad)?;
    let files_dir = item.trashed.parent().ok_or_else(bad)?;
    if files_dir.file_name() != Some(OsStr::new("files")) {
        return Err(bad());
    }
    let trash = files_dir.parent().ok_or_else(bad)?;
    // What `Path=` is relative to: nothing for the home trash, else `$topdir`.
    let top = if trash == home_trash(home) {
        None
    } else if trash.file_name() == Some(OsStr::new(&format!(".Trash-{uid}"))) {
        trash.parent()
    } else if trash.file_name() == Some(OsStr::new(&uid.to_string()))
        && trash.parent().and_then(Path::file_name) == Some(OsStr::new(".Trash"))
    {
        trash.parent().and_then(Path::parent)
    } else {
        return Err(bad());
    };
    let trash_fd = open_dir_safely(&host.path(trash), false).map_err(|_| bad())?;
    if rustix::fs::fstat(&trash_fd)?.st_uid != uid {
        return Err(bad());
    }
    let sub = |n: &CStr| {
        rustix::fs::openat(
            &trash_fd,
            n,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| bad())
    };
    let (files, info_dir) = (sub(c"files")?, sub(c"info")?);
    let mut info_name = name.to_os_string().into_vec();
    info_name.extend_from_slice(b".trashinfo");
    let info_name = CString::new(info_name)?;
    let info = rustix::fs::openat(
        &info_dir,
        &info_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| bad())?;
    let mut text = String::new();
    io::Read::read_to_string(
        &mut io::Read::take(fs::File::from(info), 64 << 10),
        &mut text,
    )?;
    let recorded = text
        .lines()
        .find_map(|l| l.strip_prefix("Path="))
        .map(|p| PathBuf::from(OsStr::from_bytes(&decode(p))))
        .ok_or_else(bad)?;
    let recorded = match top {
        None => recorded,
        Some(top) => top.join(recorded),
    };
    if recorded != item.original {
        return Err(bad());
    }
    let to_name = item.original.file_name().context("no name")?;
    let to_parent = item.original.parent().context("no parent folder")?;
    let to = open_dir_safely(&host.path(to_parent), true)
        .with_context(|| format!("opening {}", to_parent.display()))?;
    match rustix::fs::renameat_with(
        &files,
        &cstr(name)?,
        &to,
        &cstr(to_name)?,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST) => {
            bail!("something else is at {} now", item.original.display())
        }
        Err(e) => {
            return Err(e).with_context(|| format!("putting back {}", item.original.display()));
        }
    }
    let _ = rustix::fs::unlinkat(&info_dir, &info_name, AtFlags::empty());
    Ok(())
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

/// Undo [`encode`].
fn decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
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

    /// Picking one item: system folders, homes and the folders above them,
    /// trash folders and what the user can't change are refused; the rest
    /// goes to the trash and comes back exactly where it was.
    #[test]
    fn trash_one_item_and_restore() {
        use super::{Trashed, check_item, put_for, restore_for};
        use std::path::Path;

        let root = std::env::temp_dir().join(format!("gigamap-trash1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home_rel = Path::new("/var/home/tester");
        let home = root.join("var/home/tester");
        for d in ["usr/share", "var/tmp", "var/mnt/games", "etc"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("var/tmp/x"), b"x").unwrap();
        fs::create_dir_all(home.join("Videos/old")).unwrap();
        fs::write(home.join("Videos/old/a b.mkv"), vec![1u8; 4096]).unwrap();
        fs::create_dir_all(home.join("locked")).unwrap();
        fs::write(home.join("locked/f"), b"f").unwrap();
        fs::create_dir_all(home.join(".local/share/Trash/files")).unwrap();
        fs::create_dir_all(root.join("var/mnt/games/.Trash-1000")).unwrap();
        std::os::unix::fs::symlink("var/home", root.join("home")).unwrap();
        let host = Host::new(&root);
        let refused = |p: &str| check_item(&host, home_rel, Path::new(p)).is_err();

        for p in [
            "/",
            "/usr",
            "/usr/share",
            "/var/tmp/x",
            "/var/home",
            "/var/mnt",
            "/home",
            "/var/home/tester",
            "/home/tester",
            "/var/home/tester/.local/share/Trash",
            "/var/mnt/games/.Trash-1000",
            "relative/path",
            "/var/home/tester/Videos/../Videos",
            "/var/home/tester/missing",
        ] {
            assert!(refused(p), "{p} must be refused");
        }
        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o500)).unwrap();
            assert!(refused("/var/home/tester/locked/f"));
            assert!(refused("/var/home/tester/locked"), "its `..` can't change");
            fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
        }

        // Through the /home symlink, as the app may show it.
        let item = check_item(&host, home_rel, Path::new("/home/tester/Videos/old")).unwrap();
        assert_eq!(item, Path::new("/var/home/tester/Videos/old"));
        let uid = rustix::process::geteuid().as_raw();
        let local = put_for(&host, home_rel, uid, &item).unwrap().unwrap();
        let t = Trashed {
            original: item.clone(),
            trashed: Path::new("/").join(host.host_path(&local)),
        };
        assert!(!home.join("Videos/old").exists());
        assert!(home.join(".local/share/Trash/files/old/a b.mkv").is_file());

        // Only a matching item in the user's own trash comes back.
        let fake = Trashed {
            original: t.original.clone(),
            trashed: "/var/home/tester/Videos".into(),
        };
        assert!(restore_for(&host, home_rel, uid, &fake).is_err());
        let elsewhere = Trashed {
            original: "/var/home/tester/Music/old".into(),
            trashed: t.trashed.clone(),
        };
        assert!(restore_for(&host, home_rel, uid, &elsewhere).is_err());
        // Never over something new in its place.
        fs::create_dir(home.join("Videos/old")).unwrap();
        assert!(restore_for(&host, home_rel, uid, &t).is_err());
        fs::remove_dir(home.join("Videos/old")).unwrap();

        restore_for(&host, home_rel, uid, &t).unwrap();
        assert_eq!(
            fs::read(home.join("Videos/old/a b.mkv")).unwrap().len(),
            4096
        );
        assert!(!home.join(".local/share/Trash/files/old").exists());
        assert!(!home.join(".local/share/Trash/info/old.trashinfo").exists());

        // Deleting for good: same refusals, and only the item goes.
        use super::delete_for;
        for p in [
            "/var/home/tester",
            "/home",
            "/usr/share",
            "/var/home/tester/.local/share/Trash",
        ] {
            assert!(delete_for(&host, home_rel, Path::new(p)).is_err(), "{p}");
        }
        assert!(home.join(".local/share/Trash").is_dir());
        delete_for(&host, home_rel, Path::new("/home/tester/Videos/old")).unwrap();
        assert!(!home.join("Videos/old").exists());
        assert!(home.join("Videos").is_dir() && home.join("locked/f").is_file());
        fs::remove_dir_all(root).unwrap();
    }
}
