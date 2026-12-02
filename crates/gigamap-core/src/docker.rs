//! Docker: images, containers, volumes and build cache, for the system-wide
//! daemon (`/var/lib/docker`) and each user's rootless one
//! (`~/.local/share/docker`).
//!
//! Sizes come from Docker's own bookkeeping on disk when it uses its classic
//! layout (`image/<driver>/…`, readable as root). Newer installs keep images
//! in containerd's store instead (`/var/lib/containerd`); then Docker itself
//! is asked, read-only, through its API (`GET /system/df`, what `docker
//! system df` shows), but only when the daemon is already running: connecting
//! to its socket could otherwise start it. Either way the store's total is
//! measured from its folders, so nothing is counted twice. A socket that
//! belongs to Podman (its Docker-compatible service) is ignored, since
//! Podman's storage is reported on its own.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cleanup::{Action, PlanItem, Step};
use crate::containers::{Container, ContainerKind, Image};
use crate::du::{self, Usage};
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    pub bytes: u64,
    /// Containers that mount it.
    pub used_by: Vec<String>,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
    /// Host path of the volume's directory.
    #[serde(skip)]
    pub(crate) dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// Docker's files on disk.
    Disk,
    /// Asked the running Docker daemon.
    Daemon,
    /// Only the folder's total size is known.
    FolderOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    /// "root" for the system-wide daemon, otherwise the user (rootless).
    pub owner: String,
    /// Docker's data folder.
    pub path: PathBuf,
    /// containerd's folder, where newer Docker installs keep images. Part of
    /// `bytes`.
    pub containerd: Option<PathBuf>,
    /// The daemon's socket, used for cleanup.
    pub socket: PathBuf,
    /// The data folder's size on disk.
    pub bytes: u64,
    /// False if some folders couldn't be read, so sizes are too low.
    pub complete: bool,
    pub source: Source,
    pub images: Vec<Image>,
    pub containers: Vec<Container>,
    pub volumes: Vec<Volume>,
    /// Build cache Docker can delete (`docker builder prune`).
    pub build_cache_bytes: u64,
}

struct Candidate {
    owner: String,
    uid: u32,
    path: PathBuf,
    socket: PathBuf,
    /// Running dockerd processes of this owner.
    running: bool,
}

pub fn analyze(host: &Host, users: &[User]) -> Vec<Store> {
    let daemons = dockerd_uids(host);
    let mut candidates = vec![Candidate {
        owner: "root".to_string(),
        uid: 0,
        path: data_root(host, Path::new("/etc/docker/daemon.json"))
            .unwrap_or_else(|| "/var/lib/docker".into()),
        socket: PathBuf::from("/run/docker.sock"),
        running: daemons.contains(&0),
    }];
    for u in users.iter().filter(|u| u.uid != 0) {
        candidates.push(Candidate {
            owner: u.name.clone(),
            uid: u.uid,
            path: data_root(host, &u.home.join(".config/docker/daemon.json"))
                .unwrap_or_else(|| u.home.join(".local/share/docker")),
            socket: PathBuf::from(format!("/run/user/{}/docker.sock", u.uid)),
            running: daemons.contains(&u.uid),
        });
    }
    candidates
        .into_par_iter()
        .filter_map(|c| read_store(host, c))
        .collect()
}

/// Owners (uids) of running `dockerd` processes.
fn dockerd_uids(host: &Host) -> HashSet<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::read_dir(host.path(Path::new("/proc")))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|c| c.is_ascii_digit())
        })
        .filter(|e| read(&e.path().join("comm")).as_deref() == Some("dockerd"))
        .filter_map(|e| e.metadata().ok().map(|m| m.uid()))
        .collect()
}

/// `data-root` from a daemon.json, if set.
fn data_root(host: &Host, config: &Path) -> Option<PathBuf> {
    let v: serde_json::Value =
        serde_json::from_slice(&crate::host::read_file(&host.path(config)).ok()?).ok()?;
    Some(PathBuf::from(v.get("data-root")?.as_str()?)).filter(|p| p.is_absolute())
}

fn read_store(host: &Host, c: Candidate) -> Option<Store> {
    let local = host.path(&c.path);
    // A Docker data folder always has these. The system-wide one can only be
    // opened by root; without root it's still listed, with its size unknown.
    // (Another user's home can't be opened either, but then there may well
    // be nothing there.)
    let unreadable = c.uid == 0
        && fs::read_dir(&local).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    if !unreadable && !local.join("containers").is_dir() && !local.join("volumes").is_dir() {
        return None;
    }
    let total = du::usage(&local, 1);
    let mut store = Store {
        owner: c.owner,
        socket: c.socket,
        bytes: total.bytes,
        complete: total.complete() && !unreadable,
        source: Source::FolderOnly,
        images: Vec::new(),
        containers: Vec::new(),
        volumes: Vec::new(),
        build_cache_bytes: 0,
        path: c.path,
        containerd: None,
    };
    if let Some(driver) = classic_driver(&local) {
        read_disk(&local, &driver, &mut store);
        store.source = Source::Disk;
    } else {
        // containerd's image store: the system one for the system-wide
        // Docker, its own inside the data folder for rootless Docker (that
        // one is part of the folder already).
        if c.uid == 0 {
            let cd = PathBuf::from("/var/lib/containerd");
            if host.path(&cd).is_dir() {
                let u = du::usage(&host.path(&cd), 1);
                store.bytes += u.bytes;
                store.complete &= u.complete();
                store.containerd = Some(cd);
            }
        }
        if c.running
            && let Ok(df) = ask_daemon(host, &store.socket)
        {
            apply_df(df, &mut store);
            store.source = Source::Daemon;
        }
    }
    store.images.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    store.volumes.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    Some(store)
}

/// The storage driver whose image bookkeeping is on disk, if any.
fn classic_driver(root: &Path) -> Option<String> {
    fs::read_dir(root.join("image"))
        .ok()?
        .flatten()
        .filter(|e| e.path().join("imagedb").is_dir() && e.path().join("layerdb").is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|d| root.join(d).is_dir())
}

fn read(p: &Path) -> Option<String> {
    crate::host::read_text(p).ok().map(|s| s.trim().to_string())
}

/// Where a layer's files are for each storage driver.
fn layer_dir(root: &Path, driver: &str, cache_id: &str) -> PathBuf {
    match driver {
        "btrfs" => root.join("btrfs/subvolumes").join(cache_id),
        "vfs" => root.join("vfs/dir").join(cache_id),
        "zfs" => root.join("zfs/graph").join(cache_id),
        _ => root.join(driver).join(cache_id),
    }
}

#[derive(Deserialize)]
struct ImageConfig {
    rootfs: Option<RootFs>,
}

#[derive(Deserialize)]
struct RootFs {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfig {
    #[serde(rename = "ID")]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    image: String,
    config: Option<ContainerConfigInner>,
    #[serde(default)]
    mount_points: HashMap<String, MountPoint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfigInner {
    image: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MountPoint {
    #[serde(rename = "Type", default)]
    kind: String,
    #[serde(default)]
    name: String,
}

fn short(id: &str) -> String {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id[..12.min(id.len())].to_string()
}

fn read_disk(root: &Path, driver: &str, store: &mut Store) {
    let meta = root.join("image").join(driver);
    let layerdb = meta.join("layerdb/sha256");

    // Layers by chain id: (parent chain id, diff id, local folder, host folder).
    struct Layer {
        parent: Option<String>,
        diff: String,
        dir: PathBuf,
        host_dir: PathBuf,
    }
    let mut layers: HashMap<String, Layer> = HashMap::new();
    for e in fs::read_dir(&layerdb).into_iter().flatten().flatten() {
        let p = e.path();
        let (Some(diff), Some(cache)) = (read(&p.join("diff")), read(&p.join("cache-id"))) else {
            continue;
        };
        if cache.contains('/') || cache.starts_with('.') {
            continue;
        }
        layers.insert(
            format!("sha256:{}", e.file_name().to_string_lossy()),
            Layer {
                parent: read(&p.join("parent")),
                diff,
                dir: layer_dir(root, driver, &cache),
                host_dir: layer_dir(&store.path, driver, &cache),
            },
        );
    }
    let by_parent_diff: HashMap<(Option<&str>, &str), &str> = layers
        .iter()
        .map(|(id, l)| ((l.parent.as_deref(), l.diff.as_str()), id.as_str()))
        .collect();

    // Image names from repositories.json: {"Repositories": {repo: {ref: id}}}.
    let mut names: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(v) = crate::host::read_file(&meta.join("repositories.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        && let Some(repos) = v.get("Repositories").and_then(|r| r.as_object())
    {
        for refs in repos.values().filter_map(|r| r.as_object()) {
            for (name, id) in refs {
                if let Some(id) = id.as_str()
                    && !name.contains('@')
                {
                    names.entry(id.to_string()).or_default().push(name.clone());
                }
            }
        }
    }

    // Images other images were built on (intermediate steps of the classic
    // builder): hidden like in `docker images`; their layers belong to the
    // images built on them, and Docker won't remove them on their own.
    let parents: HashSet<String> = fs::read_dir(meta.join("imagedb/metadata/sha256"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read(&e.path().join("parent")))
        .collect();

    // Each image's layer chain.
    let mut images: Vec<(String, Vec<String>)> = Vec::new();
    for e in fs::read_dir(meta.join("imagedb/content/sha256"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let id = format!("sha256:{}", e.file_name().to_string_lossy());
        if parents.contains(&id) {
            continue;
        }
        let cfg: Option<ImageConfig> = crate::host::read_file(&e.path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let diffs = cfg
            .and_then(|c| c.rootfs)
            .map(|r| r.diff_ids)
            .unwrap_or_default();
        let mut chain = Vec::new();
        let mut parent: Option<String> = None;
        for d in &diffs {
            let Some(&c) = by_parent_diff.get(&(parent.as_deref(), d.as_str())) else {
                break;
            };
            chain.push(c.to_string());
            parent = Some(c.to_string());
        }
        images.push((id, chain));
    }

    let containers: Vec<ContainerConfig> = fs::read_dir(root.join("containers"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            serde_json::from_slice(&crate::host::read_file(&e.path().join("config.v2.json")).ok()?)
                .ok()
        })
        .collect();
    // A container's own writable layer, and its folder (settings, logs).
    let (container_dirs, container_host_dirs): (Vec<Vec<PathBuf>>, Vec<Vec<PathBuf>>) = containers
        .iter()
        .map(|c| {
            let mut dirs = vec![root.join("containers").join(&c.id)];
            let mut hdirs = vec![store.path.join("containers").join(&c.id)];
            if let Some(m) = read(&meta.join("layerdb/mounts").join(&c.id).join("mount-id"))
                .filter(|m| !m.contains('/') && !m.starts_with('.'))
            {
                dirs.push(layer_dir(root, driver, &m));
                dirs.push(layer_dir(root, driver, &format!("{m}-init")));
                hdirs.push(layer_dir(&store.path, driver, &m));
                hdirs.push(layer_dir(&store.path, driver, &format!("{m}-init")));
            }
            (dirs, hdirs)
        })
        .unzip();

    let layer_sizes: HashMap<&str, Usage> = layers
        .par_iter()
        .map(|(id, l)| (id.as_str(), du::usage(&l.dir, 1)))
        .collect();
    let size = |id: &str| layer_sizes.get(id).map_or(0, |u| u.bytes);
    let mut refs: HashMap<&str, usize> = HashMap::new();
    for (_, chain) in &images {
        for l in chain {
            *refs.entry(l.as_str()).or_default() += 1;
        }
    }

    let container_name = |c: &ContainerConfig| {
        let n = c.name.trim_start_matches('/');
        if n.is_empty() {
            short(&c.id)
        } else {
            n.to_string()
        }
    };
    store.containers = containers
        .iter()
        .zip(&container_dirs)
        .zip(container_host_dirs)
        .map(|((c, dirs), hdirs)| {
            let us: Vec<Usage> = dirs.par_iter().map(|d| du::usage(d, 1)).collect();
            Container {
                id: c.id.clone(),
                name: container_name(c),
                image: c
                    .config
                    .as_ref()
                    .and_then(|x| x.image.clone())
                    .or_else(|| names.get(&c.image).and_then(|n| n.first().cloned())),
                kind: ContainerKind::Plain,
                bytes: us.iter().map(|u| u.bytes).sum(),
                complete: us.iter().all(Usage::complete),
                exact: None,
                dirs: hdirs,
            }
        })
        .collect();
    store.images = images
        .iter()
        .map(|(id, chain)| Image {
            id: id.clone(),
            names: names.get(id).cloned().unwrap_or_default(),
            bytes: chain.iter().map(|l| size(l)).sum(),
            unique_bytes: chain
                .iter()
                .filter(|l| refs.get(l.as_str()) == Some(&1))
                .map(|l| size(l))
                .sum(),
            used_by: containers
                .iter()
                .filter(|c| &c.image == id)
                .map(container_name)
                .collect(),
            exact: None,
            layer_dirs: chain
                .iter()
                .filter_map(|l| layers.get(l).map(|x| x.host_dir.clone()))
                .collect(),
            unique_layer_dirs: chain
                .iter()
                .filter(|l| refs.get(l.as_str()) == Some(&1))
                .filter_map(|l| layers.get(l).map(|x| x.host_dir.clone()))
                .collect(),
        })
        .collect();

    store.volumes = fs::read_dir(root.join("volumes"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("_data").is_dir())
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Volume {
                bytes: du::usage(&e.path(), 1).bytes,
                used_by: containers
                    .iter()
                    .filter(|c| {
                        c.mount_points
                            .values()
                            .any(|m| m.kind == "volume" && m.name == name)
                    })
                    .map(container_name)
                    .collect(),
                exact: None,
                dir: Some(store.path.join("volumes").join(&name)),
                name,
            }
        })
        .collect();

    // Build cache: layer folders no image or container uses, plus BuildKit's
    // own folder. `docker builder prune` deletes these.
    let known: HashSet<PathBuf> = layers
        .values()
        .map(|l| l.dir.clone())
        .chain(container_dirs.into_iter().flatten())
        .collect();
    let driver_dir = layer_dir(root, driver, "");
    let orphans: Vec<PathBuf> = fs::read_dir(&driver_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !known.contains(p) && !p.ends_with("l"))
        .collect();
    store.build_cache_bytes = orphans
        .par_iter()
        .map(|p| du::usage(p, 1).bytes)
        .sum::<u64>()
        + du::usage(&root.join("buildkit"), 1).bytes;

    // Layers in btrfs subvolumes aren't part of the folder walk above.
    if driver == "btrfs" {
        store.bytes += layer_sizes.values().map(|u| u.bytes).sum::<u64>();
    }
}

// --- Asking the daemon ---

/// Docker and Podman send `null` for empty lists and unknown values.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Df {
    images: Option<Vec<DfImage>>,
    containers: Option<Vec<DfContainer>>,
    volumes: Option<Vec<DfVolume>>,
    build_cache: Option<Vec<DfBuild>>,
    // Newer API versions (Docker 29+) group each list with a summary
    // instead; with `verbose` the lists are in `Items`.
    image_usage: Option<DfItems<DfImage>>,
    container_usage: Option<DfItems<DfContainer>>,
    volume_usage: Option<DfItems<DfVolume>>,
    build_cache_usage: Option<DfItems<DfBuild>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfItems<T> {
    items: Option<Vec<T>>,
}

impl Df {
    /// Fill the old-style lists from the newer grouped ones.
    fn normalize(mut self) -> Self {
        fn take<T>(old: &mut Option<Vec<T>>, new: Option<DfItems<T>>) {
            if old.is_none() {
                *old = new.and_then(|n| n.items);
            }
        }
        take(&mut self.images, self.image_usage.take());
        take(&mut self.containers, self.container_usage.take());
        take(&mut self.volumes, self.volume_usage.take());
        take(&mut self.build_cache, self.build_cache_usage.take());
        self
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfImage {
    id: String,
    #[serde(default, deserialize_with = "nullable")]
    repo_tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "nullable")]
    size: i64,
    #[serde(default, deserialize_with = "nullable")]
    shared_size: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfContainer {
    id: String,
    #[serde(default, deserialize_with = "nullable")]
    names: Vec<String>,
    #[serde(default, deserialize_with = "nullable")]
    image: String,
    #[serde(rename = "ImageID", default, deserialize_with = "nullable")]
    image_id: String,
    #[serde(default, deserialize_with = "nullable")]
    size_rw: i64,
    #[serde(default, deserialize_with = "nullable")]
    mounts: Vec<DfMount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfMount {
    #[serde(rename = "Type", default, deserialize_with = "nullable")]
    kind: String,
    #[serde(default, deserialize_with = "nullable")]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfVolume {
    name: String,
    usage_data: Option<DfUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfUsage {
    size: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DfBuild {
    #[serde(default, deserialize_with = "nullable")]
    size: i64,
    #[serde(default, deserialize_with = "nullable")]
    in_use: bool,
    #[serde(default, deserialize_with = "nullable")]
    shared: bool,
}

/// One GET to the daemon's API over its socket.
fn get(socket: &Path, path: &str) -> Result<serde_json::Value> {
    let mut s = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    // HTTP/1.0: the reply ends when the connection closes, never chunked.
    write!(s, "GET {path} HTTP/1.0\r\nHost: docker\r\n\r\n")?;
    let mut buf = Vec::new();
    s.take(256 << 20).read_to_end(&mut buf)?;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("bad reply from daemon")?;
    let head = String::from_utf8_lossy(&buf[..split]);
    if !head.starts_with("HTTP/1.") || head.split_whitespace().nth(1) != Some("200") {
        bail!("daemon replied: {}", head.lines().next().unwrap_or(""));
    }
    Ok(serde_json::from_slice(&buf[split + 4..])?)
}

fn ask_daemon(host: &Host, socket: &Path) -> Result<Df> {
    let socket = host.path(socket);
    // Podman's Docker-compatible service: its storage is reported already.
    let v = get(&socket, "/version")?;
    let podman = v
        .get("Components")
        .and_then(|c| c.as_array())
        .is_some_and(|c| {
            c.iter().any(|x| {
                x.get("Name")
                    .and_then(|n| n.as_str())
                    .is_some_and(|n| n.contains("Podman"))
            })
        });
    if podman {
        bail!("this socket is Podman's");
    }
    let df: Df = serde_json::from_value(get(&socket, "/system/df?verbose=1")?)?;
    Ok(df.normalize())
}

fn apply_df(df: Df, store: &mut Store) {
    let pos = |n: i64| n.max(0) as u64;
    let containers = df.containers.unwrap_or_default();
    let cname = |c: &DfContainer| {
        c.names
            .first()
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_else(|| short(&c.id))
    };
    store.images = df
        .images
        .unwrap_or_default()
        .into_iter()
        .map(|i| Image {
            names: i
                .repo_tags
                .unwrap_or_default()
                .into_iter()
                .filter(|t| !t.starts_with("<none>"))
                .collect(),
            bytes: pos(i.size),
            // SharedSize is -1 when the daemon didn't work it out.
            unique_bytes: pos(i.size - i.shared_size.max(0)),
            used_by: containers
                .iter()
                .filter(|c| c.image_id == i.id)
                .map(cname)
                .collect(),
            exact: None,
            layer_dirs: Vec::new(),
            unique_layer_dirs: Vec::new(),
            id: i.id,
        })
        .collect();
    store.volumes = df
        .volumes
        .unwrap_or_default()
        .into_iter()
        .map(|v| Volume {
            bytes: v.usage_data.map_or(0, |u| pos(u.size)),
            used_by: containers
                .iter()
                .filter(|c| {
                    c.mounts
                        .iter()
                        .any(|m| m.kind == "volume" && m.name == v.name)
                })
                .map(cname)
                .collect(),
            exact: None,
            dir: Some(store.path.join("volumes").join(&v.name)),
            name: v.name,
        })
        .collect();
    store.build_cache_bytes = df
        .build_cache
        .unwrap_or_default()
        .iter()
        .filter(|b| !b.in_use && !b.shared)
        .map(|b| pos(b.size))
        .sum();
    store.containers = containers
        .iter()
        .map(|c| Container {
            id: c.id.clone(),
            name: cname(c),
            image: Some(c.image.clone()).filter(|s| !s.is_empty()),
            kind: ContainerKind::Plain,
            bytes: pos(c.size_rw),
            complete: true,
            exact: None,
            dirs: Vec::new(),
        })
        .collect();
}

// --- Suggestions and cleanup ---

pub fn suggestions(stores: &[Store]) -> Vec<Suggestion> {
    let mut out = Vec::new();
    for dangling in [true, false] {
        let mut bytes = 0;
        let mut items = Vec::new();
        let mut actions = Vec::new();
        for s in stores {
            let imgs: Vec<&Image> = s
                .images
                .iter()
                .filter(|i| i.used_by.is_empty() && i.names.is_empty() == dangling)
                .collect();
            if imgs.is_empty() {
                continue;
            }
            bytes += imgs.iter().map(|i| i.unique_bytes).sum::<u64>();
            items.extend(
                imgs.iter()
                    .map(|i| format!("{} ({})", i.display_name(), s.owner)),
            );
            actions.push(Action::DockerRemoveImages {
                owner: s.owner.clone(),
                image_ids: imgs.iter().map(|i| i.id.clone()).collect(),
            });
        }
        if actions.is_empty() {
            continue;
        }
        let n = items.len();
        out.push(if dangling {
            Suggestion {
                kind: "docker-dangling-images".into(),
                title: format!("{n} outdated Docker images"),
                detail: "Older versions of Docker images, replaced by newer downloads or \
                         builds and not used by any container. (Same as `docker image prune`.)"
                    .into(),
                risk: Risk::Safe,
                bytes,
                items,
                actions,
            }
        } else {
            Suggestion {
                kind: "docker-unused-images".into(),
                title: format!("{n} unused Docker images"),
                detail: "Docker images are templates containers are created from. No \
                         container uses these; Docker downloads them again if you need them."
                    .into(),
                risk: Risk::Caution,
                bytes,
                items,
                actions,
            }
        });
    }
    let cache: Vec<&Store> = stores.iter().filter(|s| s.build_cache_bytes > 0).collect();
    if !cache.is_empty() {
        out.push(Suggestion {
            kind: "docker-build-cache".into(),
            title: "Docker build cache".into(),
            detail: "Leftover steps from building Docker images, kept to make the next build \
                     faster. Builds redo them when needed. (Same as `docker builder prune`.)"
                .into(),
            risk: Risk::Safe,
            bytes: cache.iter().map(|s| s.build_cache_bytes).sum(),
            items: cache
                .iter()
                .map(|s| format!("{} ({})", s.path.display(), s.owner))
                .collect(),
            actions: cache
                .iter()
                .map(|s| Action::DockerPruneBuildCache {
                    owner: s.owner.clone(),
                })
                .collect(),
        });
    }
    out
}

fn find_store(host: &Host, owner: &str) -> Result<Store> {
    let users: Vec<User> = crate::users::users(host)
        .into_iter()
        .filter(|u| owner == "root" || u.name == owner)
        .collect();
    analyze(host, &users)
        .into_iter()
        .find(|s| s.owner == owner)
        .with_context(|| format!("no Docker storage for {owner}"))
}

/// `docker` pointed at exactly this store's daemon, never whichever one the
/// current context happens to pick.
fn docker(store: &Store) -> Vec<String> {
    vec![
        "docker".into(),
        "-H".into(),
        format!("unix://{}", store.socket.display()),
    ]
}

pub fn plan_remove_images(
    host: &Host,
    owner: &str,
    ids: &[String],
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    let store = find_store(host, owner)?;
    if store.source == Source::FolderOnly {
        bail!(
            "can't see {owner}'s Docker images right now (Docker isn't running, or this \
             needs --root)"
        );
    }
    let mut chosen = Vec::new();
    for id in ids {
        let img = store
            .images
            .iter()
            .find(|i| &i.id == id)
            .with_context(|| format!("no image {id}"))?;
        if !img.used_by.is_empty() {
            bail!(
                "{} is used by {}",
                img.display_name(),
                img.used_by.join(", ")
            );
        }
        items.push(PlanItem {
            label: img.display_name(),
            bytes: img.unique_bytes,
        });
        // By name when it has any: removing an image by id fails while it
        // has several names. Without `--force`, Docker itself still refuses
        // to remove an image a container uses.
        if img.names.is_empty() {
            chosen.push(id.clone());
        } else {
            chosen.extend(img.names.iter().cloned());
        }
    }
    if !chosen.is_empty() {
        let mut argv = docker(&store);
        argv.push("rmi".into());
        argv.extend(chosen);
        steps.push(Step::Run(argv));
    }
    Ok(())
}

pub fn plan_prune_build_cache(
    host: &Host,
    owner: &str,
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    let store = find_store(host, owner)?;
    if store.build_cache_bytes > 0 {
        items.push(PlanItem {
            label: format!("build cache in {}", store.path.display()),
            bytes: store.build_cache_bytes,
        });
        let mut argv = docker(&store);
        // --all: every cache entry no build is using right now, which is
        // what the estimate counts (not just entries no image refers to).
        argv.extend([
            "builder".into(),
            "prune".into(),
            "--all".into(),
            "--force".into(),
        ]);
        steps.push(Step::Run(argv));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    /// Two images sharing a base layer, one used by a container, plus a
    /// leftover build layer and a volume.
    #[test]
    fn reads_classic_layout_without_double_counting() {
        let root = std::env::temp_dir().join(format!("gigamap-docker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let d = root.join("var/lib/docker");
        let meta = d.join("image/overlay2");
        let layer = |chain: &str, parent: Option<&str>, diff: &str, cache: &str, size: usize| {
            let l = meta.join("layerdb/sha256").join(chain);
            write(&l.join("diff"), diff);
            write(&l.join("cache-id"), cache);
            if let Some(p) = parent {
                write(&l.join("parent"), &format!("sha256:{p}"));
            }
            write(
                &d.join("overlay2").join(cache).join("diff/f"),
                &"x".repeat(size),
            );
        };
        layer("c1", None, "sha256:d1", "base", 400_000);
        layer("c2", Some("c1"), "sha256:d2", "app", 200_000);
        layer("c3", Some("c1"), "sha256:d3", "old", 300_000);
        write(&d.join("overlay2/buildstep/diff/f"), &"x".repeat(500_000));
        let img = |id: &str, diffs: &[&str]| {
            write(
                &meta.join("imagedb/content/sha256").join(id),
                &serde_json::json!({"rootfs": {"type": "layers", "diff_ids": diffs}}).to_string(),
            );
        };
        img("aaa", &["sha256:d1", "sha256:d2"]);
        img("bbb", &["sha256:d1", "sha256:d3"]);
        write(
            &meta.join("repositories.json"),
            r#"{"Repositories":{"app":{"app:latest":"sha256:aaa","app@sha256:x":"sha256:aaa"}}}"#,
        );
        write(
            &d.join("containers/ctr1/config.v2.json"),
            r#"{"ID":"ctr1","Name":"/web","Image":"sha256:aaa","Config":{"Image":"app"},
                "MountPoints":{"/data":{"Type":"volume","Name":"db"}}}"#,
        );
        write(&meta.join("layerdb/mounts/ctr1/mount-id"), "rw1");
        write(&d.join("overlay2/rw1/diff/f"), &"x".repeat(100_000));
        write(&d.join("volumes/db/_data/f"), "x");

        // Sizes are what the files take on disk: large enough that block
        // and directory overhead (4 KiB each on ext4) can't cross a bound.
        let host = Host::new(&root);
        let stores = analyze(&host, &[]);
        assert_eq!(stores.len(), 1);
        let s = &stores[0];
        assert_eq!(s.source, Source::Disk);
        let a = s.images.iter().find(|i| i.id == "sha256:aaa").unwrap();
        let b = s.images.iter().find(|i| i.id == "sha256:bbb").unwrap();
        assert_eq!(a.names, ["app:latest"]);
        assert_eq!(a.used_by, ["web"]);
        assert!(b.used_by.is_empty() && b.names.is_empty());
        // The shared base layer is in both sizes but in neither unique size.
        assert!(a.bytes > a.unique_bytes && a.unique_bytes >= 200_000 && a.unique_bytes < 300_000);
        assert!(b.unique_bytes >= 300_000 && b.unique_bytes < 400_000);
        assert!(s.containers[0].bytes >= 100_000 && s.containers[0].bytes < 200_000);
        assert_eq!(s.volumes[0].used_by, ["web"]);
        // Only the leftover build step is build cache.
        assert!(s.build_cache_bytes >= 500_000 && s.build_cache_bytes < 600_000);

        let (mut items, mut steps) = (Vec::new(), Vec::new());
        let ids = ["sha256:aaa".to_string()];
        assert!(plan_remove_images(&host, "root", &ids, &mut items, &mut steps).is_err());
        let ids = ["sha256:bbb".to_string()];
        plan_remove_images(&host, "root", &ids, &mut items, &mut steps).unwrap();
        match &steps[0] {
            Step::Run(argv) => assert_eq!(
                argv,
                &[
                    "docker",
                    "-H",
                    "unix:///run/docker.sock",
                    "rmi",
                    "sha256:bbb"
                ]
            ),
            other => panic!("{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// The daemon's reply in the newer grouped shape, with the nulls Docker
    /// and Podman send for empty lists.
    #[test]
    fn reads_daemon_reply() {
        let json = r#"{"ImageUsage":{"Items":[
            {"Id":"sha256:a","RepoTags":["web:1"],"Size":300,"SharedSize":100},
            {"Id":"sha256:b","RepoTags":null,"Size":50,"SharedSize":-1},
            {"Id":"sha256:c","RepoTags":["<none>:<none>"],"Size":70,"SharedSize":0}]},
          "ContainerUsage":{"Items":[{"Id":"c1","Names":null,"ImageID":"sha256:a",
            "Image":"web:1","SizeRw":5,"Mounts":[{"Type":"volume","Name":"db"}]}]},
          "VolumeUsage":{"Items":[{"Name":"db","UsageData":{"Size":9}}]},
          "BuildCacheUsage":{"Items":[{"Size":40,"InUse":false,"Shared":false},
            {"Size":1000,"InUse":true,"Shared":false}]}}"#;
        let df: Df = serde_json::from_str::<Df>(json).unwrap().normalize();
        let mut s = Store {
            owner: "root".into(),
            path: "/var/lib/docker".into(),
            containerd: None,
            socket: "/run/docker.sock".into(),
            bytes: 0,
            complete: true,
            source: Source::Daemon,
            images: Vec::new(),
            containers: Vec::new(),
            volumes: Vec::new(),
            build_cache_bytes: 0,
        };
        apply_df(df, &mut s);
        let img = |id: &str| s.images.iter().find(|i| i.id == id).unwrap();
        assert_eq!(img("sha256:a").used_by, ["c1"]);
        assert_eq!(img("sha256:a").unique_bytes, 200);
        assert!(img("sha256:b").used_by.is_empty() && img("sha256:b").names.is_empty());
        assert!(img("sha256:c").names.is_empty());
        assert_eq!(s.volumes[0].used_by, ["c1"]);
        assert_eq!(s.build_cache_bytes, 40);
    }
}
