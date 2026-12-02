//! Running the `gigamap` binary on the host, from wherever the app runs, and
//! making sure it's safe to run as root.
//!
//! Inside a Flatpak (a sandbox that only sees the app's own files) the app
//! can't look at the disks, so it runs the `gigamap` command bundled with it
//! on the host through `flatpak-spawn --host`. Outside a sandbox commands just
//! run directly.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::keyfile::KeyFile;

const FLATPAK_INFO: &str = "/.flatpak-info";

/// Whether this process runs inside a Flatpak sandbox.
pub fn in_flatpak() -> bool {
    Path::new(FLATPAK_INFO).exists()
}

/// The path of `exe` (as this process sees it) on the host.
///
/// The app's own files (`/app` in the sandbox) live in the host's Flatpak
/// folder; other paths are assumed to be shared with the host as they are.
pub fn host_path(exe: &Path) -> Result<PathBuf> {
    if !in_flatpak() {
        return Ok(exe.to_path_buf());
    }
    let Ok(rel) = exe.strip_prefix("/app") else {
        return Ok(exe.to_path_buf());
    };
    let info = std::fs::read_to_string(FLATPAK_INFO).context("reading /.flatpak-info")?;
    let app = KeyFile::parse(&info)
        .get("Instance", "app-path")
        .map(PathBuf::from)
        .context("/.flatpak-info doesn't say where the app is installed")?;
    Ok(app.join(rel))
}

/// A command that runs `program` (a host path) on the host.
pub fn host_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    if in_flatpak() {
        let mut c = Command::new("flatpak-spawn");
        c.arg("--host").arg(program);
        c
    } else {
        Command::new(program)
    }
}

/// Owner and permission bits of one path on the host.
#[derive(Debug, Clone, Copy)]
struct Meta {
    uid: u32,
    mode: u32,
}

/// Make sure only root can change `program` (a host path) before it is run
/// as root. Returns the resolved path to run.
///
/// If the program, or any folder above it, can be changed by a normal user,
/// any program running as that user could swap it out and get full control
/// of the computer the next time someone types their password.
pub fn check_safe_to_elevate(program: &Path) -> Result<PathBuf> {
    let (resolved, chain) = if in_flatpak() {
        host_chain(program)?
    } else {
        local_chain(program)?
    };
    check_chain(&resolved, &chain)?;
    Ok(resolved)
}

/// The path with symlinks resolved, and the owner and permissions of it and
/// every folder above it, read directly.
fn local_chain(program: &Path) -> Result<(PathBuf, Vec<(PathBuf, Meta)>)> {
    let resolved = std::fs::canonicalize(program)
        .with_context(|| format!("can't find {}", program.display()))?;
    let chain = resolved
        .ancestors()
        .map(|p| {
            let m = std::fs::symlink_metadata(p)
                .with_context(|| format!("can't check {}", p.display()))?;
            Ok((
                p.to_path_buf(),
                Meta {
                    uid: m.uid(),
                    mode: m.mode(),
                },
            ))
        })
        .collect::<Result<_>>()?;
    Ok((resolved, chain))
}

/// Same as [`local_chain`], read on the host with its own tools. (Inside the
/// sandbox the host's owners aren't visible: root shows up as "nobody".)
fn host_chain(program: &Path) -> Result<(PathBuf, Vec<(PathBuf, Meta)>)> {
    let run = |args: &[&std::ffi::OsStr]| -> Result<String> {
        let out = host_command(args[0])
            .args(&args[1..])
            .output()
            .context("running a command on the host")?;
        if !out.status.success() {
            bail!(
                "can't check {}: {}",
                program.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        String::from_utf8(out.stdout).context("unexpected output")
    };
    let resolved = PathBuf::from(
        run(&[
            "/usr/bin/realpath".as_ref(),
            "-e".as_ref(),
            "--".as_ref(),
            program.as_ref(),
        ])?
        .trim_end_matches('\n'),
    );
    let paths: Vec<&Path> = resolved.ancestors().collect();
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "/usr/bin/stat".as_ref(),
        "-c".as_ref(),
        "%u %f".as_ref(),
        "--".as_ref(),
    ];
    args.extend(paths.iter().map(|p| p.as_os_str()));
    let out = run(&args)?;
    let metas: Vec<Meta> = out
        .lines()
        .map(|l| {
            let (uid, mode) = l.split_once(' ')?;
            Some(Meta {
                uid: uid.parse().ok()?,
                mode: u32::from_str_radix(mode, 16).ok()?,
            })
        })
        .collect::<Option<_>>()
        .context("unexpected output from stat on the host")?;
    if metas.len() != paths.len() {
        bail!("unexpected output from stat on the host");
    }
    let chain = paths.iter().map(|p| p.to_path_buf()).zip(metas).collect();
    Ok((resolved, chain))
}

/// Refuse unless every entry is owned by root and not writable by group or
/// others.
fn check_chain(program: &Path, chain: &[(PathBuf, Meta)]) -> Result<()> {
    for (path, m) in chain {
        let what = if path == program {
            "it".to_string()
        } else {
            format!("the folder {}", path.display())
        };
        let problem = if m.uid != 0 {
            let owner = crate::users::users(&crate::host::Host::default())
                .into_iter()
                .find(|u| u.uid == m.uid)
                .map(|u| u.name)
                .unwrap_or_else(|| format!("user {}", m.uid));
            format!("{what} belongs to {owner}, not to the system")
        } else if m.mode & 0o022 != 0 {
            format!("other users can change {what}")
        } else {
            continue;
        };
        // The app's own files on the host are under …/flatpak/app/<id>/…
        // (also when its bundled command runs this check on the host).
        let flatpak_install = program.to_string_lossy().contains("/flatpak/app/");
        let fix = if flatpak_install {
            "Install Gigamap for all users instead (`flatpak install --system` with \
             the downloaded .flatpak file or the Gigamap repository), then remove the \
             copy installed just for you (`flatpak uninstall --user com.chrismin13.Gigamap`)."
                .to_string()
        } else {
            format!(
                "Install it system-wide instead, for example: \
                 `sudo install -m 755 {} /usr/local/bin/gigamap`.",
                program.display()
            )
        };
        return Err(UnsafeToElevate(format!(
            "For your safety, Gigamap won't ask for your password to run {} as \
             administrator: {problem}. Any program running as you could swap it out \
             and take full control of this computer. {fix}",
            program.display()
        ))
        .into());
    }
    Ok(())
}

/// The refusal from [`check_safe_to_elevate`], with a plain explanation and
/// what to do instead.
#[derive(Debug)]
pub struct UnsafeToElevate(pub String);

impl std::fmt::Display for UnsafeToElevate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnsafeToElevate {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_elevate_a_binary_a_user_can_change() {
        // A file in the temp folder: owned by whoever runs the tests, inside a
        // folder everyone can write to. Either way it must be refused.
        let dir = std::env::temp_dir().join(format!("gigamap-elevate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("gigamap");
        std::fs::write(&exe, b"").unwrap();
        let err = check_safe_to_elevate(&exe).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(err.downcast_ref::<UnsafeToElevate>().is_some(), "{err:#}");

        let root = |mode| Meta { uid: 0, mode };
        let ok = [
            ("/usr/bin/gigamap", root(0o100755)),
            ("/usr/bin", root(0o40755)),
            ("/usr", root(0o40755)),
            ("/", root(0o40755)),
        ];
        let chain = |c: &[(&str, Meta)]| -> Vec<(PathBuf, Meta)> {
            c.iter().map(|(p, m)| (PathBuf::from(p), *m)).collect()
        };
        let exe = Path::new("/usr/bin/gigamap");
        assert!(check_chain(exe, &chain(&ok)).is_ok());
        let mut group_writable = ok;
        group_writable[2].1 = root(0o40775);
        assert!(check_chain(exe, &chain(&group_writable)).is_err());
        let mut users_file = ok;
        users_file[0].1 = Meta {
            uid: 1000,
            mode: 0o100755,
        };
        assert!(check_chain(exe, &chain(&users_file)).is_err());
    }
}
