//! Podman (containers/storage) image and container usage, including
//! distrobox and toolbox containers.
//!
//! Reads the storage's own JSON bookkeeping and measures each overlay layer.
//! Rootless stores contain files owned by subordinate UIDs, so sizes are
//! only complete when running as root.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::du::{self, Usage};
use crate::host::Host;
use crate::users::User;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerKind {
    Distrobox,
    Toolbox,
    Plain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: Option<String>,
    pub kind: ContainerKind,
    /// The container's own writable layer: everything installed or changed
    /// inside it. Deleting the container deletes this.
    pub bytes: u64,
    /// False if parts of the layer couldn't be read (rootless containers
    /// need root to measure), so `bytes` is a lower bound.
    pub complete: bool,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
    /// Host directories belonging to this container (writable layer, etc.).
    #[serde(skip)]
    pub(crate) dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Image {
    pub id: String,
    pub names: Vec<String>,
    /// All layers of the image.
    pub bytes: u64,
    /// Layers no other image shares: what removing just this image frees.
    pub unique_bytes: u64,
    /// Names of containers created from this image.
    pub used_by: Vec<String>,
    /// Exact on-disk size and what removing it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
    /// Host directories of all layers in this image's chain.
    #[serde(skip)]
    pub(crate) layer_dirs: Vec<PathBuf>,
    /// Host directories of layers no other image shares.
    #[serde(skip)]
    pub(crate) unique_layer_dirs: Vec<PathBuf>,
}

impl Image {
    pub fn display_name(&self) -> String {
        self.names
            .first()
            .cloned()
            .unwrap_or_else(|| format!("<none> ({})", &self.id[..12.min(self.id.len())]))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    /// User the store belongs to ("root" for the system store).
    pub owner: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub containers: Vec<Container>,
    pub images: Vec<Image>,
    /// False if some folders couldn't be read, so sizes are too low.
    pub complete: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContainersReport {
    pub stores: Vec<Store>,
}

pub fn analyze(host: &Host, users: &[User]) -> ContainersReport {
    let mut candidates = vec![(
        "root".to_string(),
        PathBuf::from("/var/lib/containers/storage"),
    )];
    for u in users {
        candidates.push((
            u.name.clone(),
            u.home.join(".local/share/containers/storage"),
        ));
    }
    ContainersReport {
        stores: candidates
            .into_iter()
            .filter_map(|(owner, path)| read_store(host, owner, &path))
            .collect(),
    }
}

#[derive(Deserialize)]
struct LayerJson {
    id: String,
    parent: Option<String>,
}

#[derive(Deserialize)]
struct ImageJson {
    id: String,
    names: Option<Vec<String>>,
    layer: Option<String>,
}

#[derive(Deserialize)]
struct ContainerJson {
    id: String,
    names: Option<Vec<String>>,
    image: Option<String>,
    layer: Option<String>,
}

fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Vec<T> {
    crate::host::read_file(p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn read_store(host: &Host, owner: String, path: &Path) -> Option<Store> {
    let local = host.path(path);
    if !local.join("overlay-layers").is_dir() {
        return None;
    }
    let layers: Vec<LayerJson> = read_json(&local.join("overlay-layers/layers.json"));
    let images: Vec<ImageJson> = read_json(&local.join("overlay-images/images.json"));
    let containers: Vec<ContainerJson> =
        read_json(&local.join("overlay-containers/containers.json"));

    let parent: HashMap<&str, Option<&str>> = layers
        .iter()
        .map(|l| (l.id.as_str(), l.parent.as_deref()))
        .collect();
    let sizes: HashMap<&str, Usage> = layers
        .par_iter()
        .map(|l| {
            (
                l.id.as_str(),
                du::usage(&local.join("overlay").join(&l.id), 1),
            )
        })
        .collect();
    let size = |id: &str| sizes.get(id).map_or(0, |u| u.bytes);

    let chain = |top: Option<&str>| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = top;
        while let Some(id) = cur {
            if out.iter().any(|x| x == id) {
                break; // corrupt metadata; don't loop forever
            }
            out.push(id.to_string());
            cur = parent.get(id).copied().flatten();
        }
        out
    };

    let image_chains: Vec<Vec<String>> = images.iter().map(|i| chain(i.layer.as_deref())).collect();
    let mut layer_refs: HashMap<&str, usize> = HashMap::new();
    for c in &image_chains {
        for l in c {
            *layer_refs.entry(l.as_str()).or_default() += 1;
        }
    }

    let container_list: Vec<Container> = containers
        .iter()
        .map(|c| {
            let config = crate::host::read_text(
                &local
                    .join("overlay-containers")
                    .join(&c.id)
                    .join("userdata/config.json"),
            )
            .unwrap_or_default();
            let kind = if config.contains("distrobox-init") {
                ContainerKind::Distrobox
            } else if config.contains("toolbox") {
                ContainerKind::Toolbox
            } else {
                ContainerKind::Plain
            };
            Container {
                name: c
                    .names
                    .as_ref()
                    .and_then(|n| n.first().cloned())
                    .unwrap_or_else(|| c.id[..12.min(c.id.len())].to_string()),
                image: c.image.as_ref().and_then(|id| {
                    images
                        .iter()
                        .find(|i| &i.id == id)
                        .and_then(|i| i.names.as_ref()?.first().cloned())
                }),
                kind,
                bytes: c.layer.as_deref().map_or(0, size),
                complete: c
                    .layer
                    .as_deref()
                    .and_then(|l| sizes.get(l))
                    .is_none_or(Usage::complete),
                exact: None,
                dirs: c
                    .layer
                    .iter()
                    .map(|l| path.join("overlay").join(l))
                    .collect(),
                id: c.id.clone(),
            }
        })
        .collect();

    let mut image_list: Vec<Image> = images
        .iter()
        .zip(&image_chains)
        .map(|(i, ch)| Image {
            id: i.id.clone(),
            names: i.names.clone().unwrap_or_default(),
            bytes: ch.iter().map(|l| size(l)).sum(),
            unique_bytes: ch
                .iter()
                .filter(|l| layer_refs.get(l.as_str()) == Some(&1))
                .map(|l| size(l))
                .sum(),
            used_by: containers
                .iter()
                .zip(&container_list)
                .filter(|(cj, _)| cj.image.as_deref() == Some(i.id.as_str()))
                .map(|(_, c)| c.name.clone())
                .collect(),
            exact: None,
            layer_dirs: ch.iter().map(|l| path.join("overlay").join(l)).collect(),
            unique_layer_dirs: ch
                .iter()
                .filter(|l| layer_refs.get(l.as_str()) == Some(&1))
                .map(|l| path.join("overlay").join(l))
                .collect(),
        })
        .collect();
    image_list.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    let total = du::usage(&local, 1);
    Some(Store {
        owner,
        path: path.to_path_buf(),
        bytes: total.bytes,
        complete: total.complete(),
        containers: container_list,
        images: image_list,
    })
}
