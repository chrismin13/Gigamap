//! Which stored objects each system version uses, read straight from an
//! ostree repository (no libostree).
//!
//! An ostree repository stores every file once, named by its checksum, under
//! `objects/xx/…`. A commit (one system version) points to a tree of
//! directory listings (`.dirtree`) and permissions (`.dirmeta`) that name the
//! file objects (`.file`) it contains. Versions share every unchanged file.
//! Deployed versions are hard links to these objects, so each object's size
//! is counted once.
//!
//! We walk each group of commits (one version, or "everything else that keeps
//! objects alive") and record, per object, a bit mask of the groups that use
//! it. What removing a set of groups frees is then the size of the objects
//! used by nothing outside that set.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::gvariant::{self, Member, VAR};

pub type Csum = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    File,
    DirTree,
    DirMeta,
    Commit,
    /// Detached commit metadata (signatures); goes with its commit.
    CommitMeta,
}

impl Kind {
    fn from_ext(ext: &str) -> Option<Self> {
        Some(match ext {
            "file" | "filez" => Kind::File,
            "dirtree" => Kind::DirTree,
            "dirmeta" => Kind::DirMeta,
            "commit" => Kind::Commit,
            "commitmeta" => Kind::CommitMeta,
            _ => return None,
        })
    }

    fn ext(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::DirTree => "dirtree",
            Kind::DirMeta => "dirmeta",
            Kind::Commit => "commit",
            Kind::CommitMeta => "commitmeta",
        }
    }
}

type Key = (Csum, Kind);

pub fn parse_csum(hex: &str) -> Option<Csum> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

pub(crate) fn hex(c: &Csum) -> String {
    c.iter().map(|b| format!("{b:02x}")).collect()
}

fn object_path(repo: &Path, c: &Csum, kind: Kind) -> std::path::PathBuf {
    let h = hex(c);
    repo.join("objects")
        .join(&h[..2])
        .join(format!("{}.{}", &h[2..], kind.ext()))
}

/// Every object in the repository and its allocated size.
fn list_objects(repo: &Path) -> Result<HashMap<Key, u64>> {
    let objects = repo.join("objects");
    let dirs: Vec<_> = fs::read_dir(&objects)
        .with_context(|| format!("reading {}", objects.display()))?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (name.len() == 2).then_some((name, e.path()))
        })
        .collect();
    let per_dir: Vec<Vec<(Key, u64)>> = dirs
        .par_iter()
        .map(|(prefix, dir)| {
            let mut v = Vec::new();
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = e.file_name();
                let Some(name) = name.to_str() else { continue };
                let Some((rest, ext)) = name.split_once('.') else {
                    continue;
                };
                let (Some(kind), Some(c)) =
                    (Kind::from_ext(ext), parse_csum(&format!("{prefix}{rest}")))
                else {
                    continue;
                };
                // DirEntry::metadata doesn't follow symlinks (bare repos store
                // symlinks as symlinks).
                if let Ok(md) = e.metadata() {
                    v.push(((c, kind), md.blocks() * 512));
                }
            }
            v
        })
        .collect();
    Ok(per_dir.into_iter().flatten().collect())
}

/// A commit's members: (a{sv} aya(say) s s t ay ay) = metadata, parent,
/// related, subject, body, timestamp, root dirtree, root dirmeta.
fn commit_members(data: &[u8]) -> Option<Vec<&[u8]>> {
    let align8 = |fixed| Member { align: 8, fixed };
    gvariant::struct_members(
        data,
        &[align8(None), VAR, VAR, VAR, VAR, align8(Some(8)), VAR, VAR],
    )
}

/// Root directory listing and permissions of a commit.
fn read_commit(repo: &Path, c: &Csum) -> Result<(Csum, Csum)> {
    let data = fs::read(object_path(repo, c, Kind::Commit))
        .with_context(|| format!("reading commit {}", hex(c)))?;
    let m = commit_members(&data).with_context(|| format!("malformed commit {}", hex(c)))?;
    match (Csum::try_from(m[6]), Csum::try_from(m[7])) {
        (Ok(t), Ok(d)) => Ok((t, d)),
        _ => bail!("malformed commit {}", hex(c)),
    }
}

/// A text value from a commit's metadata (`ostree show --print-metadata-key`).
/// `None` if the commit, the key, or a text value under it is missing.
pub fn commit_string(repo: &Path, c: &Csum, key: &str) -> Option<String> {
    let data = fs::read(object_path(repo, c, Kind::Commit)).ok()?;
    let meta = commit_members(&data)?[0];
    // a{sv}: entries are (key, variant); a variant is its value, a nul, then
    // its type.
    for entry in gvariant::var_array(meta, 8)? {
        let kv = gvariant::struct_members(
            entry,
            &[
                VAR,
                Member {
                    align: 8,
                    fixed: None,
                },
            ],
        )?;
        if gvariant::string(kv[0]) != Some(key) {
            continue;
        }
        let split = kv[1].iter().rposition(|b| *b == 0)?;
        let (value, ty) = kv[1].split_at(split);
        return (ty == b"\0s").then(|| gvariant::string(value).map(str::to_owned))?;
    }
    None
}

struct DirTree {
    files: Vec<Csum>,
    /// (dirtree, dirmeta) of each subdirectory.
    dirs: Vec<(Csum, Csum)>,
}

fn read_dirtree(repo: &Path, c: &Csum) -> Option<DirTree> {
    let data = fs::read(object_path(repo, c, Kind::DirTree)).ok()?;
    // (a(say) a(sayay)): files (name, checksum), dirs (name, tree, meta).
    let m = gvariant::struct_members(&data, &[VAR, VAR])?;
    let mut files = Vec::new();
    for e in gvariant::var_array(m[0], 1)? {
        let f = gvariant::struct_members(e, &[VAR, VAR])?;
        files.push(Csum::try_from(f[1]).ok()?);
    }
    let mut dirs = Vec::new();
    for e in gvariant::var_array(m[1], 1)? {
        let d = gvariant::struct_members(e, &[VAR, VAR, VAR])?;
        dirs.push((Csum::try_from(d[1]).ok()?, Csum::try_from(d[2]).ok()?));
    }
    Some(DirTree { files, dirs })
}

/// Who uses how much of a repository.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoUsage {
    /// Allocated bytes of every object in the repository.
    pub total_bytes: u64,
    /// Bytes of objects, by the bit mask of groups using them (bit `i` =
    /// group `i`). Mask 0 is used by none of the groups.
    pub by_mask: Vec<(u64, u64)>,
    /// Objects some commit names that aren't in the repository (partial
    /// downloads). Not counted anywhere.
    pub missing_objects: u64,
    /// Per-object group bitmask, for exact measurement ([`crate::exact`]).
    #[serde(skip)]
    masks: HashMap<Key, u64>,
}

impl RepoUsage {
    /// Group bitmask of the object at `rel` (e.g. `ab/cdef….file` under
    /// `objects/`), or `None` if `rel` isn't a known object.
    pub(crate) fn object_mask(&self, rel: &Path) -> Option<u64> {
        let mut comps = rel.components();
        let prefix = comps.next()?.as_os_str().to_str()?;
        let file = comps.next()?.as_os_str().to_str()?;
        if prefix.len() != 2 || comps.next().is_some() {
            return None;
        }
        let (rest, ext) = file.split_once('.')?;
        let key = (
            parse_csum(&format!("{prefix}{rest}"))?,
            Kind::from_ext(ext)?,
        );
        self.masks.get(&key).copied()
    }
    /// Bytes freed if every group in `set` (a bit mask) went away.
    pub fn frees(&self, set: u64) -> u64 {
        self.by_mask
            .iter()
            .filter(|(m, _)| *m != 0 && m & !set == 0)
            .map(|(_, b)| b)
            .sum()
    }

    /// Bytes of every object `group` uses.
    pub fn used_by(&self, group: usize) -> u64 {
        self.by_mask
            .iter()
            .filter(|(m, _)| m & (1 << group) != 0)
            .map(|(_, b)| b)
            .sum()
    }

    /// Bytes no group uses.
    pub fn unused(&self) -> u64 {
        self.by_mask
            .iter()
            .filter(|(m, _)| *m == 0)
            .map(|(_, b)| b)
            .sum()
    }
}

/// Measure the repository at `repo` (a local path) against groups of commits.
/// At most 64 groups.
pub fn usage(repo: &Path, groups: &[Vec<Csum>]) -> Result<RepoUsage> {
    if groups.len() > 64 {
        bail!("too many groups of commits");
    }
    let sizes = list_objects(repo)?;
    let mut masks: HashMap<Key, u64> = HashMap::new();
    let mut trees: HashMap<Csum, Option<DirTree>> = HashMap::new();
    let mut missing = 0u64;

    for (g, commits) in groups.iter().enumerate() {
        let bit = 1u64 << g;
        for c in commits {
            let Ok((root_tree, root_meta)) = read_commit(repo, c) else {
                missing += 1;
                continue;
            };
            *masks.entry((*c, Kind::Commit)).or_default() |= bit;
            *masks.entry((*c, Kind::CommitMeta)).or_default() |= bit;
            let mut stack = vec![(root_tree, root_meta)];
            while let Some((tree, meta)) = stack.pop() {
                *masks.entry((meta, Kind::DirMeta)).or_default() |= bit;
                let m = masks.entry((tree, Kind::DirTree)).or_default();
                if *m & bit != 0 {
                    continue; // this group already has the whole subtree
                }
                *m |= bit;
                // A missing listing shows up below as a missing object.
                let Some(t) = trees
                    .entry(tree)
                    .or_insert_with(|| read_dirtree(repo, &tree))
                else {
                    continue;
                };
                for f in &t.files {
                    *masks.entry((*f, Kind::File)).or_default() |= bit;
                }
                stack.extend(t.dirs.iter().copied());
            }
        }
    }

    let mut by_mask: HashMap<u64, u64> = HashMap::new();
    for (key, mask) in &masks {
        match sizes.get(key) {
            Some(b) => *by_mask.entry(*mask).or_default() += b,
            // Commits without detached metadata are normal.
            None if key.1 != Kind::CommitMeta => missing += 1,
            None => {}
        }
    }
    let mut total = 0;
    for (key, b) in &sizes {
        total += b;
        if !masks.contains_key(key) {
            *by_mask.entry(0).or_default() += b;
        }
    }
    let mut by_mask: Vec<(u64, u64)> = by_mask.into_iter().collect();
    by_mask.sort();
    Ok(RepoUsage {
        total_bytes: total,
        by_mask,
        missing_objects: missing,
        masks,
    })
}

/// Every ref in the repository (local branches and remote-tracking ones),
/// as (name, commit). Remote refs are named `remote:branch`.
pub fn refs(repo: &Path) -> Vec<(String, Csum)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, Csum)>) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let full = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&e.path(), &full, out),
                Ok(t) if t.is_file() => {
                    if let Some(c) = fs::read_to_string(e.path())
                        .ok()
                        .and_then(|s| parse_csum(&s))
                    {
                        out.push((full, c));
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&repo.join("refs/heads"), "", &mut out);
    for remote in fs::read_dir(repo.join("refs/remotes"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let r = remote.file_name().to_string_lossy().into_owned();
        let mut v = Vec::new();
        walk(&remote.path(), "", &mut v);
        out.extend(v.into_iter().map(|(n, c)| (format!("{r}:{n}"), c)));
    }
    out
}

/// Scratch repositories built with the real `ostree` command.
#[cfg(test)]
pub(crate) mod test_repo {
    use super::*;
    use std::process::Command;

    /// Tests that need the `ostree` command skip themselves without it.
    pub fn available() -> bool {
        let ok = Command::new("ostree").arg("--version").output().is_ok();
        if !ok {
            eprintln!("ostree not installed; skipping");
        }
        ok
    }

    pub fn ostree(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("ostree")
            .arg(format!("--repo={}", repo.display()))
            .args(args)
            .output()
            .expect("run ostree");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn init(repo: &Path) {
        fs::create_dir_all(repo).unwrap();
        ostree(repo, &["init", "--mode=bare-user"]);
    }

    /// Commit a tree to `branch`. Files are (path, seed, length); the same
    /// seed and length give the same contents. Every tree also has a symlink.
    pub fn commit(repo: &Path, branch: &str, files: &[(&str, u8, usize)]) -> Csum {
        commit_with(repo, branch, files, &[])
    }

    /// `commit` with extra `ostree commit` arguments (e.g. metadata).
    pub fn commit_with(
        repo: &Path,
        branch: &str,
        files: &[(&str, u8, usize)],
        extra: &[&str],
    ) -> Csum {
        let tree = repo.with_extension(format!("tree-{}", branch.replace('/', "-")));
        let _ = fs::remove_dir_all(&tree);
        for (name, seed, len) in files {
            let p = tree.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let data: Vec<u8> = (0..*len)
                .map(|i| (i as u8).wrapping_mul(*seed) ^ seed)
                .collect();
            fs::write(p, data).unwrap();
        }
        std::os::unix::fs::symlink("lib", tree.join("usr/lib64")).unwrap();
        let out = ostree(
            repo,
            &[
                "commit",
                "--branch",
                branch,
                "--tree",
                &format!("dir={}", tree.display()),
            ]
            .into_iter()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>(),
        );
        fs::remove_dir_all(&tree).unwrap();
        parse_csum(out.trim()).unwrap()
    }

    /// What deleting `branches` and pruning really frees, on a copy of the repo.
    pub fn really_frees(repo: &Path, branches: &[&str]) -> u64 {
        let copy = repo.with_extension("copy");
        let _ = fs::remove_dir_all(&copy);
        let cp = Command::new("cp").arg("-a").arg(repo).arg(&copy).status();
        assert!(cp.unwrap().success());
        let before = object_bytes(&copy);
        for b in branches {
            ostree(&copy, &["refs", "--delete", b]);
        }
        ostree(&copy, &["prune", "--refs-only"]);
        let after = object_bytes(&copy);
        fs::remove_dir_all(&copy).unwrap();
        before - after
    }

    /// Allocated bytes of everything under `objects/`.
    pub fn object_bytes(repo: &Path) -> u64 {
        list_objects(repo).unwrap().values().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::test_repo::*;
    use super::*;

    /// Two versions sharing most files, checked against what ostree's own
    /// prune frees.
    #[test]
    fn frees_match_ostree_prune() {
        if !available() {
            return;
        }
        let base = std::env::temp_dir().join(format!("gigamap-ostree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        init(&repo);
        let shared = [
            ("usr/lib/shared.bin", 3, 300_000),
            ("usr/share/doc/same/README", 5, 10_000),
        ];
        // Branch names mustn't look like checksum prefixes: ostree would read
        // "a" or "b" as a short commit id whenever a checksum starts with it.
        let ca = commit(
            &repo,
            "version-a",
            &[shared[0], shared[1], ("usr/bin/only-a", 7, 200_000)],
        );
        let cb = commit(
            &repo,
            "version-b",
            &[
                shared[0],
                shared[1],
                ("usr/bin/only-b", 11, 120_000),
                ("usr/lib/new/x.so", 13, 50_000),
            ],
        );

        let u = usage(&repo, &[vec![ca], vec![cb]]).unwrap();
        assert_eq!(u.missing_objects, 0);
        assert_eq!(u.unused(), 0);
        assert_eq!(u.total_bytes, object_bytes(&repo));
        assert_eq!(u.frees(0b01), really_frees(&repo, &["version-a"]));
        assert_eq!(u.frees(0b10), really_frees(&repo, &["version-b"]));
        assert_eq!(u.frees(0b11), u.total_bytes);
        // Shared parts are counted for both, but only once in the total.
        let shared = u.used_by(0) - u.frees(0b01);
        assert!(shared >= 300_000, "shared {shared}");
        assert_eq!(u.used_by(0) + u.frees(0b10), u.total_bytes);
        fs::remove_dir_all(&base).unwrap();
    }
}
